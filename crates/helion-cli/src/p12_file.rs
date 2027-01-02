//! Writing the PKCS#12 file.

use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::Path;

/// Writes `bytes` to `path`, readable by the owner only. A new file is created
/// with mode 0600 and an existing wider one is tightened before the bytes go
/// in: the P12 password is all that stands between a reader and the key. A
/// path that is not a regular file (`/dev/stdout`) keeps its mode.
pub fn write_p12(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let meta = file.metadata()?;
        if meta.is_file() && meta.permissions().mode() & 0o077 != 0 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    file.write_all(bytes)
}
