// src/seccomp_filter.rs — seccomp-bpf allowlist for job processes.
//
// Builds a BPF program that allows a conservative set of syscalls and
// kills the process (SIGSYS) for everything else.  Two more filters, stacked
// on it, make some listed calls return an error instead: one refuses a few
// calls outright, one refuses `prlimit64` on a named process.  All are
// installed in the child process via pre_exec (after fork, before exec) so
// they do not restrict the runtime process itself.
//
// Syscall numbers are architecture-specific; this file targets x86-64.
// The seccompiler crate is used because it does not require libseccomp to
// be installed on the build host (it generates BPF bytecode at compile
// time rather than linking against a shared library).
//
// This module is only compiled on Linux.

use anyhow::Result;
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// The `prlimit64` filter, built by `build_job_filters` before the fork so
/// that the child only has to read it.
static OTHER_PID_REFUSAL: OnceLock<BpfProgram> = OnceLock::new();

/// Compile and return a BPF allowlist program for the default job sandbox.
///
/// Allowed syscalls cover normal process execution (I/O, memory, threading,
/// signals, file operations).  Dangerous syscalls such as ptrace(2),
/// process_vm_readv(2), and kexec_load(2) are not in the list and will
/// cause the kernel to send SIGSYS to the process and kill it immediately.
///
/// KillProcess is chosen over Errno(EPERM) so that:
///   1. The violation is unambiguously detectable (SIGSYS / signal 31).
///   2. A malicious job cannot inspect the EPERM return and adapt its
///      behaviour — it is terminated before it can react.
pub fn build_allowlist() -> Result<BpfProgram> {
    build_with(SeccompAction::KillProcess)
}

/// Compile the allowlist with `default` as the action for unlisted syscalls.
fn build_with(default: SeccompAction) -> Result<BpfProgram> {
    // Each entry: (syscall_number, vec_of_conditions).
    // An empty conditions vec means "always allow this syscall".
    let rules: BTreeMap<i64, Vec<seccompiler::SeccompRule>> = allowed_syscalls()
        .into_iter()
        .map(|nr| (nr, vec![]))
        .collect();

    let filter = SeccompFilter::new(
        rules,
        // Default action for syscalls NOT in the allowlist. Production uses
        // KillProcess: SIGSYS (signal 31), which the runtime detects as
        // kill_reason = "Seccomp".
        default,
        // Action for syscalls IN the allowlist (matching empty conditions).
        SeccompAction::Allow,
        // Target architecture — must match the process being filtered.
        TargetArch::x86_64,
    )?;

    Ok(filter.try_into()?)
}

/// Compile the filter that makes `statfs`, `getxattr`, `lgetxattr`,
/// `listxattr` and `llistxattr` return EOPNOTSUPP and allows every other call.
///
/// Landlock governs none of the five, so they would answer for paths it
/// refuses to open. It is a filter of its own because a seccompiler filter has
/// one action for all its rules.
fn build_refusals() -> Result<BpfProgram> {
    let rules: BTreeMap<i64, Vec<seccompiler::SeccompRule>> = [
        libc::SYS_statfs,
        libc::SYS_getxattr,
        libc::SYS_lgetxattr,
        libc::SYS_listxattr,
        libc::SYS_llistxattr,
    ]
    .into_iter()
    .map(|nr| (nr, vec![]))
    .collect();

    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EOPNOTSUPP as u32),
        TargetArch::x86_64,
    )?;

    Ok(filter.try_into()?)
}

/// Compile the filter that makes `prlimit64` with a non-zero pid return EPERM
/// and allows every other call.
///
/// The kernel lets a process set the limits of any process with its uid and
/// gid, so a job could lower those of another job or of a process beside it.
/// glibc and musl `getrlimit` and `setrlimit` pass pid 0, the caller. A call
/// that names a pid, the caller's own included (`prlimit --pid $$`), gets an
/// error and not a kill: the filter is built before the fork and inherited by
/// grandchildren, so "own pid" cannot be expressed in it.
fn build_other_pid_refusal() -> Result<BpfProgram> {
    // `pid_t` is 32 bits and the kernel reads no more, so neither does the
    // comparison: a caller may leave the upper half of the register dirty.
    let named = SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, 0)?;
    let rules: BTreeMap<i64, Vec<SeccompRule>> =
        [(libc::SYS_prlimit64, vec![SeccompRule::new(vec![named])?])]
            .into_iter()
            .collect();

    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        TargetArch::x86_64,
    )?;

    Ok(filter.try_into()?)
}

/// Compile the filters a job runs under. The kernel runs every installed
/// filter and takes the strictest result, so a call the allowlist does not
/// name still kills.
///
/// The `prlimit64` filter is kept in `OTHER_PID_REFUSAL` and is not part of
/// the returned pair.
pub fn build_job_filters() -> Result<[BpfProgram; 2]> {
    let _ = OTHER_PID_REFUSAL.set(build_other_pid_refusal()?);
    Ok([build_refusals()?, build_allowlist()?])
}

/// Apply the job filters to the calling process.
///
/// Call this inside the `pre_exec` hook. It does not allocate on success.
/// It fails if `build_job_filters` has not run, so no job starts without the
/// `prlimit64` filter.
pub fn apply_job_filters(filters: &[BpfProgram; 2]) -> std::io::Result<()> {
    // Before the allowlist, like the other error-returning filter.
    let other_pid = OTHER_PID_REFUSAL
        .get()
        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    apply(other_pid)?;
    for program in filters {
        apply(program)?;
    }
    Ok(())
}

/// Apply a pre-compiled BPF program to the calling process.
///
/// Call this inside the `pre_exec` hook (child side, after fork).
pub fn apply(program: &BpfProgram) -> std::io::Result<()> {
    seccompiler::apply_filter(program).map_err(|e| std::io::Error::other(e.to_string()))
}

/// Returns the list of allowed syscall numbers for x86-64.
///
/// Covers typical needs of a subprocess (process management, file I/O,
/// memory, threading, signals, networking basics).  ptrace and other
/// introspection syscalls are intentionally excluded.
#[rustfmt::skip]
fn allowed_syscalls() -> Vec<i64> {
    vec![
        // process / scheduling
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_getpid,
        libc::SYS_getppid,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        libc::SYS_getpgrp,
        libc::SYS_setsid,
        libc::SYS_setpgid,
        libc::SYS_prctl,
        libc::SYS_arch_prctl,
        libc::SYS_prlimit64,
        libc::SYS_vfork, // a shell or runtime starts a command; grants what clone does
        libc::SYS_gettid, // a program reads its own thread id
        libc::SYS_sysinfo, // a program sizes itself by host memory, load and uptime
        libc::SYS_nanosleep,
        libc::SYS_clock_nanosleep,
        libc::SYS_clock_gettime,
        libc::SYS_clock_getres,
        libc::SYS_gettimeofday,
        libc::SYS_time,
        libc::SYS_getrlimit,
        libc::SYS_setrlimit,
        libc::SYS_sched_yield,
        libc::SYS_sched_getaffinity,
        libc::SYS_sched_setaffinity,
        libc::SYS_sched_getparam,
        libc::SYS_sched_setparam,
        libc::SYS_sched_getscheduler,
        libc::SYS_sched_setscheduler,
        // memory
        libc::SYS_brk,
        libc::SYS_mmap,
        libc::SYS_munmap,
        libc::SYS_mprotect,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_mincore,
        libc::SYS_mlock,
        libc::SYS_munlock,
        // file I/O
        libc::SYS_read,
        libc::SYS_readv,
        libc::SYS_pread64,
        libc::SYS_write,
        libc::SYS_writev,
        libc::SYS_pwrite64,
        libc::SYS_open,
        libc::SYS_openat,
        libc::SYS_close,
        libc::SYS_close_range,
        libc::SYS_lseek,
        libc::SYS_dup,
        libc::SYS_dup2,
        libc::SYS_dup3,
        libc::SYS_fstat,
        libc::SYS_stat,
        libc::SYS_lstat,
        libc::SYS_statx,
        libc::SYS_statfs, // returns EOPNOTSUPP (second filter): Landlock does not govern it
        libc::SYS_getxattr, // the same; listed because `ls -l`, `cp`, `mkdir` must not be killed
        libc::SYS_lgetxattr, // the same: Landlock governs none of these
        libc::SYS_listxattr, // the same: `ls -l` asks for attribute names
        libc::SYS_llistxattr, // the same
        libc::SYS_fadvise64, // `cat`, `cp`: page-cache hint on an open fd
        libc::SYS_newfstatat,
        libc::SYS_access,
        libc::SYS_faccessat,
        libc::SYS_getcwd,
        libc::SYS_chdir,
        libc::SYS_fchdir,
        libc::SYS_readlink,
        libc::SYS_readlinkat,
        libc::SYS_getdents64,
        libc::SYS_mkdir,
        libc::SYS_mkdirat,
        libc::SYS_unlink,
        libc::SYS_unlinkat,
        libc::SYS_rename,
        libc::SYS_renameat,
        libc::SYS_renameat2,
        libc::SYS_truncate,
        libc::SYS_ftruncate,
        libc::SYS_chmod,
        libc::SYS_fchmod,
        libc::SYS_fchmodat,
        libc::SYS_chown,
        libc::SYS_fchown,
        libc::SYS_lchown,
        libc::SYS_fchownat,
        libc::SYS_umask,
        libc::SYS_sync,
        libc::SYS_fsync,
        libc::SYS_fdatasync,
        libc::SYS_sendfile,
        libc::SYS_copy_file_range,
        libc::SYS_splice,
        libc::SYS_pipe,
        libc::SYS_pipe2,
        libc::SYS_poll,
        libc::SYS_ppoll,
        libc::SYS_select,
        libc::SYS_pselect6,
        libc::SYS_epoll_create,
        libc::SYS_epoll_create1,
        libc::SYS_epoll_ctl,
        libc::SYS_epoll_wait,
        libc::SYS_epoll_pwait,
        libc::SYS_eventfd,
        libc::SYS_eventfd2,
        libc::SYS_inotify_init,
        libc::SYS_inotify_init1,
        libc::SYS_inotify_add_watch,
        libc::SYS_inotify_rm_watch,
        // fcntl / ioctl
        libc::SYS_fcntl,
        libc::SYS_ioctl,
        // signals
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigpending,
        libc::SYS_rt_sigsuspend,
        libc::SYS_rt_sigtimedwait,
        libc::SYS_kill,
        libc::SYS_tgkill,
        libc::SYS_tkill,
        libc::SYS_sigaltstack,
        // threads / futex
        libc::SYS_futex,
        libc::SYS_futex_waitv,
        libc::SYS_set_tid_address,
        libc::SYS_set_robust_list,
        libc::SYS_get_robust_list,
        libc::SYS_clone,
        libc::SYS_clone3,
        libc::SYS_wait4,
        libc::SYS_waitid,
        // network (basic — sockets but not raw/packet)
        libc::SYS_socket,
        libc::SYS_connect,
        libc::SYS_accept,
        libc::SYS_accept4,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_getsockname,
        libc::SYS_getpeername,
        libc::SYS_getsockopt,
        libc::SYS_setsockopt,
        libc::SYS_sendto,
        libc::SYS_recvfrom,
        libc::SYS_sendmsg,
        libc::SYS_recvmsg,
        libc::SYS_shutdown,
        // misc
        libc::SYS_uname,
        libc::SYS_getrusage,
        libc::SYS_getrandom,
        libc::SYS_rseq,
        libc::SYS_membarrier,
        // exec — must be allowed: the filter is installed in pre_exec (after fork,
        // before exec), so execve/execveat must be permitted or the kernel blocks
        // the exec itself and kills the child with SIGSYS before it starts.
        // Child processes inherit this filter, so the sandbox still applies.
        libc::SYS_execve,
        libc::SYS_execveat,
    ]
}

/// `/bin/sh -c` scripts that must run under the default filter. They chain
/// with `&&`: a filter kill ends only the child that made the call, so the
/// script itself has to fail with it.
/// A script must not leave the process group (no `setsid`, `set -m` or
/// daemonising), because the tracer waits on that group.
#[cfg(test)]
pub(crate) const ORDINARY_JOBS: &[&str] = &[
    "sleep 0.1 && echo ok",
    "cat /proc/version && echo",
    "ls -l . && echo",
    "cp a b && cp -r d e && echo",
    "mkdir -p m/n && echo",
    "echo x | cat | head -n 1 | grep -qx x && echo",
    "env && echo",
    "date && echo",
    "head -n 1 a && echo",
    "tail -n 1 a && echo",
    "grep x a && echo",
    "if command -v python3 >/dev/null; then python3 -c 'print(1)'; fi && echo",
    "ulimit -n >/dev/null && ulimit -n 64 && test \"$(ulimit -n)\" = 64 && echo",
    "if command -v python3 >/dev/null; then python3 -c 'import resource as r; \
     h = r.getrlimit(r.RLIMIT_NOFILE)[1]; r.setrlimit(r.RLIMIT_NOFILE, (64, h))'; fi && echo",
];

/// A fresh working directory for one ordinary job, holding file `a` and
/// directory `d` with one file. The caller removes it.
#[cfg(test)]
pub(crate) fn ordinary_job_dir(tag: &str, index: usize) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "helion-rt-job-{}-{tag}-{index}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("d")).expect("mkdir job dir");
    std::fs::write(dir.join("a"), "x\n").expect("write a");
    std::fs::write(dir.join("d").join("f"), "x\n").expect("write d/f");
    dir
}

// ── unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};

    /// Syscalls on the refused list: each must stay out of the allowlist.
    const REFUSED: [libc::c_long; 8] = [
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_bpf,
        libc::SYS_mount,
        libc::SYS_init_module,
    ];

    /// Run `script` in `dir` under the job sandbox with a filter that reports
    /// unlisted syscalls to this thread instead of killing. Returns their
    /// numbers and the top shell's exit code (None if a signal ended it).
    fn unlisted_syscalls(script: &str, dir: &str) -> (BTreeSet<i64>, Option<i32>) {
        // The errors send programs down fallback paths, so those are traced too.
        let refusals = build_refusals().expect("build refusal filter");
        let other_pid = build_other_pid_refusal().expect("build prlimit64 filter");
        let program = build_with(SeccompAction::Trace(0)).expect("build trace filter");
        let ruleset = crate::sandbox::build_ruleset(dir).expect("build ruleset");
        let fd = ruleset.raw();

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .env_clear()
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        // SAFETY: runs after fork in the child; only syscalls, on values
        // built before fork.
        unsafe {
            cmd.pre_exec(move || {
                if libc::ptrace(libc::PTRACE_TRACEME) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                crate::sandbox::restrict_self(fd)?;
                apply(&refusals)?;
                apply(&other_pid)?;
                apply(&program)
            });
        }
        // The child is not reaped through `Child`: the loop below waits for it.
        let pid = cmd.spawn().expect("spawn traced shell").id() as libc::pid_t;
        drop(ruleset);

        let mut unlisted = BTreeSet::new();
        let mut exit_code = None;
        let mut status: libc::c_int = 0;
        // SAFETY: ptrace and waitpid on our own traced child, from the thread
        // that is its tracer; `status` and `regs` outlive the calls.
        unsafe {
            assert_eq!(libc::waitpid(pid, &mut status, 0), pid, "no exec stop");
            assert!(libc::WIFSTOPPED(status), "child did not stop after exec");
            let options = libc::PTRACE_O_TRACESECCOMP
                | libc::PTRACE_O_TRACEFORK
                | libc::PTRACE_O_TRACEVFORK
                | libc::PTRACE_O_TRACECLONE
                | libc::PTRACE_O_EXITKILL;
            let null = std::ptr::null_mut::<libc::c_void>();
            assert_eq!(
                libc::ptrace(libc::PTRACE_SETOPTIONS, pid, null, options as libc::c_long),
                0,
                "PTRACE_SETOPTIONS"
            );
            libc::ptrace(libc::PTRACE_CONT, pid, null, 0 as libc::c_long);

            // The process group, never -1: other tests' children run here too.
            loop {
                let who = libc::waitpid(-pid, &mut status, libc::__WALL);
                if who < 0 {
                    break;
                }
                if !libc::WIFSTOPPED(status) {
                    if who == pid && libc::WIFEXITED(status) {
                        exit_code = Some(libc::WEXITSTATUS(status));
                    }
                    continue;
                }
                let event = status >> 16;
                if event == libc::PTRACE_EVENT_SECCOMP {
                    let mut regs: libc::user_regs_struct = std::mem::zeroed();
                    let read = libc::ptrace(
                        libc::PTRACE_GETREGS,
                        who,
                        null,
                        &mut regs as *mut libc::user_regs_struct,
                    );
                    // -1 stands for a stop whose number could not be read.
                    unlisted.insert(if read == 0 { regs.orig_rax as i64 } else { -1 });
                }
                let stop = libc::WSTOPSIG(status);
                let deliver = if event != 0 || stop == libc::SIGTRAP || stop == libc::SIGSTOP {
                    0
                } else {
                    stop
                };
                libc::ptrace(libc::PTRACE_CONT, who, null, deliver as libc::c_long);
            }
        }
        (unlisted, exit_code)
    }

    #[test]
    fn ordinary_jobs_need_no_unlisted_syscall() {
        let mut failures = Vec::new();
        for (i, script) in ORDINARY_JOBS.iter().enumerate() {
            let dir = ordinary_job_dir("trace", i);
            let (unlisted, code) = unlisted_syscalls(script, dir.to_str().expect("utf-8 dir"));
            let _ = std::fs::remove_dir_all(&dir);
            if !unlisted.is_empty() || code != Some(0) {
                failures.push(format!("{script} -> {unlisted:?} (exit {code:?})"));
            }
        }
        assert!(
            failures.is_empty(),
            "ordinary jobs made unlisted syscalls or failed; numbers map to names in \
             /usr/include/x86_64-linux-gnu/asm/unistd_64.h:\n{}",
            failures.join("\n")
        );
    }

    /// Make syscall `nr` in a child under the job filters. The child
    /// then exits 0 without exec, so no later syscall but that exit runs.
    fn probe_syscall(nr: libc::c_long) -> std::process::ExitStatus {
        let filters = build_job_filters().expect("build_job_filters");
        let mut cmd = Command::new("/bin/true");
        // SAFETY: runs after fork in the child; only syscalls. The -1
        // arguments make the call fail harmlessly if it is allowed.
        unsafe {
            cmd.pre_exec(move || {
                apply_job_filters(&filters)?;
                let bad: libc::c_long = -1;
                libc::syscall(nr, bad, bad, bad, bad, bad);
                libc::_exit(0)
            });
        }
        cmd.status().expect("spawn probe child")
    }

    #[test]
    fn refused_syscalls_kill_the_process() {
        // Positive control: an allowed call leaves the child to exit 0.
        let status = probe_syscall(libc::SYS_getpid);
        assert_eq!(status.code(), Some(0), "getpid probe: {status:?}");
        for nr in REFUSED {
            assert_eq!(
                probe_syscall(nr).signal(),
                Some(libc::SIGSYS),
                "syscall {nr} did not kill the process"
            );
        }
    }

    /// Make syscall `nr` in a child under the job filters. The child exits 0
    /// if the call returned EOPNOTSUPP and 1 otherwise.
    fn probe_unsupported(nr: libc::c_long) -> std::process::ExitStatus {
        let filters = build_job_filters().expect("build_job_filters");
        let mut cmd = Command::new("/bin/true");
        // SAFETY: runs after fork in the child; only syscalls and a read of
        // errno. The -1 arguments make the call fail harmlessly if it is
        // allowed.
        unsafe {
            cmd.pre_exec(move || {
                apply_job_filters(&filters)?;
                let bad: libc::c_long = -1;
                let ret = libc::syscall(nr, bad, bad, bad, bad, bad);
                let errno = std::io::Error::last_os_error().raw_os_error();
                let unsupported = ret == -1 && errno == Some(libc::EOPNOTSUPP);
                libc::_exit(if unsupported { 0 } else { 1 })
            });
        }
        cmd.status().expect("spawn probe child")
    }

    #[test]
    fn file_system_reads_return_an_error() {
        // Positive control: a call that succeeds makes the child exit 1.
        let status = probe_unsupported(libc::SYS_getpid);
        assert_eq!(status.code(), Some(1), "getpid probe: {status:?}");
        for nr in [
            libc::SYS_statfs,
            libc::SYS_getxattr,
            libc::SYS_lgetxattr,
            libc::SYS_listxattr,
            libc::SYS_llistxattr,
        ] {
            let status = probe_unsupported(nr);
            assert_eq!(status.code(), Some(0), "syscall {nr}: {status:?}");
        }
    }

    /// Call `prlimit64(pid, RLIMIT_NOFILE, new, old)` in a child, under the
    /// job filters if `filtered`. A `pid` of None is the child's own, by
    /// number. The child exits 0 or with the errno of the call.
    fn probe_prlimit(
        filtered: bool,
        pid: Option<libc::c_long>,
        new: Option<libc::rlimit64>,
    ) -> Option<i32> {
        let filters = filtered.then(|| build_job_filters().expect("build_job_filters"));
        let mut cmd = Command::new("/bin/true");
        // SAFETY: runs after fork in the child; only syscalls and a read of
        // errno. `new` and `old` outlive the call.
        unsafe {
            cmd.pre_exec(move || {
                if let Some(filters) = &filters {
                    apply_job_filters(filters)?;
                }
                let pid = pid.unwrap_or_else(|| libc::c_long::from(libc::getpid()));
                let mut old: libc::rlimit64 = std::mem::zeroed();
                let (new_ptr, old_ptr) = match &new {
                    Some(new) => (new as *const libc::rlimit64, std::ptr::null_mut()),
                    None => (std::ptr::null(), &mut old as *mut libc::rlimit64),
                };
                let resource = libc::RLIMIT_NOFILE as libc::c_long;
                let ret = libc::syscall(libc::SYS_prlimit64, pid, resource, new_ptr, old_ptr);
                let errno = std::io::Error::last_os_error().raw_os_error();
                libc::_exit(if ret == 0 { 0 } else { errno.unwrap_or(255) })
            });
        }
        cmd.status().expect("spawn probe child").code()
    }

    const LOW_NOFILE: libc::rlimit64 = libc::rlimit64 {
        rlim_cur: 64,
        rlim_max: 64,
    };

    /// A process of the test's own uid, outside the job filters.
    fn sleeper() -> std::process::Child {
        Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep")
    }

    #[test]
    fn prlimit_on_another_process_is_refused() {
        let mut target = sleeper();
        let pid = Some(libc::c_long::from(target.id() as libc::pid_t));
        // Positive control: the kernel alone allows the set.
        let unfiltered = probe_prlimit(false, pid, Some(LOW_NOFILE));
        let read = probe_prlimit(true, pid, None);
        let set = probe_prlimit(true, pid, Some(LOW_NOFILE));
        let own_by_number = probe_prlimit(true, None, None);
        let _ = target.kill();
        let _ = target.wait();

        assert_eq!(unfiltered, Some(0), "set without filters");
        assert_eq!(read, Some(libc::EPERM), "read of another process");
        assert_eq!(set, Some(libc::EPERM), "set on another process");
        assert_eq!(own_by_number, Some(libc::EPERM), "own pid by number");
    }

    #[test]
    fn prlimit_with_pid_zero_is_allowed() {
        assert_eq!(probe_prlimit(true, Some(0), None), Some(0), "read");
        assert_eq!(
            probe_prlimit(true, Some(0), Some(LOW_NOFILE)),
            Some(0),
            "set"
        );
        // The kernel reads the low 32 bits of the pid, which are zero here.
        assert_eq!(
            probe_prlimit(true, Some(1 << 32), None),
            Some(0),
            "read with a dirty upper half"
        );
    }

    #[test]
    fn a_job_cannot_set_another_process_limits() {
        use crate::executor::Executor;
        use crate::proto::RunRequest;

        let mut target = sleeper();
        let pid = target.id();
        let dir = ordinary_job_dir("prlimit", 0);
        let exec = Executor::new();
        let run = |job_id: &str, script: &str| {
            exec.run(RunRequest {
                job_id: job_id.into(),
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                env: Default::default(),
                timeout_seconds: 10,
                limits: None,
                working_dir: dir.to_string_lossy().into_owned(),
                is_service: false,
            })
        };

        // Positive control: the same command works outside a job.
        let outside = Command::new("/usr/bin/prlimit")
            .args(["--pid", &pid.to_string(), "--nofile=512:512"])
            .status()
            .expect("run prlimit");
        let other = run(
            "test-prlimit-other",
            &format!("/usr/bin/prlimit --pid {pid} --nofile=64:64"),
        );
        let limits = std::fs::read_to_string(format!("/proc/{pid}/limits"));
        let own = run(
            "test-prlimit-own",
            "/usr/bin/prlimit --nofile=64:64 /bin/true",
        );
        let _ = target.kill();
        let _ = target.wait();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(outside.success(), "prlimit outside a job: {outside:?}");
        let stderr = String::from_utf8_lossy(&other.stderr);
        assert!(
            other.kill_reason.is_empty() && other.exit_code != 0,
            "kill_reason {:?}, exit {}, error {:?}, stderr: {stderr}",
            other.kill_reason,
            other.exit_code,
            other.error
        );
        assert!(
            stderr.contains("Operation not permitted"),
            "stderr: {stderr}"
        );
        let limits = limits.expect("read limits");
        let nofile: Vec<&str> = limits
            .lines()
            .find_map(|line| line.strip_prefix("Max open files"))
            .expect("Max open files line")
            .split_whitespace()
            .take(2)
            .collect();
        assert_eq!(nofile, ["512", "512"]);
        assert!(
            own.kill_reason.is_empty() && own.exit_code == 0,
            "own limits: kill_reason {:?}, exit {}, stderr: {}",
            own.kill_reason,
            own.exit_code,
            String::from_utf8_lossy(&own.stderr)
        );
    }

    /// Verify the allowlist compiles to a valid BPF program without panicking.
    #[test]
    fn build_allowlist_compiles() {
        let prog = build_allowlist().expect("build_allowlist should succeed");
        // A valid BPF program is non-empty.
        assert!(
            !prog.is_empty(),
            "BPF program should have at least one instruction"
        );
    }

    /// Verify the allowed syscalls list is non-trivially populated.
    #[test]
    fn allowed_syscalls_non_empty() {
        let syscalls = allowed_syscalls();
        assert!(
            syscalls.len() > 50,
            "expected >50 allowed syscalls, got {}",
            syscalls.len()
        );
    }

    /// Verify there are no duplicate syscall numbers in the allowlist.
    #[test]
    fn no_duplicate_syscalls() {
        let mut syscalls = allowed_syscalls();
        syscalls.sort();
        let before = syscalls.len();
        syscalls.dedup();
        assert_eq!(
            syscalls.len(),
            before,
            "duplicate syscall numbers found in allowlist"
        );
    }

    /// Verify that common safe syscalls are present.
    #[test]
    fn common_syscalls_allowed() {
        let syscalls = allowed_syscalls();
        for nr in [
            libc::SYS_read,
            libc::SYS_write,
            libc::SYS_exit_group,
            libc::SYS_mmap,
        ] {
            assert!(
                syscalls.contains(&nr),
                "syscall {} must be in allowlist",
                nr
            );
        }
    }

    /// Verify that dangerous syscalls are NOT in the allowlist.
    #[test]
    fn dangerous_syscalls_blocked() {
        let syscalls = allowed_syscalls();
        for nr in REFUSED {
            assert!(
                !syscalls.contains(&nr),
                "dangerous syscall {} must NOT be in allowlist",
                nr
            );
        }
    }

    #[test]
    fn threading_syscalls_allowed() {
        let syscalls = allowed_syscalls();
        for nr in [
            libc::SYS_clone,
            libc::SYS_clone3,
            libc::SYS_futex,
            libc::SYS_set_tid_address,
        ] {
            assert!(
                syscalls.contains(&nr),
                "threading syscall {} must be allowed",
                nr
            );
        }
    }

    #[test]
    fn networking_syscalls_allowed() {
        let syscalls = allowed_syscalls();
        for nr in [
            libc::SYS_socket,
            libc::SYS_connect,
            libc::SYS_bind,
            libc::SYS_accept,
            libc::SYS_listen,
        ] {
            assert!(
                syscalls.contains(&nr),
                "networking syscall {} must be allowed",
                nr
            );
        }
    }

    #[test]
    fn file_io_syscalls_allowed() {
        let syscalls = allowed_syscalls();
        for nr in [
            libc::SYS_open,
            libc::SYS_openat,
            libc::SYS_close,
            libc::SYS_read,
            libc::SYS_write,
            libc::SYS_lseek,
        ] {
            assert!(
                syscalls.contains(&nr),
                "file I/O syscall {} must be allowed",
                nr
            );
        }
    }

    #[test]
    fn exec_syscalls_allowed() {
        let syscalls = allowed_syscalls();
        assert!(
            syscalls.contains(&libc::SYS_execve),
            "execve must be allowed for sandbox to work"
        );
        assert!(
            syscalls.contains(&libc::SYS_execveat),
            "execveat must be allowed"
        );
    }

    #[test]
    fn signal_syscalls_allowed() {
        let syscalls = allowed_syscalls();
        for nr in [
            libc::SYS_rt_sigaction,
            libc::SYS_rt_sigprocmask,
            libc::SYS_rt_sigreturn,
            libc::SYS_kill,
        ] {
            assert!(
                syscalls.contains(&nr),
                "signal syscall {} must be allowed",
                nr
            );
        }
    }

    #[test]
    fn bpf_program_has_multiple_instructions() {
        let prog = build_allowlist().expect("build should succeed");
        assert!(
            prog.len() > 10,
            "BPF program should have many instructions, got {}",
            prog.len()
        );
    }
}
