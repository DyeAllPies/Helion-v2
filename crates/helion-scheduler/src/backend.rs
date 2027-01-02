//! Compute-backend seam (#61): a job with a non-empty `JobSpec::backend`
//! is handed to a [`ComputeBackend`] looked up by name in a
//! [`BackendRegistry`] instead of being dispatched to a Helion node.
//!
//! The registry is empty by default and nothing in this crate registers a
//! backend, so a job naming one stays pending until a backend is configured.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::record::{system_time_to_nanos, JobRecord};
use crate::status::JobStatus;

/// Longest accepted backend name, in bytes.
pub const MAX_BACKEND_NAME_LEN: usize = 64;

/// Longest a `Lost` job keeps its in-flight slot. A backend may never confirm
/// that the run ended (a purged run, an unreachable backend, no stored
/// handle), so the slot is freed after this; a run longer than it can put the
/// backend over the cap.
pub const LOST_SLOT_HOLD: Duration = Duration::from_secs(24 * 60 * 60);

/// State of a job as reported by a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendStatus {
    Pending,
    Running,
    Succeeded,
    Failed(String),
    Cancelled,
}

/// An external place to run a job. `Send + Sync` because
/// `submit` runs on a blocking-pool thread, like
/// [`crate::recovery::NodeDispatcher::dispatch_to_node`].
///
/// The dispatch loop's poll task calls `poll`, and the job and workflow
/// cancel handlers call `cancel`.
pub trait ComputeBackend: Send + Sync {
    /// Submits `job` and returns an opaque handle for `poll`/`cancel`.
    ///
    /// The handle must be non-empty: an empty one is treated as a failed
    /// submit. `poll` and `cancel` are called from blocking threads and may
    /// be called again for the same handle, so both should be idempotent.
    /// `submit` should be idempotent per job id too: if the coordinator
    /// stops between `submit` returning and the handle being stored, the job
    /// is listed as `Lost` after the restart, not resubmitted. [`attempt_key`]
    /// is the same for one dispatch attempt and different for a re-run, so an
    /// adapter that names or tags the run by it can look the run up before
    /// submitting. The job id is the dedup identity, never the name or id the
    /// scheduler returns.
    ///
    /// The record's `spec.env` holds secret values in plain text
    /// (`secret_keys` names them), so an adapter must refuse a job with
    /// `secret_keys` or strip those values before anything leaves the
    /// coordinator.
    fn submit(&self, job: &JobRecord) -> Result<String, String>;

    /// Reads the state of the run named by `handle`.
    fn poll(&self, handle: &str) -> Result<BackendStatus, String>;

    /// Asks the backend to stop the run named by `handle`.
    fn cancel(&self, handle: &str) -> Result<(), String>;

    /// `Some` means the backend runs jobs that carry `inputs` or `outputs`,
    /// staged through that directory. `None` (the default) means it does
    /// not, and such jobs are refused.
    fn stage_dirs(&self) -> Option<StageDirs> {
        None
    }
}

/// Named backends. Empty by default.
#[derive(Default, Clone)]
pub struct BackendRegistry {
    backends: HashMap<String, Arc<dyn ComputeBackend>>,
    /// Per-backend in-flight caps; a backend with no entry has no cap.
    max_in_flight_caps: HashMap<String, usize>,
}

impl BackendRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `b` under `name` with no in-flight cap.
    pub fn register(&mut self, name: impl Into<String>, b: Arc<dyn ComputeBackend>) {
        self.register_with_cap(name, b, 0);
    }

    /// Registers `b` under `name`, allowing at most `max_in_flight` of its
    /// jobs in flight at once (see [`count_in_flight`]); 0 means no cap.
    /// Registering a name again replaces both the backend and its cap.
    pub fn register_with_cap(
        &mut self,
        name: impl Into<String>,
        b: Arc<dyn ComputeBackend>,
        max_in_flight: usize,
    ) {
        let name = name.into();
        if max_in_flight == 0 {
            self.max_in_flight_caps.remove(&name);
        } else {
            self.max_in_flight_caps.insert(name.clone(), max_in_flight);
        }
        self.backends.insert(name, b);
    }

    /// The in-flight cap of `name`; `None` for no cap or an unknown name.
    pub fn max_in_flight(&self, name: &str) -> Option<usize> {
        self.max_in_flight_caps.get(name).copied()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn ComputeBackend>> {
        self.backends.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.backends.contains_key(name)
    }

    pub fn is_empty(&self) -> bool {
        self.backends.is_empty()
    }

    /// Registered names, sorted.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.backends.keys().cloned().collect();
        names.sort();
        names
    }
}

/// Whether `job`, marked `Lost`, still takes an in-flight slot at `now`: a
/// backend job that reached Dispatching (so the backend may run it), whose run
/// is not known ended, marked Lost less than [`LOST_SLOT_HOLD`] ago.
pub fn holds_lost_slot(job: &JobRecord, now: SystemTime) -> bool {
    let has_backend = job.spec.as_ref().is_some_and(|s| !s.backend.is_empty());
    let hold = LOST_SLOT_HOLD.as_nanos() as i64;
    has_backend
        && job.status() == JobStatus::Lost
        && job.dispatched_at_nanos.is_some()
        && !job.backend_slot_released
        && job
            .finished_at_nanos
            .is_some_and(|t| system_time_to_nanos(now).saturating_sub(t) < hold)
}

/// Jobs in flight per backend name: those with a non-empty `spec.backend`
/// whose status is Scheduled, Dispatching or Running, and `Lost` ones that
/// [`holds_lost_slot`]. Counted from the records, so the count survives a
/// restart and no counter is held anywhere.
pub fn count_in_flight(jobs: &[JobRecord]) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let now = SystemTime::now();
    for job in jobs {
        let Some(spec) = job.spec.as_ref() else {
            continue;
        };
        if spec.backend.is_empty() {
            continue;
        }
        if matches!(
            job.status(),
            JobStatus::Scheduled | JobStatus::Dispatching | JobStatus::Running
        ) || holds_lost_slot(job, now)
        {
            *counts.entry(spec.backend.clone()).or_insert(0) += 1;
        }
    }
    counts
}

/// `(gpus, slots, cpu_millicores, memory_bytes)` of the job's request, all
/// zero when the spec or its resources are absent.
fn request_size(job: &JobRecord) -> (u32, u32, u32, u64) {
    match job.spec.as_ref().and_then(|s| s.resources.as_ref()) {
        Some(r) => (r.gpus, r.slots, r.cpu_millicores, r.memory_bytes),
        None => (0, 0, 0, 0),
    }
}

/// Submit order for pending jobs: effective priority descending, then the
/// bigger request first (its wait overlaps the small jobs), then
/// `created_at_nanos` ascending. Size only breaks priority ties.
pub fn pending_order(a: &JobRecord, b: &JobRecord) -> std::cmp::Ordering {
    crate::priority::effective_priority(b)
        .cmp(&crate::priority::effective_priority(a))
        .then_with(|| request_size(b).cmp(&request_size(a)))
        .then_with(|| a.created_at_nanos.cmp(&b.created_at_nanos))
}

/// Key naming one dispatch attempt of `job`: the job id and the
/// `dispatched_at_nanos` of the attempt. It is the same for one attempt
/// (and survives a coordinator restart) and different for a re-run, which
/// puts `dispatched_at_nanos` anew. An adapter that names or tags a run by it
/// can look the run up before submitting.
pub fn attempt_key(job: &JobRecord) -> String {
    format!("{}-{}", job.id, job.dispatched_at_nanos.unwrap_or(0))
}

/// SHA-256 of a job id as 64 lowercase hex digits, for an adapter whose
/// system refuses some bytes of an id (a workflow job's holds `/`) but still
/// needs a name that is unique per job.
pub fn job_id_digest(id: &str) -> String {
    format!("{:x}", Sha256::digest(id.as_bytes()))
}

/// One directory that both the coordinator and the backend's compute nodes
/// mount. `coordinator` is its path in this process; `backend` is the same
/// directory as the job sees it (the two paths may differ).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageDirs {
    pub coordinator: PathBuf,
    pub backend: PathBuf,
}

/// `""` is valid (a node). Otherwise 1 to [`MAX_BACKEND_NAME_LEN`] bytes of
/// `[a-z0-9_-]`, the first of them `[a-z0-9]`.
pub fn validate_backend_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Ok(());
    }
    let bytes = name.as_bytes();
    let ok = bytes.len() <= MAX_BACKEND_NAME_LEN
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-');
    if ok {
        Ok(())
    } else {
        Err(
            "backend name must be 1-64 bytes of [a-z0-9_-] starting with a letter or digit"
                .to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::JobSpec;

    const HOUR: Duration = Duration::from_secs(60 * 60);

    struct Idle;

    impl ComputeBackend for Idle {
        fn submit(&self, _job: &JobRecord) -> Result<String, String> {
            Ok("handle".to_string())
        }
        fn poll(&self, _handle: &str) -> Result<BackendStatus, String> {
            Ok(BackendStatus::Running)
        }
        fn cancel(&self, _handle: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn job(id: &str, backend: &str, status: JobStatus) -> JobRecord {
        let mut job = JobRecord::new(id);
        job.spec = Some(JobSpec {
            backend: backend.to_string(),
            ..Default::default()
        });
        job.set_status(status);
        job
    }

    fn lost(id: &str, dispatched_at: Option<i64>, now: SystemTime) -> JobRecord {
        let mut job = job(id, "b", JobStatus::Lost);
        job.dispatched_at_nanos = dispatched_at;
        job.finished_at_nanos = Some(system_time_to_nanos(now));
        job
    }

    #[test]
    fn a_cap_of_zero_is_none_and_registering_again_removes_it() {
        let mut registry = BackendRegistry::new();
        registry.register_with_cap("capped", Arc::new(Idle), 3);
        registry.register_with_cap("uncapped", Arc::new(Idle), 0);
        assert_eq!(registry.max_in_flight("capped"), Some(3));
        assert_eq!(registry.max_in_flight("uncapped"), None);

        registry.register("capped", Arc::new(Idle));
        assert_eq!(registry.max_in_flight("capped"), None);
        assert!(registry.contains("capped"));
    }

    #[test]
    fn only_scheduled_dispatching_and_running_backend_jobs_are_in_flight() {
        let jobs = [
            job("scheduled", "b", JobStatus::Scheduled),
            job("dispatching", "b", JobStatus::Dispatching),
            job("running", "b", JobStatus::Running),
            job("pending", "b", JobStatus::Pending),
            job("on-a-node", "", JobStatus::Running),
        ];
        assert_eq!(
            count_in_flight(&jobs),
            HashMap::from([("b".to_string(), 3)])
        );
    }

    #[test]
    fn a_lost_job_holds_a_slot_only_if_it_was_dispatched() {
        let now = SystemTime::now();
        let jobs = [
            lost("dispatched", Some(1), now),
            lost("never-sent", None, now),
        ];
        assert!(holds_lost_slot(&jobs[0], now));
        assert!(!holds_lost_slot(&jobs[1], now));
        assert_eq!(
            count_in_flight(&jobs),
            HashMap::from([("b".to_string(), 1)])
        );
    }

    #[test]
    fn a_lost_slot_is_freed_after_the_hold() {
        let now = SystemTime::now();
        let job = lost("old", Some(1), now);
        assert!(holds_lost_slot(&job, now + 23 * HOUR));
        assert!(!holds_lost_slot(&job, now + 25 * HOUR));
    }

    #[test]
    fn pending_order_is_priority_then_bigger_request_then_age() {
        let created = system_time_to_nanos(SystemTime::now());
        let pending = |id: &str, priority: u32, gpus: u32, age_order: i64| {
            let mut job = job(id, "b", JobStatus::Pending);
            job.priority = priority;
            job.created_at_nanos = created + age_order;
            let spec = job.spec.as_mut().expect("spec");
            spec.resources = Some(crate::record::ResourceRequestRecord {
                gpus,
                ..Default::default()
            });
            job
        };
        let mut jobs = [
            pending("small-newer", 50, 1, 2),
            pending("small-older", 50, 1, 1),
            pending("big", 50, 4, 3),
            pending("urgent", 90, 0, 4),
        ];
        jobs.sort_by(pending_order);
        let order: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(order, ["urgent", "big", "small-older", "small-newer"]);
    }

    #[test]
    fn attempt_key_is_one_per_dispatch_attempt() {
        let mut first = job("j", "b", JobStatus::Dispatching);
        first.dispatched_at_nanos = Some(1);
        let mut second = first.clone();
        assert_eq!(attempt_key(&first), attempt_key(&second));
        second.dispatched_at_nanos = Some(2);
        assert_ne!(attempt_key(&first), attempt_key(&second));
    }
}
