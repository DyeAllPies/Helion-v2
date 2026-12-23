// src/cgroups.rs — cgroup v2 resource limits for job processes.
//
// Creates a per-job cgroup under /sys/fs/cgroup/helion/{job_id}/,
// writes memory.max and cpu.max limits, then adds the child PID to
// cgroup.procs.  The cgroup is removed when CgroupHandle is dropped.
//
// Only compiled on Linux (guarded by #[cfg(target_os = "linux")] in
// executor.rs).  On other platforms a no-op stub is used instead.

use crate::executor::CgroupUsage;
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// A cgroup v2 scope created for one job.  Cleaned up on drop.
pub struct CgroupHandle {
    path: PathBuf,
}

impl CgroupHandle {
    /// Create a cgroup at /sys/fs/cgroup/helion/{job_id} and apply limits.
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
        // On a cgroup v1 host /sys/fs/cgroup is a plain tmpfs: as root the
        // mkdir would succeed, cgroup.procs would be a plain file and the
        // directory could never be removed. cgroup.controllers exists at the
        // root only of a cgroup v2 mount, so refuse before creating anything.
        if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
            anyhow::bail!("/sys/fs/cgroup is not a cgroup v2 mount");
        }
        let path = PathBuf::from(format!("/sys/fs/cgroup/helion/{}", job_id));
        fs::create_dir_all(&path).with_context(|| format!("create cgroup dir {:?}", path))?;

        // Ensure the subtree controller delegation for memory and cpu is
        // enabled on the parent cgroup (/sys/fs/cgroup/helion/).
        // Best-effort: may already be set or may require root.
        let _ = fs::write(
            "/sys/fs/cgroup/helion/cgroup.subtree_control",
            "+memory +cpu",
        );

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

        Ok(CgroupHandle { path })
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
