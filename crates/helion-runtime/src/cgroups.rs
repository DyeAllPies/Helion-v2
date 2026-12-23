// src/cgroups.rs — cgroup v2 resource limits for job processes.
//
// Creates a per-job cgroup under /sys/fs/cgroup/helion/, one flat directory
// named by the escaped job id (see `dir_name`), writes memory.max and cpu.max
// limits, then adds the child PID to cgroup.procs.  The cgroup is removed when
// CgroupHandle is dropped.
//
// Only compiled on Linux (guarded by #[cfg(target_os = "linux")] in
// executor.rs).  On other platforms a no-op stub is used instead.

use crate::executor::CgroupUsage;
use anyhow::{Context, Result};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// Longest directory name the kernel accepts.
const NAME_MAX: usize = 255;

/// The job's one directory name under `helion/`. Ids hold `/` (workflow jobs)
/// and are only checked non-empty at submit, so every byte outside
/// [A-Za-z0-9_-] is written %XX: no nesting, no `..`, no clash with a cgroup
/// interface file (those contain a dot), and distinct ids stay distinct.
fn dir_name(job_id: &str) -> String {
    let mut out = String::with_capacity(job_id.len());
    for b in job_id.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    if out.len() <= NAME_MAX {
        return out;
    }
    // Too long for one directory: keep a prefix and add a hash of the whole id.
    // `~` is always escaped above, so this cannot equal a short id's name.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    job_id.hash(&mut hasher);
    out.truncate(NAME_MAX - 17);
    format!("{out}~{:016x}", hasher.finish())
}

/// A cgroup v2 scope created for one job.  Cleaned up on drop.
pub struct CgroupHandle {
    path: PathBuf,
}

impl CgroupHandle {
    /// Create a cgroup at /sys/fs/cgroup/helion/<escaped job id> and apply
    /// limits. The directory is removed again if a limit cannot be written.
    ///
    /// `memory_bytes` — 0 means no limit.
    /// `cpu_quota_us` — microseconds of CPU per `cpu_period_us`; 0 = no limit.
    /// `cpu_period_us` — accounting period; 0 defaults to 100 000 µs (100 ms).
    pub fn create(
        job_id: &str,
        memory_bytes: u64,
        cpu_quota_us: u64,
        cpu_period_us: u64,
    ) -> Result<Self> {
        Self::create_in(
            Path::new("/sys/fs/cgroup"),
            job_id,
            memory_bytes,
            cpu_quota_us,
            cpu_period_us,
        )
    }

    /// `create` against the cgroup mount at `root`.
    pub(crate) fn create_in(
        root: &Path,
        job_id: &str,
        memory_bytes: u64,
        cpu_quota_us: u64,
        cpu_period_us: u64,
    ) -> Result<Self> {
        // An empty id would name helion/ itself.
        if job_id.is_empty() {
            anyhow::bail!("empty job id");
        }
        // On a cgroup v1 host /sys/fs/cgroup is a plain tmpfs: as root the
        // mkdir would succeed, cgroup.procs would be a plain file and the
        // directory could never be removed. cgroup.controllers exists at the
        // root only of a cgroup v2 mount, so refuse before creating anything.
        if !root.join("cgroup.controllers").exists() {
            anyhow::bail!("{:?} is not a cgroup v2 mount", root);
        }
        let parent = root.join("helion");
        let path = parent.join(dir_name(job_id));
        fs::create_dir_all(&path).with_context(|| format!("create cgroup dir {:?}", path))?;

        // Ensure the subtree controller delegation for memory and cpu is
        // enabled on the parent cgroup (/sys/fs/cgroup/helion/).
        // Best-effort: may already be set or may require root.
        let _ = fs::write(parent.join("cgroup.subtree_control"), "+memory +cpu");

        // The handle exists before the limits are written, so a failed write
        // drops it and removes the directory.
        let handle = CgroupHandle { path };
        handle.write_limits(memory_bytes, cpu_quota_us, cpu_period_us)?;
        Ok(handle)
    }

    /// Write memory.max and cpu.max. A zero value writes no limit file.
    fn write_limits(&self, memory_bytes: u64, cpu_quota_us: u64, cpu_period_us: u64) -> Result<()> {
        let path = &self.path;
        if memory_bytes > 0 {
            fs::write(path.join("memory.max"), format!("{}\n", memory_bytes))
                .context("write memory.max")?;
            // Enable OOM kill so the kernel kills the process (not the whole
            // cgroup) and we can detect it via the exit status.
            let _ = fs::write(path.join("memory.oom.group"), "0\n");
        }

        if cpu_quota_us > 0 {
            let period = if cpu_period_us > 0 {
                cpu_period_us
            } else {
                100_000
            };
            // cpu.max format: "quota period" (both in microseconds)
            fs::write(
                path.join("cpu.max"),
                format!("{} {}\n", cpu_quota_us, period),
            )
            .context("write cpu.max")?;
        }

        Ok(())
    }

    /// Add `pid` to cgroup.procs, moving the process into this cgroup.
    pub fn add_pid(&self, pid: u32) -> Result<()> {
        fs::write(self.path.join("cgroup.procs"), format!("{}\n", pid))
            .with_context(|| format!("add pid {} to cgroup", pid))
    }

    /// Check whether an OOM kill occurred in this cgroup by reading
    /// memory.events.  Returns true if oom_kill count > 0.
    pub fn was_oom_killed(&self) -> bool {
        let events = match fs::read_to_string(self.path.join("memory.events")) {
            Ok(s) => s,
            Err(_) => return false,
        };
        for line in events.lines() {
            if let Some(rest) = line.strip_prefix("oom_kill ") {
                return rest.trim().parse::<u64>().unwrap_or(0) > 0;
            }
        }
        false
    }

    /// Read peak memory and CPU time. Call before the handle is dropped (the
    /// cgroup directory is removed then); a job killed on timeout, cancel or
    /// OOM is read the same way.
    ///
    /// Memory comes from `memory.peak` (kernel 5.19+). When that file is
    /// missing the memory is `None`; `memory.current` is never used as a
    /// fallback because it is about zero once the job has exited. CPU comes
    /// from `usage_usec` in `cpu.stat`. Any read or parse error is `None`.
    pub fn read_usage(&self) -> CgroupUsage {
        let peak_memory_bytes = fs::read_to_string(self.path.join("memory.peak"))
            .ok()
            .and_then(|s| parse_single_u64(&s));
        let cpu_time_us = fs::read_to_string(self.path.join("cpu.stat"))
            .ok()
            .and_then(|s| parse_cpu_stat_usage_usec(&s));
        CgroupUsage {
            peak_memory_bytes,
            cpu_time_us,
        }
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Parse a cgroup file holding one unsigned integer (e.g. `memory.peak`).
pub(crate) fn parse_single_u64(s: &str) -> Option<u64> {
    s.trim().parse::<u64>().ok()
}

/// Find the `usage_usec` line of a `cpu.stat` file.
pub(crate) fn parse_cpu_stat_usage_usec(s: &str) -> Option<u64> {
    s.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse::<u64>().ok())
}

impl Drop for CgroupHandle {
    fn drop(&mut self) {
        // Remove the cgroup directory.  This will fail if there are still
        // processes inside it, but by the time we drop the handle the job
        // process should already have exited.
        let _ = fs::remove_dir(&self.path);
        // The parent /sys/fs/cgroup/helion stays: jobs share it, and removing
        // it could fail a job that is starting at this moment.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::Executor;
    use crate::proto::{ResourceLimits, RunRequest, RunResponse};

    #[test]
    fn job_id_maps_to_one_path_component() {
        assert_eq!(dir_name("wf-1/a"), "wf-1%2Fa");
        assert_eq!(dir_name(".."), "%2E%2E");
        assert_eq!(dir_name("memory.max"), "memory%2Emax");
        assert_ne!(dir_name("a%2Fb"), dir_name("a/b"));
    }

    #[test]
    fn long_job_id_fits_one_component() {
        let prefix = "x".repeat(400);
        let a = dir_name(&format!("{prefix}a"));
        let b = dir_name(&format!("{prefix}b"));
        assert!(a.len() <= NAME_MAX, "len {}", a.len());
        assert!(b.len() <= NAME_MAX, "len {}", b.len());
        assert_ne!(a, b);
    }

    /// A fresh directory standing in for a cgroup mount.
    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("helion-cg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn workflow_job_cgroup_is_a_direct_child_of_helion() {
        let root = temp_root("child");
        fs::write(root.join("cgroup.controllers"), "").unwrap();
        let handle = CgroupHandle::create_in(&root, "wf-1/a", 0, 0, 0).unwrap();
        assert_eq!(handle.path().parent(), Some(root.join("helion").as_path()));
        drop(handle);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn non_cgroup2_root_is_refused_before_anything_is_created() {
        let root = temp_root("v1");
        assert!(CgroupHandle::create_in(&root, "wf-1/a", 0, 0, 0).is_err());
        assert!(!root.join("helion").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    // The real_cgroup tests write to /sys/fs/cgroup. Run them as root on cgroup
    // v2 with the memory and cpu controllers delegated:
    //
    //   HELION_RUNTIME_SECCOMP=off HELION_RUNTIME_SANDBOX=off \
    //     cargo test -p helion-runtime real_cgroup -- --ignored --test-threads=1
    //
    // SECCOMP=off: the default filter kills the scripts' `sleep` and `cat`.
    // SANDBOX=off: a kernel without Landlock would otherwise refuse the jobs.
    // Swap must be off (docker: --memory-swap equal to --memory), or the OOM
    // test's job swaps instead of being killed.

    fn run_shell(job_id: &str, memory_bytes: u64, script: &str) -> RunResponse {
        Executor::new().run(RunRequest {
            job_id: job_id.into(),
            command: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: [("PATH".to_string(), "/usr/bin:/bin".to_string())]
                .into_iter()
                .collect(),
            timeout_seconds: 60,
            limits: Some(ResourceLimits {
                memory_bytes,
                cpu_quota_us: 50_000,
                cpu_period_us: 100_000,
            }),
            working_dir: String::new(),
            is_service: false,
        })
    }

    fn assert_no_job_directory_left() {
        let left: Vec<_> = fs::read_dir("/sys/fs/cgroup/helion")
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_dir())
            .collect();
        assert!(left.is_empty(), "left behind: {left:?}");
    }

    #[test]
    #[ignore = "needs a delegated cgroup v2 hierarchy"]
    fn real_cgroup_workflow_job_reports_peak_and_is_removed() {
        // memory.peak needs kernel 5.19+.
        let has_peak = {
            let h = CgroupHandle::create("peakprobe238", 0, 0, 0).unwrap();
            h.path().join("memory.peak").exists()
        };
        // The sleeps let the runtime move the shell into the cgroup first.
        let resp = run_shell(
            "wf-238/step",
            256 << 20,
            "sleep 0.5; d=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup); \
             cat $d/memory.max $d/cpu.max; sleep 0.5",
        );
        assert_eq!(
            resp.exit_code,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&resp.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&resp.stdout),
            "268435456\n50000 100000\n"
        );
        let usage = resp.usage.expect("usage reported");
        assert!(usage.cpu_reported);
        assert_eq!(usage.memory_reported, has_peak);
        if has_peak {
            assert!(usage.peak_memory_bytes > 0);
        }
        assert_no_job_directory_left();
    }

    #[test]
    #[ignore = "needs a delegated cgroup v2 hierarchy"]
    fn real_cgroup_workflow_job_over_memory_limit_is_oom_killed() {
        let resp = run_shell(
            "wf-238/hog",
            64 << 20,
            "sleep 0.5; head -c 400M /dev/zero | tail >/dev/null",
        );
        assert_eq!(resp.kill_reason, "OOMKilled");
        assert_no_job_directory_left();
    }

    #[test]
    #[ignore = "needs a delegated cgroup v2 hierarchy"]
    fn real_cgroup_failed_limit_write_leaves_no_directory() {
        // Without cgroup v2, create fails before any write and proves nothing.
        assert!(Path::new("/sys/fs/cgroup/cgroup.controllers").exists());
        // The kernel refuses a 1 us CPU quota.
        assert!(CgroupHandle::create("wf-238/badcpu", 0, 1, 0).is_err());
        assert!(!Path::new("/sys/fs/cgroup/helion/wf-238%2Fbadcpu").exists());
        assert!(!Path::new("/sys/fs/cgroup/helion/wf-238/badcpu").exists());
    }
}
