// src/executor.rs — job execution engine for the Rust runtime.
//
// Executor::run() forks a child process for each job:
//   1. (Linux) Creates a cgroup v2 scope with memory + CPU limits.
//   2. (Linux) Installs a seccomp-bpf allowlist in the child via pre_exec.
//   3. Spawns the child and adds its PID to the cgroup.
//   4. Waits for the child; enforces a wall-clock timeout via a kill thread.
//   5. Returns a RunResponse with exit code, stdout, stderr, and kill reason.
//
// Executor::cancel() sends SIGKILL to a running job via a stored channel.

use crate::proto::{CancelResponse, RunRequest, RunResponse};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

/// Shared job registry: job_id → cancel sender.
type CancelMap = Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>;

pub struct Executor {
    cancels: CancelMap,
}

impl Executor {
    pub fn new() -> Self {
        Executor {
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Execute a job synchronously (call via `tokio::task::spawn_blocking`).
    pub fn run(&self, req: RunRequest) -> RunResponse {
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        self.cancels
            .lock()
            .unwrap()
            .insert(req.job_id.clone(), cancel_tx);

        let resp = self.run_inner(&req, cancel_rx);

        self.cancels.lock().unwrap().remove(&req.job_id);
        resp
    }

    /// Cancel a running job by job ID.
    pub fn cancel(&self, job_id: &str) -> CancelResponse {
        if let Some(tx) = self.cancels.lock().unwrap().remove(job_id) {
            let _ = tx.send(());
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
            match crate::cgroups::CgroupHandle::create(&req.job_id, mem, quota, period) {
                Ok(cg) => Some(cg),
                Err(e) => {
                    if req.limits.is_some() {
                        tracing::warn!("cgroup setup failed: {}", e);
                    } else {
                        // No limits were asked for; accounting is best-effort.
                        tracing::debug!("cgroup setup failed (no limits requested): {}", e);
                    }
                    None
                }
            }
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
            match seccomp_program(disabled, crate::seccomp_filter::build_allowlist) {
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

        // ── build Command ─────────────────────────────────────────────────────
        let mut cmd = std::process::Command::new(&req.command);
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
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        // ── Linux: install Landlock, then seccomp, in child via pre_exec ──────
        // A failure here makes spawn return Err: the job does not run.
        #[cfg(target_os = "linux")]
        if sandbox_ruleset.is_some() || seccomp_prog.is_some() {
            use std::os::unix::process::CommandExt;
            let sandbox_fd = sandbox_ruleset.as_ref().map(|r| r.raw());
            // SAFETY: runs after fork in child process; only async-signal-safe
            // operations (prctl, the landlock_restrict_self syscall) are
            // performed, on values built before fork.
            unsafe {
                cmd.pre_exec(move || {
                    if let Some(fd) = sandbox_fd {
                        crate::sandbox::restrict_self(fd)?;
                    }
                    if let Some(prog) = &seccomp_prog {
                        crate::seccomp_filter::apply(prog)?;
                    }
                    Ok(())
                });
            }
        }

        // ── spawn ─────────────────────────────────────────────────────────────
        let spawned = cmd.spawn();
        // The ruleset fd is only needed until the child has been forked.
        #[cfg(target_os = "linux")]
        drop(sandbox_ruleset);
        let child = match spawned {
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

        // ── Linux: move child into cgroup ─────────────────────────────────────
        // `in_cgroup` is true only when the process was really placed there;
        // otherwise the cgroup is empty and its counters would read as zero.
        #[cfg(target_os = "linux")]
        let mut in_cgroup = false;
        #[cfg(target_os = "linux")]
        if let Some(ref cg) = cgroup {
            match cg.add_pid(pid) {
                Ok(()) => in_cgroup = true,
                Err(e) => {
                    if req.limits.is_some() {
                        tracing::warn!("add_pid to cgroup: {}", e);
                    } else {
                        // No limits were asked for; accounting is best-effort.
                        tracing::debug!("add_pid to cgroup (no limits requested): {}", e);
                    }
                }
            }
        }

        // ── timeout thread ────────────────────────────────────────────────────
        // Races against process completion via a channel. Service jobs pass
        // timeout_secs = None, so this thread blocks until done_tx fires
        // (i.e. the process exits or is cancelled) and never kills on a clock.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        let killer = std::thread::spawn(move || -> bool {
            let recv = match timeout_secs {
                Some(secs) => done_rx.recv_timeout(Duration::from_secs(secs)),
                None => done_rx
                    .recv()
                    .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
            };
            match recv {
                Ok(_) => false, // process finished normally
                Err(_) => {
                    // Timed out — kill the child.
                    kill_pid(pid);
                    true // timed out
                }
            }
        });

        // ── cancel thread: forward cancel signal to SIGKILL ───────────────────
        let pid_for_cancel = pid;
        std::thread::spawn(move || {
            if cancel_rx.blocking_recv().is_ok() {
                kill_pid(pid_for_cancel);
            }
        });

        // ── wait for child output ─────────────────────────────────────────────
        let output = match child.wait_with_output() {
            Ok(o) => o,
            Err(e) => {
                let _ = done_tx.send(());
                return RunResponse {
                    job_id: req.job_id.clone(),
                    exit_code: -1,
                    error: format!("wait failed: {}", e),
                    ..Default::default()
                };
            }
        };
        let _ = done_tx.send(()); // signal killer that process exited
        let timed_out = killer.join().unwrap_or(false);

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

        // Drop cgroup now (removes /sys/fs/cgroup/helion/<escaped job id>/).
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
    build: impl FnOnce() -> anyhow::Result<seccompiler::BpfProgram>,
) -> Result<Option<seccompiler::BpfProgram>, String> {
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

/// Send SIGKILL to `pid` (Unix) or silently skip (non-Unix).
fn kill_pid(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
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
        }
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
}
