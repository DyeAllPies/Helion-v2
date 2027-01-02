// src/executor.rs — job execution engine for the Rust runtime.
//
// Executor::run() forks a child process for each job:
//   1. (Linux) Creates a cgroup v2 scope with memory + CPU limits. A job that
//      asks for limits is refused when they cannot be applied, unless the
//      operator set HELION_RUNTIME_LIMITS=best-effort.
//   2. (Linux) In pre_exec the child joins the cgroup, then installs the
//      Landlock ruleset and the seccomp-bpf allowlist.
//   3. Spawns the child as leader of its own session and process group, with
//      stdin /dev/null; once it exits, kills what it left in the group and in
//      the cgroup.
//   4. Reads stdout and stderr, for a bounded time after the child has exited;
//      enforces a wall-clock timeout via a kill thread, which SIGKILLs the
//      process group.
//   5. Returns a RunResponse with exit code, stdout, stderr, and kill reason.
//
// Executor::cancel() sends SIGKILL to the process group of every live run of a
// job id, via stored channels.

use crate::proto::{CancelResponse, RunRequest, RunResponse};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

/// Shared job registry: job_id → (run number, cancel sender) of each live run.
type CancelMap = Arc<Mutex<HashMap<String, Vec<(u64, oneshot::Sender<()>)>>>>;

pub struct Executor {
    cancels: CancelMap,
    /// Numbers each run, to tell two runs of one job id apart.
    next_run: AtomicU64,
    /// The cgroup v2 mount job scopes are created under.
    #[cfg(target_os = "linux")]
    cgroup_root: std::path::PathBuf,
    /// The operator's `HELION_RUNTIME_LIMITS=best-effort`, read once.
    limits_best_effort: bool,
}

impl Executor {
    pub fn new() -> Self {
        let limits =
            std::env::var_os("HELION_RUNTIME_LIMITS").map(|v| v.to_string_lossy().into_owned());
        Executor {
            limits_best_effort: limits_best_effort(limits.as_deref()),
            cancels: Arc::new(Mutex::new(HashMap::new())),
            next_run: AtomicU64::new(0),
            #[cfg(target_os = "linux")]
            cgroup_root: "/sys/fs/cgroup".into(),
        }
    }

    /// An executor whose job scopes live under a stand-in for the mount.
    #[cfg(all(test, target_os = "linux"))]
    fn with_cgroup_root(root: std::path::PathBuf) -> Self {
        Executor {
            cgroup_root: root,
            limits_best_effort: false,
            ..Executor::new()
        }
    }

    /// Execute a job synchronously (call via `tokio::task::spawn_blocking`).
    pub fn run(&self, req: RunRequest) -> RunResponse {
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let run = self.next_run.fetch_add(1, Ordering::Relaxed);
        self.cancels
            .lock()
            .unwrap()
            .entry(req.job_id.clone())
            .or_default()
            .push((run, cancel_tx));

        let resp = self.run_inner(&req, cancel_rx);

        // Only this run's entry: another run of the id may still be live.
        let mut cancels = self.cancels.lock().unwrap();
        if let Some(runs) = cancels.get_mut(&req.job_id) {
            runs.retain(|(n, _)| *n != run);
            if runs.is_empty() {
                cancels.remove(&req.job_id);
            }
        }
        resp
    }

    /// Cancel every live run of a job ID.
    pub fn cancel(&self, job_id: &str) -> CancelResponse {
        if let Some(runs) = self.cancels.lock().unwrap().remove(job_id) {
            for (_, tx) in runs {
                let _ = tx.send(());
            }
            CancelResponse {
                ok: true,
                error: String::new(),
            }
        } else {
            CancelResponse {
                ok: false,
                error: format!("job {} not found", job_id),
            }
        }
    }

    fn run_inner(&self, req: &RunRequest, cancel_rx: oneshot::Receiver<()>) -> RunResponse {
        // Feature 17 — service jobs run until explicitly cancelled. The
        // node-side prober + Cancel RPC (or process self-exit) is the only
        // thing that should stop them; timeout_seconds is ignored.
        let timeout_secs = if req.is_service {
            None
        } else if req.timeout_seconds > 0 {
            Some(req.timeout_seconds as u64)
        } else {
            Some(1800) // 30-minute safety default
        };

        // A job that asked for limits never runs without them, unless the
        // operator switched that off. For a job that asks for none, cgroups are
        // best-effort: they only feed the usage report.
        let must_apply = asks_for_limits(req) && !self.limits_best_effort;
        #[cfg(not(target_os = "linux"))]
        if asks_for_limits(req) {
            let detail = "this runtime applies limits only on Linux";
            if let Some(refused) = limits_not_applied(req, must_apply, detail) {
                return refused;
            }
        }

        // ── Linux: cgroup v2 setup ────────────────────────────────────────────
        #[cfg(target_os = "linux")]
        // Every job gets a cgroup, limits or not, so peak memory and CPU
        // time can be read at the end. Zeros write no limit file.
        let cgroup = {
            let (mem, quota, period) = req
                .limits
                .as_ref()
                .map(|l| (l.memory_bytes, l.cpu_quota_us, l.cpu_period_us))
                .unwrap_or((0, 0, 0));
            match crate::cgroups::CgroupHandle::create_in(
                &self.cgroup_root,
                &req.job_id,
                mem,
                quota,
                period,
            ) {
                Ok(cg) => Some(cg),
                Err(e) => {
                    if let Some(refused) = limits_not_applied(req, must_apply, &format!("{e:#}")) {
                        return refused;
                    }
                    None
                }
            }
        };

        // Opened here, written by the child (see `join_self`).
        #[cfg(target_os = "linux")]
        let procs = match cgroup.as_ref().map(|cg| cg.open_procs()) {
            Some(Ok(f)) => Some(f),
            Some(Err(e)) => {
                if let Some(refused) = limits_not_applied(req, must_apply, &format!("{e:#}")) {
                    return refused;
                }
                None
            }
            None => None,
        };

        // ── Linux: compile seccomp filter ─────────────────────────────────────
        //
        // Operator escape hatch: `HELION_RUNTIME_SECCOMP=off` on the
        // node-agent process env disables the seccomp-bpf allowlist
        // for every job this runtime spawns. Shipped for the MNIST
        // heterogeneous-scheduling demo (feature 21) so Python ML
        // workloads whose CPython-level syscalls aren't in the
        // allowlist can still run on a Rust-runtime node. Defaults
        // to enforcing — operators opt in explicitly per-cluster.
        #[cfg(target_os = "linux")]
        let seccomp_prog = {
            let disabled = std::env::var("HELION_RUNTIME_SECCOMP")
                .map(|v| {
                    v.eq_ignore_ascii_case("off") || v == "0" || v.eq_ignore_ascii_case("disabled")
                })
                .unwrap_or(false);
            match seccomp_program(disabled, crate::seccomp_filter::build_job_filters) {
                Ok(p) => p,
                Err(e) => {
                    return RunResponse {
                        job_id: req.job_id.clone(),
                        exit_code: -1,
                        error: format!(
                            "seccomp filter failed to compile, job not started (set HELION_RUNTIME_SECCOMP=off to run without it): {e}"
                        ),
                        ..Default::default()
                    };
                }
            }
        };

        // ── Linux: Landlock ruleset (parent side, before fork) ────────────────
        //
        // Jobs may read and write only the allow-list in sandbox.rs, so they
        // cannot read Helion state. `HELION_RUNTIME_SANDBOX=off` is the
        // explicit operator opt-out; a kernel without Landlock otherwise
        // refuses the job (fail closed).
        #[cfg(target_os = "linux")]
        let sandbox_ruleset = if crate::sandbox::disabled() {
            tracing::warn!(
                "job sandbox disabled via HELION_RUNTIME_SANDBOX (opt-in; jobs can read Helion state)"
            );
            None
        } else {
            match crate::sandbox::build_ruleset(&req.working_dir) {
                Ok(r) => Some(r),
                Err(e) => {
                    return RunResponse {
                        job_id: req.job_id.clone(),
                        exit_code: -1,
                        error: format!("job sandbox could not be set up, job not started: {e}"),
                        ..Default::default()
                    };
                }
            }
        };

        // ── spawn ─────────────────────────────────────────────────────────────
        // In the child: join the cgroup, then Landlock, then seccomp. A failure
        // of any of them makes spawn return Err: the job does not run. One
        // exception: when the job need not apply limits (it asks for none, or
        // best-effort), a failed cgroup join is retried without the cgroup and
        // the job runs.
        #[cfg(target_os = "linux")]
        let (spawned, in_cgroup) = {
            use std::os::fd::{AsRawFd, RawFd};
            use std::os::unix::process::CommandExt;

            let sandbox_fd = sandbox_ruleset.as_ref().map(|r| r.raw());
            let spawn = |procs_fd: Option<RawFd>| {
                let mut cmd = build_command(req);
                let prog = seccomp_prog.clone();
                if procs_fd.is_some() || sandbox_fd.is_some() || prog.is_some() {
                    // SAFETY: runs after fork in child process; only
                    // async-signal-safe operations (write, prctl, the
                    // landlock_restrict_self syscall) are performed, on values
                    // built before fork.
                    unsafe {
                        cmd.pre_exec(move || {
                            if let Some(fd) = procs_fd {
                                crate::cgroups::join_self(fd)?;
                            }
                            if let Some(fd) = sandbox_fd {
                                crate::sandbox::restrict_self(fd)?;
                            }
                            if let Some(prog) = &prog {
                                crate::seccomp_filter::apply_job_filters(prog)?;
                            }
                            Ok(())
                        });
                    }
                }
                cmd.spawn()
            };

            let fd = procs.as_ref().map(|f| f.as_raw_fd());
            // `in_cgroup` is true only when the process was really placed
            // there; otherwise the cgroup is empty and reads as zero usage.
            let mut in_cgroup = fd.is_some();
            let mut spawned = spawn(fd);
            if matches!(&spawned, Err(e) if e.raw_os_error() == Some(crate::cgroups::JOIN_FAILED)) {
                let detail = "the job could not join its cgroup";
                if let Some(refused) = limits_not_applied(req, must_apply, detail) {
                    return refused;
                }
                in_cgroup = false;
                spawned = spawn(None);
            }
            (spawned, in_cgroup)
        };
        #[cfg(not(target_os = "linux"))]
        let spawned = build_command(req).spawn();
        // The ruleset fd is only needed until the child has been forked.
        #[cfg(target_os = "linux")]
        drop(sandbox_ruleset);
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                return RunResponse {
                    job_id: req.job_id.clone(),
                    exit_code: -1,
                    error: format!("exec failed: {}", e),
                    ..Default::default()
                }
            }
        };

        let pid = child.id();

        let group = JobGroup::new(pid);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let (exit_tx, exit_rx) = std::sync::mpsc::channel::<()>();

        // ── end leftover processes ────────────────────────────────────────────
        // A descendant that outlives the job may hold stdout/stderr open, so
        // what is left in the group and the cgroup is killed as soon as the
        // job's main process exits.
        #[cfg(target_os = "linux")]
        let scope = cgroup
            .as_ref()
            .filter(|_| in_cgroup)
            .map(|cg| cg.path().to_path_buf());
        let watched = group.clone();
        let watcher = std::thread::spawn(move || {
            let ours = wait_unreaped(pid);
            watched.close(ours);
            #[cfg(target_os = "linux")]
            if let Some(dir) = &scope {
                crate::cgroups::kill_all(dir);
            }
            let _ = done_tx.send(());
            let _ = exit_tx.send(());
        });

        // ── timeout thread ────────────────────────────────────────────────────
        // Races against process completion via a channel. Service jobs pass
        // timeout_secs = None, so this thread blocks until done_tx fires
        // (i.e. the process exits or is cancelled) and never kills on a clock.
        let timed_group = group.clone();
        let killer = std::thread::spawn(move || -> bool {
            let recv = match timeout_secs {
                Some(secs) => done_rx.recv_timeout(Duration::from_secs(secs)),
                None => done_rx
                    .recv()
                    .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
            };
            match recv {
                Ok(_) => false, // process finished normally
                // Timed out, unless the main process has already exited.
                Err(_) => timed_group.kill(),
            }
        });

        // ── cancel thread: forward cancel signal to SIGKILL ───────────────────
        let cancelled_group = group.clone();
        std::thread::spawn(move || {
            if cancel_rx.blocking_recv().is_ok() {
                cancelled_group.kill();
            }
        });

        // ── wait for child output ─────────────────────────────────────────────
        let collected = collect_output(
            &req.job_id,
            child.stdout.take(),
            child.stderr.take(),
            &exit_rx,
        );
        if collected.is_err() {
            group.kill();
        }
        // The order matters: the child is reaped only after the watcher has
        // closed the group, so no signal can reach a reused pid. The join also
        // comes before the cgroup is dropped.
        let _ = watcher.join();
        let status = child.wait();
        let timed_out = killer.join().unwrap_or(false);
        let output = match (status, collected) {
            (Ok(status), Ok((stdout, stderr))) => std::process::Output {
                status,
                stdout,
                stderr,
            },
            (Err(e), _) | (_, Err(e)) => {
                return RunResponse {
                    job_id: req.job_id.clone(),
                    exit_code: -1,
                    error: format!("wait failed: {}", e),
                    ..Default::default()
                };
            }
        };

        // ── determine kill reason (before cgroup is dropped) ─────────────────
        let exit_code = output.status.code().unwrap_or(-1);

        #[cfg(target_os = "linux")]
        let oom_killed = cgroup
            .as_ref()
            .map(|cg| cg.was_oom_killed())
            .unwrap_or(false);
        #[cfg(not(target_os = "linux"))]
        let oom_killed = false;

        // Read usage while the cgroup still exists; a job killed on timeout,
        // cancel or OOM is read the same way. No cgroup (v1, setup failure,
        // non-Linux) or a process never placed in it means usage stays
        // unreported.
        #[cfg(target_os = "linux")]
        let usage = cgroup
            .as_ref()
            .filter(|_| in_cgroup)
            .map(|cg| cg.read_usage());
        #[cfg(not(target_os = "linux"))]
        let usage: Option<CgroupUsage> = None;

        // Drop cgroup now (removes the job's directory under helion/).
        #[cfg(target_os = "linux")]
        drop(cgroup);

        let kill_reason = if timed_out {
            "Timeout".to_string()
        } else if oom_killed {
            "OOMKilled".to_string()
        } else {
            seccomp_kill_reason(&output)
        };

        RunResponse {
            job_id: req.job_id.clone(),
            exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
            error: String::new(),
            kill_reason,
            usage: usage_to_proto(usage),
        }
    }
}

/// Whether the request sets a limit the runtime has to enforce. An all-zero
/// `ResourceLimits`, or a period alone, sets none.
fn asks_for_limits(req: &RunRequest) -> bool {
    req.limits
        .as_ref()
        .is_some_and(|l| l.memory_bytes > 0 || l.cpu_quota_us > 0)
}

/// Whether the operator's `HELION_RUNTIME_LIMITS` value lets a job run without
/// the limits it asked for. Only `best-effort` does: an unknown value is warned
/// about and refuses, so that a typo never lifts the refusal.
fn limits_best_effort(value: Option<&str>) -> bool {
    let value = value.unwrap_or_default().trim();
    if value.eq_ignore_ascii_case("best-effort") {
        return true;
    }
    if !value.is_empty() && !value.eq_ignore_ascii_case("required") {
        tracing::warn!(
            "unknown HELION_RUNTIME_LIMITS={value:?} (accepted: required, best-effort); \
             jobs whose limits cannot be applied stay refused"
        );
    }
    false
}

/// The job's cgroup step failed. Returns the refusal when the job `must_apply`
/// its limits; otherwise logs and returns `None`, and the job carries on.
fn limits_not_applied(req: &RunRequest, must_apply: bool, detail: &str) -> Option<RunResponse> {
    if must_apply {
        return Some(limits_refused(&req.job_id, detail));
    }
    if asks_for_limits(req) {
        tracing::warn!(
            "job {} runs WITHOUT its resource limits, they could not be applied: {detail}",
            req.job_id
        );
    } else {
        tracing::debug!(
            "cgroup not used for job {} (no limits requested): {detail}",
            req.job_id
        );
    }
    None
}

/// The answer to a job whose limits cannot be applied: it is not started.
fn limits_refused(job_id: &str, detail: &str) -> RunResponse {
    tracing::warn!("job {job_id} refused, resource limits could not be applied: {detail}");
    RunResponse {
        job_id: job_id.to_string(),
        exit_code: -1,
        error: format!(
            "resource limits could not be applied, job not started (set HELION_RUNTIME_LIMITS=best-effort to run such jobs without limits): {detail}"
        ),
        ..Default::default()
    }
}

/// The program to start for `command`. The child's environment is cleared to
/// the job's own, so a bare name such as `python` would not be found in
/// /usr/local/bin unless the job set PATH. The Go runner (`exec.Command`)
/// looks the name up on the agent's own PATH, and jobs written for it rely on
/// that. A command with a `/`, or a job that sets PATH, is left as written, as
/// is a name found in no absolute entry of `agent_path`.
fn resolve_program(
    command: &str,
    job_sets_path: bool,
    agent_path: Option<&std::ffi::OsStr>,
) -> std::path::PathBuf {
    if job_sets_path || command.contains('/') {
        return command.into();
    }
    agent_path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(command))
        .find(|candidate| is_executable_file(candidate))
        .unwrap_or_else(|| command.into())
}

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

/// The job's command, without the Linux child-side setup.
fn build_command(req: &RunRequest) -> std::process::Command {
    let mut cmd = std::process::Command::new(resolve_program(
        &req.command,
        req.env.contains_key("PATH"),
        std::env::var_os("PATH").as_deref(),
    ));
    cmd.args(&req.args);
    cmd.env_clear();
    for (k, v) in &req.env {
        cmd.env(k, v);
    }
    // Working directory: populated by the Go staging layer
    // (internal/staging) with a per-job path so each job sees only its
    // own inputs. Empty means "inherit the agent's cwd" — legacy
    // behaviour for jobs submitted without artifact staging.
    if !req.working_dir.is_empty() {
        cmd.current_dir(&req.working_dir);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // A session, and so a process group, of the job's own (pgid = pid): timeout
    // and cancel signal the whole group, and the job has no controlling
    // terminal. Registered first, so it runs before any other child-side setup.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: runs after fork in the child; setsid is one
        // async-signal-safe syscall.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd
}

/// SIGKILL the process group led by `pid`, and `pid` itself.
fn kill_group(pid: u32) {
    // SAFETY: plain syscalls with integer arguments.
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// A job's process group, and the only way any thread signals the job.
///
/// Invariant: no signal is sent after the main process is reaped, so a reused
/// pid or group id is never signalled. While the leader is unreaped (running or
/// zombie) the kernel keeps its number. `close` is therefore called before the
/// main process is reaped.
#[derive(Clone)]
struct JobGroup {
    pid: u32,
    /// False once the group may no longer be signalled.
    open: Arc<Mutex<bool>>,
}

impl JobGroup {
    fn new(pid: u32) -> Self {
        JobGroup {
            pid,
            open: Arc::new(Mutex::new(true)),
        }
    }

    /// SIGKILL the group if it is still open; returns whether it was.
    fn kill(&self) -> bool {
        // Held across the signal, so `close` cannot return in between.
        let open = self.open.lock().unwrap();
        if *open {
            kill_group(self.pid);
        }
        *open
    }

    /// End all signalling, after one last kill of the group if `sweep`.
    fn close(&self, sweep: bool) {
        let mut open = self.open.lock().unwrap();
        if *open && sweep {
            kill_group(self.pid);
        }
        *open = false;
    }
}

/// Block until the child `pid` has exited, without reaping it: the zombie is
/// left for `Child::wait`. Returns false on any error but EINTR (ECHILD when it
/// was reaped already): the pid is then no longer ours.
#[cfg(unix)]
fn wait_unreaped(pid: u32) -> bool {
    loop {
        // SAFETY: siginfo_t is plain data, and `info` outlives the call.
        let r = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 {
            return true;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return false;
        }
    }
}

/// How long a run still reads output once the job's main process has exited
/// and its group was killed. Only a process that left the group can still
/// hold a pipe by then.
const OUTPUT_GRACE: Duration = Duration::from_secs(5);

/// The most a run keeps of each of stdout and stderr, so that a stream fits one
/// gRPC message (4 MiB default) on its way to the coordinator, and both fit one
/// IPC frame.
const OUTPUT_CAP: usize = 4 * 1024 * 1024 - 64 * 1024;

/// Read stdout and stderr to their end. Once `exited` fires, reading stops
/// after `OUTPUT_GRACE` with what has arrived by then.
///
/// Only the first `OUTPUT_CAP` bytes of each stream are kept; the rest is read
/// and dropped, so the job does not block on a full pipe. Each cut is marked by
/// a line starting `[helion:` appended to the stream: one giving the number of
/// bytes dropped at the cap, and one on a pipe still open when reading stopped.
#[cfg(unix)]
fn collect_output(
    job_id: &str,
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    exited: &std::sync::mpsc::Receiver<()>,
) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    use std::io::{ErrorKind, Read};
    use std::os::fd::{AsRawFd, OwnedFd};

    let mut pipes: [Option<std::fs::File>; 2] = [
        stdout.map(|p| OwnedFd::from(p).into()),
        stderr.map(|p| OwnedFd::from(p).into()),
    ];
    let mut out = [Vec::new(), Vec::new()];
    let mut dropped = [0u64; 2];
    let mut grace_cut = false;
    let mut chunk = vec![0u8; 64 * 1024];
    let mut deadline: Option<std::time::Instant> = None;
    while pipes.iter().any(Option::is_some) {
        if deadline.is_none() && exited.try_recv().is_ok() {
            deadline = Some(std::time::Instant::now() + OUTPUT_GRACE);
        }
        // Checked on every turn, so a writer that never stops cannot pass it.
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            tracing::warn!(
                "job {job_id} output cut: a pipe was still open {OUTPUT_GRACE:?} after the job's main process exited"
            );
            grace_cut = true;
            break;
        }
        // poll(2) ignores a negative fd.
        let mut fds = [0, 1].map(|i| libc::pollfd {
            fd: pipes[i].as_ref().map_or(-1, |f| f.as_raw_fd()),
            events: libc::POLLIN,
            revents: 0,
        });
        // SAFETY: fds is a live array of the length passed.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, 50) } < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        for (i, fd) in fds.iter().enumerate() {
            if fd.revents == 0 {
                continue;
            }
            let Some(pipe) = pipes[i].as_mut() else {
                continue;
            };
            // One read after a ready poll does not block.
            match pipe.read(&mut chunk) {
                Ok(0) => pipes[i] = None,
                Ok(n) => {
                    let kept = n.min(OUTPUT_CAP.saturating_sub(out[i].len()));
                    out[i].extend_from_slice(&chunk[..kept]);
                    dropped[i] += (n - kept) as u64;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
    for (i, stream) in out.iter_mut().enumerate() {
        if dropped[i] > 0 {
            let marker = format!(
                "\n[helion: output cut at {OUTPUT_CAP} bytes; {} more bytes were dropped]\n",
                dropped[i]
            );
            stream.extend_from_slice(marker.as_bytes());
        }
        if grace_cut && pipes[i].is_some() {
            let marker = format!(
                "\n[helion: stopped reading {OUTPUT_GRACE:?} after the job's main process exited, with this pipe still open; any later output is lost]\n"
            );
            stream.extend_from_slice(marker.as_bytes());
        }
    }
    let [stdout, stderr] = out;
    Ok((stdout, stderr))
}

/// Peak memory and CPU time of one job, as read from its cgroup. A field is
/// `None` when it could not be read. Defined here, not in `cgroups`, because
/// that module is compiled out off Linux (main.rs) and this type is needed on
/// every platform.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CgroupUsage {
    pub peak_memory_bytes: Option<u64>,
    pub cpu_time_us: Option<u64>,
}

/// Convert cgroup usage to the wire message. `None` (and a value with both
/// fields `None`) yields no message at all, which readers take as "not
/// reported"; a flag is set only for a field that was actually read.
pub fn usage_to_proto(usage: Option<CgroupUsage>) -> Option<crate::proto::JobUsage> {
    let u = usage?;
    if u.peak_memory_bytes.is_none() && u.cpu_time_us.is_none() {
        return None;
    }
    Some(crate::proto::JobUsage {
        memory_reported: u.peak_memory_bytes.is_some(),
        peak_memory_bytes: u.peak_memory_bytes.unwrap_or(0),
        cpu_reported: u.cpu_time_us.is_some(),
        cpu_time_us: u.cpu_time_us.unwrap_or(0),
    })
}

/// Decide the seccomp program for a job. `disabled` (the operator's
/// HELION_RUNTIME_SECCOMP switch) yields no filter with a warning; otherwise a
/// filter that fails to build is an error, so the job is not started unfiltered.
#[cfg(target_os = "linux")]
fn seccomp_program(
    disabled: bool,
    build: impl FnOnce() -> anyhow::Result<[seccompiler::BpfProgram; 2]>,
) -> Result<Option<[seccompiler::BpfProgram; 2]>, String> {
    if disabled {
        tracing::warn!(
            "seccomp filter disabled via HELION_RUNTIME_SECCOMP={} (opt-in; reduces isolation)",
            std::env::var("HELION_RUNTIME_SECCOMP").unwrap_or_default()
        );
        return Ok(None);
    }
    match build() {
        Ok(p) => Ok(Some(p)),
        Err(e) => Err(e.to_string()),
    }
}

/// Returns "Seccomp" if the process was killed by SIGSYS (seccomp default
/// action on Linux), otherwise returns an empty string.
#[allow(dead_code)] // called only on Linux inside kill_reason()
fn seccomp_kill_reason(output: &std::process::Output) -> String {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::ExitStatusExt;
        // The kernel sends SIGSYS (signal 31) when a seccomp KILL filter fires.
        if output.status.signal() == Some(31) {
            return "Seccomp".to_string();
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = output;
    String::new()
}

// ── unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp directory holding an executable file named `tool`.
    fn dir_with_tool(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("helion-rt-path-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir tmp");
        let tool = dir.join("tool");
        std::fs::write(&tool, "#!/bin/sh\n").expect("write tool");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
                .expect("chmod tool");
        }
        dir
    }

    #[test]
    fn resolves_a_bare_name_on_the_agent_path() {
        let dir = dir_with_tool("resolve");
        let found = resolve_program("tool", false, Some(dir.as_os_str()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found, dir.join("tool"));
    }

    #[test]
    fn keeps_the_name_when_the_job_sets_path() {
        let dir = dir_with_tool("job-path");
        let found = resolve_program("tool", true, Some(dir.as_os_str()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found, std::path::Path::new("tool"));
    }

    #[test]
    #[cfg(unix)]
    fn build_command_resolves_a_bare_name() {
        let req = RunRequest {
            job_id: "test-bare-name".into(),
            command: "sh".into(),
            args: vec![],
            env: Default::default(),
            timeout_seconds: 5,
            limits: None,
            working_dir: String::new(),
            is_service: false,
        };
        let cmd = build_command(&req);
        let program = std::path::Path::new(cmd.get_program());
        assert!(program.is_absolute(), "program: {program:?}");
    }

    #[test]
    fn executor_new() {
        let exec = Executor::new();
        // Should have an empty cancel map.
        assert!(exec.cancels.lock().unwrap().is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn run_true_succeeds() {
        let exec = Executor::new();
        let req = RunRequest {
            job_id: "test-true".into(),
            command: "/bin/true".into(),
            args: vec![],
            env: Default::default(),
            timeout_seconds: 5,
            limits: None,
            working_dir: String::new(),
            is_service: false,
        };
        let resp = exec.run(req);
        assert_eq!(
            resp.exit_code,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&resp.stderr)
        );
        assert!(resp.kill_reason.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn run_false_fails() {
        let exec = Executor::new();
        let req = RunRequest {
            job_id: "test-false".into(),
            command: "/bin/false".into(),
            args: vec![],
            env: Default::default(),
            timeout_seconds: 5,
            limits: None,
            working_dir: String::new(),
            is_service: false,
        };
        let resp = exec.run(req);
        assert_ne!(resp.exit_code, 0);
    }

    #[test]
    #[cfg(unix)]
    fn run_captures_stdout() {
        let exec = Executor::new();
        let req = RunRequest {
            job_id: "test-echo".into(),
            command: "/usr/bin/echo".into(),
            args: vec!["hello-rust".into()],
            env: Default::default(),
            timeout_seconds: 5,
            limits: None,
            working_dir: String::new(),
            is_service: false,
        };
        let resp = exec.run(req);
        assert_eq!(resp.exit_code, 0);
        assert!(
            String::from_utf8_lossy(&resp.stdout).contains("hello-rust"),
            "stdout: {:?}",
            resp.stdout
        );
    }

    #[test]
    #[cfg(unix)]
    fn run_timeout_kills_job() {
        let exec = Executor::new();
        let req = RunRequest {
            job_id: "test-timeout".into(),
            command: "/bin/sleep".into(),
            args: vec!["60".into()],
            env: Default::default(),
            timeout_seconds: 1,
            limits: None,
            working_dir: String::new(),
            is_service: false,
        };
        let resp = exec.run(req);
        assert_eq!(resp.kill_reason, "Timeout", "expected Timeout kill_reason");
    }

    /// Feature 17 parity: a service job's timeout_seconds must be ignored.
    /// The process sleeps for longer than timeout_seconds; a non-service
    /// job would be killed (see run_timeout_kills_job above), but a
    /// service job must run to completion.
    #[test]
    #[cfg(unix)]
    fn run_service_job_ignores_timeout() {
        let exec = Executor::new();
        let req = RunRequest {
            job_id: "test-service-timeout".into(),
            command: "/bin/sleep".into(),
            args: vec!["2".into()],
            env: Default::default(),
            timeout_seconds: 1,
            limits: None,
            working_dir: String::new(),
            is_service: true,
        };
        let resp = exec.run(req);
        assert_eq!(
            resp.exit_code, 0,
            "service job should complete, not be killed"
        );
        assert_ne!(
            resp.kill_reason, "Timeout",
            "service job must not be killed by timeout_seconds"
        );
    }

    #[test]
    fn cancel_unknown_job_returns_error() {
        let exec = Executor::new();
        let resp = exec.cancel("does-not-exist");
        assert!(!resp.ok);
        assert!(!resp.error.is_empty());
    }

    #[test]
    fn run_bad_command_returns_error() {
        let exec = Executor::new();
        let req = RunRequest {
            job_id: "test-bad-cmd".into(),
            command: "/nonexistent/binary".into(),
            args: vec![],
            env: Default::default(),
            timeout_seconds: 5,
            limits: None,
            working_dir: String::new(),
            is_service: false,
        };
        let resp = exec.run(req);
        assert_ne!(resp.exit_code, 0);
        assert!(
            !resp.error.is_empty(),
            "expected error message for missing binary"
        );
    }

    #[test]
    fn zero_timeout_defaults_to_1800() {
        let exec = Executor::new();
        let req = RunRequest {
            job_id: "test-zero-timeout".into(),
            command: "/bin/true".into(),
            args: vec![],
            env: Default::default(),
            timeout_seconds: 0,
            limits: None,
            working_dir: String::new(),
            is_service: false,
        };
        let resp = exec.run(req);
        assert_eq!(resp.exit_code, 0, "zero-timeout job should still succeed");
        assert!(resp.kill_reason.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn run_passes_env_vars() {
        let exec = Executor::new();
        let mut env = std::collections::HashMap::new();
        env.insert("MY_VAR".into(), "hello_from_test".into());
        let req = RunRequest {
            job_id: "test-env".into(),
            command: "/usr/bin/env".into(),
            args: vec![],
            env,
            timeout_seconds: 5,
            limits: None,
            working_dir: String::new(),
            is_service: false,
        };
        let resp = exec.run(req);
        assert_eq!(resp.exit_code, 0);
        let stdout = String::from_utf8_lossy(&resp.stdout);
        assert!(
            stdout.contains("MY_VAR=hello_from_test"),
            "env not passed: {}",
            stdout
        );
    }

    #[test]
    #[cfg(unix)]
    fn run_captures_stderr() {
        let exec = Executor::new();
        let req = RunRequest {
            job_id: "test-stderr".into(),
            command: "/bin/sh".into(),
            args: vec!["-c".into(), "echo err_msg >&2".into()],
            env: Default::default(),
            timeout_seconds: 5,
            limits: None,
            working_dir: String::new(),
            is_service: false,
        };
        let resp = exec.run(req);
        assert_eq!(resp.exit_code, 0);
        let stderr = String::from_utf8_lossy(&resp.stderr);
        assert!(
            stderr.contains("err_msg"),
            "stderr not captured: {}",
            stderr
        );
    }

    #[test]
    fn seccomp_kill_reason_non_linux_returns_empty() {
        let output = std::process::Output {
            status: std::process::Command::new("/bin/true")
                .status()
                .unwrap_or_else(|_| {
                    std::process::Command::new("cmd")
                        .arg("/C")
                        .arg("exit 0")
                        .status()
                        .unwrap()
                }),
            stdout: vec![],
            stderr: vec![],
        };
        let reason = seccomp_kill_reason(&output);
        #[cfg(not(target_os = "linux"))]
        assert!(reason.is_empty());
        #[cfg(target_os = "linux")]
        {
            // On Linux, normal exit -> no SIGSYS -> empty string
            assert!(reason.is_empty());
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn ordinary_jobs_run_under_default_filter() {
        use crate::seccomp_filter::{ordinary_job_dir, ORDINARY_JOBS};

        let exec = Executor::new();
        for (i, script) in ORDINARY_JOBS.iter().enumerate() {
            let dir = ordinary_job_dir("exec", i);
            let resp = exec.run(RunRequest {
                job_id: format!("test-ordinary-{i}"),
                command: "/bin/sh".into(),
                args: vec!["-c".into(), (*script).into()],
                env: Default::default(),
                timeout_seconds: 10,
                limits: None,
                working_dir: dir.to_string_lossy().into_owned(),
                is_service: false,
            });
            let _ = std::fs::remove_dir_all(&dir);

            assert!(
                resp.kill_reason.is_empty() && resp.exit_code == 0,
                "{script}: kill_reason {:?}, exit {}, error {:?}, stderr: {}",
                resp.kill_reason,
                resp.exit_code,
                resp.error,
                String::from_utf8_lossy(&resp.stderr)
            );
            // A tool that warns about a refused call may still exit 0.
            assert!(
                resp.stderr.is_empty(),
                "{script}: stderr: {}",
                String::from_utf8_lossy(&resp.stderr)
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_job_cannot_read_file_system_space() {
        let dir = crate::seccomp_filter::ordinary_job_dir("statfs", 0);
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
        // Control: `stat` of the same directory works.
        let plain = run("test-stat", "stat .");
        let space = run("test-statfs", "stat -f .");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            plain.exit_code,
            0,
            "error {:?}, stderr: {}",
            plain.error,
            String::from_utf8_lossy(&plain.stderr)
        );
        let stderr = String::from_utf8_lossy(&space.stderr);
        assert_ne!(space.exit_code, 0, "stat -f succeeded");
        assert!(
            space.kill_reason.is_empty(),
            "kill_reason {:?}",
            space.kill_reason
        );
        assert!(stderr.contains("not supported"), "stderr: {stderr}");
    }

    /// When `working_dir` is set, the child process must be cd'd into it
    /// before exec. This mirrors Go's `TestGoRuntime_WorkingDir_CdIntoIt`
    /// and is load-bearing for artifact staging (internal/staging) on the
    /// Rust-runtime path.
    #[test]
    #[cfg(unix)]
    fn run_honours_working_dir() {
        let tmp = std::env::temp_dir().join(format!("helion-rt-wd-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("mkdir tmp");
        // Resolve symlinks up-front (macOS /tmp → /private/tmp) so we can
        // match whichever form `pwd` prints.
        let want = std::fs::canonicalize(&tmp)
            .unwrap_or_else(|_| tmp.clone())
            .to_string_lossy()
            .into_owned();

        let exec = Executor::new();
        let req = RunRequest {
            job_id: "test-wd".into(),
            command: "/bin/pwd".into(),
            args: vec![],
            env: Default::default(),
            timeout_seconds: 5,
            limits: None,
            working_dir: tmp.to_string_lossy().into_owned(),
            is_service: false,
        };
        let resp = exec.run(req);
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(
            resp.exit_code,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&resp.stderr)
        );
        let got = String::from_utf8_lossy(&resp.stdout).trim().to_owned();
        let leaf = tmp.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            got == want || got.ends_with(&leaf),
            "cwd mismatch: got {:?}, want {:?}",
            got,
            want,
        );
    }

    #[test]
    #[cfg(unix)]
    fn cancel_running_job() {
        let exec = Arc::new(Executor::new());
        let exec2 = Arc::clone(&exec);

        let handle = std::thread::spawn(move || {
            let req = RunRequest {
                job_id: "test-cancel".into(),
                command: "/bin/sleep".into(),
                args: vec!["60".into()],
                env: Default::default(),
                timeout_seconds: 30,
                limits: None,
                working_dir: String::new(),
                is_service: false,
            };
            exec2.run(req)
        });

        // Wait for the job to register in the cancel map
        std::thread::sleep(Duration::from_millis(200));
        let cancel_resp = exec.cancel("test-cancel");
        assert!(cancel_resp.ok, "cancel should succeed");

        let resp = handle.join().unwrap();
        assert_ne!(resp.exit_code, 0, "cancelled job should have non-zero exit");
    }

    /// The process group, cancel of several runs, and the output cap. No run
    /// here has a cgroup: a real job scope would also kill what leaves the
    /// group, and hide whether the group kill did its part.
    #[cfg(target_os = "linux")]
    pub(super) mod group {
        use super::*;
        use std::path::{Path, PathBuf};
        use std::time::Instant;

        pub(super) const GRACE_LINE: &str = "[helion: stopped reading";

        /// A background child; prints its pid.
        const BACKGROUND_CHILD: &str = "sleep 30 & echo $!";

        fn no_cgroup() -> Executor {
            Executor::with_cgroup_root("/nonexistent/helion-no-cgroup".into())
        }

        fn run(exec: &Executor, job_id: &str, timeout: i64, script: &str) -> RunResponse {
            exec.run(RunRequest {
                job_id: job_id.into(),
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                env: [("PATH".to_string(), "/usr/bin:/bin".to_string())]
                    .into_iter()
                    .collect(),
                timeout_seconds: timeout as _,
                limits: None,
                working_dir: String::new(),
                is_service: false,
            })
        }

        /// A child that leaves the process group and then prints its pid. The
        /// script goes on only once the child has written `marker`, from
        /// outside the group. `redirect` applies to the child.
        fn setsid_child(marker: &Path, redirect: &str) -> String {
            let m = marker.display();
            format!(
                "setsid sh -c ': > {m}; exec sleep 30' {redirect}& echo $!; \
                 while [ ! -e {m} ]; do sleep 0.05; done"
            )
        }

        /// A fresh directory for the files by which a job says it has started.
        fn marker_dir(tag: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!("helion-grp-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir tmp");
            dir
        }

        fn wait_for(marker: &Path) {
            let start = Instant::now();
            while !marker.exists() {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "the job did not start"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// The pid a job printed as its first line.
        pub(super) fn first_pid(resp: &RunResponse) -> u32 {
            let stdout = String::from_utf8_lossy(&resp.stdout);
            stdout
                .lines()
                .next()
                .and_then(|l| l.trim().parse().ok())
                .unwrap_or_else(|| {
                    panic!(
                        "no pid; exit {}, error {:?}, stdout {stdout:?}, stderr {:?}",
                        resp.exit_code,
                        resp.error,
                        String::from_utf8_lossy(&resp.stderr)
                    )
                })
        }

        /// Gone, or a zombie, within 2 s.
        pub(super) fn assert_dead(pid: u32) {
            let start = Instant::now();
            loop {
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    return;
                };
                // The state follows the parenthesised name.
                let state = stat.rsplit(')').next().unwrap_or("").trim_start();
                if state.starts_with('Z') {
                    return;
                }
                if start.elapsed() >= Duration::from_secs(2) {
                    // A red run leaves no child behind.
                    kill_pid(pid);
                    panic!("process {pid} is still alive: {stat}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn kill_pid(pid: u32) {
            // SAFETY: plain syscall with integer arguments.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }

        fn assert_group_ended(resp: &RunResponse) {
            assert_dead(first_pid(resp));
            let stdout = String::from_utf8_lossy(&resp.stdout);
            assert!(!stdout.contains(GRACE_LINE), "{stdout}");
        }

        #[test]
        fn timeout_ends_a_background_child() {
            let script = format!("{BACKGROUND_CHILD}; sleep 60");
            let resp = run(&no_cgroup(), "grp-timeout", 1, &script);
            assert_eq!(resp.kill_reason, "Timeout");
            assert_group_ended(&resp);
        }

        #[test]
        fn cancel_ends_a_background_child() {
            let dir = marker_dir("cancel");
            let started = dir.join("started");
            let script = format!("{BACKGROUND_CHILD}; : > {}; sleep 60", started.display());
            let exec = no_cgroup();
            let resp = std::thread::scope(|s| {
                let job = s.spawn(|| run(&exec, "grp-cancel", 60, &script));
                wait_for(&started);
                assert!(exec.cancel("grp-cancel").ok);
                job.join().unwrap()
            });
            std::fs::remove_dir_all(&dir).unwrap();
            assert_ne!(resp.kill_reason, "Timeout");
            assert_group_ended(&resp);
        }

        #[test]
        fn a_child_left_after_exit_does_not_hold_the_run() {
            let start = Instant::now();
            let resp = run(&no_cgroup(), "grp-left", 60, BACKGROUND_CHILD);
            let elapsed = start.elapsed();
            assert_eq!(resp.exit_code, 0, "error {:?}", resp.error);
            assert!(elapsed < Duration::from_secs(4), "waited {elapsed:?}");
            assert_dead(first_pid(&resp));
        }

        #[test]
        fn a_setsid_child_holds_the_run_only_for_the_grace() {
            let dir = marker_dir("setsid");
            let script = setsid_child(&dir.join("left"), "");
            let start = Instant::now();
            let resp = run(&no_cgroup(), "grp-setsid", 60, &script);
            let elapsed = start.elapsed();
            let pid = first_pid(&resp);
            kill_pid(pid);
            std::fs::remove_dir_all(&dir).unwrap();
            assert_eq!(resp.exit_code, 0, "error {:?}", resp.error);
            assert!(
                elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(15),
                "waited {elapsed:?}"
            );
            let stdout = String::from_utf8_lossy(&resp.stdout);
            assert!(stdout.contains(GRACE_LINE), "{stdout}");
        }

        #[test]
        fn cancel_reaches_a_run_after_another_of_its_id_ended() {
            let dir = marker_dir("outlive");
            let started = dir.join("started");
            let long = format!(": > {}; sleep 60", started.display());
            let exec = no_cgroup();
            let resp = std::thread::scope(|s| {
                let job = s.spawn(|| run(&exec, "grp-twice", 30, &long));
                wait_for(&started);
                let short = s.spawn(|| run(&exec, "grp-twice", 30, "sleep 1"));
                assert_eq!(short.join().unwrap().exit_code, 0);
                let cancel = exec.cancel("grp-twice");
                assert!(cancel.ok, "{}", cancel.error);
                job.join().unwrap()
            });
            std::fs::remove_dir_all(&dir).unwrap();
            assert_ne!(resp.exit_code, 0);
            assert_ne!(resp.kill_reason, "Timeout");
            // A run that ends with no cancel leaves nothing to cancel.
            assert_eq!(run(&exec, "grp-once", 30, "true").exit_code, 0);
            assert!(
                !exec.cancel("grp-once").ok,
                "a cancel after the run ended was accepted"
            );
        }

        #[test]
        fn one_cancel_ends_every_live_run_of_an_id() {
            let dir = marker_dir("both");
            let started = [dir.join("first"), dir.join("second")];
            let scripts = started
                .each_ref()
                .map(|m| format!(": > {}; sleep 60", m.display()));
            let exec = no_cgroup();
            let responses = std::thread::scope(|s| {
                let jobs = scripts
                    .each_ref()
                    .map(|script| s.spawn(|| run(&exec, "grp-both", 20, script)));
                started.iter().for_each(|m| wait_for(m));
                assert!(exec.cancel("grp-both").ok);
                jobs.map(|job| job.join().unwrap())
            });
            std::fs::remove_dir_all(&dir).unwrap();
            for resp in responses {
                assert_ne!(resp.exit_code, 0);
                assert_ne!(resp.kill_reason, "Timeout");
            }
        }

        fn cap_marker(dropped: usize) -> String {
            format!(
                "\n[helion: output cut at {OUTPUT_CAP} bytes; {dropped} more bytes were dropped]\n"
            )
        }

        #[test]
        fn over_the_cap_keeps_the_exit_code_and_marks_the_count() {
            let script = format!(
                "head -c {} /dev/zero; head -c {} /dev/zero >&2; exit 3",
                OUTPUT_CAP + 1000,
                OUTPUT_CAP + 7
            );
            let resp = run(&no_cgroup(), "grp-over", 60, &script);
            assert_eq!(resp.exit_code, 3, "error {:?}", resp.error);
            for (stream, dropped) in [(&resp.stdout, 1000), (&resp.stderr, 7)] {
                let marker = cap_marker(dropped);
                assert_eq!(stream.len(), OUTPUT_CAP + marker.len());
                let (kept, tail) = stream.split_at(OUTPUT_CAP);
                assert!(kept.iter().all(|&b| b == 0), "the kept bytes differ");
                assert_eq!(String::from_utf8_lossy(tail), marker);
            }
        }

        #[test]
        fn output_exactly_at_the_cap_is_unmarked() {
            let script = format!("head -c {OUTPUT_CAP} /dev/zero");
            let resp = run(&no_cgroup(), "grp-at", 60, &script);
            assert_eq!(resp.exit_code, 0, "error {:?}", resp.error);
            assert_eq!(resp.stdout.len(), OUTPUT_CAP);
        }

        #[test]
        fn only_the_stream_a_child_still_holds_is_marked() {
            let dir = marker_dir("held");
            let script = setsid_child(&dir.join("left"), "2>/dev/null ");
            let resp = run(&no_cgroup(), "grp-held", 60, &script);
            kill_pid(first_pid(&resp));
            std::fs::remove_dir_all(&dir).unwrap();
            let stdout = String::from_utf8_lossy(&resp.stdout);
            assert!(stdout.contains(GRACE_LINE), "{stdout}");
            assert_eq!(String::from_utf8_lossy(&resp.stderr), "");
        }
    }

    /// Fresh directories that no sandbox rule covers, for the caller to
    /// remove. The first is beside the test binary, under the cargo target
    /// directory. The second is under `/run`, where the runtime socket and the
    /// node's identity file live; it is there only when this user can create
    /// it (root can, an ordinary user cannot).
    #[cfg(target_os = "linux")]
    fn ungranted_dirs(tag: &str) -> Vec<std::path::PathBuf> {
        let name = format!("helion-rt-deny-{}-{tag}", std::process::id());
        let exe = std::env::current_exe().expect("current_exe");
        let beside = exe.parent().expect("test binary directory").join(&name);
        // Never skip: under a granted directory every denial test would be
        // testing nothing.
        for granted in [
            "/tmp", "/var/tmp", "/dev", "/usr", "/opt", "/etc", "/proc", "/sys",
        ] {
            assert!(
                !beside.starts_with(granted),
                "{} is inside the job allow-list: build with a target directory outside it",
                beside.display()
            );
        }
        let _ = std::fs::remove_dir_all(&beside);
        std::fs::create_dir_all(&beside).expect("mkdir ungranted dir");
        let mut dirs = vec![beside];
        let run = std::path::Path::new("/run").join(&name);
        let _ = std::fs::remove_dir_all(&run);
        if std::fs::create_dir(&run).is_ok() {
            dirs.push(run);
        }
        dirs
    }

    /// Run `script` under `/bin/sh` in `dir`; the script reads `arg` as `"$1"`,
    /// so no path is spliced into shell text.
    #[cfg(target_os = "linux")]
    fn run_script_in(
        job_id: &str,
        dir: &std::path::Path,
        script: &str,
        arg: &std::path::Path,
    ) -> RunResponse {
        Executor::new().run(RunRequest {
            job_id: job_id.into(),
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                "sh".into(),
                arg.to_string_lossy().into_owned(),
            ],
            env: Default::default(),
            timeout_seconds: 10,
            limits: None,
            working_dir: dir.to_string_lossy().into_owned(),
            is_service: false,
        })
    }

    /// The job runs as the same user as the file's owner, so the file mode does
    /// not protect it: only the sandbox does (#225).
    #[test]
    #[cfg(target_os = "linux")]
    fn a_job_cannot_read_outside_the_allow_list() {
        use std::os::unix::fs::PermissionsExt;

        const MARKER: &str = "node-identity-marker";
        let wd = crate::seccomp_filter::ordinary_job_dir("deny-read", 0);
        let dirs = ungranted_dirs("read");
        // Control: the same sandbox does read its own working directory.
        let control = run_script_in("test-deny-read-control", &wd, "cat a", &wd);
        let mut denied = Vec::new();
        for (i, dir) in dirs.iter().enumerate() {
            let identity = dir.join("node-identity.pem");
            std::fs::write(&identity, MARKER).expect("write identity");
            std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o600))
                .expect("chmod identity");
            denied.push((
                run_script_in(
                    &format!("test-deny-read-file-{i}"),
                    &wd,
                    "cat \"$1\"",
                    &identity,
                ),
                run_script_in(&format!("test-deny-read-dir-{i}"), &wd, "ls \"$1\"", dir),
            ));
        }
        let _ = std::fs::remove_dir_all(&wd);
        for dir in &dirs {
            let _ = std::fs::remove_dir_all(dir);
        }

        for resp in std::iter::once(&control).chain(denied.iter().flat_map(|(f, d)| [f, d])) {
            assert!(
                resp.error.is_empty() && resp.kill_reason.is_empty(),
                "error {:?}, kill_reason {:?}, stderr: {}",
                resp.error,
                resp.kill_reason,
                String::from_utf8_lossy(&resp.stderr)
            );
        }
        assert_eq!(
            control.exit_code,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&control.stderr)
        );
        assert_eq!(control.stdout, b"x\n");
        for (file, listing) in &denied {
            for resp in [file, listing] {
                let stderr = String::from_utf8_lossy(&resp.stderr);
                assert_ne!(resp.exit_code, 0, "read succeeded, stderr: {stderr}");
                assert!(stderr.contains("Permission denied"), "stderr: {stderr}");
            }
            assert!(
                !String::from_utf8_lossy(&file.stdout).contains(MARKER),
                "the job read the identity file"
            );
        }
    }

    /// The working directory is outside `/tmp` here, so only its own grant can
    /// make these reads and writes work.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_job_reads_and_writes_its_working_directory() {
        let dirs = ungranted_dirs("wd");
        let wd = &dirs[0];
        std::fs::write(wd.join("a"), "x\n").expect("write a");
        let resp = run_script_in(
            "test-working-dir",
            wd,
            "cat a && echo y > b && cat b && mkdir d && echo z > d/c && cat d/c",
            wd,
        );
        let written = wd.join("d").join("c").exists();
        for dir in &dirs {
            let _ = std::fs::remove_dir_all(dir);
        }

        let stderr = String::from_utf8_lossy(&resp.stderr);
        assert!(
            resp.error.is_empty() && resp.kill_reason.is_empty(),
            "error {:?}, kill_reason {:?}, stderr: {stderr}",
            resp.error,
            resp.kill_reason
        );
        assert_eq!(resp.exit_code, 0, "stderr: {stderr}");
        assert!(stderr.is_empty(), "stderr: {stderr}");
        assert_eq!(resp.stdout, b"x\ny\nz\n");
        assert!(written, "d/c is missing on the host");
    }

    /// Each ungranted directory stands for the runtime socket's folder: a job
    /// that could create a file there could plant a socket.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_job_cannot_create_a_file_in_the_socket_directory() {
        let wd = crate::seccomp_filter::ordinary_job_dir("deny-sock", 0);
        let dirs = ungranted_dirs("sock");
        let script = "echo x > \"$1\"";
        // Control: the same script creates a file where the job may write.
        let control = run_script_in("test-deny-sock-control", &wd, script, &wd.join("new"));
        let mut denied = Vec::new();
        for (i, dir) in dirs.iter().enumerate() {
            let target = dir.join("new");
            let resp = run_script_in(&format!("test-deny-sock-{i}"), &wd, script, &target);
            denied.push((resp, target.exists()));
        }
        let _ = std::fs::remove_dir_all(&wd);
        for dir in &dirs {
            let _ = std::fs::remove_dir_all(dir);
        }

        for resp in std::iter::once(&control).chain(denied.iter().map(|(r, _)| r)) {
            assert!(
                resp.error.is_empty() && resp.kill_reason.is_empty(),
                "error {:?}, kill_reason {:?}, stderr: {}",
                resp.error,
                resp.kill_reason,
                String::from_utf8_lossy(&resp.stderr)
            );
        }
        assert_eq!(
            control.exit_code,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&control.stderr)
        );
        for (resp, created) in &denied {
            let stderr = String::from_utf8_lossy(&resp.stderr);
            assert_ne!(resp.exit_code, 0, "create succeeded, stderr: {stderr}");
            assert!(stderr.contains("Permission denied"), "stderr: {stderr}");
            assert!(!created, "the job created a file outside the allow-list");
        }
    }

    /// Fail closed: a job must not start unfiltered because the build failed.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_seccomp_filter_that_fails_to_build_is_an_error() {
        assert!(matches!(
            seccomp_program(false, || Err(anyhow::anyhow!("boom"))),
            Err(m) if m == "boom"
        ));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_disabled_seccomp_filter_is_not_built() {
        assert!(matches!(
            seccomp_program(true, || panic!("build was called")),
            Ok(None)
        ));
    }

    /// The real builder yields a filter, not the "no filter" answer.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_job_seccomp_filters_build() {
        assert!(matches!(
            seccomp_program(false, crate::seccomp_filter::build_job_filters),
            Ok(Some(_))
        ));
    }

    /// The test process stands for the runtime (the job's parent), and a
    /// process it spawns for another job or the node. Below Landlock ABI 6
    /// both signals get through: that is the documented gap.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_job_cannot_signal_processes_outside_its_sandbox() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;

        let abi = crate::sandbox::abi_version().expect("Landlock ABI");
        // Written past libtest's capture, so a passing run still shows it.
        let _ = std::io::stderr().write_all(format!("\nLandlock ABI {abi}\n").as_bytes());
        let wd = crate::seccomp_filter::ordinary_job_dir("scope", 0);
        let run = |job_id: &str, script: &str, pid: u32| {
            run_script_in(job_id, &wd, script, std::path::Path::new(&pid.to_string()))
        };
        let own_pid = std::process::id();
        // Control: a job may signal its own child.
        let control = run(
            "test-scope-control",
            "sleep 5 & p=$!; kill \"$p\" && echo ok",
            own_pid,
        );
        // Signal 0 only: a real signal would kill the test if the scope were
        // missing.
        let runtime = run("test-scope-runtime", "kill -0 \"$1\"", own_pid);
        let mut victim = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn victim");
        let sibling = run("test-scope-sibling", "kill -KILL \"$1\"", victim.id());
        // Read the victim before the clean-up kill, which also sends signal 9.
        let state = if abi >= 6 {
            victim.try_wait()
        } else {
            victim.wait().map(Some)
        };
        let _ = victim.kill();
        let _ = victim.wait();
        let _ = std::fs::remove_dir_all(&wd);

        for resp in [&control, &runtime, &sibling] {
            assert!(
                resp.error.is_empty() && resp.kill_reason.is_empty(),
                "error {:?}, kill_reason {:?}, stderr: {}",
                resp.error,
                resp.kill_reason,
                String::from_utf8_lossy(&resp.stderr)
            );
        }
        assert_eq!(
            control.exit_code,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&control.stderr)
        );
        assert_eq!(control.stdout, b"ok\n");
        for resp in [&runtime, &sibling] {
            let stderr = String::from_utf8_lossy(&resp.stderr);
            if abi >= 6 {
                assert_ne!(resp.exit_code, 0, "signal sent, stderr: {stderr}");
                assert!(stderr.contains("not permitted"), "stderr: {stderr}");
            } else {
                assert_eq!(resp.exit_code, 0, "ABI {abi}, stderr: {stderr}");
            }
        }
        let state = state.expect("wait for victim");
        if abi >= 6 {
            assert_eq!(state, None, "the job's signal reached the victim");
        } else {
            assert_eq!(state.and_then(|s| s.signal()), Some(9), "ABI {abi}");
        }
    }

    /// Jobs against a plain directory standing in for the cgroup mount.
    #[cfg(target_os = "linux")]
    mod limits {
        use super::*;
        use crate::proto::ResourceLimits;
        use std::fs;
        use std::path::{Path, PathBuf};

        /// A fresh stand-in root; `v2` gives it `cgroup.controllers`.
        fn fake_root(tag: &str, v2: bool) -> PathBuf {
            let root = std::env::temp_dir().join(format!("helion-ex-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            if v2 {
                fs::write(root.join("cgroup.controllers"), "").unwrap();
            }
            root
        }

        /// The job's scope directory, with these empty interface files.
        fn fake_scope(root: &Path, job_id: &str, files: &[&str]) -> PathBuf {
            let dir = root.join("helion").join(job_id);
            fs::create_dir_all(&dir).unwrap();
            for f in files {
                fs::write(dir.join(f), "").unwrap();
            }
            dir
        }

        fn some_limits() -> Option<ResourceLimits> {
            Some(ResourceLimits {
                memory_bytes: 64 << 20,
                cpu_quota_us: 50_000,
                cpu_period_us: 100_000,
            })
        }

        fn run_in(
            root: &Path,
            job_id: &str,
            limits: Option<ResourceLimits>,
            script: &str,
        ) -> RunResponse {
            let exec = Executor::with_cgroup_root(root.to_path_buf());
            run_with(&exec, job_id, limits, script)
        }

        /// An executor on `root` with `HELION_RUNTIME_LIMITS=best-effort`.
        fn best_effort_in(root: &Path) -> Executor {
            let mut exec = Executor::with_cgroup_root(root.to_path_buf());
            exec.limits_best_effort = true;
            exec
        }

        fn run_with(
            exec: &Executor,
            job_id: &str,
            limits: Option<ResourceLimits>,
            script: &str,
        ) -> RunResponse {
            exec.run(RunRequest {
                job_id: job_id.into(),
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                env: [("PATH".to_string(), "/usr/bin:/bin".to_string())]
                    .into_iter()
                    .collect(),
                timeout_seconds: 60,
                limits,
                working_dir: String::new(),
                is_service: false,
            })
        }

        fn assert_refused(resp: &RunResponse, marker: &Path) {
            assert!(
                resp.error.contains("resource limits could not be applied"),
                "error: {:?}",
                resp.error
            );
            assert_eq!(resp.exit_code, -1);
            assert!(!marker.exists(), "the refused job ran");
        }

        fn assert_ran(resp: &RunResponse) {
            assert_eq!(resp.error, "");
            assert_eq!(
                resp.exit_code,
                0,
                "kill_reason {:?}, stderr: {}",
                resp.kill_reason,
                String::from_utf8_lossy(&resp.stderr)
            );
        }

        #[test]
        fn limits_are_refused_without_cgroup2() {
            let root = fake_root("v1", false);
            let marker = root.join("ran");
            let script = format!(": > {}", marker.display());
            let resp = run_in(&root, "refused-v1", some_limits(), &script);
            assert_refused(&resp, &marker);
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn job_with_zero_limits_runs_without_cgroup2() {
            let root = fake_root("zero", false);
            let period_only = ResourceLimits {
                cpu_period_us: 100_000,
                ..Default::default()
            };
            for limits in [ResourceLimits::default(), period_only] {
                assert_ran(&run_in(&root, "zero-limits", Some(limits), "exit 0"));
            }
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn job_joins_its_cgroup_before_exec() {
            let root = fake_root("join", true);
            let dir = fake_scope(
                &root,
                "joins",
                &["cgroup.procs", "cgroup.kill", "memory.swap.max"],
            );
            let script = format!("cat {}", dir.join("cgroup.procs").display());
            let resp = run_in(&root, "joins", some_limits(), &script);
            assert_ran(&resp);
            assert_eq!(String::from_utf8_lossy(&resp.stdout).trim(), "0");
            fs::remove_dir_all(&root).unwrap();
        }

        /// A scope whose `cgroup.procs` opens but cannot be written.
        fn unjoinable_scope(root: &Path, job_id: &str) {
            let dir = fake_scope(root, job_id, &["cgroup.kill", "memory.swap.max"]);
            std::os::unix::fs::symlink("/dev/full", dir.join("cgroup.procs")).unwrap();
        }

        #[test]
        fn limited_job_is_refused_when_it_cannot_join() {
            let root = fake_root("full", true);
            unjoinable_scope(&root, "full-limited");
            let marker = root.join("ran");
            let script = format!(": > {}", marker.display());
            let resp = run_in(&root, "full-limited", some_limits(), &script);
            assert_refused(&resp, &marker);
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn unlimited_job_runs_when_it_cannot_join() {
            let root = fake_root("fullfree", true);
            unjoinable_scope(&root, "full-unlimited");
            let resp = run_in(&root, "full-unlimited", None, "exit 0");
            assert_ran(&resp);
            assert!(resp.usage.is_none());
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn leftover_process_is_ended_with_the_job() {
            let root = fake_root("left", true);
            // No cgroup.kill: the runtime signals the listed pids itself.
            let dir = fake_scope(&root, "leftover", &["cgroup.procs", "memory.swap.max"]);
            // `setsid` takes the leftover out of the job's process group, so
            // only the cgroup kill can reach it.
            let script = format!(
                "setsid sleep 30 & echo $!; echo $! > {}; sleep 0.3",
                dir.join("cgroup.procs").display()
            );
            let start = std::time::Instant::now();
            let resp = run_in(&root, "leftover", some_limits(), &script);
            let elapsed = start.elapsed();
            assert_ran(&resp);
            // First: it kills a leftover that is still alive, which a later
            // failure would otherwise leave running.
            super::group::assert_dead(super::group::first_pid(&resp));
            let stdout = String::from_utf8_lossy(&resp.stdout);
            assert!(!stdout.contains(super::group::GRACE_LINE), "{stdout}");
            assert!(
                elapsed < Duration::from_secs(4),
                "waited {elapsed:?} for the leftover"
            );
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn best_effort_runs_a_limited_job_without_cgroup2() {
            let root = fake_root("be-v1", false);
            let marker = root.join("ran");
            let script = format!(": > {}", marker.display());
            let exec = best_effort_in(&root);
            assert_ran(&run_with(&exec, "be-v1", some_limits(), &script));
            assert!(marker.exists(), "the job did not run");
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn best_effort_runs_a_limited_job_that_cannot_join() {
            let root = fake_root("be-full", true);
            unjoinable_scope(&root, "be-full");
            let exec = best_effort_in(&root);
            let resp = run_with(&exec, "be-full", some_limits(), "exit 0");
            assert_ran(&resp);
            assert!(resp.usage.is_none());
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn best_effort_still_applies_limits_that_can_be_applied() {
            let root = fake_root("be-apply", true);
            let dir = fake_scope(
                &root,
                "be-applies",
                &["cgroup.procs", "cgroup.kill", "memory.swap.max"],
            );
            let script = format!("cat {}", dir.join("memory.max").display());
            let exec = best_effort_in(&root);
            let resp = run_with(&exec, "be-applies", some_limits(), &script);
            assert_ran(&resp);
            assert_eq!(String::from_utf8_lossy(&resp.stdout).trim(), "67108864");
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn limited_job_has_its_swap_capped() {
            let root = fake_root("swapcap", true);
            let dir = fake_scope(
                &root,
                "swap-capped",
                &["cgroup.procs", "cgroup.kill", "memory.swap.max"],
            );
            let script = format!("cat {}", dir.join("memory.swap.max").display());
            let resp = run_in(&root, "swap-capped", some_limits(), &script);
            assert_ran(&resp);
            assert_eq!(String::from_utf8_lossy(&resp.stdout).trim(), "0");
            fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn only_best_effort_lifts_the_refusal() {
            for (value, lifts) in [
                (None, false),
                (Some(""), false),
                (Some("required"), false),
                (Some("off"), false),
                (Some("0"), false),
                (Some("besteffort"), false),
                (Some("best-effort"), true),
                (Some("Best-Effort"), true),
                (Some(" best-effort\n"), true),
            ] {
                assert_eq!(limits_best_effort(value), lifts, "value {value:?}");
            }
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn sigsys_is_reported_as_a_seccomp_kill() {
        use std::os::unix::process::ExitStatusExt;

        // A raw wait status with no exit bits is the number of the signal.
        let reason = |raw| {
            seccomp_kill_reason(&std::process::Output {
                status: std::process::ExitStatus::from_raw(raw),
                stdout: vec![],
                stderr: vec![],
            })
        };
        assert_eq!(reason(31), "Seccomp");
        assert_eq!(reason(9), "");
    }

    #[test]
    #[cfg(unix)]
    fn five_concurrent_jobs_each_keep_their_own_output() {
        let exec = Executor::new();
        std::thread::scope(|s| {
            let jobs: Vec<_> = (0..5)
                .map(|i| {
                    let exec = &exec;
                    s.spawn(move || {
                        exec.run(RunRequest {
                            job_id: format!("test-concurrent-{i}"),
                            command: "/bin/echo".into(),
                            args: vec![format!("output-of-{i}")],
                            env: Default::default(),
                            timeout_seconds: 30,
                            limits: None,
                            working_dir: String::new(),
                            is_service: false,
                        })
                    })
                })
                .collect();
            for (i, job) in jobs.into_iter().enumerate() {
                let resp = job.join().unwrap();
                assert_eq!(resp.exit_code, 0, "error {:?}", resp.error);
                assert_eq!(
                    String::from_utf8_lossy(&resp.stdout),
                    format!("output-of-{i}\n")
                );
            }
        });
    }
}
