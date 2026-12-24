// src/sandbox.rs — Landlock filesystem sandbox for jobs, plus the helpers the
// runtime uses to protect itself (non-dumpable, socket peer check).
//
// On Landlock ABI 6 (Linux 6.12) and later the ruleset also scopes signals and
// abstract unix sockets to the job's own domain.
//
// Landlock is driven with raw syscalls (libc is already a dependency; no
// landlock or nix crate). The ruleset is built on the parent side before fork
// (allocation is fine there); the child only calls `restrict_self`, which is
// async-signal-safe (prctl + one syscall, no allocation, no logging).

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

// Landlock syscall numbers: the same on every architecture since Linux 5.13.
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

const LANDLOCK_CREATE_RULESET_VERSION: libc::c_ulong = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: libc::c_ulong = 1;
const NO_FLAGS: libc::c_ulong = 0;

const ACCESS_EXECUTE: u64 = 1 << 0;
const ACCESS_WRITE_FILE: u64 = 1 << 1;
const ACCESS_READ_FILE: u64 = 1 << 2;
const ACCESS_READ_DIR: u64 = 1 << 3;
const ACCESS_REMOVE_DIR: u64 = 1 << 4;
const ACCESS_REMOVE_FILE: u64 = 1 << 5;
const ACCESS_MAKE_CHAR: u64 = 1 << 6;
const ACCESS_MAKE_DIR: u64 = 1 << 7;
const ACCESS_MAKE_REG: u64 = 1 << 8;
const ACCESS_MAKE_SOCK: u64 = 1 << 9;
const ACCESS_MAKE_FIFO: u64 = 1 << 10;
const ACCESS_MAKE_BLOCK: u64 = 1 << 11;
const ACCESS_MAKE_SYM: u64 = 1 << 12;
/// ABI 2.
const ACCESS_REFER: u64 = 1 << 13;
/// ABI 3.
const ACCESS_TRUNCATE: u64 = 1 << 14;

/// Every access right ABI 1 knows (bits 0-12).
const ACCESS_ABI1: u64 = ACCESS_EXECUTE
    | ACCESS_WRITE_FILE
    | ACCESS_READ_FILE
    | ACCESS_READ_DIR
    | ACCESS_REMOVE_DIR
    | ACCESS_REMOVE_FILE
    | ACCESS_MAKE_CHAR
    | ACCESS_MAKE_DIR
    | ACCESS_MAKE_REG
    | ACCESS_MAKE_SOCK
    | ACCESS_MAKE_FIFO
    | ACCESS_MAKE_BLOCK
    | ACCESS_MAKE_SYM;

/// The only rights that make sense on a non-directory.
const ACCESS_FILE_ONLY: u64 =
    ACCESS_EXECUTE | ACCESS_WRITE_FILE | ACCESS_READ_FILE | ACCESS_TRUNCATE;

const RESOLVE_NO_SYMLINKS: u64 = 0x04;

/// ABI 4 (Linux 6.7) added `handled_access_net`.
const ABI_NET: u32 = 4;
/// ABI 6 (Linux 6.12) added `scoped`.
const ABI_SCOPE: u32 = 6;
/// ABI 6 (Linux 6.12): no connecting to an abstract unix socket made outside
/// the job's domain.
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
/// ABI 6 (Linux 6.12): no signals to a process outside the job's domain.
const SCOPE_SIGNAL: u64 = 1 << 1;

/// struct landlock_ruleset_attr, full size (24 bytes). The kernel accepts a
/// struct smaller than it knows, so the size passed varies by ABI (see
/// `attr_size_for`); `scoped` comes after `handled_access_net`.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// struct landlock_path_beneath_attr.
#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

/// struct open_how (openat2), size 24.
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// A Landlock ruleset file descriptor (O_CLOEXEC, closed on drop).
pub struct Ruleset(OwnedFd);

impl Ruleset {
    pub fn raw(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// True when `v`, trimmed, is off, 0 or disabled (case-insensitive).
fn is_off(v: &str) -> bool {
    let v = v.trim();
    v.eq_ignore_ascii_case("off") || v == "0" || v.eq_ignore_ascii_case("disabled")
}

/// True when the operator turned the sandbox off with HELION_RUNTIME_SANDBOX.
pub fn disabled() -> bool {
    std::env::var("HELION_RUNTIME_SANDBOX")
        .map(|v| is_off(&v))
        .unwrap_or(false)
}

/// Colon-separated paths from the environment variable `var`; empty items
/// are dropped.
pub fn env_paths(var: &str) -> Vec<PathBuf> {
    match std::env::var(var) {
        Ok(v) => v
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Landlock ABI version of the running kernel, or an error when Landlock is
/// not usable (ENOSYS, EOPNOTSUPP, EPERM from a seccomp profile, ...).
pub fn abi_version() -> io::Result<u32> {
    // SAFETY: plain syscall with a null attr and size 0 (version query).
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<RulesetAttr>(),
            NO_FLAGS,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if r < 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::other(format!(
            "Landlock unavailable (needs Linux 5.13+ with Landlock enabled; set HELION_RUNTIME_SANDBOX=off to run jobs without the sandbox): {e}"
        )));
    }
    Ok(r as u32)
}

fn handled_for(abi: u32) -> u64 {
    let mut m = ACCESS_ABI1;
    if abi >= 2 {
        m |= ACCESS_REFER;
    }
    if abi >= 3 {
        m |= ACCESS_TRUNCATE;
    }
    m
}

/// Scopes the kernel of this ABI supports: signals and abstract unix sockets
/// from ABI 6, none before.
fn scoped_for(abi: u32) -> u64 {
    if abi >= ABI_SCOPE {
        SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
    } else {
        0
    }
}

/// Bytes of `RulesetAttr` the kernel of this ABI reads: a larger struct is
/// E2BIG unless the extra bytes are zero, so never more than it knows.
fn attr_size_for(abi: u32) -> usize {
    if abi >= ABI_SCOPE {
        24
    } else if abi >= ABI_NET {
        16
    } else {
        8
    }
}

fn is_dir_fd(fd: RawFd) -> io::Result<bool> {
    // SAFETY: st is fully written by a successful fstat.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::fstat(fd, &mut st) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((st.st_mode & libc::S_IFMT) == libc::S_IFDIR)
}

fn add_rule(ruleset: RawFd, path_fd: RawFd, access: u64) -> io::Result<()> {
    let attr = PathBeneath {
        allowed_access: access,
        parent_fd: path_fd,
    };
    // SAFETY: attr outlives the call; the kernel reads 12 bytes from it.
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset as libc::c_long,
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const PathBeneath,
            NO_FLAGS,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Grant `access` beneath `path`. A missing path is skipped.
fn grant(ruleset: RawFd, path: &Path, access: u64, handled: u64) -> io::Result<()> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::other(format!("path contains NUL: {}", path.display())))?;
    // SAFETY: c is a valid NUL-terminated string.
    let raw = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if raw < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOENT) {
            tracing::debug!(path = %path.display(), "sandbox: path absent, not granted");
            return Ok(());
        }
        return Err(io::Error::other(format!("open {}: {e}", path.display())));
    }
    // SAFETY: raw is a freshly opened descriptor we own.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut access = access & handled;
    // A directory-only right on a file is EINVAL.
    if !is_dir_fd(fd.as_raw_fd())? {
        access &= ACCESS_FILE_ONLY;
    }
    add_rule(ruleset, fd.as_raw_fd(), access)
        .map_err(|e| io::Error::other(format!("landlock add rule {}: {e}", path.display())))
}

/// Grant `access` beneath the request's working directory, opened with
/// openat2 and RESOLVE_NO_SYMLINKS. Other jobs can write to /tmp, so one
/// could swap the folder, or a parent of it, for a symlink to /app/state
/// before this open, and a plain open would then make the grant follow it
/// (a read-only grant from HELION_RUNTIME_SANDBOX_READ stays read-only for
/// the same reason). Every error is returned, ENOENT included.
fn grant_working_dir(ruleset: RawFd, dir: &str, access: u64) -> io::Result<()> {
    let c = CString::new(dir)
        .map_err(|_| io::Error::other(format!("working_dir contains NUL: {dir}")))?;
    let how = OpenHow {
        flags: (libc::O_PATH | libc::O_CLOEXEC | libc::O_DIRECTORY) as u64,
        mode: 0,
        resolve: RESOLVE_NO_SYMLINKS,
    };
    // SAFETY: c and how outlive the call; size matches struct open_how.
    let raw = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD as libc::c_long,
            c.as_ptr(),
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>() as libc::c_ulong,
        )
    };
    if raw < 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::other(format!(
            "working directory {dir} refused (it must exist, be a directory and have no symlink in its path): {e}"
        )));
    }
    // SAFETY: raw is a freshly opened descriptor we own.
    let fd = unsafe { OwnedFd::from_raw_fd(raw as RawFd) };
    add_rule(ruleset, fd.as_raw_fd(), access)
        .map_err(|e| io::Error::other(format!("landlock add rule {dir}: {e}")))
}

/// Build the job ruleset (parent side, before fork).
pub fn build_ruleset(working_dir: &str) -> io::Result<Ruleset> {
    let abi = abi_version()?;
    let handled = handled_for(abi);

    let attr = RulesetAttr {
        handled_access_fs: handled,
        handled_access_net: 0,
        scoped: scoped_for(abi),
    };
    // SAFETY: attr outlives the call; the kernel reads only `attr_size_for`
    // bytes, all inside the struct.
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const RulesetAttr,
            attr_size_for(abi) as libc::c_ulong,
            NO_FLAGS,
        )
    };
    if r < 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::other(format!("landlock create ruleset: {e}")));
    }
    // SAFETY: r is a new descriptor we own (the kernel sets O_CLOEXEC).
    let ruleset = Ruleset(unsafe { OwnedFd::from_raw_fd(r as RawFd) });
    let rs = ruleset.raw();

    let read_exec = ACCESS_READ_FILE | ACCESS_READ_DIR | ACCESS_EXECUTE;
    for p in [
        "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/opt", "/etc", "/proc",
        "/sys",
    ] {
        grant(rs, Path::new(p), read_exec, handled)?;
    }
    for p in env_paths("HELION_RUNTIME_SANDBOX_READ") {
        grant(rs, &p, read_exec, handled)?;
    }

    // /dev: no EXECUTE, no MAKE_*; GPU nodes keep working.
    let dev = ACCESS_READ_FILE | ACCESS_WRITE_FILE | ACCESS_READ_DIR | ACCESS_TRUNCATE;
    grant(rs, Path::new("/dev"), dev, handled)?;

    for p in ["/tmp", "/var/tmp", "/dev/shm"] {
        grant(rs, Path::new(p), handled, handled)?;
    }
    for p in env_paths("HELION_RUNTIME_SANDBOX_WRITE") {
        grant(rs, &p, handled, handled)?;
    }
    if !working_dir.is_empty() {
        grant_working_dir(rs, working_dir, handled)?;
    }

    Ok(ruleset)
}

/// Enter the sandbox (child side, after fork). Async-signal-safe: only
/// prctl and one syscall; no allocation, no logging.
pub fn restrict_self(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain prctl / syscall with integer arguments.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, fd as libc::c_long, NO_FLAGS) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Mark this process non-dumpable (no ptrace or /proc/<pid>/mem by same-uid
/// processes).
pub fn make_non_dumpable() -> io::Result<()> {
    // SAFETY: plain prctl with integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A socket peer is allowed only when it is this process's parent and runs as
/// the same uid. Every other input is refused.
pub fn peer_allowed(peer_pid: Option<i32>, peer_uid: u32, parent_pid: i32, my_uid: u32) -> bool {
    peer_pid == Some(parent_pid) && peer_uid == my_uid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn is_off_reads_only_the_off_words() {
        for v in ["off", "OFF", "0", "disabled", " Disabled\n"] {
            assert!(is_off(v), "{v:?} should be off");
        }
        // Anything else must leave the sandbox on.
        for v in ["", "on", "1", "false", "of"] {
            assert!(!is_off(v), "{v:?} should not be off");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn only_a_parent_with_the_same_uid_is_allowed() {
        let allowed = |pid, uid| peer_allowed(pid, uid, 10, 1000);
        assert!(allowed(Some(10), 1000));
        assert!(!allowed(Some(11), 1000));
        assert!(!allowed(Some(10), 0));
        assert!(!allowed(Some(11), 0));
        assert!(!allowed(None, 1000));
    }

    /// The flag is read in a child, so the test process stays dumpable.
    #[test]
    #[cfg(target_os = "linux")]
    fn make_non_dumpable_reads_back_zero_in_a_child() {
        use std::os::unix::process::CommandExt;

        fn dumpable_in_child(call: bool) -> Option<i32> {
            let mut cmd = std::process::Command::new("/bin/true");
            // SAFETY: runs after fork in the child; only syscalls.
            unsafe {
                cmd.pre_exec(move || {
                    if call {
                        make_non_dumpable()?;
                    }
                    // Exit before exec, which would reset the flag.
                    libc::_exit(libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0))
                });
            }
            cmd.status().expect("spawn child").code()
        }

        // Control: without the call the child is dumpable.
        assert_eq!(dumpable_in_child(false), Some(1));
        assert_eq!(dumpable_in_child(true), Some(0));
    }

    /// A job can swap a folder under /tmp for a symlink to Helion state, so no
    /// part of a working directory's path may be a symlink.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_symlinked_working_dir_is_refused() {
        // Canonical, so that the only symlink in a path is the one made here.
        let base = std::env::temp_dir()
            .canonicalize()
            .expect("canonicalize temp dir")
            .join(format!("helion-rt-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real").join("sub")).expect("mkdir real/sub");
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).expect("symlink");
        let build = |dir: PathBuf| {
            build_ruleset(&dir.to_string_lossy())
                .map(drop)
                .map_err(|e| e.to_string())
        };
        let real = build(base.join("real").join("sub"));
        let linked = [
            build(base.join("link")),
            build(base.join("link").join("sub")),
        ];
        let _ = std::fs::remove_dir_all(&base);

        // Control: the same folder by its real path is accepted.
        assert_eq!(real, Ok(()));
        for result in linked {
            let e = result.expect_err("a symlinked working directory was accepted");
            assert!(
                e.contains("working directory") && e.contains("refused"),
                "error: {e}"
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn scopes_start_at_abi_6() {
        for abi in 1..=5 {
            assert_eq!(scoped_for(abi), 0, "ABI {abi}");
        }
        assert_eq!(scoped_for(6), 3);
        assert_eq!(scoped_for(7), 3);
    }

    /// An older kernel refuses a longer attr whose extra bytes are not zero.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_attr_size_follows_the_abi() {
        for (abi, size) in [(1, 8), (2, 8), (3, 8), (4, 16), (5, 16), (6, 24), (9, 24)] {
            assert_eq!(attr_size_for(abi), size, "ABI {abi}");
        }
        assert_eq!(std::mem::size_of::<RulesetAttr>(), 24);
    }

    /// The listener belongs to the test process, which is outside the job's
    /// domain. Below ABI 6 the connect succeeds: that is the documented gap.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_job_cannot_reach_an_abstract_socket_made_outside() {
        use std::io::Write;
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
        use std::os::unix::process::CommandExt;

        /// Connect to `addr` in a child, sandboxed when a ruleset is given.
        /// The exit code is 0 or the connect's errno.
        fn connect_in_child(addr: &SocketAddr, ruleset: Option<RawFd>) -> Option<i32> {
            let addr = addr.clone();
            let mut cmd = std::process::Command::new("/bin/true");
            // SAFETY: runs after fork in the child; only syscalls.
            unsafe {
                cmd.pre_exec(move || {
                    if let Some(fd) = ruleset {
                        restrict_self(fd)?;
                    }
                    let code = match UnixStream::connect_addr(&addr) {
                        Ok(_) => 0,
                        Err(e) => e.raw_os_error().unwrap_or(255),
                    };
                    libc::_exit(code)
                });
            }
            cmd.status().expect("spawn child").code()
        }

        let abi = abi_version().expect("Landlock ABI");
        // Written past libtest's capture, so a passing run still shows it.
        let _ = std::io::stderr().write_all(format!("\nLandlock ABI {abi}\n").as_bytes());
        let name = format!("helion-rt-scope-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name).expect("abstract address");
        let _listener = UnixListener::bind_addr(&addr).expect("bind abstract socket");

        // Control: without the sandbox the connect succeeds.
        assert_eq!(connect_in_child(&addr, None), Some(0));
        let ruleset = build_ruleset("").expect("build ruleset");
        let expected = if abi >= 6 { libc::EPERM } else { 0 };
        assert_eq!(
            connect_in_child(&addr, Some(ruleset.raw())),
            Some(expected),
            "Landlock ABI {abi}"
        );
    }
}
