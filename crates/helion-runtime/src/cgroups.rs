// src/cgroups.rs — cgroup v2 resource limits for job processes.
//
// Creates a per-job cgroup under /sys/fs/cgroup/helion/, one flat directory
// named by the escaped job id (see `dir_name`; a second live run of one id gets
// its own, see `Reservation`), and writes the memory.max, memory.swap.max and
// cpu.max limits. The child writes itself into
// cgroup.procs before exec (`join_self`), so it never runs outside its limits.
// Dropping the CgroupHandle kills whatever is still inside and removes the
// directory.
//
// Only compiled on Linux (guarded by #[cfg(target_os = "linux")] in
// executor.rs).  On other platforms a no-op stub is used instead.

use crate::executor::CgroupUsage;
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Longest directory name the kernel accepts.
const NAME_MAX: usize = 255;

/// Room `dir_name` leaves under `NAME_MAX` for a `~N` suffix (`~` and the ten
/// digits of a u32).
const SUFFIX_ROOM: usize = 11;

/// Longest name `dir_name` gives.
const DIR_NAME_MAX: usize = NAME_MAX - SUFFIX_ROOM;

/// The errno `join_self` reports. exec never gives it, so the parent can tell
/// a failed join from a failed exec.
pub const JOIN_FAILED: i32 = libc::ENOTRECOVERABLE;

/// Move the calling process into the cgroup whose `cgroup.procs` is `fd`
/// (writing `0` moves the writer). Called between fork and exec, so it is
/// async-signal-safe: one syscall, no allocation, no logging.
pub fn join_self(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: the buffer is a static of the length passed.
    let n = unsafe { libc::write(fd, b"0\n".as_ptr().cast(), 2) };
    if n != 2 {
        return Err(std::io::Error::from_raw_os_error(JOIN_FAILED));
    }
    Ok(())
}

/// Forbid the group to swap, so `memory.max` cannot be dodged. Without
/// `memory.swap.max` that is only safe on a host that has no swap; `swaps` is
/// the content of `/proc/swaps`.
fn cap_swap(dir: &Path, swaps: std::io::Result<String>) -> Result<()> {
    let max = dir.join("memory.swap.max");
    if max.exists() {
        return fs::write(&max, "0\n").context("write memory.swap.max");
    }
    let swaps = swaps.context("no memory.swap.max, and /proc/swaps is unreadable")?;
    if host_has_swap(&swaps) {
        anyhow::bail!("the host has swap and the cgroup has no memory.swap.max");
    }
    Ok(())
}

/// Whether `/proc/swaps` lists a device after its header line.
fn host_has_swap(swaps: &str) -> bool {
    swaps.lines().skip(1).any(|l| !l.trim().is_empty())
}

/// The pids in a `cgroup.procs` listing that may be signalled. 0 would signal
/// the runtime's own process group, and 1 and the runtime itself are never
/// part of a job.
fn pids_to_kill(s: &str) -> Vec<i32> {
    s.lines()
        .filter_map(|l| l.trim().parse::<i32>().ok())
        .filter(|&pid| pid > 1 && pid as u32 != std::process::id())
        .collect()
}

/// SIGKILL every process in the cgroup at `dir`.
pub fn kill_all(dir: &Path) {
    let kill = dir.join("cgroup.kill");
    if kill.exists() && fs::write(&kill, "1").is_ok() {
        return;
    }
    // Kernels before 5.14 have no cgroup.kill. Repeat, since a process may
    // fork while the list is being worked through.
    for _ in 0..10 {
        let mut procs = String::new();
        let read = fs::File::open(dir.join("cgroup.procs"))
            .and_then(|f| f.take(1 << 20).read_to_string(&mut procs));
        if read.is_err() {
            return;
        }
        let pids = pids_to_kill(&procs);
        if pids.is_empty() {
            return;
        }
        for pid in pids {
            // SAFETY: plain syscall with integer arguments.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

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
    if out.len() <= DIR_NAME_MAX {
        return out;
    }
    // Too long for one directory: keep a prefix and add a hash of the whole id.
    // `~` is always escaped above, so this cannot equal a short id's name.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    job_id.hash(&mut hasher);
    out.truncate(DIR_NAME_MAX - 17);
    format!("{out}~{:016x}", hasher.finish())
}

/// The scope paths that live handles hold.
static IN_USE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn in_use() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    // Each holder makes one insert or remove, so a poisoned set is still whole.
    IN_USE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A scope path held for one handle, and given back when dropped. Two runs of
/// one job id can overlap (a dispatch may be sent again while the first still
/// runs), and in a shared scope the first to end would kill the other.
struct Reservation(PathBuf);

impl Reservation {
    /// Take the first name for `job_id` under `parent` that is free:
    /// `dir_name`, then that name with `~2`, `~3` and so on. `~` is always
    /// escaped in an id, so no id is named like a suffixed scope; a hashed name
    /// has 16 digits after its `~`, more than a suffix can have.
    fn take(parent: &Path, job_id: &str) -> Self {
        let name = dir_name(job_id);
        let mut held = in_use();
        let mut path = parent.join(&name);
        let mut n: u32 = 1;
        while held.contains(&path) {
            n += 1;
            path = parent.join(format!("{name}~{n}"));
        }
        held.insert(path.clone());
        Reservation(path)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        in_use().remove(&self.0);
    }
}

/// A cgroup v2 scope created for one job.  Cleaned up on drop.
pub struct CgroupHandle {
    path: PathBuf,
    /// Fields are dropped after `Drop::drop`, so the name is given back only
    /// once the directory has been dealt with.
    _reservation: Reservation,
}

impl CgroupHandle {
    /// Create a cgroup at /sys/fs/cgroup/helion/<escaped job id> (suffixed
    /// while another handle holds that name) and apply limits. The directory
    /// is removed again if a limit cannot be written.
    ///
    /// `memory_bytes` — 0 means no limit.
    /// `cpu_quota_us` — microseconds of CPU per `cpu_period_us`; 0 = no limit.
    /// `cpu_period_us` — accounting period; 0 defaults to 100 000 µs (100 ms).
    #[cfg(test)]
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
        let reservation = Reservation::take(&parent, job_id);
        let path = reservation.0.clone();
        fs::create_dir_all(&path).with_context(|| format!("create cgroup dir {:?}", path))?;

        // Ensure the subtree controller delegation for memory and cpu is
        // enabled on the parent cgroup (/sys/fs/cgroup/helion/).
        // Best-effort: may already be set or may require root.
        let _ = fs::write(parent.join("cgroup.subtree_control"), "+memory +cpu");

        // The handle exists before the limits are written, so a failed write
        // drops it and removes the directory.
        let handle = CgroupHandle {
            path,
            _reservation: reservation,
        };
        handle.write_limits(memory_bytes, cpu_quota_us, cpu_period_us)?;
        Ok(handle)
    }

    /// Write memory.max, memory.swap.max and cpu.max. A zero value writes no
    /// limit file.
    fn write_limits(&self, memory_bytes: u64, cpu_quota_us: u64, cpu_period_us: u64) -> Result<()> {
        let path = &self.path;
        if memory_bytes > 0 {
            fs::write(path.join("memory.max"), format!("{}\n", memory_bytes))
                .context("write memory.max")?;
            cap_swap(path, fs::read_to_string("/proc/swaps"))?;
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

    /// Open cgroup.procs for `join_self`. Opened before fork (std sets
    /// CLOEXEC), so the child needs no path access of its own.
    pub fn open_procs(&self) -> Result<fs::File> {
        let path = self.path.join("cgroup.procs");
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .with_context(|| format!("open {:?}", path))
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
        // A directory with processes in it cannot be removed, and a killed
        // process takes a moment to leave: retry while the kernel says busy,
        // for at most about a second.
        kill_all(&self.path);
        let mut tries = 0;
        while let Err(e) = fs::remove_dir(&self.path) {
            if e.raw_os_error() != Some(libc::EBUSY) || tries == 100 {
                tracing::warn!("cgroup {:?} not removed: {}", self.path, e);
                break;
            }
            tries += 1;
            std::thread::sleep(Duration::from_millis(10));
        }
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

    /// A temporary root that passes for a cgroup v2 mount.
    fn v2_root(tag: &str) -> PathBuf {
        let root = temp_root(tag);
        fs::write(root.join("cgroup.controllers"), "").unwrap();
        root
    }

    fn scope(root: &Path, job_id: &str) -> CgroupHandle {
        CgroupHandle::create_in(root, job_id, 0, 0, 0).unwrap()
    }

    #[test]
    fn one_job_id_never_shares_a_live_scope() {
        let root = v2_root("twice");
        let first = scope(&root, "twice");
        let second = scope(&root, "twice");
        assert_ne!(first.path(), second.path());
        let kept = second.path().join("cgroup.procs");
        fs::write(&kept, "").unwrap();
        drop(first);
        assert!(kept.exists(), "the second scope lost its files");
        drop(second);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_ended_or_failed_scope_frees_its_name() {
        let root = v2_root("free");
        let plain = |id: &str| root.join("helion").join(id);

        drop(scope(&root, "ended"));
        assert_eq!(scope(&root, "ended").path(), plain("ended"));

        // memory.max as a directory: the limit write fails.
        fs::create_dir_all(plain("nowrite").join("memory.max")).unwrap();
        assert!(CgroupHandle::create_in(&root, "nowrite", 1 << 20, 0, 0).is_err());
        assert_eq!(scope(&root, "nowrite").path(), plain("nowrite"));

        // A file where the directory goes: the mkdir fails.
        fs::write(plain("nodir"), "").unwrap();
        assert!(CgroupHandle::create_in(&root, "nodir", 0, 0, 0).is_err());
        fs::remove_file(plain("nodir")).unwrap();
        assert_eq!(scope(&root, "nodir").path(), plain("nodir"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn longest_job_id_leaves_room_for_the_suffix() {
        let suffix = format!("~{}", u32::MAX).len();
        for len in [244, 245, 255, 400] {
            let name = dir_name(&"x".repeat(len));
            assert!(name.len() + suffix <= 255, "id of {len}: {}", name.len());
        }
    }

    // The real_cgroup tests write to /sys/fs/cgroup. Run them as root on cgroup
    // v2 with the memory and cpu controllers delegated:
    //
    //   HELION_RUNTIME_SECCOMP=off HELION_RUNTIME_SANDBOX=off \
    //     cargo test -p helion-runtime real_cgroup -- --ignored --test-threads=1
    //
    // SECCOMP=off: these tests have not been run with the filter on.
    // SANDBOX=off: a kernel without Landlock would otherwise refuse the jobs.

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
        let resp = run_shell(
            "wf-238/step",
            256 << 20,
            "d=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup); \
             cat $d/memory.max $d/memory.swap.max $d/cpu.max; sleep 0.5",
        );
        assert_eq!(
            resp.exit_code,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&resp.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&resp.stdout),
            "268435456\n0\n50000 100000\n"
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
            "head -c 400M /dev/zero | tail >/dev/null",
        );
        assert_eq!(resp.kill_reason, "OOMKilled");
        assert_no_job_directory_left();
    }

    #[test]
    fn swap_file_is_set_to_zero() {
        let dir = temp_root("swapfile");
        fs::write(dir.join("memory.swap.max"), "").unwrap();
        cap_swap(&dir, Ok(String::new())).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("memory.swap.max")).unwrap(),
            "0\n"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    const SWAPS_HEADER: &str = "Filename\tType\tSize\tUsed\tPriority\n";

    #[test]
    fn missing_swap_file_is_refused_when_the_host_has_swap() {
        let dir = temp_root("swapon");
        let swaps = format!("{SWAPS_HEADER}/dev/sda2 partition 1024 0 -2\n");
        assert!(cap_swap(&dir, Ok(swaps)).is_err());
        assert!(cap_swap(&dir, Err(std::io::ErrorKind::NotFound.into())).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_swap_file_is_accepted_without_swap() {
        let dir = temp_root("swapoff");
        cap_swap(&dir, Ok(SWAPS_HEADER.to_string())).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn kill_list_skips_special_and_own_pids() {
        let listing = format!("0\n1\n{}\n4242\n", std::process::id());
        assert_eq!(pids_to_kill(&listing), vec![4242]);
    }

    #[test]
    #[ignore = "needs a delegated cgroup v2 hierarchy"]
    fn real_cgroup_job_is_inside_its_cgroup_at_start() {
        let resp = run_shell("wf-239/start", 64 << 20, "cat /proc/self/cgroup");
        let out = String::from_utf8_lossy(&resp.stdout);
        assert!(out.contains("helion/"), "cgroup: {out:?}");
        assert_no_job_directory_left();
    }

    #[test]
    #[ignore = "needs a delegated cgroup v2 hierarchy"]
    fn real_cgroup_detached_descendant_is_ended() {
        let start = std::time::Instant::now();
        let resp = run_shell("wf-239/detached", 64 << 20, "setsid sleep 60 & echo $!");
        assert!(start.elapsed() < Duration::from_secs(30));
        let pid: u32 = String::from_utf8_lossy(&resp.stdout)
            .trim()
            .parse()
            .expect("pid of the descendant");
        // Gone, or a zombie waiting for its new parent to reap it.
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            let state = stat.rsplit(')').next().unwrap().trim_start();
            assert!(state.starts_with('Z'), "still alive: {stat}");
        }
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
