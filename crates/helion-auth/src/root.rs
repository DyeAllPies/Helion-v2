//! Writing the root token to disk for the operator to read.

use std::fs;
#[cfg(unix)]
use std::io::Write;
use std::path::Path;

use crate::error::{Error, Result};

/// Persists `token` to `path` with owner-only permissions (0600) and never
/// renders it to stdout — a caller reads it from disk and applies its own
/// access controls. The parent directory is created (0700) if missing.
#[cfg(unix)]
pub fn write_root_token(token: &str, path: impl AsRef<Path>) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let path = path.as_ref();
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir).map_err(|e| Error::Other(e.to_string()))?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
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
