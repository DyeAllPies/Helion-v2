//! `JobStore` — the I/O-coupled half of the job lifecycle.
//!
//! Ported from `internal/cluster/job.go`, `job_submit.go`, `job_read.go`,
//! `job_cancel.go`, `job_transition.go`, `job_retry.go`,
//! `job_update_priority.go`, and `job_unschedulable_reason.go`. Crash
//! recovery (`recovery.go`'s mark-lost half only — see module-level notes
//! on what's deferred) lives in [`crate::recovery`].
//!
//! ## Why a runtime-checked tag here, when `job.rs` has a typestate
//!
//! [`crate::job`]'s `Job<S>` encodes "what transitions are legal from
//! here" at the type level — but that only works when the concrete state
//! is known at *compile* time. `JobStore` holds an unbounded number of
//! jobs in arbitrary, independent lifecycle stages inside one
//! `HashMap<String, JobRecord>` — the map's value type has to be a single
//! concrete Rust type, so it cannot be `Job<S>` for a `S` that varies per
//! entry. [`crate::record::JobRecord`] carries a [`crate::status::JobStatus`]
//! tag instead and `JobStore::transition` re-derives the legality check at
//! runtime via [`crate::status::is_allowed`] — the same tradeoff
//! `status.rs`'s own doc comment makes for keeping the transition table as
//! data: a `HashMap` of typestated jobs literally cannot type-check, so
//! the runtime check here isn't a missed opportunity for typestate, it's
//! the one place in this crate where typestate doesn't apply.
//!
//! ## Persistence model
//!
//! Go's `JobPersister` interface exists so production (BadgerDB) and tests
//! (`MemJobPersister`) can swap implementations. Rust has exactly one
//! persister — `helion_persistence::Store` — so `JobStore` owns it
//! directly; there is no trait for a single implementation. The in-memory
//! `HashMap` plus the durable `Store` mirrors `mem_job_persister.go`'s
//! role being folded into the "index" instead of being a swappable layer:
//! every mutation updates the map and `Store::put` inside the same lock
//! scope, exactly like the Go `Transition`'s "persist-before-unlock"
//! comment describes.
//!
//! ## Live event-bus publishing (#111)
//!
//! `events.Bus`/`publishEvent` (job.go) now has a Rust equivalent —
//! [`helion_events::EventBus`] (#110). `JobStore` holds an optional bus
//! (attached via [`JobStore::with_event_bus`]); every place the Go original
//! calls `publishEvent` alongside `appendAuditAsync`, this port now does
//! both: the synchronous audit write (still no goroutine-equivalent to
//! detach onto — see below) and a non-blocking `EventBus::publish`, mirroring
//! `Transition`'s `job.transition`/`job.completed`/`job.failed` emits and
//! `RetryIfEligible`'s `job.retrying` emit. A bus-less `JobStore` (the
//! common case in unit tests that don't care about live events) silently
//! skips publishing, same as Go's `if s.eventBus != nil` guard.
//!
//! The audit write itself stays synchronous, not fire-and-forget — there's
//! no tokio/async runtime in this crate (see `lib.rs`), so there is no
//! goroutine-equivalent to detach onto; `auditWG`/`Close`'s drain logic is
//! therefore moot here and not ported.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use helion_events::{topics, Event, EventBus};
use helion_persistence::Store as PersistenceStore;
use helion_secretstore::KeyRing;
use serde_json::json;

use crate::record::{ArtifactBindingRecord, ArtifactOutputRecord, JobRecord, StageDirRecord};
use crate::retry::{self, RetryContext};
use crate::secret_env;
use crate::status::{self, JobStatus};

/// Mirrors the Go sentinel errors in `job.go`/`job_update_priority.go`.
#[derive(Debug, thiserror::Error)]
pub enum JobStoreError {
    #[error("job: not found: {0}")]
    NotFound(String),

    #[error("job: id already exists: {0}")]
    AlreadyExists(String),

    #[error("job: id is used by a workflow: {0}")]
    IdUsedByWorkflow(String),

    #[error("job: {0} is a running service; cancel it first")]
    ServiceRunning(String),

    #[error("job: invalid state transition: {from:?} -> {to:?} not permitted")]
    InvalidTransition { from: JobStatus, to: JobStatus },

    #[error("job: already in terminal state: {0} is {1:?}")]
    AlreadyTerminal(String, JobStatus),

    #[error("job: priority can only be changed while pending or scheduled")]
    NotMutable,

    #[error("persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),

    #[error("secret env: {0}")]
    SecretEnv(#[from] secret_env::Error),
}

pub type Result<T> = std::result::Result<T, JobStoreError>;

/// Optional metadata for a transition. Mirrors Go's `TransitionOptions`;
/// `Default` (all `None`/zero) is valid for any transition, same as Go's
/// zero value.
#[derive(Debug, Default, Clone)]
pub struct TransitionOptions {
    pub node_id: Option<String>,
    pub exit_code: i32,
    pub err_msg: Option<String>,
    /// Peak memory and CPU time from a node's terminal report; only applied
    /// on Completed, Failed and Timeout. `None` leaves the record's fields
    /// untouched.
    pub usage: Option<JobUsageReport>,
}

/// Usage a node reported for one job. A `None` field was not reported,
/// which is not the same as zero.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct JobUsageReport {
    pub peak_memory_bytes: Option<u64>,
    pub cpu_time_us: Option<u64>,
}

/// The coordinator's in-memory index of all jobs, durable via
/// `helion_persistence::Store`. See the module doc comment for the
/// typestate-vs-runtime-tag tradeoff and what's deferred.
pub struct JobStore {
    jobs: RwLock<HashMap<String, JobRecord>>,
    persistence: PersistenceStore,
    event_bus: Option<EventBus>,
    keyring: Option<Arc<KeyRing>>,
    /// Workflow ids, which a standalone job may not take. Only locked while
    /// the `jobs` lock is held.
    workflow_ids: Mutex<HashSet<String>>,
}

impl JobStore {
    /// Opens (or creates) the durable store at `path` with an empty
    /// in-memory index. Call [`JobStore::restore`] afterwards to repopulate
    /// the index from a previous run.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Ok(Self {
            jobs: RwLock::new(HashMap::new()),
            persistence: PersistenceStore::open(path)?,
            event_bus: None,
            keyring: None,
            workflow_ids: Mutex::new(HashSet::new()),
        })
    }

    /// Wraps an already-open [`helion_persistence::Store`] — used by tests
    /// that need to reopen the same on-disk store to simulate a restart.
    pub fn with_persistence(persistence: PersistenceStore) -> Self {
        Self {
            jobs: RwLock::new(HashMap::new()),
            persistence,
            event_bus: None,
            keyring: None,
            workflow_ids: Mutex::new(HashSet::new()),
        }
    }

    /// Attaches an [`EventBus`] so transition/retry mutations also publish
    /// real-time events, not just audit-log entries. Mirrors Go's
    /// `JobStore.eventBus` field — optional, since plenty of callers
    /// (most unit tests, offline tooling) have no live subscriber to serve.
    pub fn with_event_bus(mut self, bus: EventBus) -> Self {
        self.event_bus = Some(bus);
        self
    }

    /// Attaches a [`KeyRing`] so `spec.env` values named in
    /// `spec.secret_keys` are moved into `spec.encrypted_env` at every
    /// persist and reversed on [`JobStore::restore`] (feature 30, #148).
    /// Mirrors Go's `BadgerJSONPersister.keyring` — optional, since a
    /// coordinator with no `HELION_SECRETSTORE_KEK` configured (and most
    /// unit tests) persists `env` in plaintext, same as before this field
    /// existed.
    pub fn with_keyring(mut self, keyring: Option<Arc<KeyRing>>) -> Self {
        self.keyring = keyring;
        self
    }

    /// Writes `job`'s on-disk form (secret `env` values moved into
    /// `encrypted_env` when a keyring is attached) under `key`. The
    /// in-memory `job` passed in is never mutated — see
    /// [`secret_env::on_disk_job`]'s doc comment.
    fn persist_job(&self, key: &[u8], job: &JobRecord) -> Result<()> {
        let on_disk = secret_env::on_disk_job(job, self.keyring.as_deref())?;
        self.persistence.put(key, on_disk.as_ref())?;
        Ok(())
    }

    fn publish(&self, event: Event) {
        if let Some(bus) = &self.event_bus {
            bus.publish(event);
        }
    }

    fn append_audit(&self, event_type: &str, target: &str, detail: &str) {
        // Best-effort, like the Go fire-and-forget audit write, but
        // synchronous since this crate has no async runtime to detach
        // onto (see module doc comment). A failed audit write costs
        // observability, not correctness, so it is logged-and-swallowed
        // rather than propagated — mirroring `appendAuditAsync`'s
        // warn-and-continue behavior.
        let record = AuditRecord {
            event_type: event_type.to_string(),
            actor: "coordinator".to_string(),
            target: target.to_string(),
            detail: detail.to_string(),
        };
        let event_id = format!("{target}-{event_type}");
        if let Err(err) = self.persistence.append_audit(&event_id, &record) {
            tracing::warn!(event = event_type, target, %err, "audit write failed");
        }
    }

    // ── submit ───────────────────────────────────────────────────────

    /// Mirrors `Submit`: inserts a new job in `Pending`, persisted before
    /// returning. Defaults `attempt` to 1 and `priority` to 50 if unset —
    /// callers wanting different defaults should construct the record via
    /// [`JobRecord::from_data`] directly and call [`JobStore::submit_record`].
    pub fn submit(&self, id: impl Into<String>) -> Result<()> {
        self.submit_record(JobRecord::new(id))
    }

    /// Mirrors `Submit` but accepts a fully-populated [`JobRecord`] (e.g.
    /// with a non-default `RetryPolicy` or `priority`) — still forced to
    /// `Pending`, same as the Go original always sets `j.Status = Pending`
    /// regardless of what the caller passed in.
    pub fn submit_record(&self, mut record: JobRecord) -> Result<()> {
        record.set_status(JobStatus::Pending);

        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        if jobs.contains_key(&record.id) {
            return Err(JobStoreError::AlreadyExists(record.id.clone()));
        }
        let workflow_id = record.spec.as_ref().and_then(|s| s.workflow_id.clone());
        let mut claimed = self
            .workflow_ids
            .lock()
            .expect("workflow ids lock poisoned");
        if workflow_id.is_none() && claimed.contains(&record.id) {
            return Err(JobStoreError::IdUsedByWorkflow(record.id.clone()));
        }
        let key = helion_persistence::job_key(&record.id);
        self.persist_job(&key, &record)?;
        claimed.extend(workflow_id);
        drop(claimed);
        let id = record.id.clone();
        // Go's `events.JobSubmitted(id, command, priority)` payload (#190).
        let command = record
            .spec
            .as_ref()
            .map(|s| s.command.as_str())
            .unwrap_or_default();
        let submitted = json!({"job_id": id, "command": command, "priority": record.priority});
        jobs.insert(id.clone(), record);
        drop(jobs);

        self.append_audit("job.submitted", &id, "");
        self.publish(Event::new(topics::JOB_SUBMITTED, submitted));
        Ok(())
    }

    /// Claims `id` for a workflow. A workflow id and a standalone job id are
    /// one namespace: both name `jobs/<id>/` and `logs/<id>/`, so a shared id
    /// would mix the artifacts and logs of the two. Fails with
    /// [`JobStoreError::AlreadyExists`] when a job holds `id`.
    pub fn reserve_workflow_id(&self, id: &str) -> Result<()> {
        let jobs = self.jobs.write().expect("jobs lock poisoned");
        if jobs.contains_key(id) {
            return Err(JobStoreError::AlreadyExists(id.to_string()));
        }
        self.workflow_ids
            .lock()
            .expect("workflow ids lock poisoned")
            .insert(id.to_string());
        Ok(())
    }

    // ── reads ────────────────────────────────────────────────────────

    /// Mirrors `Get`: a snapshot copy, not a live reference, so callers
    /// can't observe a transition mid-flight.
    pub fn get(&self, id: &str) -> Result<JobRecord> {
        let jobs = self.jobs.read().expect("jobs lock poisoned");
        jobs.get(id)
            .cloned()
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))
    }

    /// Mirrors `List`.
    pub fn list(&self) -> Vec<JobRecord> {
        let jobs = self.jobs.read().expect("jobs lock poisoned");
        jobs.values().cloned().collect()
    }

    /// Mirrors `NonTerminal` — used by crash recovery to find jobs that
    /// were in-flight when the coordinator went down.
    pub fn non_terminal(&self) -> Vec<JobRecord> {
        let jobs = self.jobs.read().expect("jobs lock poisoned");
        jobs.values()
            .filter(|j| !j.status().is_terminal())
            .cloned()
            .collect()
    }

    /// `Lost` jobs that still take one of their backend's in-flight slots
    /// ([`crate::backend::holds_lost_slot`]).
    pub fn lost_slot_holders(&self) -> Vec<JobRecord> {
        let now = SystemTime::now();
        let jobs = self.jobs.read().expect("jobs lock poisoned");
        jobs.values()
            .filter(|j| crate::backend::holds_lost_slot(j, now))
            .cloned()
            .collect()
    }

    /// Mirrors `GetJobsByStatus`/`CountByStatus`.
    pub fn jobs_by_status(&self, status: JobStatus) -> Vec<JobRecord> {
        let jobs = self.jobs.read().expect("jobs lock poisoned");
        jobs.values()
            .filter(|j| j.status() == status)
            .cloned()
            .collect()
    }

    /// Mirrors `CountTotal`.
    pub fn count_total(&self) -> usize {
        self.jobs.read().expect("jobs lock poisoned").len()
    }

    /// Mirrors `Restore`: loads every persisted job into the in-memory
    /// index. Does **not** mark anything lost — see [`crate::recovery`]
    /// for the part of crash recovery that does.
    pub fn restore(&self) -> Result<()> {
        let records: Vec<JobRecord> = self
            .persistence
            .list(helion_persistence::PREFIX_JOBS.as_bytes())?;
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let mut restored_ids = self
            .workflow_ids
            .lock()
            .expect("workflow ids lock poisoned");
        for mut r in records {
            secret_env::in_memory_job(&mut r, self.keyring.as_deref())?;
            restored_ids.extend(r.spec.as_ref().and_then(|s| s.workflow_id.clone()));
            jobs.insert(r.id.clone(), r);
        }
        Ok(())
    }

    /// Mirrors `rewrapJobRecord`'s sweep half of
    /// `internal/cluster/persistence_rotate.go` (feature 30, #149): rereads
    /// every on-disk job, rewraps any `encrypted_env` entry not already under
    /// [`KeyRing::active_version`], and rewrites the record when at least one
    /// envelope changed. Returns `(rewrapped_envelopes, scanned_records)`.
    ///
    /// Reads the persisted (on-disk) form directly rather than going through
    /// the in-memory index — the index only ever holds the decrypted form
    /// (see [`secret_env::in_memory_job`]), so the still-encrypted envelope
    /// with its `kek_version` tag only exists on disk. A no-op (returns
    /// `(0, 0)`) when no keyring is configured, same as Go's `RewrapAll`
    /// short-circuit on a `nil` keyring.
    pub fn rewrap_all(&self) -> Result<(usize, usize)> {
        let Some(ring) = self.keyring.as_deref() else {
            return Ok((0, 0));
        };
        let active = ring.active_version().get();
        let records: Vec<JobRecord> = self
            .persistence
            .list(helion_persistence::PREFIX_JOBS.as_bytes())?;

        let mut rewrapped = 0usize;
        let mut scanned = 0usize;
        for mut record in records {
            let Some(spec) = record.spec.as_mut() else {
                continue;
            };
            if spec.encrypted_env.is_empty() {
                continue;
            }
            let mut changed = 0usize;
            for blob in spec.encrypted_env.values_mut() {
                if blob.kek_version == active {
                    continue;
                }
                *blob = ring.rewrap(blob).map_err(secret_env::Error::from)?;
                changed += 1;
            }
            if changed == 0 {
                continue;
            }
            let key = helion_persistence::job_key(&record.id);
            self.persistence.put(&key, &record)?;
            rewrapped += changed;
            scanned += 1;
        }
        Ok((rewrapped, scanned))
    }

    // ── transition ───────────────────────────────────────────────────

    /// Mirrors `Transition`. Validates against
    /// [`crate::status::is_allowed`], applies the same per-target-status
    /// field mutations as the Go switch statement, persists, then audits.
    pub fn transition(
        &self,
        id: &str,
        to: JobStatus,
        opts: TransitionOptions,
    ) -> Result<JobRecord> {
        Ok(self
            .transition_inner(id, to, opts, None)?
            .expect("no dispatch mark was given, so the move is never skipped"))
    }

    /// The body of [`JobStore::transition`]. With `expect_dispatched_at` set,
    /// the move happens only if the job is `Dispatching` with exactly that
    /// `dispatched_at_nanos`, checked under the same hold of the write lock as
    /// the move; otherwise it returns `Ok(None)` and changes nothing. With
    /// `None` it behaves as `transition` always has and never returns `Ok(None)`.
    fn transition_inner(
        &self,
        id: &str,
        to: JobStatus,
        opts: TransitionOptions,
        expect_dispatched_at: Option<Option<i64>>,
    ) -> Result<Option<JobRecord>> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        let from = job.status();
        if let Some(mark) = expect_dispatched_at {
            if from != JobStatus::Dispatching || job.dispatched_at_nanos != mark {
                return Ok(None);
            }
        }
        if from.is_terminal() {
            return Err(JobStoreError::AlreadyTerminal(id.to_string(), from));
        }
        if !status::is_allowed(from, to) {
            return Err(JobStoreError::InvalidTransition { from, to });
        }

        apply_transition_fields(job, to, &opts);
        job.set_status(to);

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            // Roll back the in-memory mutation on persist failure, mirroring
            // `Transition`'s `j.Status = from` rollback.
            job.set_status(from);
            return Err(err);
        }

        let snapshot = job.clone();
        drop(jobs);

        let mut detail = format!("from={from:?} to={to:?}");
        if let Some(node_id) = &opts.node_id {
            detail.push_str(&format!(" node={node_id}"));
        }
        if let Some(err_msg) = &snapshot.error {
            detail.push_str(&format!(" error={err_msg}"));
        }
        self.append_audit("job.transition", id, &detail);

        self.publish(Event::new(
            topics::JOB_TRANSITION,
            json!({
                "job_id": id,
                "from_status": format!("{from:?}"),
                "to_status": format!("{to:?}"),
                "node_id": snapshot.node_id,
            }),
        ));
        match to {
            JobStatus::Completed => {
                let duration_ms = snapshot
                    .finished_at_nanos
                    .map(|finished| (finished - snapshot.created_at_nanos).max(0) / 1_000_000)
                    .unwrap_or(0);
                self.publish(Event::new(
                    topics::JOB_COMPLETED,
                    json!({
                        "job_id": id,
                        "node_id": snapshot.node_id,
                        "duration_ms": duration_ms,
                    }),
                ));
            }
            JobStatus::Failed => {
                self.publish(Event::new(
                    topics::JOB_FAILED,
                    json!({
                        "job_id": id,
                        "error": snapshot.error,
                        "exit_code": snapshot.exit_code,
                        "attempt": snapshot.attempt,
                    }),
                ));
            }
            _ => {}
        }

        Ok(Some(snapshot))
    }

    /// Fails a backend job whose `submit` failed (#61), but only if it is
    /// still the attempt that called `submit`: `Ok(false)` without a write
    /// unless the job is `Dispatching` with `dispatched_at_nanos` equal to
    /// `dispatched_at`. A cancel and re-run while `submit` blocked makes a new
    /// attempt, and the late failure of the old one must not fail it. The check
    /// and the move share one hold of the write lock.
    pub fn fail_backend_submit(
        &self,
        id: &str,
        dispatched_at: Option<i64>,
        err_msg: String,
    ) -> Result<bool> {
        let opts = TransitionOptions {
            err_msg: Some(err_msg),
            ..Default::default()
        };
        Ok(self
            .transition_inner(id, JobStatus::Failed, opts, Some(dispatched_at))?
            .is_some())
    }

    /// Mirrors `CancelJob`: cancels from any non-terminal state, falling
    /// back to the mark-lost bypass for states (e.g. `Dispatching`) that
    /// have no direct `-> Cancelled` table entry.
    pub fn cancel_job(&self, id: &str, reason: &str) -> Result<JobRecord> {
        let current_status = {
            let jobs = self.jobs.read().expect("jobs lock poisoned");
            let job = jobs
                .get(id)
                .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;
            let status = job.status();
            if status.is_terminal() {
                return Err(JobStoreError::AlreadyTerminal(id.to_string(), status));
            }
            status
        };

        if status::is_allowed(current_status, JobStatus::Cancelled) {
            self.transition(
                id,
                JobStatus::Cancelled,
                TransitionOptions {
                    err_msg: Some(reason.to_string()),
                    ..Default::default()
                },
            )
        } else {
            self.mark_lost(id, &format!("cancelled: {reason}"))
        }
    }

    /// Mirrors `MarkLost`: bypasses the transition table — reachable from
    /// any non-terminal state, idempotent (a no-op, not an error) if the
    /// job is already terminal.
    pub fn mark_lost(&self, id: &str, reason: &str) -> Result<JobRecord> {
        let (record, _) = self.mark_lost_if(id, reason, |job| !job.status().is_terminal())?;
        Ok(record)
    }

    /// Marks a job `Lost`, but only while it is still the attempt the caller
    /// gave up on: `Ok(false)` without a write unless the job is `Dispatching`
    /// or `Running` with `dispatched_at_nanos` equal to `dispatched_at`. The
    /// job can finish, or be run again, while the caller waits on its node.
    /// The check and the move share one hold of the write lock.
    pub fn mark_attempt_lost(
        &self,
        id: &str,
        dispatched_at: Option<i64>,
        reason: &str,
    ) -> Result<bool> {
        let (_, applied) = self.mark_lost_if(id, reason, |job| {
            matches!(job.status(), JobStatus::Dispatching | JobStatus::Running)
                && job.dispatched_at_nanos == dispatched_at
        })?;
        Ok(applied)
    }

    /// Shared body of [`JobStore::mark_lost`] and
    /// [`JobStore::mark_attempt_lost`]: moves the job to `Lost` if `applies`
    /// holds, and returns the record with whether it did.
    fn mark_lost_if(
        &self,
        id: &str,
        reason: &str,
        applies: impl FnOnce(&JobRecord) -> bool,
    ) -> Result<(JobRecord, bool)> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        if !applies(job) {
            return Ok((job.clone(), false));
        }

        let prev = job.status();
        job.set_status(JobStatus::Lost);
        job.finished_at_nanos = Some(now_nanos());
        job.error = Some(reason.to_string());

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            job.set_status(prev);
            job.finished_at_nanos = None;
            job.error = None;
            return Err(err);
        }
        let snapshot = job.clone();
        drop(jobs);

        self.append_audit("job.lost", id, &format!("prev={prev:?} reason={reason}"));
        Ok((snapshot, true))
    }

    /// Records that a `serve_ready` service has ended, leaving its status and
    /// `finished_at_nanos` alone. `Ok(false)` without a write unless the job is
    /// still a running service of `node_id` with `dispatched_at_nanos` equal to
    /// `dispatched_at`. The check and the write share one hold of the write
    /// lock.
    pub fn mark_service_ended(
        &self,
        id: &str,
        node_id: &str,
        dispatched_at: Option<i64>,
    ) -> Result<bool> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        if !job.service_running()
            || job.node_id.as_deref() != Some(node_id)
            || job.dispatched_at_nanos != dispatched_at
        {
            return Ok(false);
        }

        job.service_ended_at_nanos = Some(now_nanos());
        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            job.service_ended_at_nanos = None;
            return Err(err);
        }
        drop(jobs);

        self.append_audit("job.service_ended", id, &format!("node={node_id}"));
        Ok(true)
    }

    /// Every `serve_ready` service not yet taken to have ended.
    pub fn running_services(&self) -> Vec<JobRecord> {
        let jobs = self.jobs.read().expect("jobs lock poisoned");
        jobs.values()
            .filter(|job| job.service_running())
            .cloned()
            .collect()
    }

    /// Mirrors `ResetForRerun`: forcibly moves a terminal job back to
    /// `Pending`, bypassing `RetryPolicy` — an operator-requested re-run,
    /// not the automatic retry path. Attempt resets to 0.
    pub fn reset_for_rerun(&self, id: &str) -> Result<JobRecord> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        let prev = job.status();
        if !prev.is_terminal() {
            return Err(JobStoreError::InvalidTransition {
                from: prev,
                to: JobStatus::Pending,
            });
        }
        if job.service_running() {
            return Err(JobStoreError::ServiceRunning(id.to_string()));
        }

        let backup = job.clone();
        job.set_status(JobStatus::Pending);
        job.attempt = 0;
        job.service_ended_at_nanos = None;
        job.unpin();
        job.backend_handle.clear();
        job.backend_finished = false;
        job.backend_slot_released = false;
        if let Some(s) = job.spec.as_mut() {
            if !s.backend.is_empty() {
                s.resolved_outputs.clear();
            }
        }
        job.dispatched_at_nanos = None;
        job.run_id = None;
        job.peak_memory_bytes = None;
        job.cpu_time_us = None;
        job.finished_at_nanos = None;
        job.error = None;
        job.exit_code = 0;
        job.retry_after_nanos = None;

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            *job = backup;
            return Err(err);
        }
        let snapshot = job.clone();
        drop(jobs);

        self.append_audit("job.rerun", id, &format!("prev={prev:?}"));
        Ok(snapshot)
    }

    /// Mirrors `RetryIfEligible`: the stateful half of retry, built on top
    /// of the pure [`crate::retry::should_retry`]/[`crate::retry::next_retry_delay`].
    /// Returns `true` if the job was retried (now `Pending` again), `false`
    /// if it stays terminal. `jitter_fraction` is threaded through to
    /// `next_retry_delay` for deterministic tests — see that function's
    /// doc comment.
    pub fn retry_if_eligible(&self, id: &str, jitter_fraction: f64) -> bool {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let Some(job) = jobs.get_mut(id) else {
            return false;
        };

        let status = job.status();
        if !status::is_retryable(status) {
            return false;
        }

        let ctx = RetryContext {
            status_is_failed: status == JobStatus::Failed,
            attempt: job.attempt,
            exit_code: job.exit_code,
            retry_policy: job.retry_policy(),
        };
        if !retry::should_retry(&ctx) {
            return false;
        }

        let backup = job.clone();
        let policy = job.retry_policy();

        // Mirrors the Go transition through `Retrying` before landing on
        // `Pending` — the intermediate status exists in the Go original
        // purely as an audit/observability waypoint (see status.rs's doc
        // comment: `Retrying` is dead in the *typestate* graph but still
        // meaningful here as a transient record-only marker).
        job.set_status(JobStatus::Retrying);
        // A re-run job counts from 0 (`reset_for_rerun`); its first failure is still attempt 1 to the backoff.
        let failed_attempt = job.attempt.max(1);
        job.attempt += 1;
        let delay = retry::next_retry_delay(policy.as_ref(), failed_attempt, jitter_fraction);

        job.set_status(JobStatus::Pending);
        job.service_ended_at_nanos = None;
        job.unpin();
        job.backend_handle.clear();
        job.backend_finished = false;
        job.backend_slot_released = false;
        if let Some(s) = job.spec.as_mut() {
            if !s.backend.is_empty() {
                s.resolved_outputs.clear();
            }
        }
        job.dispatched_at_nanos = None;
        job.run_id = None;
        job.peak_memory_bytes = None;
        job.cpu_time_us = None;
        job.finished_at_nanos = None;
        job.error = None;
        let retry_after =
            now_nanos().saturating_add(i64::try_from(delay.as_nanos()).unwrap_or(i64::MAX));
        job.retry_after_nanos = Some(retry_after);

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            *job = backup;
            tracing::warn!(job_id = id, %err, "retry persist failed");
            return false;
        }
        let attempt = job.attempt;
        let max_attempts = policy.map(|p| p.max_attempts).unwrap_or(0);
        drop(jobs);

        self.append_audit(
            "job.retry",
            id,
            &format!("attempt={attempt} max={max_attempts} delay={delay:?} prev={status:?}"),
        );

        // Deviation from Go's `events.JobRetrying`, which formats
        // `next_retry_at` as an RFC3339 string: this crate has no `time`
        // dependency to format with (see module doc comment — nanos are
        // the lossless on-disk representation everywhere else here too),
        // so the payload carries raw Unix nanos instead. Subscribers that
        // need a wall-clock string format client-side; the value is the
        // same instant either way.
        self.publish(Event::new(
            topics::JOB_RETRYING,
            json!({
                "job_id": id,
                "attempt": attempt,
                "next_retry_at_nanos": retry_after,
            }),
        ));
        true
    }

    /// Mirrors `UpdatePriority`: only permitted while `Pending`/`Scheduled`.
    pub fn update_priority(&self, id: &str, priority: u32) -> Result<()> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        let status = job.status();
        if status != JobStatus::Pending && status != JobStatus::Scheduled {
            return Err(JobStoreError::NotMutable);
        }

        let previous = job.priority;
        job.priority = priority;

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            job.priority = previous;
            return Err(err);
        }
        Ok(())
    }

    /// Mirrors `PendingByPriority`: every `Pending` job, sorted by
    /// [`crate::priority::effective_priority`] (descending), then
    /// `created_at_nanos` (ascending, FIFO within same priority).
    pub fn pending_by_priority(&self) -> Vec<JobRecord> {
        let jobs = self.jobs.read().expect("jobs lock poisoned");
        let mut pending: Vec<JobRecord> = jobs
            .values()
            .filter(|j| j.status() == JobStatus::Pending)
            .cloned()
            .collect();
        drop(jobs);

        pending.sort_by(|a, b| {
            let pa = crate::priority::effective_priority(a);
            let pb = crate::priority::effective_priority(b);
            pb.cmp(&pa)
                .then_with(|| a.created_at_nanos.cmp(&b.created_at_nanos))
        });
        pending
    }

    /// Mirrors `resetToPending`: bypasses the transition table to force a
    /// non-terminal job back to `Pending`, clearing its node assignment.
    /// Unlike [`JobStore::reset_for_rerun`] (terminal jobs only, an
    /// operator-requested re-run), this is for placing a job again: one that
    /// a restart caught before it was sent, or whose node is gone or stays
    /// unreachable, needs a fresh `Pending` → `Dispatching` cycle. A no-op
    /// (not an error) if the job is already `Pending`.
    pub fn reset_to_pending(&self, id: &str) -> Result<JobRecord> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        let prev = job.status();
        if prev.is_terminal() {
            return Err(JobStoreError::AlreadyTerminal(id.to_string(), prev));
        }
        if prev == JobStatus::Pending {
            return Ok(job.clone());
        }

        let backup = job.clone();
        job.set_status(JobStatus::Pending);
        job.unpin();
        job.backend_handle.clear();
        job.backend_finished = false;
        job.backend_slot_released = false;
        if let Some(s) = job.spec.as_mut() {
            if !s.backend.is_empty() {
                s.resolved_outputs.clear();
            }
        }
        // The same attempt, so the run id stays: the node may still be
        // running it. A record with no `run_id` is sent under its dispatch
        // time, so that is kept before it is cleared.
        job.run_id = job.run_id.or(job.dispatched_at_nanos);
        job.dispatched_at_nanos = None;
        job.peak_memory_bytes = None;
        job.cpu_time_us = None;

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            *job = backup;
            return Err(err);
        }
        let snapshot = job.clone();
        drop(jobs);

        self.append_audit("job.reset_to_pending", id, &format!("prev={prev:?}"));
        Ok(snapshot)
    }

    /// Stores the handle `ComputeBackend::submit` returned for a backend job
    /// (#61). Writes only while the job is `Dispatching`; any other status
    /// (cancelled or lost meanwhile) returns `Ok(false)` without writing, so
    /// the caller knows the run has no owner and must cancel it itself.
    ///
    /// `dispatched_at` is the `dispatched_at_nanos` of the attempt that called
    /// `submit`. A cancel and re-run while `submit` blocked can put a second
    /// attempt in `Dispatching` (`attempt` is back to 0, so only this mark tells
    /// them apart); the late handle of the first must not be stored on it.
    pub fn set_backend_handle(
        &self,
        id: &str,
        handle: &str,
        dispatched_at: Option<i64>,
    ) -> Result<bool> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        if job.status() != JobStatus::Dispatching || job.dispatched_at_nanos != dispatched_at {
            return Ok(false);
        }

        let previous = std::mem::replace(&mut job.backend_handle, handle.to_string());

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            job.backend_handle = previous;
            return Err(err);
        }
        drop(jobs);

        // The handle text stays out of the audit line on purpose.
        self.append_audit("job.backend_handle", id, "stored");
        Ok(true)
    }

    /// Stores the identity of the job directory stage-in made, before the job
    /// is submitted. Returns `Ok(false)` without writing unless the job is
    /// still `Dispatching` with this attempt's `dispatched_at` (see
    /// [`JobStore::set_backend_handle`]), so the identity of an old attempt
    /// never lands on a newer one and the caller must not submit.
    pub fn set_backend_stage_dir(
        &self,
        id: &str,
        dir: StageDirRecord,
        dispatched_at: Option<i64>,
    ) -> Result<bool> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        if job.status() != JobStatus::Dispatching || job.dispatched_at_nanos != dispatched_at {
            return Ok(false);
        }

        let previous = job.stage_dir.replace(dir);

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            job.stage_dir = previous;
            return Err(err);
        }
        drop(jobs);

        self.append_audit("job.backend_stage_dir", id, "recorded");
        Ok(true)
    }

    /// Records that the backend reported the run named by `handle` as
    /// Succeeded and the job's outputs are still to be uploaded (#61).
    /// Returns `Ok(false)` unless the job is `Running` with that handle, so a
    /// cancel, a loss or a re-run in between leaves it untouched. `Ok(true)`
    /// when the flag is set, including when it already was.
    pub fn mark_backend_finished(&self, id: &str, handle: &str) -> Result<bool> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        if job.status() != JobStatus::Running || job.backend_handle != handle {
            return Ok(false);
        }
        if job.backend_finished {
            return Ok(true);
        }

        job.backend_finished = true;

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            job.backend_finished = false;
            return Err(err);
        }
        drop(jobs);

        // The handle text stays out of the audit line on purpose.
        self.append_audit("job.backend_finished", id, "outputs pending");
        Ok(true)
    }

    /// Frees the in-flight slot of a `Lost` backend job whose run is known
    /// ended or never existed. Returns `Ok(false)` without writing unless the
    /// job is `Lost`, is still the attempt with `dispatched_at` (see
    /// [`JobStore::set_backend_handle`]) and has not been released, so news of
    /// an old attempt never frees the slot of a newer one.
    pub fn release_lost_slot(&self, id: &str, dispatched_at: Option<i64>) -> Result<bool> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        if job.status() != JobStatus::Lost
            || job.dispatched_at_nanos != dispatched_at
            || job.backend_slot_released
        {
            return Ok(false);
        }

        job.backend_slot_released = true;

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            job.backend_slot_released = false;
            return Err(err);
        }
        drop(jobs);

        self.append_audit("job.backend_slot_released", id, "released");
        Ok(true)
    }

    /// Writes `outputs` as the job's `spec.resolved_outputs` and then moves
    /// it to `Completed` with exit code 0 (#61). The outputs are persisted
    /// before the status moves, so a Completed backend job always carries
    /// them. Returns `Ok(false)` unless the job is `Running` with `handle`,
    /// has `backend_finished` set and has a spec, and also when a cancel (or
    /// another terminal transition) won between the two steps.
    ///
    /// A crash between the two steps leaves the job Running with the flag set
    /// and the outputs written, so the upload is retried after the restart.
    /// `backend_finished` stays set on the Completed record.
    pub fn complete_backend_job(
        &self,
        id: &str,
        handle: &str,
        outputs: Vec<ArtifactOutputRecord>,
    ) -> Result<bool> {
        {
            let mut jobs = self.jobs.write().expect("jobs lock poisoned");
            let job = jobs
                .get_mut(id)
                .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

            if job.status() != JobStatus::Running
                || job.backend_handle != handle
                || !job.backend_finished
                || job.spec.is_none()
            {
                return Ok(false);
            }

            let previous = match job.spec.as_mut() {
                Some(spec) => std::mem::replace(&mut spec.resolved_outputs, outputs),
                None => return Ok(false),
            };

            let key = helion_persistence::job_key(id);
            if let Err(err) = self.persist_job(&key, job) {
                if let Some(spec) = job.spec.as_mut() {
                    spec.resolved_outputs = previous;
                }
                return Err(err);
            }
        }

        match self.transition(
            id,
            JobStatus::Completed,
            TransitionOptions {
                exit_code: 0,
                ..Default::default()
            },
        ) {
            Ok(_) => Ok(true),
            Err(JobStoreError::AlreadyTerminal(..))
            | Err(JobStoreError::InvalidTransition { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Stores the attested `outputs` as the job's `spec.resolved_outputs`
    /// without moving its status. The node path writes them before the
    /// Completed transition, so a Completed node job always carries them (as
    /// [`Self::complete_backend_job`] does for backend jobs). Only a `Running`
    /// job with a spec is written, because `report_result` moves Dispatching
    /// to Running first; a replayed report on a finished job cannot overwrite
    /// them. Returns `Ok(false)` with no write otherwise. Persisted before
    /// returning; the old vector is restored on a persist error. No audit
    /// line: the later transition audits.
    pub fn set_resolved_outputs(
        &self,
        id: &str,
        outputs: Vec<ArtifactOutputRecord>,
    ) -> Result<bool> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        if job.status() != JobStatus::Running || job.spec.is_none() {
            return Ok(false);
        }

        let previous = match job.spec.as_mut() {
            Some(spec) => std::mem::replace(&mut spec.resolved_outputs, outputs),
            None => return Ok(false),
        };

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            if let Some(spec) = job.spec.as_mut() {
                spec.resolved_outputs = previous;
            }
            return Err(err);
        }
        Ok(true)
    }

    /// Replaces the job's `spec.inputs` with the dispatch-time resolved
    /// bindings, so `GET /jobs/{id}` shows what dispatched. `from` stays on
    /// each entry (lineage). Mirrors Go `UpdateResolvedInputs`. Only a
    /// `Pending` job with a spec is written; `Ok(false)` otherwise. Persisted
    /// before returning; the old inputs are restored on a persist error.
    pub fn update_resolved_inputs(
        &self,
        id: &str,
        inputs: Vec<ArtifactBindingRecord>,
    ) -> Result<bool> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        if job.status() != JobStatus::Pending || job.spec.is_none() {
            return Ok(false);
        }

        let previous = match job.spec.as_mut() {
            Some(spec) => std::mem::replace(&mut spec.inputs, inputs),
            None => return Ok(false),
        };

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            if let Some(spec) = job.spec.as_mut() {
                spec.inputs = previous;
            }
            return Err(err);
        }
        Ok(true)
    }

    /// Mirrors `shares.go`'s `UpdateShares`: read-modify-write of `Shares`
    /// under the store's existing lock, persisted before the lock is
    /// released so in-memory and on-disk state stay consistent — same
    /// pattern every other mutator in this file already follows. Does
    /// **not** touch `OwnerPrincipal`/`status`/any other field, matching
    /// the Go original's ownership-preservation invariant. A nil/empty
    /// `shares` is a valid revoke-all, same as Go.
    pub fn update_shares(&self, id: &str, shares: &[helion_authz::Share]) -> Result<()> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        let previous = job.shares.clone();
        job.set_shares(shares);

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            job.shares = previous;
            return Err(err);
        }
        Ok(())
    }

    /// Mirrors `SetUnschedulableReason`: best-effort by design in the Go
    /// original (the dispatch loop logs but doesn't abort on error) — this
    /// port keeps that by returning `Result` but callers are expected to
    /// log-and-continue rather than propagate, same as the Go caller.
    pub fn set_unschedulable_reason(&self, id: &str, reason: Option<&str>) -> Result<()> {
        let mut jobs = self.jobs.write().expect("jobs lock poisoned");
        let job = jobs
            .get_mut(id)
            .ok_or_else(|| JobStoreError::NotFound(id.to_string()))?;

        let reason = reason.map(|r| r.to_string());
        if job.unschedulable_reason == reason {
            return Ok(());
        }
        let previous = job.unschedulable_reason.clone();
        job.unschedulable_reason = reason;

        let key = helion_persistence::job_key(id);
        if let Err(err) = self.persist_job(&key, job) {
            job.unschedulable_reason = previous;
            return Err(err);
        }
        Ok(())
    }
}

/// Applies the same per-target-status field mutations as `Transition`'s Go
/// switch statement (dispatched_at on `Dispatching`, node_id on
/// `Dispatching`/`Scheduled`, finished_at/exit_code/error on every terminal
/// target). Split out from [`JobStore::transition`] so the lock-holding
/// method body stays focused on the lock/validate/persist/audit shape.
fn apply_transition_fields(job: &mut JobRecord, to: JobStatus, opts: &TransitionOptions) {
    let now = now_nanos();
    match to {
        JobStatus::Dispatching => {
            job.dispatched_at_nanos = Some(now);
            job.run_id.get_or_insert(now);
            if let Some(node_id) = &opts.node_id {
                job.node_id = Some(node_id.clone());
            }
        }
        JobStatus::Scheduled => {
            if let Some(node_id) = &opts.node_id {
                job.node_id = Some(node_id.clone());
            }
        }
        JobStatus::Completed | JobStatus::Failed | JobStatus::Timeout => {
            job.finished_at_nanos = Some(now);
            job.exit_code = opts.exit_code;
            if let Some(err_msg) = &opts.err_msg {
                job.error = Some(err_msg.clone());
            }
            if let Some(u) = &opts.usage {
                job.peak_memory_bytes = u.peak_memory_bytes;
                job.cpu_time_us = u.cpu_time_us;
            }
        }
        JobStatus::Cancelled | JobStatus::Skipped => {
            job.finished_at_nanos = Some(now);
            if let Some(err_msg) = &opts.err_msg {
                job.error = Some(err_msg.clone());
            }
        }
        // ServeReady deliberately does NOT set finished_at — the
        // underlying service process keeps running (see job.rs's
        // `serve_ready` doc comment).
        _ => {}
    }
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// Stand-in for `coordinatorpb.AuditEvent` — see `record.rs`'s doc comment
/// for why this crate defines a small local proto message rather than
/// depending on a not-yet-written generated crate.
#[derive(Clone, PartialEq, ::prost::Message)]
struct AuditRecord {
    #[prost(string, tag = "1")]
    event_type: String,
    #[prost(string, tag = "2")]
    actor: String,
    #[prost(string, tag = "3")]
    target: String,
    #[prost(string, tag = "4")]
    detail: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::RetryPolicy;

    fn open_temp() -> (tempfile::TempDir, JobStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = JobStore::open(dir.path().join("db")).expect("open");
        (dir, store)
    }

    fn drive_to_completed(store: &JobStore, id: &str) {
        store
            .transition(
                id,
                JobStatus::Dispatching,
                TransitionOptions {
                    node_id: Some("node-1".to_string()),
                    ..Default::default()
                },
            )
            .expect("-> dispatching");
        store
            .transition(id, JobStatus::Running, TransitionOptions::default())
            .expect("-> running");
        store
            .transition(id, JobStatus::Completed, TransitionOptions::default())
            .expect("-> completed");
    }

    #[test]
    fn every_unpin_keeps_the_node_it_was_on() {
        let (_dir, store) = open_temp();
        let pin = |id: &str| {
            store
                .transition(
                    id,
                    JobStatus::Dispatching,
                    TransitionOptions {
                        node_id: Some("node-1".to_string()),
                        ..Default::default()
                    },
                )
                .expect("-> dispatching");
        };

        let mut record = JobRecord::new("retry");
        record.retry_policy = Some(
            RetryPolicy {
                max_attempts: 3,
                ..Default::default()
            }
            .into(),
        );
        store.submit_record(record).unwrap();
        pin("retry");
        for status in [JobStatus::Running, JobStatus::Failed] {
            store
                .transition("retry", status, TransitionOptions::default())
                .unwrap();
        }
        assert!(store.retry_if_eligible("retry", 0.0));

        store.submit("rerun").unwrap();
        drive_to_completed(&store, "rerun");
        store.reset_for_rerun("rerun").unwrap();

        store.submit("requeue").unwrap();
        pin("requeue");
        store.reset_to_pending("requeue").unwrap();

        for id in ["retry", "rerun", "requeue"] {
            let job = store.get(id).unwrap();
            assert_eq!(job.node_id, None, "{id}");
            assert!(job.ran_on_earlier_attempt("node-1"), "{id}");
            assert!(!job.ran_on_earlier_attempt("node-2"), "{id}");
        }

        pin("requeue");
        store.reset_to_pending("requeue").unwrap();
        assert_eq!(store.get("requeue").unwrap().past_nodes.len(), 1);
    }

    // ── happy path ───────────────────────────────────────────────────

    #[test]
    fn happy_path_pending_to_completed() {
        let (_dir, store) = open_temp();
        store.submit("job-happy").unwrap();

        let got = store.get("job-happy").unwrap();
        assert_eq!(got.status(), JobStatus::Pending);

        let got = store
            .transition(
                "job-happy",
                JobStatus::Dispatching,
                TransitionOptions {
                    node_id: Some("node-42".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(got.status(), JobStatus::Dispatching);
        assert_eq!(got.node_id.as_deref(), Some("node-42"));
        assert!(got.dispatched_at_nanos.is_some());

        store
            .transition(
                "job-happy",
                JobStatus::Running,
                TransitionOptions::default(),
            )
            .unwrap();
        let got = store
            .transition(
                "job-happy",
                JobStatus::Completed,
                TransitionOptions {
                    exit_code: 0,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(got.status(), JobStatus::Completed);
        assert!(got.finished_at_nanos.is_some());
        assert!(got.status().is_terminal());

        // Persisted, not just in memory.
        let persisted: JobRecord = store
            .persistence
            .get(&helion_persistence::job_key("job-happy"))
            .unwrap();
        assert_eq!(persisted.status(), JobStatus::Completed);
    }

    // ── invalid transitions ──────────────────────────────────────────

    #[test]
    fn pending_to_running_is_rejected() {
        let (_dir, store) = open_temp();
        store.submit("j1").unwrap();
        let err = store
            .transition("j1", JobStatus::Running, TransitionOptions::default())
            .unwrap_err();
        assert!(matches!(err, JobStoreError::InvalidTransition { .. }));
    }

    #[test]
    fn completed_job_rejects_further_transitions() {
        let (_dir, store) = open_temp();
        store.submit("j2").unwrap();
        drive_to_completed(&store, "j2");

        let err = store
            .transition("j2", JobStatus::Failed, TransitionOptions::default())
            .unwrap_err();
        assert!(matches!(
            err,
            JobStoreError::AlreadyTerminal(_, JobStatus::Completed)
        ));
    }

    #[test]
    fn unknown_job_returns_not_found() {
        let (_dir, store) = open_temp();
        let err = store
            .transition(
                "does-not-exist",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap_err();
        assert!(matches!(err, JobStoreError::NotFound(_)));
    }

    #[test]
    fn submit_duplicate_id_is_rejected() {
        let (_dir, store) = open_temp();
        store.submit("dup").unwrap();
        let err = store.submit("dup").unwrap_err();
        assert!(matches!(err, JobStoreError::AlreadyExists(_)));
    }

    // ── terminal variants ────────────────────────────────────────────

    type TerminalCase = (&'static str, JobStatus, fn(&JobStore, &str));

    #[test]
    fn all_terminal_variants_are_terminal_and_set_finished_at() {
        let cases: &[TerminalCase] = &[
            ("completed", JobStatus::Completed, |s, id| {
                s.transition(id, JobStatus::Dispatching, TransitionOptions::default())
                    .unwrap();
                s.transition(id, JobStatus::Running, TransitionOptions::default())
                    .unwrap();
                s.transition(id, JobStatus::Completed, TransitionOptions::default())
                    .unwrap();
            }),
            ("failed_from_running", JobStatus::Failed, |s, id| {
                s.transition(id, JobStatus::Dispatching, TransitionOptions::default())
                    .unwrap();
                s.transition(id, JobStatus::Running, TransitionOptions::default())
                    .unwrap();
                s.transition(
                    id,
                    JobStatus::Failed,
                    TransitionOptions {
                        exit_code: 1,
                        err_msg: Some("exit 1".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            }),
            ("failed_from_dispatching", JobStatus::Failed, |s, id| {
                s.transition(id, JobStatus::Dispatching, TransitionOptions::default())
                    .unwrap();
                s.transition(
                    id,
                    JobStatus::Failed,
                    TransitionOptions {
                        err_msg: Some("dispatch rpc error".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            }),
            ("timeout", JobStatus::Timeout, |s, id| {
                s.transition(id, JobStatus::Dispatching, TransitionOptions::default())
                    .unwrap();
                s.transition(id, JobStatus::Running, TransitionOptions::default())
                    .unwrap();
                s.transition(
                    id,
                    JobStatus::Timeout,
                    TransitionOptions {
                        err_msg: Some("exceeded 30s limit".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            }),
        ];

        for (name, terminal, setup) in cases {
            let (_dir, store) = open_temp();
            let id = format!("job-{name}");
            store.submit(id.clone()).unwrap();
            setup(&store, &id);

            let got = store.get(&id).unwrap();
            assert_eq!(got.status(), *terminal, "case {name}");
            assert!(got.status().is_terminal(), "case {name}");
            assert!(
                got.finished_at_nanos.is_some(),
                "case {name}: finished_at not set"
            );
        }
    }

    #[test]
    fn lost_via_mark_lost() {
        let (_dir, store) = open_temp();
        store.submit("job-lost").unwrap();
        store
            .transition(
                "job-lost",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .mark_lost("job-lost", "coordinator restarted")
            .unwrap();

        let got = store.get("job-lost").unwrap();
        assert_eq!(got.status(), JobStatus::Lost);
        assert!(got.status().is_terminal());
        assert!(got.finished_at_nanos.is_some());
    }

    #[test]
    fn mark_attempt_lost_applies_to_the_live_attempt() {
        let (_dir, store) = open_temp();
        let mark = dispatching(&store, "j1");

        assert!(store
            .mark_attempt_lost("j1", mark, "node unreachable")
            .unwrap());

        let got = store.get("j1").unwrap();
        assert_eq!(got.status(), JobStatus::Lost);
        assert_eq!(got.error.as_deref(), Some("node unreachable"));
        assert!(got.finished_at_nanos.is_some());
    }

    #[test]
    fn mark_attempt_lost_leaves_a_finished_job() {
        let (_dir, store) = open_temp();
        let mark = dispatching(&store, "j1");
        for status in [JobStatus::Running, JobStatus::Completed] {
            store
                .transition("j1", status, TransitionOptions::default())
                .unwrap();
        }

        assert!(!store
            .mark_attempt_lost("j1", mark, "node unreachable")
            .unwrap());

        let got = store.get("j1").unwrap();
        assert_eq!(got.status(), JobStatus::Completed);
        assert!(got.error.is_none());
    }

    #[test]
    fn mark_attempt_lost_leaves_a_newer_attempt() {
        let (_dir, store) = open_temp();
        let old = dispatching(&store, "j1");
        store.cancel_job("j1", "test").unwrap();
        store.reset_for_rerun("j1").unwrap();
        // The clock must move on for the two attempts to differ.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let new = store
            .transition("j1", JobStatus::Dispatching, TransitionOptions::default())
            .unwrap()
            .dispatched_at_nanos;
        assert_ne!(old, new);

        assert!(!store
            .mark_attempt_lost("j1", old, "node unreachable")
            .unwrap());

        assert_eq!(store.get("j1").unwrap().status(), JobStatus::Dispatching);
    }

    #[test]
    fn serve_ready_does_not_set_finished_at_and_is_terminal() {
        let (_dir, store) = open_temp();
        store.submit("job-serve").unwrap();
        store
            .transition(
                "job-serve",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-serve",
                JobStatus::Running,
                TransitionOptions::default(),
            )
            .unwrap();
        let got = store
            .transition(
                "job-serve",
                JobStatus::ServeReady,
                TransitionOptions::default(),
            )
            .unwrap();

        assert_eq!(got.status(), JobStatus::ServeReady);
        assert!(got.status().is_terminal());
        assert!(got.finished_at_nanos.is_none());

        let err = store
            .transition("job-serve", JobStatus::Failed, TransitionOptions::default())
            .unwrap_err();
        assert!(matches!(
            err,
            JobStoreError::AlreadyTerminal(_, JobStatus::ServeReady)
        ));
    }

    // ── cancel ───────────────────────────────────────────────────────

    #[test]
    fn cancel_job_from_pending() {
        let (_dir, store) = open_temp();
        store.submit("job-cancel").unwrap();
        let got = store.cancel_job("job-cancel", "user requested").unwrap();
        assert_eq!(got.status(), JobStatus::Cancelled);
        assert_eq!(got.error.as_deref(), Some("user requested"));
    }

    #[test]
    fn cancel_job_from_dispatching_falls_back_to_mark_lost() {
        let (_dir, store) = open_temp();
        store.submit("job-cancel-disp").unwrap();
        store
            .transition(
                "job-cancel-disp",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        // Dispatching has no direct -> Cancelled edge in the transition
        // table, so this should fall back to the mark-lost bypass.
        let got = store
            .cancel_job("job-cancel-disp", "operator abort")
            .unwrap();
        assert_eq!(got.status(), JobStatus::Lost);
        assert_eq!(got.error.as_deref(), Some("cancelled: operator abort"));
    }

    #[test]
    fn cancel_job_already_terminal_errors() {
        let (_dir, store) = open_temp();
        store.submit("job-cancel-term").unwrap();
        drive_to_completed(&store, "job-cancel-term");
        let err = store.cancel_job("job-cancel-term", "too late").unwrap_err();
        assert!(matches!(
            err,
            JobStoreError::AlreadyTerminal(_, JobStatus::Completed)
        ));
    }

    #[test]
    fn cancel_unknown_job_errors() {
        let (_dir, store) = open_temp();
        let err = store.cancel_job("nope", "x").unwrap_err();
        assert!(matches!(err, JobStoreError::NotFound(_)));
    }

    // ── reset for rerun ──────────────────────────────────────────────

    #[test]
    fn reset_for_rerun_from_terminal_clears_fields() {
        let (_dir, store) = open_temp();
        store.submit("job-rerun").unwrap();
        drive_to_completed(&store, "job-rerun");

        let got = store.reset_for_rerun("job-rerun").unwrap();
        assert_eq!(got.status(), JobStatus::Pending);
        assert_eq!(got.attempt, 0);
        assert!(got.node_id.is_none());
        assert!(got.finished_at_nanos.is_none());
        assert_eq!(got.exit_code, 0);
    }

    #[test]
    fn reset_for_rerun_non_terminal_errors() {
        let (_dir, store) = open_temp();
        store.submit("job-rerun-bad").unwrap();
        let err = store.reset_for_rerun("job-rerun-bad").unwrap_err();
        assert!(matches!(err, JobStoreError::InvalidTransition { .. }));
    }

    // ── retry ────────────────────────────────────────────────────────

    fn submit_with_policy(store: &JobStore, id: &str, policy: RetryPolicy) {
        let mut record = JobRecord::new(id);
        record.retry_policy = Some(policy.into());
        store.submit_record(record).unwrap();
    }

    #[test]
    fn retry_if_eligible_transitions_failed_back_to_pending() {
        let (_dir, store) = open_temp();
        let policy = RetryPolicy {
            max_attempts: 3,
            ..Default::default()
        };
        submit_with_policy(&store, "job-retry", policy);

        store
            .transition(
                "job-retry",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-retry",
                JobStatus::Running,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-retry",
                JobStatus::Failed,
                TransitionOptions {
                    exit_code: 1,
                    err_msg: Some("boom".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let retried = store.retry_if_eligible("job-retry", 0.0);
        assert!(retried);

        let got = store.get("job-retry").unwrap();
        assert_eq!(got.status(), JobStatus::Pending);
        assert_eq!(got.attempt, 2);
        assert!(got.node_id.is_none());
        assert!(got.error.is_none());
    }

    const RETRY_WAIT_NANOS: i64 = 60_000_000_000;

    /// Fails job `id` once and retries it under a policy with a 60 s wait.
    fn retry_with_a_long_wait(store: &JobStore, id: &str) {
        let policy = RetryPolicy {
            max_attempts: 2,
            backoff: crate::retry::Backoff::None,
            initial_delay_ms: 60_000,
            max_delay_ms: 60_000,
            jitter: false,
        };
        submit_with_policy(store, id, policy);
        for status in [JobStatus::Dispatching, JobStatus::Failed] {
            store
                .transition(id, status, TransitionOptions::default())
                .unwrap();
        }
        assert!(store.retry_if_eligible(id, 0.0));
    }

    #[test]
    fn retry_wait_is_stored_and_survives_a_restart() {
        let (dir, store) = open_temp();
        let before = now_nanos();
        retry_with_a_long_wait(&store, "job-wait");
        let after = now_nanos();

        let stored = store.get("job-wait").unwrap().retry_after_nanos;
        let at = stored.expect("the retry stores its not-before time");
        assert!(at >= before + RETRY_WAIT_NANOS && at <= after + RETRY_WAIT_NANOS);

        drop(store);
        let reopened = JobStore::open(dir.path().join("db")).expect("reopen");
        reopened.restore().unwrap();
        assert_eq!(reopened.get("job-wait").unwrap().retry_after_nanos, stored);
    }

    fn drive_to_failed(store: &JobStore, id: &str) {
        for status in [JobStatus::Dispatching, JobStatus::Failed] {
            store
                .transition(id, status, TransitionOptions::default())
                .unwrap();
        }
    }

    /// Retries the failed job `id` and checks the not-before time it stores.
    fn assert_retry_wait(store: &JobStore, id: &str, wait_secs: i64, case: &str) {
        let before = now_nanos();
        assert!(store.retry_if_eligible(id, 0.0));
        let after = now_nanos();

        let wait = wait_secs * 1_000_000_000;
        let stored = store.get(id).unwrap().retry_after_nanos;
        let at = stored.expect("the retry stores its not-before time");
        assert!(
            at >= before + wait && at <= after + wait,
            "{case}: want a {wait_secs} s wait, got {} ns",
            at - before
        );
    }

    fn four_second_policy(backoff: crate::retry::Backoff) -> RetryPolicy {
        RetryPolicy {
            max_attempts: 3,
            backoff,
            initial_delay_ms: 4_000,
            max_delay_ms: 60_000,
            jitter: false,
        }
    }

    #[test]
    fn retry_wait_follows_the_failed_attempt() {
        use crate::retry::Backoff;

        let (_dir, store) = open_temp();
        for (id, backoff) in [
            ("job-linear", Backoff::Linear),
            ("job-exponential", Backoff::Exponential),
        ] {
            submit_with_policy(&store, id, four_second_policy(backoff));

            for (failure, wait_secs) in [(1, 4), (2, 8)] {
                drive_to_failed(&store, id);
                let case = format!("{backoff:?} failure {failure}");
                assert_retry_wait(&store, id, wait_secs, &case);
            }
        }
    }

    #[test]
    fn retry_wait_after_a_rerun_starts_at_the_initial_delay() {
        let (_dir, store) = open_temp();
        let policy = four_second_policy(crate::retry::Backoff::Linear);
        submit_with_policy(&store, "job-rerun-wait", policy);
        drive_to_failed(&store, "job-rerun-wait");
        store.reset_for_rerun("job-rerun-wait").unwrap();
        drive_to_failed(&store, "job-rerun-wait");

        assert_retry_wait(&store, "job-rerun-wait", 4, "first failure after a re-run");
    }

    #[test]
    fn rerun_after_a_cancel_during_the_retry_wait_does_not_wait() {
        let (_dir, store) = open_temp();
        retry_with_a_long_wait(&store, "job-rerun");
        assert!(store.get("job-rerun").unwrap().retry_after_nanos.is_some());

        let cancelled = store.cancel_job("job-rerun", "test").unwrap();
        assert_eq!(cancelled.status(), JobStatus::Cancelled);

        let rerun = store.reset_for_rerun("job-rerun").unwrap();
        assert_eq!(rerun.retry_after_nanos, None);
        assert!(rerun.retry_due(SystemTime::now()));
    }

    #[test]
    fn retry_if_eligible_false_when_attempts_exhausted() {
        let (_dir, store) = open_temp();
        let policy = RetryPolicy {
            max_attempts: 1,
            ..Default::default()
        };
        submit_with_policy(&store, "job-retry-exhausted", policy);

        store
            .transition(
                "job-retry-exhausted",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-retry-exhausted",
                JobStatus::Running,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-retry-exhausted",
                JobStatus::Failed,
                TransitionOptions::default(),
            )
            .unwrap();

        assert!(!store.retry_if_eligible("job-retry-exhausted", 0.0));
        let got = store.get("job-retry-exhausted").unwrap();
        assert_eq!(got.status(), JobStatus::Failed);
    }

    #[test]
    fn retry_if_eligible_false_for_non_retryable_status() {
        let (_dir, store) = open_temp();
        store.submit("job-no-retry").unwrap();
        assert!(!store.retry_if_eligible("job-no-retry", 0.0));
    }

    #[test]
    fn retry_if_eligible_false_for_permanent_exit_code() {
        let (_dir, store) = open_temp();
        let policy = RetryPolicy {
            max_attempts: 5,
            ..Default::default()
        };
        submit_with_policy(&store, "job-retry-permanent", policy);

        store
            .transition(
                "job-retry-permanent",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-retry-permanent",
                JobStatus::Running,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-retry-permanent",
                JobStatus::Failed,
                TransitionOptions {
                    exit_code: 127,
                    ..Default::default()
                },
            )
            .unwrap();

        assert!(!store.retry_if_eligible("job-retry-permanent", 0.0));
    }

    // ── priority ─────────────────────────────────────────────────────

    #[test]
    fn update_priority_while_pending() {
        let (_dir, store) = open_temp();
        store.submit("job-prio").unwrap();
        store.update_priority("job-prio", 90).unwrap();
        assert_eq!(store.get("job-prio").unwrap().priority, 90);
    }

    #[test]
    fn update_priority_after_dispatch_rejected() {
        let (_dir, store) = open_temp();
        store.submit("job-prio-2").unwrap();
        store
            .transition(
                "job-prio-2",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        let err = store.update_priority("job-prio-2", 90).unwrap_err();
        assert!(matches!(err, JobStoreError::NotMutable));
    }

    // ── unschedulable reason ─────────────────────────────────────────

    #[test]
    fn set_and_clear_unschedulable_reason() {
        let (_dir, store) = open_temp();
        store.submit("job-unsched").unwrap();
        store
            .set_unschedulable_reason("job-unsched", Some("no healthy nodes"))
            .unwrap();
        assert_eq!(
            store
                .get("job-unsched")
                .unwrap()
                .unschedulable_reason
                .as_deref(),
            Some("no healthy nodes")
        );
        store.set_unschedulable_reason("job-unsched", None).unwrap();
        assert!(store
            .get("job-unsched")
            .unwrap()
            .unschedulable_reason
            .is_none());
    }

    // ── pending_by_priority ──────────────────────────────────────────

    #[test]
    fn pending_by_priority_orders_high_priority_first() {
        let (_dir, store) = open_temp();
        let mut low = JobRecord::new("low");
        low.priority = 10;
        let mut high = JobRecord::new("high");
        high.priority = 90;
        store.submit_record(low).unwrap();
        store.submit_record(high).unwrap();

        let pending = store.pending_by_priority();
        assert_eq!(pending[0].id, "high");
        assert_eq!(pending[1].id, "low");
    }

    #[test]
    fn pending_by_priority_breaks_ties_fifo() {
        let (_dir, store) = open_temp();
        let mut first = JobRecord::new("first");
        first.priority = 50;
        first.created_at_nanos = 100;
        let mut second = JobRecord::new("second");
        second.priority = 50;
        second.created_at_nanos = 200;
        store.submit_record(second).unwrap();
        store.submit_record(first).unwrap();

        let pending = store.pending_by_priority();
        assert_eq!(pending[0].id, "first");
        assert_eq!(pending[1].id, "second");
    }

    #[test]
    fn pending_by_priority_excludes_non_pending() {
        let (_dir, store) = open_temp();
        store.submit("pending-job").unwrap();
        store.submit("dispatching-job").unwrap();
        store
            .transition(
                "dispatching-job",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();

        let pending = store.pending_by_priority();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "pending-job");
    }

    // ── reset_to_pending ─────────────────────────────────────────────

    #[test]
    fn reset_to_pending_clears_node_assignment() {
        let (_dir, store) = open_temp();
        store.submit("job-reset").unwrap();
        store
            .transition(
                "job-reset",
                JobStatus::Dispatching,
                TransitionOptions {
                    node_id: Some("node-1".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();

        let got = store.reset_to_pending("job-reset").unwrap();
        assert_eq!(got.status(), JobStatus::Pending);
        assert!(got.node_id.is_none());
        assert!(got.dispatched_at_nanos.is_none());
    }

    #[test]
    fn reset_to_pending_already_pending_is_noop() {
        let (_dir, store) = open_temp();
        store.submit("job-reset-noop").unwrap();
        let got = store.reset_to_pending("job-reset-noop").unwrap();
        assert_eq!(got.status(), JobStatus::Pending);
    }

    #[test]
    fn reset_to_pending_terminal_job_errors() {
        let (_dir, store) = open_temp();
        store.submit("job-reset-term").unwrap();
        drive_to_completed(&store, "job-reset-term");
        let err = store.reset_to_pending("job-reset-term").unwrap_err();
        assert!(matches!(
            err,
            JobStoreError::AlreadyTerminal(_, JobStatus::Completed)
        ));
    }

    // ── concurrency ──────────────────────────────────────────────────

    #[test]
    fn ten_concurrent_jobs_all_reach_terminal() {
        let (_dir, store) = open_temp();
        let store = std::sync::Arc::new(store);

        let ids: Vec<String> = (0..10).map(|i| format!("concurrent-job-{i:02}")).collect();
        for id in &ids {
            store.submit(id.clone()).unwrap();
        }

        let handles: Vec<_> = ids
            .iter()
            .cloned()
            .map(|id| {
                let store = std::sync::Arc::clone(&store);
                std::thread::spawn(move || drive_to_completed(&store, &id))
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        for id in &ids {
            let got = store.get(id).unwrap();
            assert!(got.status().is_terminal(), "{id} did not reach terminal");
            assert_eq!(got.status(), JobStatus::Completed);
        }
        assert_eq!(store.count_total(), 10);
    }

    // ── shares ───────────────────────────────────────────────────────

    #[test]
    fn update_shares_replaces_list_and_persists() {
        use helion_authz::{Action, Share};
        let (_dir, store) = open_temp();
        store.submit("job-shares").unwrap();

        let shares = vec![Share {
            grantee: "user:bob".to_string(),
            actions: vec![Action::Read],
            granted_by: "user:owner".to_string(),
            granted_at: std::time::SystemTime::now(),
        }];
        store.update_shares("job-shares", &shares).unwrap();

        let got = store.get("job-shares").unwrap();
        assert_eq!(got.shares().len(), 1);
        assert_eq!(got.shares()[0].grantee, "user:bob");

        let persisted: JobRecord = store
            .persistence
            .get(&helion_persistence::job_key("job-shares"))
            .unwrap();
        assert_eq!(persisted.shares().len(), 1);
    }

    #[test]
    fn update_shares_empty_revokes_all() {
        use helion_authz::{Action, Share};
        let (_dir, store) = open_temp();
        store.submit("job-revoke").unwrap();
        store
            .update_shares(
                "job-revoke",
                &[Share {
                    grantee: "user:bob".to_string(),
                    actions: vec![Action::Read],
                    granted_by: "user:owner".to_string(),
                    granted_at: std::time::SystemTime::now(),
                }],
            )
            .unwrap();

        store.update_shares("job-revoke", &[]).unwrap();
        assert!(store.get("job-revoke").unwrap().shares().is_empty());
    }

    #[test]
    fn update_shares_unknown_job_errors() {
        let (_dir, store) = open_temp();
        let err = store.update_shares("nope", &[]).unwrap_err();
        assert!(matches!(err, JobStoreError::NotFound(_)));
    }

    #[test]
    fn update_shares_does_not_touch_other_fields() {
        let (_dir, store) = open_temp();
        store.submit("job-isolated").unwrap();
        store
            .transition(
                "job-isolated",
                JobStatus::Dispatching,
                TransitionOptions {
                    node_id: Some("node-9".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();

        store.update_shares("job-isolated", &[]).unwrap();

        let got = store.get("job-isolated").unwrap();
        assert_eq!(got.status(), JobStatus::Dispatching);
        assert_eq!(got.node_id.as_deref(), Some("node-9"));
    }

    // ── event bus publishing (#111) ─────────────────────────────────

    #[tokio::test]
    async fn transition_publishes_job_transition_and_job_completed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe(["job.*"]);
        let store = JobStore::open(dir.path().join("db"))
            .unwrap()
            .with_event_bus(bus);
        store.submit("job-evt").unwrap();
        let evt = sub.recv().await.expect("expected job.submitted");
        assert_eq!(evt.topic, "job.submitted");
        assert_eq!(evt.data["job_id"], "job-evt");
        assert_eq!(evt.data["priority"], 50);

        store
            .transition(
                "job-evt",
                JobStatus::Dispatching,
                TransitionOptions {
                    node_id: Some("node-1".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        let evt = sub.recv().await.expect("expected job.transition");
        assert_eq!(evt.topic, "job.transition");
        assert_eq!(evt.data["to_status"], "Dispatching");

        store
            .transition("job-evt", JobStatus::Running, TransitionOptions::default())
            .unwrap();
        let evt = sub.recv().await.expect("expected job.transition");
        assert_eq!(evt.topic, "job.transition");

        store
            .transition(
                "job-evt",
                JobStatus::Completed,
                TransitionOptions::default(),
            )
            .unwrap();
        let evt = sub.recv().await.expect("expected job.transition");
        assert_eq!(evt.topic, "job.transition");
        let completed = sub.recv().await.expect("expected job.completed");
        assert_eq!(completed.topic, "job.completed");
        assert_eq!(completed.data["job_id"], "job-evt");
    }

    #[tokio::test]
    async fn transition_to_failed_publishes_job_failed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe(["job.failed"]);
        let store = JobStore::open(dir.path().join("db"))
            .unwrap()
            .with_event_bus(bus);
        store.submit("job-fail-evt").unwrap();
        store
            .transition(
                "job-fail-evt",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();

        store
            .transition(
                "job-fail-evt",
                JobStatus::Failed,
                TransitionOptions {
                    exit_code: 1,
                    err_msg: Some("boom".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();

        let evt = sub.recv().await.expect("expected job.failed");
        assert_eq!(evt.topic, "job.failed");
        assert_eq!(evt.data["error"], "boom");
        assert_eq!(evt.data["exit_code"], 1);
    }

    #[tokio::test]
    async fn retry_if_eligible_publishes_job_retrying() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe(["job.retrying"]);
        let store = JobStore::open(dir.path().join("db"))
            .unwrap()
            .with_event_bus(bus);
        let policy = RetryPolicy {
            max_attempts: 3,
            ..Default::default()
        };
        let mut record = JobRecord::new("job-retry-evt");
        record.retry_policy = Some(policy.into());
        store.submit_record(record).unwrap();
        store
            .transition(
                "job-retry-evt",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-retry-evt",
                JobStatus::Failed,
                TransitionOptions::default(),
            )
            .unwrap();

        assert!(store.retry_if_eligible("job-retry-evt", 0.0));

        let evt = sub.recv().await.expect("expected job.retrying");
        assert_eq!(evt.topic, "job.retrying");
        assert_eq!(evt.data["attempt"], 2);
        let stored = store.get("job-retry-evt").unwrap().retry_after_nanos;
        assert_eq!(evt.data["next_retry_at_nanos"].as_i64(), stored);
        assert!(stored.is_some());
    }

    #[test]
    fn no_event_bus_attached_does_not_panic() {
        let (_dir, store) = open_temp();
        store.submit("job-no-bus").unwrap();
        // No `with_event_bus` call — every publish() call should be a
        // silent no-op, same as Go's `if s.eventBus != nil` guard.
        store
            .transition(
                "job-no-bus",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-no-bus",
                JobStatus::Running,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "job-no-bus",
                JobStatus::Completed,
                TransitionOptions::default(),
            )
            .unwrap();
    }

    // ── restore / persistence round trip ────────────────────────────

    #[test]
    fn restore_repopulates_index_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");

        {
            let store = JobStore::open(&db_path).unwrap();
            store.submit("job-a").unwrap();
            store.submit("job-b").unwrap();
            store
                .transition(
                    "job-b",
                    JobStatus::Dispatching,
                    TransitionOptions::default(),
                )
                .unwrap();
        }

        // Simulate a restart: fresh JobStore, same on-disk path.
        let store = JobStore::open(&db_path).unwrap();
        assert_eq!(store.count_total(), 0);
        store.restore().unwrap();
        assert_eq!(store.count_total(), 2);

        assert_eq!(store.get("job-a").unwrap().status(), JobStatus::Pending);
        assert_eq!(store.get("job-b").unwrap().status(), JobStatus::Dispatching);
    }

    // ── one namespace for workflow and job ids ───────────────────────

    /// The materialized job `w/a` of workflow `w`.
    fn workflow_job_record() -> JobRecord {
        JobRecord::new("w/a").with_spec(crate::record::JobSpec {
            workflow_id: Some("w".to_string()),
            ..Default::default()
        })
    }

    #[test]
    fn id_namespace_refuses_a_standalone_job_under_a_workflow_id() {
        let (_dir, store) = open_temp();
        store.reserve_workflow_id("w").unwrap();
        let err = store.submit("w").unwrap_err();
        assert!(matches!(err, JobStoreError::IdUsedByWorkflow(_)));
        assert!(store.get("w").is_err());
    }

    #[test]
    fn id_namespace_refuses_a_workflow_id_a_job_holds() {
        let (_dir, store) = open_temp();
        store.submit("w").unwrap();
        let err = store.reserve_workflow_id("w").unwrap_err();
        assert!(matches!(err, JobStoreError::AlreadyExists(_)));
    }

    #[test]
    fn id_namespace_survives_restore() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");
        {
            let store = JobStore::open(&db_path).unwrap();
            store.submit_record(workflow_job_record()).unwrap();
        }

        let store = JobStore::open(&db_path).unwrap();
        store.restore().unwrap();
        let err = store.submit("w").unwrap_err();
        assert!(matches!(err, JobStoreError::IdUsedByWorkflow(_)));
    }

    #[test]
    fn id_namespace_workflow_jobs_claim_their_workflow_id() {
        let (_dir, store) = open_temp();
        store.submit_record(workflow_job_record()).unwrap();
        let err = store.submit("w").unwrap_err();
        assert!(matches!(err, JobStoreError::IdUsedByWorkflow(_)));
    }

    #[test]
    fn concurrent_submits_of_one_id_take_exactly_one() {
        let (_dir, store) = open_temp();
        for i in 0..50 {
            let id = format!("race-{i}");
            let barrier = std::sync::Barrier::new(2);
            let (workflow, job) = std::thread::scope(|s| {
                let workflow = s.spawn(|| {
                    barrier.wait();
                    store.reserve_workflow_id(&id).is_ok()
                });
                let job = s.spawn(|| {
                    barrier.wait();
                    store.submit(id.as_str()).is_ok()
                });
                (workflow.join().unwrap(), job.join().unwrap())
            });
            assert!(workflow != job, "{id}: workflow={workflow} job={job}");
        }
    }

    // ── backend stage directory ──────────────────────────────────────

    /// Puts job `id` in `Dispatching` and returns that attempt's mark.
    fn dispatching(store: &JobStore, id: &str) -> Option<i64> {
        store.submit(id).unwrap();
        store
            .transition(id, JobStatus::Dispatching, TransitionOptions::default())
            .unwrap()
            .dispatched_at_nanos
    }

    #[test]
    fn backend_stage_dir_is_refused_for_another_attempt() {
        let (_dir, store) = open_temp();
        let at = dispatching(&store, "j");

        let wrote = store
            .set_backend_stage_dir("j", StageDirRecord { dev: 1, ino: 2 }, at.map(|n| n + 1))
            .unwrap();

        assert!(!wrote);
        assert_eq!(store.get("j").unwrap().stage_dir, None);
    }

    #[test]
    fn backend_stage_dir_survives_a_restore() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");
        let recorded = StageDirRecord { dev: 1, ino: 2 };
        {
            let store = JobStore::open(&db_path).unwrap();
            let at = dispatching(&store, "j");
            assert!(store
                .set_backend_stage_dir("j", recorded.clone(), at)
                .unwrap());
        }

        let store = JobStore::open(&db_path).unwrap();
        store.restore().unwrap();
        assert_eq!(store.get("j").unwrap().stage_dir, Some(recorded));
    }

    // ── rewrap_all (feature 30, #149) ────────────────────────────────

    fn keyring_v1() -> Arc<KeyRing> {
        Arc::new(
            KeyRing::new(
                std::num::NonZeroU32::new(1).unwrap(),
                &[7u8; helion_secretstore::KEK_SIZE],
            )
            .unwrap(),
        )
    }

    fn job_with_secret(id: &str) -> JobRecord {
        let mut env = HashMap::new();
        env.insert("TOKEN".to_string(), "s3cr3t".to_string());
        let spec = crate::record::JobSpec {
            env,
            secret_keys: vec!["TOKEN".to_string()],
            ..Default::default()
        };
        JobRecord::new(id).with_spec(spec)
    }

    #[test]
    fn rewrap_all_with_no_keyring_is_noop() {
        let (_dir, store) = open_temp();
        store.submit("job-a").unwrap();
        assert_eq!(store.rewrap_all().unwrap(), (0, 0));
    }

    #[test]
    fn rewrap_all_with_nothing_encrypted_scans_zero() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ring = keyring_v1();
        let store = JobStore::open(dir.path().join("db"))
            .unwrap()
            .with_keyring(Some(ring));
        store.submit("job-a").unwrap();
        assert_eq!(store.rewrap_all().unwrap(), (0, 0));
    }

    #[test]
    fn rewrap_all_advances_stale_envelopes_to_the_active_kek() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");
        let ring = keyring_v1();

        {
            let store = JobStore::open(&db_path)
                .unwrap()
                .with_keyring(Some(ring.clone()));
            store.submit_record(job_with_secret("job-secret")).unwrap();

            let v2 = std::num::NonZeroU32::new(2).unwrap();
            ring.add_kek(v2, &[9u8; helion_secretstore::KEK_SIZE])
                .unwrap();
            ring.set_active(v2).unwrap();

            let (rewrapped, scanned) = store.rewrap_all().unwrap();
            assert_eq!(rewrapped, 1);
            assert_eq!(scanned, 1);

            // A second sweep is a no-op — every envelope is already at v2.
            assert_eq!(store.rewrap_all().unwrap(), (0, 0));
        }

        // The plaintext still round-trips through restore under the new KEK.
        let store = JobStore::open(&db_path).unwrap().with_keyring(Some(ring));
        store.restore().unwrap();
        assert_eq!(
            store
                .get("job-secret")
                .unwrap()
                .spec
                .unwrap()
                .env
                .get("TOKEN"),
            Some(&"s3cr3t".to_string())
        );
    }

    // ── artifact bindings (#231) ─────────────────────────────────────

    /// A record with a spec: both artifact setters refuse a spec-less job
    /// in every state.
    fn submit_with_spec(store: &JobStore, id: &str) {
        store
            .submit_record(JobRecord::new(id).with_spec(crate::record::JobSpec::default()))
            .unwrap();
    }

    fn outputs() -> Vec<ArtifactOutputRecord> {
        vec![ArtifactOutputRecord {
            name: "OUT".to_string(),
            uri: "s3://b/jobs/j/out".to_string(),
            size: 3,
            sha256: None,
        }]
    }

    fn inputs() -> Vec<ArtifactBindingRecord> {
        vec![ArtifactBindingRecord {
            name: "IN".to_string(),
            uri: Some("s3://b/jobs/u/out".to_string()),
            from: Some("a.OUT".to_string()),
            ..Default::default()
        }]
    }

    fn resolved_outputs_of(store: &JobStore, id: &str) -> Vec<ArtifactOutputRecord> {
        store.get(id).unwrap().spec.unwrap().resolved_outputs
    }

    fn to(store: &JobStore, id: &str, status: JobStatus) {
        store
            .transition(id, status, TransitionOptions::default())
            .unwrap();
    }

    #[test]
    fn set_resolved_outputs_only_while_running() {
        let (_dir, store) = open_temp();
        submit_with_spec(&store, "j");

        assert!(!store.set_resolved_outputs("j", outputs()).unwrap());
        assert!(resolved_outputs_of(&store, "j").is_empty());

        to(&store, "j", JobStatus::Dispatching);
        to(&store, "j", JobStatus::Running);
        assert!(store.set_resolved_outputs("j", outputs()).unwrap());
        assert_eq!(resolved_outputs_of(&store, "j"), outputs());

        to(&store, "j", JobStatus::Completed);
        assert!(!store.set_resolved_outputs("j", Vec::new()).unwrap());
        assert_eq!(resolved_outputs_of(&store, "j"), outputs());
    }

    #[test]
    fn update_resolved_inputs_only_while_pending() {
        let (_dir, store) = open_temp();
        submit_with_spec(&store, "j");

        assert!(store.update_resolved_inputs("j", inputs()).unwrap());
        assert_eq!(store.get("j").unwrap().spec.unwrap().inputs, inputs());

        to(&store, "j", JobStatus::Dispatching);
        assert!(!store.update_resolved_inputs("j", Vec::new()).unwrap());
        assert_eq!(store.get("j").unwrap().spec.unwrap().inputs, inputs());
    }

    #[test]
    fn resolved_outputs_survive_a_restore() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");
        {
            let store = JobStore::open(&db_path).unwrap();
            submit_with_spec(&store, "j");
            to(&store, "j", JobStatus::Dispatching);
            to(&store, "j", JobStatus::Running);
            // No transition after this: one would persist the outputs too.
            assert!(store.set_resolved_outputs("j", outputs()).unwrap());
        }

        let store = JobStore::open(&db_path).unwrap();
        store.restore().unwrap();
        assert_eq!(resolved_outputs_of(&store, "j"), outputs());
    }

    // ── run_id ───────────────────────────────────────────────────────

    /// Moves the clock on, then moves `id` to `Dispatching`.
    fn dispatch_later(store: &JobStore, id: &str) -> JobRecord {
        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .transition(id, JobStatus::Dispatching, TransitionOptions::default())
            .unwrap()
    }

    #[test]
    fn run_id_is_set_once_and_kept_by_a_requeue() {
        let (_dir, store) = open_temp();
        store.submit("j1").unwrap();
        assert_eq!(store.get("j1").unwrap().run_id, None);

        let first = dispatch_later(&store, "j1");
        assert!(first.run_id.is_some());
        assert_eq!(first.run_id, first.dispatched_at_nanos);

        let requeued = store.reset_to_pending("j1").unwrap();
        assert_eq!(requeued.run_id, first.run_id);

        let second = dispatch_later(&store, "j1");
        assert_eq!(second.run_id, first.run_id);
        assert_ne!(second.dispatched_at_nanos, first.dispatched_at_nanos);
    }

    #[test]
    fn run_id_of_an_older_record_is_its_dispatch_time_after_a_requeue() {
        let (_dir, store) = open_temp();
        store.submit("j1").unwrap();
        let first = dispatch_later(&store, "j1");
        store.jobs.write().unwrap().get_mut("j1").unwrap().run_id = None;

        store.reset_to_pending("j1").unwrap();

        assert_eq!(
            dispatch_later(&store, "j1").run_id,
            first.dispatched_at_nanos
        );
    }

    #[test]
    fn run_id_changes_on_rerun_and_retry() {
        let (_dir, store) = open_temp();

        store.submit("rerun").unwrap();
        let first = dispatch_later(&store, "rerun");
        store.cancel_job("rerun", "test").unwrap();
        assert_eq!(store.reset_for_rerun("rerun").unwrap().run_id, None);
        assert_ne!(dispatch_later(&store, "rerun").run_id, first.run_id);

        let policy = RetryPolicy {
            max_attempts: 3,
            ..Default::default()
        };
        submit_with_policy(&store, "retry", policy);
        let first = dispatch_later(&store, "retry");
        store
            .transition(
                "retry",
                JobStatus::Failed,
                TransitionOptions {
                    exit_code: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(store.retry_if_eligible("retry", 0.0));
        assert_eq!(store.get("retry").unwrap().run_id, None);
        assert_ne!(dispatch_later(&store, "retry").run_id, first.run_id);
    }

    #[test]
    fn run_id_survives_a_reopened_store() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("db");
        let sent = {
            let store = JobStore::open(&db_path).unwrap();
            store.submit("j1").unwrap();
            let sent = dispatch_later(&store, "j1").run_id;
            store.reset_to_pending("j1").unwrap();
            sent
        };
        assert!(sent.is_some());

        let store = JobStore::open(&db_path).unwrap();
        store.restore().unwrap();

        assert_eq!(store.get("j1").unwrap().run_id, sent);
    }

    // ── backend jobs: finished mark and completion ───────────────────

    /// Submits a job for backend "b" and takes it to `Running` with handle
    /// "h". Returns that attempt's dispatch mark.
    fn running_backend_job(store: &JobStore, id: &str, retry: Option<RetryPolicy>) -> Option<i64> {
        let mut record = JobRecord::new(id).with_spec(crate::record::JobSpec {
            backend: "b".to_string(),
            ..Default::default()
        });
        record.retry_policy = retry.map(Into::into);
        store.submit_record(record).unwrap();
        let at = store
            .transition(id, JobStatus::Dispatching, TransitionOptions::default())
            .unwrap()
            .dispatched_at_nanos;
        assert!(store.set_backend_handle(id, "h", at).unwrap());
        to(store, id, JobStatus::Running);
        at
    }

    #[test]
    fn mark_backend_finished_needs_a_running_job_with_that_handle() {
        let (_dir, store) = open_temp();
        let at = dispatching(&store, "early");
        assert!(store.set_backend_handle("early", "h", at).unwrap());
        running_backend_job(&store, "other", None);

        assert!(!store.mark_backend_finished("early", "h").unwrap());
        assert!(!store.mark_backend_finished("other", "other").unwrap());

        assert!(!store.get("early").unwrap().backend_finished);
        assert!(!store.get("other").unwrap().backend_finished);
    }

    #[test]
    fn backend_finished_is_persisted_and_marking_twice_succeeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");
        {
            let store = JobStore::open(&db_path).unwrap();
            running_backend_job(&store, "j", None);
            assert!(store.mark_backend_finished("j", "h").unwrap());
            // No other write after this: one would persist the flag too.
            assert!(store.mark_backend_finished("j", "h").unwrap());
        }

        let store = JobStore::open(&db_path).unwrap();
        store.restore().unwrap();
        assert!(store.get("j").unwrap().backend_finished);
    }

    #[test]
    fn complete_backend_job_records_outputs_and_completes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");
        {
            let store = JobStore::open(&db_path).unwrap();
            running_backend_job(&store, "j", None);
            assert!(store.mark_backend_finished("j", "h").unwrap());
            assert!(store.complete_backend_job("j", "h", outputs()).unwrap());
        }

        let store = JobStore::open(&db_path).unwrap();
        store.restore().unwrap();
        let got = store.get("j").unwrap();
        assert_eq!(got.status(), JobStatus::Completed);
        assert_eq!(got.exit_code, 0);
        assert!(got.backend_finished);
        assert_eq!(resolved_outputs_of(&store, "j"), outputs());
    }

    #[test]
    fn complete_backend_job_refuses_unmarked_other_handle_or_not_running() {
        let (_dir, store) = open_temp();
        running_backend_job(&store, "unmarked", None);
        running_backend_job(&store, "other", None);
        assert!(store.mark_backend_finished("other", "h").unwrap());
        running_backend_job(&store, "failed", None);
        assert!(store.mark_backend_finished("failed", "h").unwrap());
        to(&store, "failed", JobStatus::Failed);

        for (id, handle) in [("unmarked", "h"), ("other", "other"), ("failed", "h")] {
            assert!(
                !store.complete_backend_job(id, handle, outputs()).unwrap(),
                "{id}"
            );
            assert!(resolved_outputs_of(&store, id).is_empty(), "{id}");
        }
        assert_eq!(store.get("unmarked").unwrap().status(), JobStatus::Running);
        assert_eq!(store.get("other").unwrap().status(), JobStatus::Running);
    }

    #[test]
    fn rerun_clears_the_backend_finished_mark_and_outputs() {
        let (_dir, store) = open_temp();
        running_backend_job(&store, "j", None);
        assert!(store.mark_backend_finished("j", "h").unwrap());
        assert!(store.complete_backend_job("j", "h", outputs()).unwrap());

        store.reset_for_rerun("j").unwrap();

        assert!(!store.get("j").unwrap().backend_finished);
        assert!(resolved_outputs_of(&store, "j").is_empty());
    }

    #[test]
    fn retry_clears_the_backend_finished_mark_and_outputs() {
        let (_dir, store) = open_temp();
        let policy = RetryPolicy {
            max_attempts: 3,
            ..Default::default()
        };
        running_backend_job(&store, "j", Some(policy));
        assert!(store.mark_backend_finished("j", "h").unwrap());
        assert!(store.set_resolved_outputs("j", outputs()).unwrap());
        store
            .transition(
                "j",
                JobStatus::Failed,
                TransitionOptions {
                    exit_code: 1,
                    ..Default::default()
                },
            )
            .unwrap();

        assert!(store.retry_if_eligible("j", 0.0));

        assert!(!store.get("j").unwrap().backend_finished);
        assert!(resolved_outputs_of(&store, "j").is_empty());
    }

    #[test]
    fn requeue_clears_the_backend_finished_mark_and_outputs() {
        let (_dir, store) = open_temp();
        running_backend_job(&store, "j", None);
        assert!(store.mark_backend_finished("j", "h").unwrap());
        assert!(store.set_resolved_outputs("j", outputs()).unwrap());

        store.reset_to_pending("j").unwrap();

        assert!(!store.get("j").unwrap().backend_finished);
        assert!(resolved_outputs_of(&store, "j").is_empty());
    }

    // ── lost backend slot ────────────────────────────────────────────

    /// Submits a backend job, dispatches it and marks it `Lost`; returns
    /// the `dispatched_at_nanos` of that attempt.
    fn lose_backend_job(store: &JobStore, id: &str) -> Option<i64> {
        let mut record = JobRecord::new(id);
        record.spec = Some(crate::record::JobSpec {
            backend: "b".to_string(),
            ..Default::default()
        });
        store.submit_record(record).unwrap();
        let job = store
            .transition(id, JobStatus::Dispatching, TransitionOptions::default())
            .unwrap();
        store.mark_lost(id, "backend unreachable").unwrap();
        job.dispatched_at_nanos
    }

    #[test]
    fn news_of_another_attempt_does_not_release_a_lost_slot() {
        let (_dir, store) = open_temp();
        let dispatched_at = lose_backend_job(&store, "lost");
        let other = dispatched_at.map(|t| t - 1);

        assert!(!store.release_lost_slot("lost", other).unwrap());
        assert_eq!(store.lost_slot_holders().len(), 1);
        assert!(store.release_lost_slot("lost", dispatched_at).unwrap());
        assert!(store.lost_slot_holders().is_empty());
    }

    #[test]
    fn a_released_lost_slot_stays_released_after_a_reopen() {
        let (dir, store) = open_temp();
        let dispatched_at = lose_backend_job(&store, "lost");
        assert!(store.release_lost_slot("lost", dispatched_at).unwrap());
        drop(store);

        let store = JobStore::open(dir.path().join("db")).expect("reopen");
        store.restore().unwrap();
        assert!(store.get("lost").unwrap().backend_slot_released);
        assert!(store.lost_slot_holders().is_empty());
    }

    #[test]
    fn a_rerun_clears_the_released_lost_slot() {
        let (_dir, store) = open_temp();
        let dispatched_at = lose_backend_job(&store, "lost");
        assert!(store.release_lost_slot("lost", dispatched_at).unwrap());

        let got = store.reset_for_rerun("lost").unwrap();
        assert!(!got.backend_slot_released);
    }

    // ── running service ──────────────────────────────────────────────

    /// Submits a job and drives it to `ServeReady` on `node-1`.
    fn start_service(store: &JobStore, id: &str) -> JobRecord {
        store.submit(id).unwrap();
        store
            .transition(
                id,
                JobStatus::Dispatching,
                TransitionOptions {
                    node_id: Some("node-1".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .transition(id, JobStatus::Running, TransitionOptions::default())
            .unwrap();
        store
            .transition(id, JobStatus::ServeReady, TransitionOptions::default())
            .unwrap()
    }

    #[test]
    fn a_service_is_marked_ended_once_and_only_by_its_own_attempt() {
        let (_dir, store) = open_temp();
        let at = start_service(&store, "svc").dispatched_at_nanos;
        let listed = || {
            store
                .running_services()
                .into_iter()
                .map(|j| j.id)
                .collect::<Vec<_>>()
        };

        let other = at.map(|t| t - 1);
        assert!(!store.mark_service_ended("svc", "node-1", other).unwrap());
        assert!(!store.mark_service_ended("svc", "node-2", at).unwrap());
        assert_eq!(listed(), ["svc"]);

        assert!(store.mark_service_ended("svc", "node-1", at).unwrap());
        assert!(listed().is_empty());
        assert!(!store.mark_service_ended("svc", "node-1", at).unwrap());
    }

    #[test]
    fn a_running_service_is_not_reset_for_rerun() {
        let (_dir, store) = open_temp();
        start_service(&store, "svc");
        let before = store.get("svc").unwrap();

        let err = store.reset_for_rerun("svc").unwrap_err();
        assert!(matches!(err, JobStoreError::ServiceRunning(_)), "{err:?}");
        assert_eq!(store.get("svc").unwrap(), before);
    }

    #[test]
    fn backend_stage_dir_is_refused_after_dispatching() {
        let (_dir, store) = open_temp();
        let at = running_backend_job(&store, "j", None);

        let wrote = store
            .set_backend_stage_dir("j", StageDirRecord { dev: 1, ino: 2 }, at)
            .unwrap();

        assert!(!wrote);
        assert_eq!(store.get("j").unwrap().stage_dir, None);
    }

    #[test]
    fn command_and_args_survive_a_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");
        let args = vec!["-c".to_string(), "echo a b".to_string()];
        {
            let store = JobStore::open(&db_path).unwrap();
            let spec = crate::record::JobSpec {
                command: "/bin/sh".to_string(),
                args: args.clone(),
                ..Default::default()
            };
            store
                .submit_record(JobRecord::new("job-a").with_spec(spec))
                .unwrap();
        }

        let store = JobStore::open(&db_path).unwrap();
        store.restore().unwrap();
        let spec = store.get("job-a").unwrap().spec.expect("spec");
        assert_eq!(spec.command, "/bin/sh");
        assert_eq!(spec.args, args);
    }
}
