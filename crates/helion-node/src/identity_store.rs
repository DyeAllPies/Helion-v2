//! The node's issued key and certificate on disk (#218).
//!
//! One file holds `RegisterResponse.signed_certificate` verbatim (certificate PEM
//! then key PEM), so the certificate and its key can never be out of step. The
//! file is written 0600 and replaced atomically; its bytes are never logged.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};

pub struct IdentityStore {
    path: PathBuf,
}

impl IdentityStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Writes `signed` to a temp file in the same directory, then renames it over
    /// the identity file. On any error the temp file is removed.
    pub fn save(&self, signed: &[u8]) -> Result<()> {
        let file_name = self
            .path
            .file_name()
            .context("identity file path has no file name")?
            .to_os_string();
        let parent = match self.path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        create_parent(&parent)?;
        let mut temp_name = file_name;
        temp_name.push(format!(".tmp.{}", std::process::id()));
        let temp = parent.join(temp_name);

        let result = (|| -> Result<()> {
            // A crash can leave this name behind, and a container's process id
            // repeats, so clear it before `create_new` would refuse it.
            let _ = std::fs::remove_file(&temp);
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&temp).context("create temporary identity file")?;
            file.write_all(signed).context("write identity file")?;
            file.sync_all().context("sync identity file")?;
            drop(file);
            std::fs::rename(&temp, &self.path).context("replace identity file")?;
            if let Ok(dir) = std::fs::File::open(&parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }

    /// `Ok(None)` when the file is absent. A symlink, a directory or (on unix) a
    /// file readable by group or others is an error.
    pub fn load(&self) -> Result<Option<Vec<u8>>> {
        let meta = match std::fs::symlink_metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).context("stat identity file"),
        };
        if !meta.file_type().is_file() {
            bail!("identity file is not a regular file (a symlink or directory is refused)");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                bail!("identity file is readable by group or others");
            }
        }
        let bytes = std::fs::read(&self.path).context("read identity file")?;
        Ok(Some(bytes))
    }
}

/// Creates `dir` and its missing parents; on unix a directory this call creates
/// is mode 0700.
fn create_parent(dir: &std::path::Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .context("create identity file directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = IdentityStore::new(dir.path().join("identity.pem"));
        assert!(store.load().unwrap().is_none());
    }

    #[cfg(unix)]
    fn set_mode(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn saved_identity_round_trips_and_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.pem");
        let store = IdentityStore::new(&path);
        store.save(b"cert then key").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            store.load().unwrap().as_deref(),
            Some(&b"cert then key"[..])
        );
    }

    #[cfg(unix)]
    #[test]
    fn group_readable_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.pem");
        std::fs::write(&path, b"cert then key").unwrap();
        set_mode(&path, 0o644);
        assert!(IdentityStore::new(&path).load().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.pem");
        std::fs::write(&target, b"cert then key").unwrap();
        set_mode(&target, 0o600);
        let link = dir.path().join("identity.pem");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(IdentityStore::new(&link).load().is_err());
    }
}
