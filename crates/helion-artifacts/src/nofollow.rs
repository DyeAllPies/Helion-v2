//! Opens a file below a directory a job can write to, without following a
//! symlink, and only if the directory is still the one that was recorded.
//!
//! The node agent and the coordinator's backend stager both upload from such
//! a directory, so they share this walk.

use std::fmt;
use std::io;
use std::path::Path;

/// Device and inode of a directory.
pub type DirId = (u64, u64);

/// The path no longer leads to the directory that was recorded. It is the
/// inner error of the [`io::Error`] that [`open_nofollow`] returns.
#[derive(Debug)]
pub struct FolderReplaced;

impl fmt::Display for FolderReplaced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("working directory was replaced")
    }
}

impl std::error::Error for FolderReplaced {}

/// Identity of the directory at `path`. A symlink in the last component, or
/// anything else that is not a directory, is an error. Non-Unix has no
/// identity and returns `(0, 0)`.
pub fn dir_id(path: &Path) -> io::Result<DirId> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::other("is not a directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    Ok((0, 0))
}

/// Opens `<dir>/<parts...>` read-only, walking with `openat` and
/// `O_NOFOLLOW` on `dir`'s last component and on every part, so a symlink in
/// any of them fails (ELOOP on Linux) instead of being followed. A symlinked
/// folder above `dir` still works. The last part is opened `O_NONBLOCK` so a
/// FIFO returns at once; the caller's type check then refuses it. The opened
/// `dir` must have the identity `expected`, which also refuses a swapped
/// parent of `dir` ([`FolderReplaced`]).
#[cfg(unix)]
pub fn open_nofollow(
    dir: &Path,
    expected: DirId,
    parts: &[String],
) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

    fn cstr(bytes: &[u8]) -> std::io::Result<CString> {
        CString::new(bytes).map_err(|e| Error::new(ErrorKind::InvalidInput, e))
    }

    let (last, dirs) = parts
        .split_last()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "empty output path"))?;
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    let root = cstr(dir.as_os_str().as_bytes())?;
    // SAFETY: `root` is a valid NUL-terminated string; the result is checked.
    let fd = unsafe { libc::open(root.as_ptr(), dir_flags) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: `fd` is a freshly opened descriptor we own.
    let root_dir = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let metadata = root_dir.metadata()?;
    if (metadata.dev(), metadata.ino()) != expected {
        return Err(Error::other(FolderReplaced));
    }
    let mut cur = OwnedFd::from(root_dir);

    for part in dirs {
        let name = cstr(part.as_bytes())?;
        // SAFETY: `cur` is a live descriptor, `name` a valid C string.
        let fd = unsafe { libc::openat(cur.as_raw_fd(), name.as_ptr(), dir_flags) };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: `fd` is a freshly opened descriptor we own.
        cur = unsafe { OwnedFd::from_raw_fd(fd) };
    }

    let name = cstr(last.as_bytes())?;
    let file_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `cur` is a live descriptor, `name` a valid C string.
    let fd = unsafe { libc::openat(cur.as_raw_fd(), name.as_ptr(), file_flags) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: `fd` is a freshly opened descriptor we own.
    Ok(std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Non-Unix fallback: `symlink_metadata` on each prefix, then a plain
/// open. It does NOT stop a swap between the check and the open and may
/// miss Windows junctions; the real guarantee is Unix only.
#[cfg(not(unix))]
pub fn open_nofollow(
    dir: &Path,
    _expected: DirId,
    parts: &[String],
) -> std::io::Result<std::fs::File> {
    let mut cur = dir.to_path_buf();
    let check = |p: &Path| -> std::io::Result<()> {
        if std::fs::symlink_metadata(p)?.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "path contains a symlink",
            ));
        }
        Ok(())
    };
    check(&cur)?;
    for part in parts {
        cur.push(part);
        check(&cur)?;
    }
    std::fs::File::open(&cur)
}
