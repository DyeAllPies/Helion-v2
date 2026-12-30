//! Writing the root token to disk for the operator to read.

use std::fs;
#[cfg(unix)]
use std::io::Write;
use std::path::Path;

use crate::error::{Error, Result};

/// Persists `token` to `path` with owner-only permissions (0600) and never
/// renders it to stdout — a caller reads it from disk and applies its own
/// access controls. A missing parent directory is created 0700; an existing
/// one is left as it is (it may belong to another user). The file is 0600
/// whether it is new or already existed.
#[cfg(unix)]
pub fn write_root_token(token: &str, path: impl AsRef<Path>) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    let path = path.as_ref();
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| Error::Other(e.to_string()))?;
        }
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::Other(e.to_string()))?;
    // `.mode` above acts only on a new file.
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| Error::Other(e.to_string()))?;
    file.write_all(token.as_bytes())
        .map_err(|e| Error::Other(e.to_string()))?;
    println!("root token written to {} (mode 0600)", path.display());
    Ok(())
}

#[cfg(not(unix))]
pub fn write_root_token(token: &str, path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir).map_err(|e| Error::Other(e.to_string()))?;
        }
    }
    fs::write(path, token.as_bytes()).map_err(|e| Error::Other(e.to_string()))?;
    println!(
        "root token written to {} (mode 0600 unavailable on this platform)",
        path.display()
    );
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn leaves_an_existing_directory_as_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        fs::create_dir(&dir).unwrap();
        set_mode(&dir, 0o755);
        let path = dir.join("root-token");

        write_root_token("tok", &path).unwrap();

        assert_eq!(mode(&dir), 0o755);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), "tok");
    }

    #[test]
    fn creates_a_missing_directory_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        let path = dir.join("root-token");

        write_root_token("tok", &path).unwrap();

        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn tightens_an_existing_token_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("root-token");
        fs::write(&path, "an older and much longer token").unwrap();
        set_mode(&path, 0o644);

        write_root_token("tok", &path).unwrap();

        assert_eq!(mode(&path), 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), "tok");
    }
}
