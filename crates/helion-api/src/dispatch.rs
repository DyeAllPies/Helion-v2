//! The dispatch *loop* (#77) — periodic polling of `JobStore` for pending
//! jobs, workflow-eligibility gating, node selection, the
//! pending→scheduled→dispatching transitions, and firing the gRPC
//! `Dispatch` RPC. Ported from `internal/cluster/dispatch.go`'s
//! `DispatchLoop`/`dispatchPending`.
//!
//! Compute-backend jobs (#60, #61): a backend registered with a cap
//! ([`BackendRegistry::register_with_cap`]) takes at most that many jobs in
//! flight (Scheduled, Dispatching or Running, counted from the job records);
//! at the cap its pending jobs stay pending with no unschedulable reason
//! while other backends and node jobs go on. Within equal priority, backend
//! jobs are submitted bigger request first; node jobs keep their order. A
//! pending job that already holds a backend handle is never submitted again.
//! A job marked Lost after reaching Dispatching also keeps its slot, until a
//! poll of its handle reports the run ended, the cancel of the orphan run
//! succeeds, the submit task ends without calling `submit`, or
//! [`LOST_SLOT_HOLD`](helion_scheduler::backend::LOST_SLOT_HOLD) has passed.
//!
//! A retried job stays pending, and out of every pass, until its
//! `retry_after_nanos`.
//!
//! Artifact-reference resolution (#231): `dispatch_pending` rewrites each
//! `from:` input of a pending job to the completed upstream's uri and sha256
//! (`ResolveJobInputs`, `UpdateResolvedInputs`) before the job is split into
//! the node path and the backend path. An unresolvable reference fails the
//! job and publishes `ml.resolve_failed`.
//!
//! Both artifact transfer events are published at the copy steps:
//! `artifact.downloaded` after a node accepts the job and after backend
//! stage-in, `artifact.uploaded` after a backend job's outputs are recorded.
//! After a restart, `adopt_in_flight` sends each in-flight job to its own node
//! again, once that node is registered, and publishes `artifact.downloaded` on
//! an Ok answer.
//!
//! Deferred, matching `helion-scheduler`'s lib.rs doc comment for why each
//! piece isn't ported here:
//! - **Live event-bus publishing for `job.unschedulable` + the
//!   `job.completed`/`job.failed` re-trigger** (#111): now wired — see
//!   [`DispatchLoop::with_event_bus`]. `tracing` spans remain alongside the
//!   publish calls, not as a substitute for them.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::backend_stage::{self, BackendStager, StageError};

use helion_events::{topics, Event, EventBus};
use helion_scheduler::backend::{BackendRegistry, BackendStatus, ComputeBackend};
use helion_scheduler::node_record::NodeRecord;
use helion_scheduler::recovery::{DispatchError, NodeDispatcher};
use helion_scheduler::scheduler::{Scheduler, SchedulerError};
use helion_scheduler::service_registry::ServiceRegistry;
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::{JobStore, TransitionOptions};
use helion_scheduler::usage::compute_node_usage;
use helion_scheduler::workflow_store::WorkflowStore;
use serde_json::json;

/// Mirrors `events.UnschedulableReason*` — kept local since
/// `helion-events`'s `topics` module owns the topic string
/// (`JOB_UNSCHEDULABLE`) but not these reason-value constants (they're
/// dispatch-loop-specific triage states, not topic names).
const REASON_NO_HEALTHY_NODE: &str = "no_healthy_node";
const REASON_NO_MATCHING_LABEL: &str = "no_matching_label";
const REASON_ALL_MATCHING_STALE: &str = "all_matching_unhealthy";
const REASON_BACKEND_UNAVAILABLE: &str = "backend_unavailable";

/// Periodically polls `jobs` for pending work, picks a node via
/// `scheduler`, and dispatches via `dispatcher`. Mirrors `dispatch.go`'s
/// `DispatchLoop`.
pub struct DispatchLoop {
    jobs: Arc<JobStore>,
    workflows: Option<Arc<WorkflowStore>>,
    scheduler: Arc<Scheduler>,
    dispatcher: Arc<dyn NodeDispatcher + Send + Sync>,
    interval: Duration,
    event_bus: Option<EventBus>,
    backends: Option<Arc<BackendRegistry>>,
    backend_poll_interval: Duration,
    /// Copies inputs in and uploads outputs for backend jobs; `None` until
    /// [`DispatchLoop::with_artifact_store`].
    stager: Option<Arc<BackendStager>>,
    /// Ids of jobs whose output upload is running, so a later poll tick does
    /// not start a second one.
    finalizing: Arc<std::sync::Mutex<HashSet<String>>>,
    /// Consecutive transient upload errors per job id and backend handle, so
    /// a later attempt never inherits an older attempt's count.
    upload_errors: Arc<std::sync::Mutex<HashMap<(String, String), PollErrors>>>,
    /// Wait between two passes of [`watch_node_job`]. A pass sends the job
    /// again only if its node has not accepted it, or has since gone
    /// unhealthy or registered again. While an unhealthy node keeps accepting
    /// the sends, they are spaced further apart than the passes, because each
    /// may start a finished job again.
    resend_delay: Duration,
    /// How long such a node must stay unreachable before the job is `Lost`.
    resend_give_up_after: Duration,
    /// Endpoints of service jobs; `None` until
    /// [`DispatchLoop::with_services`].
    services: Option<Arc<ServiceRegistry>>,
}

/// Every this many poll ticks the stage directories are swept.
const SWEEP_EVERY_TICKS: u64 = 60;

/// Removes a job id from the `finalizing` set when dropped, so an upload that
/// ends by any path (a panic included) frees its job for the next tick.
struct FinalizeGuard {
    set: Arc<std::sync::Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for FinalizeGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.set.lock() {
            set.remove(&self.id);
        }
    }
}

/// Counts one transient upload problem for `job` and fails it only once
/// `POLL_ERROR_GIVE_UP_COUNT` of them span `POLL_ERROR_GIVE_UP_AFTER`;
/// before that the next tick retries.
fn note_transient_upload_error(
    jobs: &JobStore,
    workflows: Option<&WorkflowStore>,
    upload_errors: &std::sync::Mutex<HashMap<(String, String), PollErrors>>,
    job: &helion_scheduler::record::JobRecord,
    msg: &str,
) {
    tracing::warn!(job_id = %job.id, err = %msg, "upload: transient error; the next tick retries");
    let key = (job.id.clone(), job.backend_handle.clone());
    let give_up = match upload_errors.lock() {
        Ok(mut map) => {
            let e = map.entry(key.clone()).or_insert_with(|| PollErrors {
                count: 0,
                first: std::time::Instant::now(),
                last_err: String::new(),
            });
            e.count += 1;
            e.last_err = msg.to_string();
            e.count >= POLL_ERROR_GIVE_UP_COUNT && e.first.elapsed() >= POLL_ERROR_GIVE_UP_AFTER
        }
        Err(_) => false,
    };
    if give_up {
        if let Ok(mut map) = upload_errors.lock() {
            map.remove(&key);
        }
        fail_upload(jobs, workflows, job, msg);
    }
}

/// Fails `job` after its outputs could not be uploaded, then runs the retry
/// and workflow tail. Only while the record is non-terminal and still holds
/// the same backend handle.
fn fail_upload(
    jobs: &JobStore,
    workflows: Option<&WorkflowStore>,
    job: &helion_scheduler::record::JobRecord,
    msg: &str,
) {
    let Ok(record) = jobs.get(&job.id) else {
        return;
    };
    if record.status().is_terminal() || record.backend_handle != job.backend_handle {
        return;
    }
    let opts = TransitionOptions {
        exit_code: 1,
        err_msg: Some(format!("outputs not uploaded: {msg}")),
        ..Default::default()
    };
    match jobs.transition(&job.id, JobStatus::Failed, opts) {
        Ok(_) => finish_job(jobs, workflows, &job.id, JobStatus::Failed),
        Err(err) => {
            tracing::debug!(job_id = %job.id, %err, "upload: failing the job did not apply");
        }
    }
}

/// How often the poll task reads every backend job's state.
const BACKEND_POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Longest a single backend `poll` or `cancel` call may take.
const BACKEND_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// A backend job is marked `Lost` only after this many consecutive poll errors...
const POLL_ERROR_GIVE_UP_COUNT: u32 = 10;
/// ...and only once this long has passed since the first of them.
const POLL_ERROR_GIVE_UP_AFTER: Duration = Duration::from_secs(600);
/// Wait between two passes of [`watch_node_job`], over a job whose `Dispatch`
/// call broke or was accepted, or one adopted after a restart. A pass need not
/// send the job.
const RESEND_DELAY: Duration = Duration::from_secs(10);
/// Longest hold-off between two sends an unhealthy node keeps accepting, in
/// send intervals.
const RESEND_BACKOFF_MAX_FACTOR: u32 = 60;

/// Consecutive poll errors for one job; any good poll drops the entry.
struct PollErrors {
    count: u32,
    first: std::time::Instant,
    last_err: String,
}

/// One backend `poll` on a blocking thread, bounded by
/// `BACKEND_CALL_TIMEOUT`.
async fn poll_with_timeout(
    backend: Arc<dyn ComputeBackend>,
    handle: String,
) -> Result<BackendStatus, String> {
    let polled = tokio::time::timeout(
        BACKEND_CALL_TIMEOUT,
        tokio::task::spawn_blocking(move || backend.poll(&handle)),
    )
    .await;
    match polled {
        Ok(Ok(r)) => r,
        Ok(Err(join_err)) => Err(format!("poll task failed: {join_err}")),
        Err(_) => Err(format!(
            "poll timed out after {}s",
            BACKEND_CALL_TIMEOUT.as_secs()
        )),
    }
}

/// Retry and workflow tail of a job that just reached terminal `target`.
/// Mirrors the end of `CoordinatorServer::report_result` (coordinator_server.rs):
/// a retry puts the job back to Pending and stops; otherwise the workflow is
/// told so dependants cascade and the workflow can finish.
fn finish_job(jobs: &JobStore, workflows: Option<&WorkflowStore>, id: &str, target: JobStatus) {
    if jobs.retry_if_eligible(id, rand::random()) {
        return;
    }
    if let Some(w) = workflows {
        w.on_job_completed(id, target, jobs);
    }
}

impl DispatchLoop {
    pub fn new(
        jobs: Arc<JobStore>,
        scheduler: Arc<Scheduler>,
        dispatcher: Arc<dyn NodeDispatcher + Send + Sync>,
        interval: Duration,
    ) -> Self {
        Self {
            jobs,
            workflows: None,
            scheduler,
            dispatcher,
            interval,
            event_bus: None,
            backends: None,
            backend_poll_interval: BACKEND_POLL_INTERVAL,
            stager: None,
            finalizing: Arc::new(std::sync::Mutex::new(HashSet::new())),
            upload_errors: Arc::new(std::sync::Mutex::new(HashMap::new())),
            resend_delay: RESEND_DELAY,
            resend_give_up_after: POLL_ERROR_GIVE_UP_AFTER,
            services: None,
        }
    }

    /// Attaches the service registry, so each pass removes the endpoints of
    /// services that have ended.
    pub fn with_services(mut self, services: Arc<ServiceRegistry>) -> Self {
        self.services = Some(services);
        self
    }

    /// Sets how often a watched job is checked, and sent again if its node's
    /// state calls for it (default 10 s), and how long its node must stay unreachable before the
    /// job is given up on (default 10 min): marked `Lost`, or put back to
    /// pending if it was adopted after a restart. The interval is also the
    /// first hold-off between sends an unhealthy node accepts, and sets the
    /// longest one (`RESEND_BACKOFF_MAX_FACTOR` intervals).
    pub fn with_resend_timing(mut self, delay: Duration, give_up_after: Duration) -> Self {
        self.resend_delay = delay;
        self.resend_give_up_after = give_up_after;
        self
    }

    /// Attaches the artifact store the stager copies inputs from and uploads
    /// outputs to. Without it a backend job with inputs or outputs fails.
    pub fn with_artifact_store(mut self, store: Arc<dyn helion_artifacts::Store>) -> Self {
        self.stager = Some(Arc::new(BackendStager::new(store)));
        self
    }

    /// Sets how often the backend poll task runs (default 10 s).
    pub fn with_backend_poll_interval(mut self, d: Duration) -> Self {
        self.backend_poll_interval = d;
        self
    }

    /// Attaches the compute-backend registry (#61). A job whose spec names a
    /// backend is routed to it and never to a node; without a registry (or
    /// with the name missing from it) the job stays pending.
    pub fn with_backends(mut self, b: Arc<BackendRegistry>) -> Self {
        self.backends = Some(b);
        self
    }

    /// Attaches a `WorkflowStore`, enabling dependency-aware dispatch for
    /// workflow jobs. Mirrors `SetWorkflowStore`.
    pub fn with_workflows(mut self, workflows: Arc<WorkflowStore>) -> Self {
        self.workflows = Some(workflows);
        self
    }

    /// Attaches an `EventBus`, enabling `job.unschedulable` publishing and
    /// the event-driven re-trigger (immediate `dispatch_pending` pass on
    /// `job.completed`/`job.failed`, mirroring Go's `runEventTrigger`).
    /// Mirrors `SetEventBus`.
    pub fn with_event_bus(mut self, bus: EventBus) -> Self {
        self.event_bus = Some(bus);
        self
    }

    fn publish_unschedulable(
        &self,
        job_id: &str,
        selector: &std::collections::HashMap<String, String>,
        reason: &str,
    ) {
        if let Some(bus) = &self.event_bus {
            publish_unschedulable_event(bus, job_id, selector, reason);
        }
    }

    /// Runs until `shutdown` is set to `true`. Mirrors `Run`: dispatches
    /// immediately on start, then on every tick, plus an event-driven
    /// extra pass on `job.completed`/`job.failed` when an `EventBus` is
    /// attached (mirrors `Run` spawning `runEventTrigger`). Before all of
    /// that, jobs left in flight by a restart are adopted.
    pub async fn run(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        self.adopt_in_flight();

        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        if let Some(bus) = self.event_bus.clone() {
            let this = Arc::clone(&self);
            let mut trigger_shutdown = shutdown.clone();
            tokio::spawn(async move {
                this.run_event_trigger(bus, &mut trigger_shutdown).await;
            });
        }

        self.dispatch_pending().await;
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
                _ = ticker.tick() => {
                    self.dispatch_pending().await;
                }
            }
        }
    }

    /// Asks each node job that may be on a node about it again, on its own
    /// task so no node holds up the loop. The node is the job's own, healthy
    /// or not, since another node could run the job twice. A node whose record
    /// is still stored is restored, unhealthy until its next heartbeat, and is
    /// asked at its stored address at once. A node whose record is gone but
    /// whose id is enrolled is waited for, until it registers again. Only the
    /// job of a node that cannot return (forgotten or revoked) goes back to
    /// pending without a send, at startup or on the next pass after the node is
    /// removed. After the node accepts, the job is still watched, as
    /// [`watch_node_job`] says.
    fn adopt_in_flight(&self) {
        for job in self.jobs.non_terminal() {
            if job.spec.as_ref().is_some_and(|s| !s.backend.is_empty())
                || !matches!(job.status(), JobStatus::Dispatching | JobStatus::Running)
            {
                continue;
            }
            let Some(node_id) = job.node_id.clone() else {
                continue;
            };
            if !self.scheduler.node_may_return(&node_id) {
                tracing::warn!(job_id = %job.id, node_id, "dispatch: the job's node cannot return, requeueing");
                if let Err(err) = self.jobs.reset_to_pending(&job.id) {
                    tracing::warn!(job_id = %job.id, %err, "dispatch: requeueing the job failed");
                }
                continue;
            }
            tokio::spawn(watch_node_job(
                Arc::clone(&self.jobs),
                Arc::clone(&self.dispatcher),
                self.event_bus.clone(),
                self.workflows.clone(),
                node_id,
                Arc::clone(&self.scheduler),
                job,
                None,
                Duration::ZERO,
                self.resend_delay,
                self.resend_give_up_after,
                OnUnreachable::Requeue,
            ));
        }
    }

    /// Subscribes to `job.completed`/`job.failed` and runs an extra
    /// `dispatch_pending` pass on each, so a downstream workflow job
    /// becomes eligible within the bus's delivery latency rather than the
    /// ticker's `interval`. Mirrors `runEventTrigger`: purely an
    /// optimisation, since the ticker in `run` still re-evaluates
    /// everything — a dropped/delayed event only costs latency.
    async fn run_event_trigger(
        self: Arc<Self>,
        bus: EventBus,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) {
        let mut sub = bus.subscribe([topics::JOB_COMPLETED, topics::JOB_FAILED]);
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
                event = sub.recv() => {
                    match event {
                        Some(_) => self.dispatch_pending().await,
                        None => return,
                    }
                }
            }
        }
    }

    /// Job IDs from running workflows whose dependencies are satisfied.
    /// `None` when no `WorkflowStore` is attached, meaning "no workflow
    /// gating" (every job is standalone-eligible). Mirrors
    /// `buildEligibleSet`.
    fn build_eligible_set(&self) -> Option<HashSet<String>> {
        let workflows = self.workflows.as_ref()?;
        let mut eligible = HashSet::new();
        for workflow_id in workflows.running_workflow_ids() {
            eligible.extend(workflows.eligible_jobs(&workflow_id, &self.jobs));
        }
        Some(eligible)
    }

    /// Routes a job that names compute backend `name` (#61) to that backend
    /// instead of a node. A missing registry or name leaves the job pending
    /// with reason `backend_unavailable`; it is never sent to a node.
    ///
    /// The handle `submit` returns is stored on the job
    /// ([`JobStore::set_backend_handle`]); from then on the poll task
    /// ([`DispatchLoop::run_backend_poll`]) owns the job. A failed submit
    /// fails the job and runs the retry and workflow tail.
    ///
    /// Returns `true` once the job has reached Dispatching (a slot is taken,
    /// whether or not `submit` later fails), `false` on the unavailable path,
    /// when the job already holds a handle, and when either transition fails.
    fn route_to_backend(&self, job: &helion_scheduler::record::JobRecord, name: &str) -> bool {
        let backend = self.backends.as_ref().and_then(|r| r.get(name));
        let Some(backend) = backend else {
            tracing::warn!(job_id = %job.id, backend = name, "dispatch: backend unavailable, job stays pending");
            if job.unschedulable_reason.as_deref() != Some(REASON_BACKEND_UNAVAILABLE) {
                if let Err(err) = self
                    .jobs
                    .set_unschedulable_reason(&job.id, Some(REASON_BACKEND_UNAVAILABLE))
                {
                    tracing::warn!(job_id = %job.id, %err, "dispatch: persist unschedulable reason failed");
                }
            }
            return false;
        };

        // A Pending job holding a handle should not exist. Submitting it again
        // would start a second run; the poll task already polls any
        // non-terminal job with a handle, so the existing run is not lost.
        if !job.backend_handle.is_empty() {
            tracing::error!(job_id = %job.id, handle = %job.backend_handle, backend = name, "dispatch: pending job already holds a backend handle, not submitting again");
            return false;
        }

        if job.unschedulable_reason.is_some() {
            if let Err(err) = self.jobs.set_unschedulable_reason(&job.id, None) {
                tracing::warn!(job_id = %job.id, %err, "dispatch: clear unschedulable reason failed");
            }
        }

        let opts = TransitionOptions::default();
        if let Err(err) = self
            .jobs
            .transition(&job.id, JobStatus::Scheduled, opts.clone())
        {
            tracing::warn!(job_id = %job.id, %err, "dispatch: schedule transition failed");
            return false;
        }
        let dispatching = match self.jobs.transition(&job.id, JobStatus::Dispatching, opts) {
            Ok(record) => record,
            Err(err) => {
                tracing::warn!(job_id = %job.id, %err, "dispatch: dispatching transition failed");
                return false;
            }
        };
        // This attempt's mark: a re-run puts `attempt` back to 0, but not this.
        let dispatched_at = dispatching.dispatched_at_nanos;

        let jobs = Arc::clone(&self.jobs);
        let workflows = self.workflows.clone();
        // The Dispatching record carries `dispatched_at_nanos`, which
        // `attempt_key` reads; the Pending record taken before it does not.
        let job = dispatching;
        let name = name.to_string();
        // Copying runs on this job's own blocking thread, never on the
        // dispatch task, so `block_on` here is not on a runtime worker.
        let rt = tokio::runtime::Handle::current();
        let stager = self.stager.clone();
        let dirs = backend.stage_dirs();
        let event_bus = self.event_bus.clone();
        tokio::task::spawn_blocking(move || {
            let has_bindings = job
                .spec
                .as_ref()
                .is_some_and(|s| !s.inputs.is_empty() || !s.outputs.is_empty());
            let mut submit_called = false;
            let staged = if has_bindings {
                match (&stager, &dirs) {
                    (Some(st), Some(d)) => rt.block_on(st.stage_in(d, &job)),
                    _ => Err("the backend does not stage inputs or outputs".to_string()),
                }
            } else {
                Ok(job.clone())
            };
            let failure = match staged {
                Err(e) => {
                    tracing::warn!(job_id = %job.id, backend = %name, err = %e, "dispatch: stage-in failed");
                    Some(format!("backend {name} stage-in failed: {e}"))
                }
                Ok(submit_job) => {
                    // The inputs are copied, whatever `submit` then does.
                    if let Some(bus) = &event_bus {
                        publish_input_downloads(bus, &submit_job);
                    }
                    // Recorded before `submit`, so no run exists whose job
                    // directory a restarted coordinator cannot identify.
                    let recorded = match &submit_job.stage_dir {
                        Some(dir) => {
                            match jobs.set_backend_stage_dir(&job.id, dir.clone(), dispatched_at) {
                                Ok(true) => Ok(()),
                                Ok(false) => Err("stage directory not recorded: \
                                                  the job left Dispatching"
                                    .to_string()),
                                Err(e) => Err(format!("stage directory not recorded: {e}")),
                            }
                        }
                        None => Ok(()),
                    };
                    let submitted = recorded.and_then(|()| {
                        submit_called = true;
                        match backend.submit(&submit_job) {
                            Ok(handle) if handle.is_empty() => {
                                Err("backend returned an empty handle".to_string())
                            }
                            other => other,
                        }
                    });
                    let failure = match submitted {
                        Ok(handle) => {
                            match jobs.set_backend_handle(&job.id, &handle, dispatched_at) {
                                Ok(true) => {
                                    tracing::info!(job_id = %job.id, backend = %name, handle, "job submitted to backend");
                                    None
                                }
                                Ok(false) => {
                                    // Cancelled or lost while `submit` ran, or cancelled and
                                    // re-run into a newer attempt: nobody owns this run.
                                    tracing::warn!(job_id = %job.id, backend = %name, handle, "job left Dispatching while submitting; cancelling the orphan run");
                                    if let Err(e) = backend.cancel(&handle) {
                                        tracing::error!(job_id = %job.id, backend = %name, handle, err = %e, "cancel of orphan backend run failed; the run may still be live");
                                    } else if let Err(err) =
                                        jobs.release_lost_slot(&job.id, dispatched_at)
                                    {
                                        tracing::warn!(job_id = %job.id, backend = %name, %err, "releasing the lost job's slot failed");
                                    }
                                    None
                                }
                                Err(e) => {
                                    if let Err(ce) = backend.cancel(&handle) {
                                        tracing::error!(job_id = %job.id, backend = %name, handle, err = %ce, "cancel of unrecorded backend run failed; the run may still be live");
                                    }
                                    Some(format!("backend {name} handle not recorded: {e}"))
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(job_id = %job.id, backend = %name, err = %e, "dispatch: backend submit failed");
                            Some(format!("backend {name} submit failed: {e}"))
                        }
                    };
                    if failure.is_some() && has_bindings {
                        if let Some(d) = &dirs {
                            backend_stage::remove_job_dir(d, &submit_job);
                        }
                    }
                    failure
                }
            };
            if let Some(msg) = failure {
                match jobs.fail_backend_submit(&job.id, dispatched_at, msg) {
                    Ok(true) => finish_job(&jobs, workflows.as_deref(), &job.id, JobStatus::Failed),
                    Ok(false) => {
                        tracing::debug!(job_id = %job.id, backend = %name, "submit failure is from an older attempt; job left as is");
                    }
                    Err(err) => {
                        tracing::debug!(job_id = %job.id, backend = %name, %err, "failing the job after a submit failure did not apply");
                    }
                }
            }
            // No run exists (cancelled during stage-in, say), so nothing else
            // would free a Lost job's slot before the hold ends.
            if !submit_called {
                if let Err(err) = jobs.release_lost_slot(&job.id, dispatched_at) {
                    tracing::warn!(job_id = %job.id, backend = %name, %err, "releasing the lost job's slot failed");
                }
            }
        });
        true
    }

    /// Runs until `shutdown` is set to `true`: one task, so poll passes never
    /// overlap (#61). Each tick polls every backend job that holds a handle.
    pub async fn run_backend_poll(
        self: Arc<Self>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut ticker = tokio::time::interval(self.backend_poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut errors: HashMap<String, PollErrors> = HashMap::new();
        let mut ticks: u64 = 0;

        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
                _ = ticker.tick() => {
                    self.poll_backends(&mut errors).await;
                    ticks += 1;
                    if ticks.is_multiple_of(SWEEP_EVERY_TICKS) {
                        self.sweep_stage_dirs();
                    }
                }
            }
        }
    }

    /// One poll pass over the non-terminal jobs that name a backend and hold
    /// a handle. A poll error is not a job failure: only
    /// `POLL_ERROR_GIVE_UP_COUNT` consecutive errors spanning at least
    /// `POLL_ERROR_GIVE_UP_AFTER` mark the job `Lost`.
    async fn poll_backends(&self, errors: &mut HashMap<String, PollErrors>) {
        let jobs = self.jobs.non_terminal();
        let mut seen: HashSet<String> = HashSet::new();

        for job in &jobs {
            let name = match job.spec.as_ref().map(|s| s.backend.as_str()) {
                Some(n) if !n.is_empty() => n,
                _ => continue,
            };
            if job.backend_handle.is_empty() {
                continue;
            }
            seen.insert(job.id.clone());

            let Some(backend) = self.backends.as_ref().and_then(|r| r.get(name)) else {
                tracing::warn!(job_id = %job.id, backend = name, "poll: backend not registered, job left as is");
                continue;
            };

            // Restart path: the backend already reported Succeeded, and may
            // have purged the run, so go straight to the upload.
            if job.backend_finished {
                self.start_finalize(job.clone());
                continue;
            }

            let handle = job.backend_handle.clone();
            match poll_with_timeout(backend, handle.clone()).await {
                Ok(status) => {
                    errors.remove(&job.id);
                    self.apply_backend_status(&job.id, &handle, status);
                }
                Err(e) => {
                    tracing::warn!(job_id = %job.id, backend = name, handle, err = %e, "poll: backend poll failed");
                    let entry = errors.entry(job.id.clone()).or_insert_with(|| PollErrors {
                        count: 0,
                        first: std::time::Instant::now(),
                        last_err: String::new(),
                    });
                    entry.count += 1;
                    entry.last_err = e;
                    if entry.count >= POLL_ERROR_GIVE_UP_COUNT
                        && entry.first.elapsed() >= POLL_ERROR_GIVE_UP_AFTER
                    {
                        let reason = format!(
                            "backend {name} unreachable: {}; handle {handle}; the run may still exist on the backend",
                            entry.last_err
                        );
                        if self.jobs.mark_lost(&job.id, &reason).is_ok() {
                            if let Some(w) = &self.workflows {
                                w.on_job_completed(&job.id, JobStatus::Lost, &self.jobs);
                            }
                            errors.remove(&job.id);
                        }
                    }
                }
            }
        }

        errors.retain(|id, _| seen.contains(id));
        if let Ok(mut map) = self.upload_errors.lock() {
            let live: HashSet<(String, String)> = jobs
                .iter()
                .map(|j| (j.id.clone(), j.backend_handle.clone()))
                .collect();
            map.retain(|k, _| live.contains(k));
        }

        self.poll_lost_slots().await;
    }

    /// Polls the `Lost` jobs that still hold a slot of a capped backend, and
    /// frees the slot of each run that has ended. The job stays `Lost`: no
    /// status change and no output upload. A poll error keeps the slot.
    async fn poll_lost_slots(&self) {
        let Some(registry) = self.backends.as_ref() else {
            return;
        };
        for job in self.jobs.lost_slot_holders() {
            let Some(name) = job.spec.as_ref().map(|s| s.backend.as_str()) else {
                continue;
            };
            if job.backend_handle.is_empty() || registry.max_in_flight(name).is_none() {
                continue;
            }
            let Some(backend) = registry.get(name) else {
                continue;
            };
            match poll_with_timeout(backend, job.backend_handle.clone()).await {
                Ok(
                    BackendStatus::Succeeded | BackendStatus::Failed(_) | BackendStatus::Cancelled,
                ) => {
                    if let Err(err) = self
                        .jobs
                        .release_lost_slot(&job.id, job.dispatched_at_nanos)
                    {
                        tracing::warn!(job_id = %job.id, backend = name, %err, "poll: releasing the lost job's slot failed");
                    }
                }
                Ok(BackendStatus::Pending | BackendStatus::Running) => {}
                Err(e) => {
                    tracing::debug!(job_id = %job.id, backend = name, err = %e, "poll: lost job poll failed, slot kept");
                }
            }
        }
    }

    /// Applies one polled `status` to job `id`, but only while the record
    /// still holds `handle` (a later attempt has a different or empty
    /// handle). Mirrors the node path: terminal status, then retry, then the
    /// workflow tail, and only when the transition itself succeeded.
    fn apply_backend_status(&self, id: &str, handle: &str, status: BackendStatus) {
        let Ok(record) = self.jobs.get(id) else {
            return;
        };
        if record.status().is_terminal() || record.backend_handle != handle {
            return;
        }

        if matches!(status, BackendStatus::Succeeded)
            && record.spec.as_ref().is_some_and(|s| !s.outputs.is_empty())
        {
            self.begin_output_upload(&record, handle);
            return;
        }

        let (target, opts) = match status {
            BackendStatus::Pending => return,
            BackendStatus::Running => {
                if record.status() == JobStatus::Dispatching {
                    if let Err(err) =
                        self.jobs
                            .transition(id, JobStatus::Running, TransitionOptions::default())
                    {
                        tracing::debug!(job_id = id, %err, "poll: running transition refused");
                    }
                }
                return;
            }
            BackendStatus::Succeeded => (
                JobStatus::Completed,
                TransitionOptions {
                    exit_code: 0,
                    ..Default::default()
                },
            ),
            BackendStatus::Failed(msg) => (
                JobStatus::Failed,
                TransitionOptions {
                    exit_code: 1,
                    err_msg: Some(msg),
                    ..Default::default()
                },
            ),
            BackendStatus::Cancelled => (
                JobStatus::Cancelled,
                TransitionOptions {
                    err_msg: Some("cancelled by the backend".to_string()),
                    ..Default::default()
                },
            ),
        };

        if record.status() == JobStatus::Dispatching {
            if let Err(err) =
                self.jobs
                    .transition(id, JobStatus::Running, TransitionOptions::default())
            {
                tracing::debug!(job_id = id, %err, "poll: running transition refused");
                return;
            }
        }
        match self.jobs.transition(id, target, opts) {
            Ok(_) => finish_job(&self.jobs, self.workflows.as_deref(), id, target),
            Err(err) => {
                tracing::debug!(job_id = id, %err, "poll: terminal transition refused (cancel or lost won)");
            }
        }
    }

    /// A backend reported Succeeded for a job with outputs: the job stays
    /// Running, is marked finished, and its outputs are uploaded before it
    /// can be Completed. Without a stager or staging directory the job waits
    /// the same give-up window as one finished before the restart.
    fn begin_output_upload(&self, record: &helion_scheduler::record::JobRecord, handle: &str) {
        let id = record.id.as_str();
        if record.status() == JobStatus::Dispatching {
            if let Err(err) =
                self.jobs
                    .transition(id, JobStatus::Running, TransitionOptions::default())
            {
                tracing::debug!(job_id = id, %err, "poll: running transition refused");
                return;
            }
        }
        match self.jobs.mark_backend_finished(id, handle) {
            Ok(true) => match self.jobs.get(id) {
                Ok(fresh) => self.start_finalize(fresh),
                Err(err) => {
                    tracing::warn!(job_id = id, %err, "poll: re-read after finish mark failed")
                }
            },
            Ok(false) => tracing::debug!(
                job_id = id,
                "poll: finish mark not applied; the next tick retries"
            ),
            Err(err) => {
                tracing::warn!(job_id = id, %err, "poll: finish mark failed; the next tick retries")
            }
        }
    }

    /// Starts the output upload of a finished backend job on a blocking
    /// thread of its own, so no other job's poll waits on it. One upload per
    /// job runs at a time.
    fn start_finalize(&self, job: helion_scheduler::record::JobRecord) {
        let name = job
            .spec
            .as_ref()
            .map(|s| s.backend.clone())
            .unwrap_or_default();
        let dirs = self
            .backends
            .as_ref()
            .and_then(|r| r.get(&name))
            .and_then(|b| b.stage_dirs());
        let (Some(stager), Some(dirs)) = (self.stager.clone(), dirs) else {
            // A restart without the stage directory (or the store) must not
            // leave a finished job Running for good: count it like a
            // transient error, so the job fails after the give-up window.
            note_transient_upload_error(
                &self.jobs,
                self.workflows.as_deref(),
                &self.upload_errors,
                &job,
                "outputs cannot be uploaded: the backend does not stage",
            );
            return;
        };
        match self.finalizing.lock() {
            Ok(mut set) => {
                if !set.insert(job.id.clone()) {
                    return;
                }
            }
            Err(_) => return,
        }
        let guard = FinalizeGuard {
            set: Arc::clone(&self.finalizing),
            id: job.id.clone(),
        };
        let jobs = Arc::clone(&self.jobs);
        let workflows = self.workflows.clone();
        let upload_errors = Arc::clone(&self.upload_errors);
        let event_bus = self.event_bus.clone();
        let rt = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            // A share that is not mounted for a moment makes every output look
            // missing; that must not fail a good job.
            let result = if !dirs
                .coordinator
                .join(backend_stage::job_dir_name(&job))
                .is_dir()
            {
                Err(StageError::Transient(
                    "the job's stage directory is not visible".to_string(),
                ))
            } else {
                rt.block_on(stager.upload_outputs(&dirs, &job))
            };
            match result {
                Ok(outputs) => {
                    let uploaded: Vec<(String, i64)> =
                        outputs.iter().map(|o| (o.uri.clone(), o.size)).collect();
                    match jobs.complete_backend_job(&job.id, &job.backend_handle, outputs) {
                        Ok(true) => {
                            backend_stage::remove_job_dir(&dirs, &job);
                            if let Ok(mut m) = upload_errors.lock() {
                                m.remove(&(job.id.clone(), job.backend_handle.clone()));
                            }
                            if let Some(bus) = &event_bus {
                                for (uri, size) in &uploaded {
                                    bus.publish(artifact_transfer_event(
                                        topics::ARTIFACT_UPLOADED,
                                        &job.id,
                                        uri,
                                        *size,
                                    ));
                                }
                            }
                            finish_job(&jobs, workflows.as_deref(), &job.id, JobStatus::Completed);
                        }
                        Ok(false) => {
                            if let Ok(mut m) = upload_errors.lock() {
                                m.remove(&(job.id.clone(), job.backend_handle.clone()));
                            }
                            tracing::debug!(job_id = %job.id, "upload: job no longer awaiting completion; uploaded objects stay in the store");
                        }
                        Err(err) => {
                            tracing::warn!(job_id = %job.id, %err, "upload: completing the job failed; the next tick retries");
                        }
                    }
                }
                Err(StageError::Permanent(m)) => {
                    tracing::warn!(job_id = %job.id, err = %m, "upload: permanent error");
                    if let Ok(mut map) = upload_errors.lock() {
                        map.remove(&(job.id.clone(), job.backend_handle.clone()));
                    }
                    fail_upload(&jobs, workflows.as_deref(), &job, &m);
                }
                Err(StageError::Transient(m)) => {
                    note_transient_upload_error(
                        &jobs,
                        workflows.as_deref(),
                        &upload_errors,
                        &job,
                        &m,
                    );
                }
            }
        });
    }

    /// Removes stage directories no live job owns, on a blocking thread per
    /// backend. The age floor protects one made after the `live` snapshot.
    fn sweep_stage_dirs(&self) {
        let Some(registry) = self.backends.as_ref() else {
            return;
        };
        let live: HashSet<String> = self
            .jobs
            .non_terminal()
            .iter()
            .filter(|j| j.spec.as_ref().is_some_and(|s| !s.backend.is_empty()))
            .map(backend_stage::job_dir_name)
            .collect();
        for name in registry.names() {
            let Some(dirs) = registry.get(&name).and_then(|b| b.stage_dirs()) else {
                continue;
            };
            let live = live.clone();
            tokio::task::spawn_blocking(move || {
                backend_stage::sweep(&dirs, &live, backend_stage::SWEEP_MIN_AGE);
            });
        }
    }

    /// Takes a running service whose node cannot return (forgotten or
    /// revoked) to have ended, as its batch jobs are given up, though it may
    /// still run there. Then removes the endpoints of jobs that have ended or
    /// are no longer on the endpoint's node.
    fn settle_services(&self) {
        for job in self.jobs.running_services() {
            let Some(node_id) = job.node_id.as_deref() else {
                continue;
            };
            if self.scheduler.node_may_return(node_id) {
                continue;
            }
            if let Err(err) =
                self.jobs
                    .mark_service_ended(&job.id, node_id, job.dispatched_at_nanos)
            {
                tracing::warn!(job_id = %job.id, node_id, %err, "dispatch: marking the service ended failed");
            }
        }

        let Some(services) = &self.services else {
            return;
        };
        for ep in services.snapshot() {
            let gone = self.jobs.get(&ep.job_id).is_ok_and(|job| {
                job.process_ended() || job.node_id.as_deref() != Some(ep.node_id.as_str())
            });
            if gone {
                services.delete(&ep.job_id);
            }
        }
    }

    /// One dispatch pass. Mirrors `dispatchPending` (minus the artifact
    /// resolution and event-publishing steps — see module doc comment).
    async fn dispatch_pending(&self) {
        self.settle_services();
        let non_terminal = self.jobs.non_terminal();
        // Running services are read after the snapshot above: a job becoming
        // one in between is counted twice for one pass, never zero times.
        let mut holding = non_terminal.clone();
        holding.extend(self.jobs.running_services());
        self.scheduler.set_node_usage(compute_node_usage(&holding));
        let mut in_flight = helion_scheduler::backend::count_in_flight(&non_terminal);
        // Lost jobs that still hold a slot, read after the snapshot above: a
        // job going Lost in between is counted twice for one pass, never zero
        // times.
        let lost = self.jobs.lost_slot_holders();
        for (name, count) in helion_scheduler::backend::count_in_flight(&lost) {
            *in_flight.entry(name).or_insert(0) += count;
        }

        let eligible = self.build_eligible_set();

        // Backend jobs are re-ordered among their own slots (bigger request
        // first within equal priority); node jobs and their slots stay put.
        let mut pending = self.jobs.pending_by_priority();
        // A retried job waits out its delay; a later tick picks it up.
        let now = std::time::SystemTime::now();
        pending.retain(|job| job.retry_due(now));
        let is_backend = |j: &helion_scheduler::record::JobRecord| {
            j.spec.as_ref().is_some_and(|s| !s.backend.is_empty())
        };
        let mut backend_jobs: Vec<_> = pending.iter().filter(|j| is_backend(j)).cloned().collect();
        backend_jobs.sort_by(helion_scheduler::backend::pending_order);
        let mut sorted = backend_jobs.into_iter();
        for slot in pending.iter_mut().filter(|j| is_backend(j)) {
            if let Some(next) = sorted.next() {
                *slot = next;
            }
        }

        for mut job in pending {
            let spec = job.spec.as_ref();
            let workflow_id = spec.and_then(|s| s.workflow_id.as_deref());
            if let Some(workflow_id) = workflow_id {
                if !workflow_id.is_empty() {
                    let is_eligible = eligible
                        .as_ref()
                        .map(|e| e.contains(&job.id))
                        .unwrap_or(false);
                    if !is_eligible {
                        continue;
                    }
                }
            }

            // Resolve `from` references before the node/backend split so both
            // paths see a real uri and sha256 (#231).
            if !self.resolve_inputs_for_dispatch(&mut job) {
                continue;
            }
            let spec = job.spec.as_ref();

            if let Some(name) = spec.map(|s| s.backend.as_str()).filter(|b| !b.is_empty()) {
                let cap = self.backends.as_ref().and_then(|r| r.max_in_flight(name));
                if let Some(cap) = cap {
                    if in_flight.get(name).copied().unwrap_or(0) >= cap {
                        tracing::debug!(job_id = %job.id, backend = name, cap, "dispatch: backend at its in-flight cap, job stays pending");
                        continue;
                    }
                }
                if self.route_to_backend(&job, name) {
                    *in_flight.entry(name.to_string()).or_insert(0) += 1;
                }
                continue;
            }

            let empty_selector = std::collections::HashMap::new();
            let selector = spec.map(|s| &s.node_selector).unwrap_or(&empty_selector);
            let gpus = spec
                .and_then(|s| s.resources.as_ref())
                .map(|r| r.gpus)
                .unwrap_or(0);

            let node = match self.scheduler.pick_for_job(selector, gpus) {
                Ok(node) => node,
                Err(SchedulerError::NoNodeMatchesSelector) => {
                    let reason =
                        classify_unschedulable(&self.scheduler.snapshot_all_nodes(), selector);
                    tracing::info!(job_id = %job.id, reason, "dispatch: job unschedulable");
                    if job.unschedulable_reason.as_deref() != Some(reason) {
                        if let Err(err) = self.jobs.set_unschedulable_reason(&job.id, Some(reason))
                        {
                            tracing::warn!(job_id = %job.id, %err, "dispatch: persist unschedulable reason failed");
                        }
                        self.publish_unschedulable(&job.id, selector, reason);
                    }
                    continue;
                }
                Err(SchedulerError::NoHealthyNodes) => {
                    tracing::debug!(job_id = %job.id, "dispatch: no healthy nodes, will retry");
                    if job.unschedulable_reason.as_deref() != Some(REASON_NO_HEALTHY_NODE) {
                        if let Err(err) = self
                            .jobs
                            .set_unschedulable_reason(&job.id, Some(REASON_NO_HEALTHY_NODE))
                        {
                            tracing::warn!(job_id = %job.id, %err, "dispatch: persist unschedulable reason failed");
                        }
                        self.publish_unschedulable(&job.id, selector, REASON_NO_HEALTHY_NODE);
                    }
                    return;
                }
            };

            if job.unschedulable_reason.is_some() {
                if let Err(err) = self.jobs.set_unschedulable_reason(&job.id, None) {
                    tracing::warn!(job_id = %job.id, %err, "dispatch: clear unschedulable reason failed");
                }
            }

            let opts = TransitionOptions {
                node_id: Some(node.node_id.clone()),
                ..Default::default()
            };
            if let Err(err) = self
                .jobs
                .transition(&job.id, JobStatus::Scheduled, opts.clone())
            {
                tracing::warn!(job_id = %job.id, %err, "dispatch: schedule transition failed");
                continue;
            }
            // The returned record carries this attempt's `dispatched_at_nanos`,
            // which the pre-transition snapshot does not.
            let job = match self.jobs.transition(&job.id, JobStatus::Dispatching, opts) {
                Ok(record) => record,
                Err(err) => {
                    tracing::warn!(job_id = %job.id, %err, "dispatch: dispatching transition failed");
                    continue;
                }
            };

            // Fire the RPC on its own task so the tick can move on to the
            // next eligible job immediately — mirrors the Go original
            // spawning a goroutine per dispatch (feature 42) rather than
            // serialising sibling jobs behind one subprocess runtime.
            // `dispatch_to_node` is sync (blocks a Tokio handle — see
            // `GrpcNodeDispatcher`'s doc comment), so it runs on the
            // blocking pool instead of the async worker threads.
            let jobs = Arc::clone(&self.jobs);
            let dispatcher = Arc::clone(&self.dispatcher);
            let job_id = job.id.clone();
            let node_id = node.node_id.clone();
            let node_addr = node.address.clone();
            let event_bus = self.event_bus.clone();
            let workflows = self.workflows.clone();
            let delay = self.resend_delay;
            let give_up_after = self.resend_give_up_after;
            let scheduler = Arc::clone(&self.scheduler);
            // Read before the send, so a registration made while the call is
            // open counts as a new one.
            let registered = scheduler.node_registration_count(&node_id);
            tokio::spawn(async move {
                let outcome = {
                    let jobs = Arc::clone(&jobs);
                    let dispatcher = Arc::clone(&dispatcher);
                    let event_bus = event_bus.clone();
                    let node = node.clone();
                    let job = job.clone();
                    let workflows = workflows.clone();
                    tokio::task::spawn_blocking(move || {
                        send_to_node(
                            &jobs,
                            dispatcher.as_ref(),
                            event_bus.as_ref(),
                            workflows.as_deref(),
                            &node,
                            &job,
                        )
                    })
                    .await
                    .unwrap_or(SendOutcome::Failed)
                };
                let accepted = match outcome {
                    SendOutcome::Accepted => Some(registered),
                    SendOutcome::Broken => None,
                    SendOutcome::Failed => return,
                };
                watch_node_job(
                    jobs,
                    dispatcher,
                    event_bus,
                    workflows,
                    node.node_id,
                    scheduler,
                    job,
                    accepted,
                    delay,
                    delay,
                    give_up_after,
                    OnUnreachable::Lose,
                )
                .await;
            });
            tracing::debug!(job_id, node_id, node_addr, "dispatch: rpc fired");
        }
    }
}

impl DispatchLoop {
    /// Rewrites each `from` input of a pending job to the completed
    /// upstream's uri and sha256, before the job is split into the node and
    /// backend paths. Returns false when the job must be skipped this tick
    /// (it failed, or it is no longer pending).
    ///
    /// The stored record is written only when the result differs from what it
    /// holds, because a job held back by the in-flight cap or by an
    /// unschedulable check is resolved again on every tick.
    fn resolve_inputs_for_dispatch(&self, job: &mut helion_scheduler::record::JobRecord) -> bool {
        let has_from = job.spec.as_ref().is_some_and(|s| {
            s.inputs
                .iter()
                .any(|i| i.from.as_deref().is_some_and(|f| !f.is_empty()))
        });
        if !has_from {
            return true;
        }

        match helion_scheduler::workflow_resolve::resolve_job_inputs(job, &*self.jobs) {
            Err(e) => {
                tracing::warn!(job_id = %job.id, err = %e, "dispatch: artifact resolution failed");
                if let Some(bus) = &self.event_bus {
                    let spec = job.spec.as_ref();
                    let from = spec
                        .and_then(|s| {
                            s.inputs
                                .iter()
                                .find_map(|i| i.from.as_deref().filter(|f| !f.is_empty()))
                        })
                        .unwrap_or("");
                    let (upstream, output_name) =
                        helion_dag::split_dot_ref(from).unwrap_or((from, ""));
                    let workflow_id = spec.and_then(|s| s.workflow_id.as_deref()).unwrap_or("");
                    bus.publish(Event::new(
                        topics::ML_RESOLVE_FAILED,
                        json!({
                            "job_id": job.id,
                            "workflow_id": workflow_id,
                            "upstream": upstream,
                            "output_name": output_name,
                            "reason": e.to_string(),
                        }),
                    ));
                }
                self.fail_before_dispatch(&job.id, format!("artifact resolution: {e}"));
                false
            }
            Ok(resolved) => {
                if job.spec.as_ref().is_some_and(|s| s.inputs == resolved) {
                    return true;
                }
                match self.jobs.update_resolved_inputs(&job.id, resolved.clone()) {
                    Ok(true) => {
                        if let Some(spec) = job.spec.as_mut() {
                            spec.inputs = resolved;
                        }
                        true
                    }
                    Ok(false) => {
                        tracing::debug!(job_id = %job.id, "dispatch: job no longer pending, resolved inputs not stored");
                        false
                    }
                    Err(e) => {
                        tracing::warn!(job_id = %job.id, err = %e, "dispatch: persisting resolved inputs failed");
                        self.fail_before_dispatch(&job.id, format!("persist resolved inputs: {e}"));
                        false
                    }
                }
            }
        }
    }

    /// Moves a still-pending job to Failed and wakes its workflow so the
    /// dependants cascade. It does not retry: an unresolvable reference is
    /// deterministic (the upstream did not produce the output), so a retry
    /// would fail the same way.
    fn fail_before_dispatch(&self, id: &str, msg: String) {
        let opts = TransitionOptions {
            err_msg: Some(msg),
            ..Default::default()
        };
        match self.jobs.transition(id, JobStatus::Failed, opts) {
            Ok(_) => {
                if let Some(w) = &self.workflows {
                    w.on_job_completed(id, JobStatus::Failed, &self.jobs);
                }
            }
            Err(e) => {
                tracing::debug!(job_id = %id, err = %e, "dispatch: fail-before-dispatch transition skipped");
            }
        }
    }
}

/// Publishes a `job.unschedulable` event. Mirrors `maybeEmitUnschedulable`'s
/// payload shape (`events.JobUnschedulable`) but not its debounce policy:
/// Go re-emits at most once per 30s per job via a `HashMap<job_id, Instant>`
/// (`unschedulableLastEmit`) so a stuck job doesn't spam the bus at the
/// dispatch ticker's ~10/sec default rate. This port instead gates on "the
/// persisted `unschedulable_reason` actually changed" — the call sites
/// above only reach this function inside that `if` already, since
/// `set_unschedulable_reason` is itself a no-op (and skipped here) when the
/// reason is unchanged. That's a stricter gate than a time window (no
/// repeat emits at all for a job stuck on the same reason, instead of one
/// every 30s) and needs no per-job timer state to maintain — accepted as
/// the idiomatic shape rather than porting `unschedulableLastEmit` 1:1; if
/// a future caller wants periodic re-emission (e.g. dashboard heartbeat)
/// add it back as `tokio::time::interval`-driven, not a manual timestamp map.
fn publish_unschedulable_event(
    bus: &EventBus,
    job_id: &str,
    selector: &std::collections::HashMap<String, String>,
    reason: &str,
) {
    bus.publish(Event::new(
        topics::JOB_UNSCHEDULABLE,
        json!({
            "job_id": job_id,
            "unsatisfied_selector": selector,
            "reason": reason,
        }),
    ));
}

/// An `artifact.uploaded` / `artifact.downloaded` event, with Go's field
/// names, read by `upsert_artifact_transfer`. No duration is measured and no
/// hash result is carried, so `duration_ms` is 0 and `sha256_ok` is absent.
/// `uri` is the store reference, never a presigned URL.
pub(crate) fn artifact_transfer_event(topic: &str, job_id: &str, uri: &str, bytes: i64) -> Event {
    Event::new(
        topic,
        json!({
            "job_id": job_id,
            "uri": uri,
            "bytes": bytes,
            "duration_ms": 0,
        }),
    )
}

/// One `artifact.downloaded`, `bytes` 0, per input of `job` that has a uri.
fn publish_input_downloads(bus: &EventBus, job: &helion_scheduler::record::JobRecord) {
    let inputs = job.spec.iter().flat_map(|s| &s.inputs);
    for uri in inputs.filter_map(|i| i.uri.as_deref()) {
        if !uri.is_empty() {
            bus.publish(artifact_transfer_event(
                topics::ARTIFACT_DOWNLOADED,
                &job.id,
                uri,
                0,
            ));
        }
    }
}

/// How the first send of a job to its node ended.
enum SendOutcome {
    /// The node answered that it took the job.
    Accepted,
    /// The call broke: the node may or may not have the job.
    Broken,
    /// The node did not take the job, which has been failed.
    Failed,
}

/// Sends `job` to `node` via `dispatcher` (the job is already persisted as
/// `Dispatching`, so the next tick won't re-pick it up). Mirrors `sendToNode`.
///
/// A failure that shows the node did not take the job fails it. A broken call
/// writes nothing, because the node may be running the job and a `Failed`
/// record would refuse the node's report. After a broken call, and after an
/// accepted one, the caller watches the job with [`watch_node_job`]: a node
/// that dies after answering never reports.
fn send_to_node(
    jobs: &JobStore,
    dispatcher: &(dyn NodeDispatcher + Send + Sync),
    bus: Option<&EventBus>,
    workflows: Option<&WorkflowStore>,
    node: &NodeRecord,
    job: &helion_scheduler::record::JobRecord,
) -> SendOutcome {
    match dispatcher.try_dispatch(node, job) {
        Ok(()) => {}
        Err(DispatchError::Broken(err)) => {
            tracing::warn!(job_id = %job.id, node_id = %node.node_id, %err, "dispatch: call broke, will send to the same node again");
            return SendOutcome::Broken;
        }
        Err(err) => {
            fail_dispatch(jobs, workflows, &node.node_id, job, &err);
            return SendOutcome::Failed;
        }
    }
    tracing::info!(job_id = %job.id, node_id = %node.node_id, node_addr = %node.address, "job dispatched");
    if let Some(bus) = bus {
        publish_input_downloads(bus, job);
    }
    SendOutcome::Accepted
}

/// Fails `job` after its node did not take it, but only while it is still the
/// `Dispatching` attempt that was sent. Its workflow is then told, so that
/// dependants cascade and the workflow can finish.
fn fail_dispatch(
    jobs: &JobStore,
    workflows: Option<&WorkflowStore>,
    node_id: &str,
    job: &helion_scheduler::record::JobRecord,
    err: &DispatchError,
) {
    tracing::warn!(job_id = %job.id, node_id, %err, "dispatch: send to node failed");
    let msg = format!("dispatch failed: {err}");
    match jobs.fail_backend_submit(&job.id, job.dispatched_at_nanos, msg) {
        Ok(true) => {
            if let Some(w) = workflows {
                w.on_job_completed(&job.id, JobStatus::Failed, jobs);
            }
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(job_id = %job.id, err = %e, "dispatch: failing the job did not apply");
        }
    }
}

/// What [`watch_node_job`] does with a job once it gives up on the node.
#[derive(Debug, Clone, Copy)]
enum OnUnreachable {
    /// Mark it `Lost`: the node may have taken it a moment ago.
    Lose,
    /// Put it back to pending, for the dispatch loop to place by its selector.
    Requeue,
}

/// Watches a job on its node, `node_id`, until the attempt ends: after its
/// `Dispatch` call broke or was accepted, and for a job adopted after a
/// restart. The first pass runs after `first_delay`, the next every `delay`.
///
/// `accepted` is the node's registration count read before the send it
/// accepted, `None` while it has accepted none. While the node stays healthy
/// with that count nothing is sent, because the node frees its claim on a job
/// before the report lands, so a send to a healthy node could start a finished
/// job again. Otherwise the job is sent to the same node again: a node that has
/// restarted starts it, one still running it only acknowledges. It never picks
/// another node while this one may answer, which could run the job twice.
///
/// An unhealthy node that keeps accepting is sent the job less and less often,
/// because each send may start a finished job again: the wait doubles from
/// `delay` up to `RESEND_BACKOFF_MAX_FACTOR` times it. Only the send is held
/// off. The passes keep their pace, so a finished attempt, a forgotten node, a
/// new registration and a returning heartbeat are seen at once, and the last
/// two end the wait. A node that stops answering during a wait is found out at
/// the next send.
///
/// It gives up, as `on_unreachable` says, after `POLL_ERROR_GIVE_UP_COUNT`
/// sends in a row never reached the node, spanning at least `give_up_after`,
/// or at once when the node has been forgotten or revoked. The record is not
/// written before that. While the node has no record nothing is sent, and the
/// pass counts as one that never reached it.
///
/// An async task, so that its wait holds no blocking thread and does not hang
/// runtime shutdown.
#[allow(clippy::too_many_arguments)]
async fn watch_node_job(
    jobs: Arc<JobStore>,
    dispatcher: Arc<dyn NodeDispatcher + Send + Sync>,
    event_bus: Option<EventBus>,
    workflows: Option<Arc<WorkflowStore>>,
    node_id: String,
    scheduler: Arc<Scheduler>,
    job: helion_scheduler::record::JobRecord,
    mut accepted: Option<u64>,
    first_delay: Duration,
    delay: Duration,
    give_up_after: Duration,
    on_unreachable: OnUnreachable,
) {
    let mut wait = first_delay;
    // Hold-off between sends an unhealthy node keeps accepting: each may
    // start a finished job again.
    let mut hold = delay;
    let mut next_send: Option<tokio::time::Instant> = None;
    let mut unreachable = PollErrors {
        count: 0,
        first: std::time::Instant::now(),
        last_err: String::new(),
    };
    let still_this_attempt = || {
        jobs.get(&job.id).is_ok_and(|r| {
            matches!(r.status(), JobStatus::Dispatching | JobStatus::Running)
                && r.dispatched_at_nanos == job.dispatched_at_nanos
        })
    };
    loop {
        tokio::time::sleep(wait).await;
        wait = delay;
        if !still_this_attempt() {
            return;
        }

        let backing_off = next_send.is_some_and(|t| tokio::time::Instant::now() < t);
        let gone = !scheduler.node_may_return(&node_id);
        if gone {
            unreachable.last_err = "the node was forgotten or revoked".to_string();
        } else if accepted == Some(scheduler.node_registration_count(&node_id))
            && scheduler.node_healthy(&node_id)
        {
            unreachable.count = 0;
            hold = delay;
            next_send = None;
            continue;
        } else if backing_off && accepted == Some(scheduler.node_registration_count(&node_id)) {
            continue;
        } else {
            let registered = scheduler.node_registration_count(&node_id);
            // Looked up on every send: a node that registers again may have a
            // new address.
            let node = scheduler
                .snapshot_all_nodes()
                .into_iter()
                .find(|n| n.node_id == node_id);
            let result = match node {
                Some(node) => {
                    let dispatcher = Arc::clone(&dispatcher);
                    let to_send = job.clone();
                    match tokio::task::spawn_blocking(move || {
                        dispatcher.try_dispatch(&node, &to_send)
                    })
                    .await
                    {
                        Ok(result) => result,
                        Err(err) => {
                            tracing::warn!(job_id = %job.id, %err, "dispatch: resend task failed");
                            return;
                        }
                    }
                }
                None => Err(DispatchError::NotSent(
                    "node has not registered since the restart".to_string(),
                )),
            };
            match result {
                Ok(()) => {
                    if accepted.is_none() {
                        tracing::info!(job_id = %job.id, node_id, "job dispatched on resend");
                        if let Some(bus) = &event_bus {
                            publish_input_downloads(bus, &job);
                        }
                    }
                    accepted = Some(registered);
                    unreachable.count = 0;
                    next_send = Some(tokio::time::Instant::now() + hold);
                    hold = hold
                        .saturating_mul(2)
                        .min(delay.saturating_mul(RESEND_BACKOFF_MAX_FACTOR));
                }
                Err(err @ DispatchError::Refused(_)) => {
                    fail_dispatch(&jobs, workflows.as_deref(), &node_id, &job, &err);
                    return;
                }
                Err(DispatchError::Broken(err)) => {
                    tracing::debug!(job_id = %job.id, node_id, %err, "dispatch: resend broke");
                    unreachable.count = 0;
                }
                Err(DispatchError::NotSent(err)) => {
                    if unreachable.count == 0 {
                        unreachable.first = std::time::Instant::now();
                    }
                    unreachable.count += 1;
                    unreachable.last_err = err;
                }
            }
        }

        if gone
            || (unreachable.count >= POLL_ERROR_GIVE_UP_COUNT
                && unreachable.first.elapsed() >= give_up_after)
        {
            if let OnUnreachable::Requeue = on_unreachable {
                // The send above can block until the dial times out.
                if !still_this_attempt() {
                    return;
                }
                tracing::warn!(job_id = %job.id, node_id, err = %unreachable.last_err, "dispatch: adopted job's node unreachable, requeueing");
                match jobs.reset_to_pending(&job.id) {
                    Ok(_) => return,
                    Err(err) => {
                        tracing::warn!(job_id = %job.id, %err, "dispatch: requeueing the job failed");
                        continue;
                    }
                }
            }
            let reason = format!(
                "node {} unreachable: {}; the job may still be running there",
                node_id, unreachable.last_err
            );
            // The send above can block until the dial times out, and the job
            // may have finished or been run again meanwhile.
            match jobs.mark_attempt_lost(&job.id, job.dispatched_at_nanos, &reason) {
                Ok(applied) => {
                    if applied {
                        if let Some(w) = &workflows {
                            w.on_job_completed(&job.id, JobStatus::Lost, &jobs);
                        }
                    }
                    return;
                }
                Err(err) => {
                    tracing::warn!(job_id = %job.id, %err, "dispatch: marking the job lost failed");
                }
            }
        }
    }
}

/// Distinguishes "no node in the cluster advertises the requested labels
/// at all" from "nodes exist with those labels but they're all stale".
/// Mirrors `classifyUnschedulable`.
fn classify_unschedulable(
    all_nodes: &[NodeRecord],
    selector: &std::collections::HashMap<String, String>,
) -> &'static str {
    if selector.is_empty() {
        // Shouldn't happen on this branch — the scheduler short-circuits
        // empty selectors earlier — but be defensive, same as the Go
        // original.
        return REASON_NO_MATCHING_LABEL;
    }
    if all_nodes
        .iter()
        .any(|n| helion_scheduler::scheduler::node_matches_selector(n, selector))
    {
        return REASON_ALL_MATCHING_STALE;
    }
    REASON_NO_MATCHING_LABEL
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_artifacts::{ArtifactError, LocalStore, Store, Uri};
    use helion_scheduler::record::{ArtifactBindingRecord, JobRecord};
    use helion_scheduler::scheduler::{NodeSource, RoundRobinPolicy};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tempfile::tempdir;

    struct FakeSource {
        nodes: Vec<NodeRecord>,
    }

    impl NodeSource for FakeSource {
        fn healthy_nodes(&self) -> Vec<NodeRecord> {
            self.nodes.clone()
        }
        fn snapshot(&self) -> Vec<NodeRecord> {
            self.nodes.clone()
        }
    }

    fn node(id: &str, labels: &[(&str, &str)]) -> NodeRecord {
        NodeRecord {
            node_id: id.to_string(),
            address: format!("{id}:9000"),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            total_gpus: 0,
            ..Default::default()
        }
    }

    #[derive(Default)]
    struct RecordingDispatcher {
        calls: Mutex<Vec<String>>,
        seen: Mutex<Vec<JobRecord>>,
        fail: bool,
    }

    impl NodeDispatcher for RecordingDispatcher {
        fn dispatch_to_node(&self, _node: &NodeRecord, job: &JobRecord) -> Result<(), String> {
            self.calls.lock().unwrap().push(job.id.clone());
            self.seen.lock().unwrap().push(job.clone());
            if self.fail {
                return Err("boom".to_string());
            }
            Ok(())
        }
    }

    fn new_store() -> Arc<JobStore> {
        let dir = tempdir().unwrap();
        Arc::new(JobStore::open(dir.path().join("jobs.redb")).unwrap())
    }

    #[tokio::test]
    async fn dispatches_a_plain_pending_job() {
        let jobs = new_store();
        jobs.submit_record(JobRecord::new("j1")).unwrap();

        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let loop_ = DispatchLoop::new(
            Arc::clone(&jobs),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        );

        loop_.dispatch_pending().await;
        // The RPC fires on a spawned blocking task — give it a moment.
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            dispatcher.calls.lock().unwrap().as_slice(),
            &["j1".to_string()]
        );
        let record = jobs.get("j1").unwrap();
        assert_eq!(record.status(), JobStatus::Dispatching);
        assert_eq!(record.node_id.as_deref(), Some("n1"));
    }

    #[tokio::test]
    async fn waiting_retry_is_skipped_and_the_next_job_dispatches() {
        use helion_scheduler::retry::{Backoff, RetryPolicy};

        let jobs = new_store();
        let mut record = JobRecord::new("j1");
        record.retry_policy = Some(
            RetryPolicy {
                max_attempts: 2,
                backoff: Backoff::None,
                initial_delay_ms: 60_000,
                max_delay_ms: 60_000,
                jitter: false,
            }
            .into(),
        );
        jobs.submit_record(record).unwrap();
        for status in [JobStatus::Dispatching, JobStatus::Failed] {
            jobs.transition("j1", status, TransitionOptions::default())
                .unwrap();
        }
        assert!(jobs.retry_if_eligible("j1", 0.0));
        jobs.submit_record(JobRecord::new("ready")).unwrap();

        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        );

        loop_.dispatch_pending().await;
        wait_until("a send", || !dispatcher.calls.lock().unwrap().is_empty()).await;

        assert_eq!(*dispatcher.calls.lock().unwrap(), vec!["ready"]);
        assert_eq!(jobs.get("j1").unwrap().status(), JobStatus::Pending);
    }

    #[tokio::test]
    async fn waiting_retry_is_dispatched_by_the_tick_once_due() {
        let jobs = new_store();
        let not_before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64
            + 200_000_000;
        let mut record = JobRecord::new("j1");
        record.retry_after_nanos = Some(not_before);
        jobs.submit_record(record).unwrap();

        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let loop_ = Arc::new(DispatchLoop::new(
            jobs.clone(),
            scheduler,
            Arc::new(RecordingDispatcher::default()) as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_millis(10),
        ));
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        let run = tokio::spawn(loop_.run(shutdown_rx));

        wait_until("the dispatch", || {
            jobs.get("j1").unwrap().dispatched_at_nanos.is_some()
        })
        .await;
        assert!(jobs.get("j1").unwrap().dispatched_at_nanos.unwrap() >= not_before);

        shutdown.send(true).unwrap();
        run.await.unwrap();
    }

    #[tokio::test]
    async fn node_usage_from_dispatched_jobs_is_refreshed_each_tick() {
        // n1 has 1 GPU total, already claimed by a dispatched job — a
        // second GPU job should see it as full and stay unschedulable.
        // Exercises issue #78's `compute_node_usage` wiring end-to-end.
        let jobs = new_store();

        let mut already_dispatched = JobRecord::new("running");
        already_dispatched.spec = Some(helion_scheduler::record::JobSpec {
            resources: Some(helion_scheduler::record::ResourceRequestRecord {
                gpus: 1,
                ..Default::default()
            }),
            ..Default::default()
        });
        jobs.submit_record(already_dispatched).unwrap();
        jobs.transition(
            "running",
            JobStatus::Dispatching,
            TransitionOptions {
                node_id: Some("n1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        jobs.transition("running", JobStatus::Running, TransitionOptions::default())
            .unwrap();

        let mut pending = JobRecord::new("j1");
        pending.spec = Some(helion_scheduler::record::JobSpec {
            resources: Some(helion_scheduler::record::ResourceRequestRecord {
                gpus: 1,
                ..Default::default()
            }),
            ..Default::default()
        });
        jobs.submit_record(pending).unwrap();

        let mut n1 = node("n1", &[]);
        n1.total_gpus = 1;
        let source = Arc::new(FakeSource { nodes: vec![n1] });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        );

        loop_.dispatch_pending().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(dispatcher.calls.lock().unwrap().is_empty());
        let record = jobs.get("j1").unwrap();
        assert_eq!(record.status(), JobStatus::Pending);
    }

    #[tokio::test]
    async fn unmatched_selector_stays_pending_and_records_reason() {
        let jobs = new_store();
        let mut record = JobRecord::new("j1");
        record.spec = Some(helion_scheduler::record::JobSpec {
            node_selector: [("gpu".to_string(), "a100".to_string())].into(),
            ..Default::default()
        });
        jobs.submit_record(record).unwrap();

        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        );

        loop_.dispatch_pending().await;

        assert!(dispatcher.calls.lock().unwrap().is_empty());
        let record = jobs.get("j1").unwrap();
        assert_eq!(record.status(), JobStatus::Pending);
        assert_eq!(
            record.unschedulable_reason.as_deref(),
            Some(REASON_NO_MATCHING_LABEL)
        );
    }

    #[tokio::test]
    async fn no_healthy_nodes_stops_the_pass() {
        let jobs = new_store();
        jobs.submit_record(JobRecord::new("j1")).unwrap();

        let source = Arc::new(FakeSource { nodes: vec![] });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        );

        loop_.dispatch_pending().await;

        assert!(dispatcher.calls.lock().unwrap().is_empty());
        assert_eq!(jobs.get("j1").unwrap().status(), JobStatus::Pending);
    }

    #[tokio::test]
    async fn workflow_job_blocked_until_eligible() {
        // No WorkflowStore attached at all is the simplest "ineligible"
        // case to exercise without standing up a full Workflow — a
        // workflow_id-bearing job with no WorkflowStore should never
        // dispatch, mirroring the Go loop's nil-workflows short-circuit
        // (eligible stays empty/None, so `eligible[job.ID]` is false).
        let jobs = new_store();
        let mut record = JobRecord::new("j1");
        record.spec = Some(helion_scheduler::record::JobSpec {
            workflow_id: Some("wf1".to_string()),
            ..Default::default()
        });
        jobs.submit_record(record).unwrap();

        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        );

        loop_.dispatch_pending().await;

        assert!(dispatcher.calls.lock().unwrap().is_empty());
        assert_eq!(jobs.get("j1").unwrap().status(), JobStatus::Pending);
    }

    #[tokio::test]
    async fn failed_rpc_transitions_job_to_failed() {
        let jobs = new_store();
        jobs.submit_record(JobRecord::new("j1")).unwrap();

        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher {
            fail: true,
            ..Default::default()
        });
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        );

        loop_.dispatch_pending().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(jobs.get("j1").unwrap().status(), JobStatus::Failed);
    }

    // ── broken Dispatch calls ───────────────────────────────────────

    /// Answers from `script` in order, then with `then` for every later call.
    struct ScriptedDispatcher {
        script: Mutex<std::collections::VecDeque<Result<(), DispatchError>>>,
        then: Result<(), DispatchError>,
        calls: Mutex<Vec<(String, Option<i64>)>>,
        addresses: Mutex<Vec<String>>,
    }

    impl ScriptedDispatcher {
        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl NodeDispatcher for ScriptedDispatcher {
        fn dispatch_to_node(&self, node: &NodeRecord, job: &JobRecord) -> Result<(), String> {
            self.try_dispatch(node, job).map_err(|e| e.to_string())
        }

        fn try_dispatch(&self, node: &NodeRecord, job: &JobRecord) -> Result<(), DispatchError> {
            self.calls
                .lock()
                .unwrap()
                .push((node.node_id.clone(), job.dispatched_at_nanos));
            self.addresses.lock().unwrap().push(node.address.clone());
            let next = self.script.lock().unwrap().pop_front();
            next.unwrap_or_else(|| self.then.clone())
        }
    }

    fn broken() -> Result<(), DispatchError> {
        Err(DispatchError::Broken("stream reset".to_string()))
    }

    /// One pending job `j1`, two nodes, and one dispatch pass.
    async fn dispatch_scripted(
        script: Vec<Result<(), DispatchError>>,
        then: Result<(), DispatchError>,
        delay: Duration,
    ) -> (Arc<JobStore>, Arc<ScriptedDispatcher>) {
        let jobs = new_store();
        jobs.submit_record(JobRecord::new("j1")).unwrap();
        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[]), node("n2", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(ScriptedDispatcher {
            script: Mutex::new(script.into()),
            then,
            calls: Mutex::new(Vec::new()),
            addresses: Mutex::new(Vec::new()),
        });
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_resend_timing(delay, Duration::ZERO);
        loop_.dispatch_pending().await;
        (jobs, dispatcher)
    }

    /// Polls `done` for up to 5 s and panics with `what` if it stays false.
    async fn wait_until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..1000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}");
    }

    const SHORT: Duration = Duration::from_millis(5);

    #[tokio::test]
    async fn redispatch_broken_call_leaves_the_job_and_takes_the_report() {
        let (jobs, dispatcher) = dispatch_scripted(vec![broken()], Ok(()), SHORT).await;
        wait_until("the second send", || dispatcher.call_count() >= 2).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let record = jobs.get("j1").unwrap();
        assert_eq!(record.status(), JobStatus::Dispatching);
        assert_eq!(record.node_id.as_deref(), Some("n1"));
        let sent = ("n1".to_string(), record.dispatched_at_nanos);
        assert!(sent.1.is_some());
        assert_eq!(*dispatcher.calls.lock().unwrap(), vec![sent.clone(), sent]);

        jobs.transition("j1", JobStatus::Running, TransitionOptions::default())
            .unwrap();
        jobs.transition("j1", JobStatus::Completed, TransitionOptions::default())
            .unwrap();
    }

    #[tokio::test]
    async fn redispatch_refusal_after_a_broken_call_fails_the_job() {
        let refused = Err(DispatchError::Refused("x".to_string()));
        let (jobs, _dispatcher) = dispatch_scripted(vec![broken()], refused, SHORT).await;
        wait_until("the job to fail", || {
            jobs.get("j1").unwrap().status() == JobStatus::Failed
        })
        .await;

        let error = jobs.get("j1").unwrap().error.unwrap();
        assert!(error.contains('x'), "{error}");
    }

    #[tokio::test]
    async fn redispatch_stops_once_the_job_is_terminal() {
        let delay = Duration::from_millis(200);
        let (jobs, dispatcher) = dispatch_scripted(vec![broken()], Ok(()), delay).await;
        wait_until("the first send", || dispatcher.call_count() >= 1).await;
        jobs.cancel_job("j1", "test").unwrap();
        tokio::time::sleep(delay * 3).await;

        assert_eq!(dispatcher.call_count(), 1);
    }

    #[tokio::test]
    async fn redispatch_unreachable_node_ends_lost() {
        let not_sent = Err(DispatchError::NotSent("refused".to_string()));
        let (jobs, dispatcher) = dispatch_scripted(vec![broken()], not_sent, SHORT).await;
        wait_until("the job to be lost", || {
            jobs.get("j1").unwrap().status() == JobStatus::Lost
        })
        .await;

        // The broken send, then ten that never reached the node.
        assert!(dispatcher.call_count() >= 11);
        let error = jobs.get("j1").unwrap().error.unwrap();
        assert!(error.contains("node n1 unreachable: refused"), "{error}");
    }

    #[tokio::test]
    async fn redispatch_reachable_node_never_ends_lost() {
        let (jobs, dispatcher) = dispatch_scripted(Vec::new(), broken(), SHORT).await;
        wait_until("twenty sends", || {
            dispatcher.call_count() >= 20 || jobs.get("j1").unwrap().status().is_terminal()
        })
        .await;

        assert_eq!(jobs.get("j1").unwrap().status(), JobStatus::Dispatching);
        jobs.cancel_job("j1", "test").unwrap();
    }

    #[tokio::test]
    async fn redispatch_unreachable_workflow_job_ends_its_workflow() {
        use helion_scheduler::workflow::{Workflow, WorkflowJob, WorkflowStatus};

        let jobs = new_store();
        let dir = tempdir().unwrap();
        let workflows = Arc::new(WorkflowStore::open(dir.path().join("wf.redb")).unwrap());
        workflows
            .submit(Workflow::new(
                "wf-1",
                "p",
                "owner-1",
                50,
                vec![WorkflowJob::new("a")],
            ))
            .unwrap();
        workflows.start("wf-1", &jobs).unwrap();
        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(ScriptedDispatcher {
            script: Mutex::new(vec![broken()].into()),
            then: Err(DispatchError::NotSent("refused".to_string())),
            calls: Mutex::new(Vec::new()),
            addresses: Mutex::new(Vec::new()),
        });
        DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_workflows(Arc::clone(&workflows))
        .with_resend_timing(SHORT, Duration::ZERO)
        .dispatch_pending()
        .await;

        wait_until("the workflow to fail", || {
            workflows.get("wf-1").unwrap().status() == WorkflowStatus::Failed
        })
        .await;
        assert_eq!(jobs.get("wf-1/a").unwrap().status(), JobStatus::Lost);
    }

    #[tokio::test]
    async fn redispatch_refused_workflow_job_ends_its_workflow() {
        use helion_scheduler::workflow::{Workflow, WorkflowJob, WorkflowStatus};

        let jobs = new_store();
        let dir = tempdir().unwrap();
        let workflows = Arc::new(WorkflowStore::open(dir.path().join("wf.redb")).unwrap());
        workflows
            .submit(Workflow::new(
                "wf-1",
                "p",
                "owner-1",
                50,
                vec![WorkflowJob::new("a")],
            ))
            .unwrap();
        workflows.start("wf-1", &jobs).unwrap();
        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(ScriptedDispatcher {
            script: Mutex::new(Default::default()),
            then: Err(DispatchError::Refused("x".to_string())),
            calls: Mutex::new(Vec::new()),
            addresses: Mutex::new(Vec::new()),
        });
        DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_workflows(Arc::clone(&workflows))
        .dispatch_pending()
        .await;

        wait_until("the workflow to fail", || {
            workflows.get("wf-1").unwrap().status() == WorkflowStatus::Failed
        })
        .await;
        assert_eq!(jobs.get("wf-1/a").unwrap().status(), JobStatus::Failed);
    }

    // ── adoption after a restart ────────────────────────────────────

    /// A restored registry: `all` holds the nodes with a record, only some of
    /// them healthy, and `may_return` the ids still enrolled.
    struct SplitSource {
        healthy: Mutex<Vec<NodeRecord>>,
        all: Mutex<Vec<NodeRecord>>,
        may_return: Mutex<HashSet<String>>,
        /// The registration count of every node.
        registrations: AtomicU64,
    }

    fn split_source(
        healthy: Vec<NodeRecord>,
        all: Vec<NodeRecord>,
        may_return: &[&str],
    ) -> Arc<SplitSource> {
        Arc::new(SplitSource {
            healthy: Mutex::new(healthy),
            all: Mutex::new(all),
            may_return: Mutex::new(may_return.iter().map(|id| id.to_string()).collect()),
            registrations: AtomicU64::new(0),
        })
    }

    impl NodeSource for SplitSource {
        fn healthy_nodes(&self) -> Vec<NodeRecord> {
            self.healthy.lock().unwrap().clone()
        }
        fn snapshot(&self) -> Vec<NodeRecord> {
            self.all.lock().unwrap().clone()
        }
        fn may_return(&self, node_id: &str) -> bool {
            self.may_return.lock().unwrap().contains(node_id)
        }
        fn registration_count(&self, _node_id: &str) -> u64 {
            self.registrations.load(Ordering::SeqCst)
        }
    }

    /// Leaves `record` as a restart would find it: `Dispatching` on `node_id`.
    fn seed_in_flight(jobs: &JobStore, record: JobRecord, node_id: &str) {
        let id = record.id.clone();
        jobs.submit_record(record).unwrap();
        let opts = TransitionOptions {
            node_id: Some(node_id.to_string()),
            ..Default::default()
        };
        jobs.transition(&id, JobStatus::Dispatching, opts).unwrap();
    }

    fn adopting_loop(
        jobs: &Arc<JobStore>,
        source: Arc<SplitSource>,
        then: Result<(), DispatchError>,
        give_up_after: Duration,
    ) -> (DispatchLoop, Arc<ScriptedDispatcher>) {
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(ScriptedDispatcher {
            script: Mutex::new(Default::default()),
            then,
            calls: Mutex::new(Vec::new()),
            addresses: Mutex::new(Vec::new()),
        });
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_resend_timing(SHORT, give_up_after);
        (loop_, dispatcher)
    }

    #[tokio::test]
    async fn adopt_asks_the_jobs_own_node() {
        let jobs = new_store();
        seed_in_flight(&jobs, JobRecord::new("j1"), "n2");
        let dispatched_at = jobs.get("j1").unwrap().dispatched_at_nanos;
        let source = split_source(
            vec![node("n2", &[])],
            vec![node("n1", &[]), node("n2", &[])],
            &["n1", "n2"],
        );
        let (loop_, dispatcher) = adopting_loop(&jobs, source, Ok(()), Duration::ZERO);

        loop_.adopt_in_flight();
        wait_until("the send", || dispatcher.call_count() >= 1).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            *dispatcher.calls.lock().unwrap(),
            vec![("n2".to_string(), dispatched_at)]
        );
        assert_eq!(jobs.get("j1").unwrap().status(), JobStatus::Dispatching);
    }

    #[tokio::test]
    async fn adopt_requeues_and_respects_the_selector() {
        let jobs = new_store();
        let mut record = JobRecord::new("j1");
        record.spec = Some(helion_scheduler::record::JobSpec {
            node_selector: HashMap::from([("zone".to_string(), "a".to_string())]),
            ..Default::default()
        });
        seed_in_flight(&jobs, record, "n1");
        let source = split_source(
            vec![node("n2", &[])],
            vec![node("n1", &[("zone", "a")]), node("n2", &[])],
            &["n1", "n2"],
        );
        let not_sent = Err(DispatchError::NotSent("refused".to_string()));
        let (loop_, dispatcher) = adopting_loop(&jobs, source, not_sent, Duration::ZERO);

        loop_.adopt_in_flight();
        wait_until("the job to be requeued", || {
            jobs.get("j1").unwrap().status() == JobStatus::Pending
        })
        .await;
        loop_.dispatch_pending().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(jobs.get("j1").unwrap().status(), JobStatus::Pending);
        let calls = dispatcher.calls.lock().unwrap();
        assert!(calls.iter().all(|(n, _)| n == "n1"), "{calls:?}");
    }

    /// Holds the send of job `adopted` until the test releases it.
    struct HeldDispatcher {
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        calls: Mutex<Vec<String>>,
        held_returned: std::sync::atomic::AtomicBool,
    }

    impl NodeDispatcher for HeldDispatcher {
        fn dispatch_to_node(&self, _node: &NodeRecord, job: &JobRecord) -> Result<(), String> {
            self.calls.lock().unwrap().push(job.id.clone());
            if job.id == "adopted" {
                let _ = self
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
                self.held_returned
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn adopt_does_not_block_the_first_tick() {
        let jobs = new_store();
        seed_in_flight(&jobs, JobRecord::new("adopted"), "n1");
        jobs.submit_record(JobRecord::new("fresh")).unwrap();
        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let (release, held) = std::sync::mpsc::channel();
        let dispatcher = Arc::new(HeldDispatcher {
            release: Mutex::new(held),
            calls: Mutex::new(Vec::new()),
            held_returned: Default::default(),
        });
        let loop_ = Arc::new(DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        ));
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        let run = tokio::spawn(loop_.run(shutdown_rx));

        wait_until("both sends", || dispatcher.calls.lock().unwrap().len() >= 2).await;
        assert!(!dispatcher
            .held_returned
            .load(std::sync::atomic::Ordering::SeqCst));

        release.send(()).unwrap();
        shutdown.send(true).unwrap();
        run.await.unwrap();
    }

    #[tokio::test]
    async fn adopt_forgotten_node_requeues() {
        let jobs = new_store();
        seed_in_flight(&jobs, JobRecord::new("j1"), "gone");
        let source = split_source(vec![node("n1", &[])], vec![node("n1", &[])], &["n1"]);
        let (loop_, dispatcher) = adopting_loop(&jobs, source, Ok(()), Duration::ZERO);

        loop_.adopt_in_flight();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let record = jobs.get("j1").unwrap();
        assert_eq!(record.status(), JobStatus::Pending);
        assert!(record.node_id.is_none());
        assert_eq!(dispatcher.call_count(), 0);
    }

    #[tokio::test]
    async fn adopt_waits_for_a_node_that_has_not_registered() {
        let jobs = new_store();
        seed_in_flight(&jobs, JobRecord::new("j1"), "n1");
        let dispatched_at = jobs.get("j1").unwrap().dispatched_at_nanos;
        let source = split_source(vec![node("n2", &[])], vec![node("n2", &[])], &["n1", "n2"]);
        let window = Duration::from_secs(60);
        let (loop_, dispatcher) = adopting_loop(&jobs, Arc::clone(&source), Ok(()), window);

        loop_.adopt_in_flight();
        // Many passes at `SHORT`, well past the give-up count.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let record = jobs.get("j1").unwrap();
        assert_eq!(record.status(), JobStatus::Dispatching);
        assert_eq!(record.node_id.as_deref(), Some("n1"));
        assert_eq!(record.dispatched_at_nanos, dispatched_at);
        assert_eq!(dispatcher.call_count(), 0);

        let mut back = node("n1", &[]);
        back.address = "n1:9999".to_string();
        // Healthy first: the pass that finds the record must find it healthy.
        source.healthy.lock().unwrap().push(back.clone());
        source.all.lock().unwrap().push(back);
        wait_until("the send", || dispatcher.call_count() >= 1).await;

        assert_eq!(
            *dispatcher.calls.lock().unwrap(),
            vec![("n1".to_string(), dispatched_at)]
        );
        assert_eq!(*dispatcher.addresses.lock().unwrap(), vec!["n1:9999"]);
    }

    #[tokio::test]
    async fn adopt_requeues_when_the_node_never_registers() {
        let jobs = new_store();
        seed_in_flight(&jobs, JobRecord::new("j1"), "n1");
        let source = split_source(vec![node("n2", &[])], vec![node("n2", &[])], &["n1", "n2"]);
        let (loop_, dispatcher) = adopting_loop(&jobs, source, Ok(()), Duration::ZERO);

        loop_.adopt_in_flight();
        wait_until("the job to be requeued", || {
            jobs.get("j1").unwrap().status() == JobStatus::Pending
        })
        .await;

        assert_eq!(dispatcher.call_count(), 0);
    }

    // ── a node that accepted the job ────────────────────────────────

    /// Node `n1`, healthy and enrolled.
    fn one_healthy_node() -> Arc<SplitSource> {
        split_source(vec![node("n1", &[])], vec![node("n1", &[])], &["n1"])
    }

    fn not_sent() -> Result<(), DispatchError> {
        Err(DispatchError::NotSent("refused".to_string()))
    }

    #[tokio::test]
    async fn accepted_resend_then_a_dead_node_ends_the_workflow() {
        use helion_scheduler::workflow::{Workflow, WorkflowJob, WorkflowStatus};

        let jobs = new_store();
        let dir = tempdir().unwrap();
        let workflows = Arc::new(WorkflowStore::open(dir.path().join("wf.redb")).unwrap());
        workflows
            .submit(Workflow::new(
                "wf-1",
                "p",
                "owner-1",
                50,
                vec![WorkflowJob::new("a")],
            ))
            .unwrap();
        workflows.start("wf-1", &jobs).unwrap();
        let source = one_healthy_node();
        let (loop_, dispatcher) =
            adopting_loop(&jobs, Arc::clone(&source), not_sent(), Duration::ZERO);
        dispatcher.script.lock().unwrap().extend([broken(), Ok(())]);
        loop_
            .with_workflows(Arc::clone(&workflows))
            .dispatch_pending()
            .await;

        wait_until("the second send", || dispatcher.call_count() >= 2).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(dispatcher.call_count(), 2);
        assert_eq!(status_of(&jobs, "wf-1/a"), JobStatus::Dispatching);

        source.healthy.lock().unwrap().clear();
        wait_until("the workflow to fail", || {
            workflows.get("wf-1").unwrap().status() == WorkflowStatus::Failed
        })
        .await;
        assert_eq!(status_of(&jobs, "wf-1/a"), JobStatus::Lost);
    }

    #[tokio::test]
    async fn accepted_node_that_registers_again_is_sent_the_job_again() {
        let jobs = new_store();
        jobs.submit_record(JobRecord::new("j1")).unwrap();
        let source = one_healthy_node();
        let (loop_, dispatcher) = adopting_loop(&jobs, Arc::clone(&source), Ok(()), Duration::ZERO);
        dispatcher.script.lock().unwrap().extend([broken()]);
        loop_.dispatch_pending().await;

        wait_until("the second send", || dispatcher.call_count() >= 2).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(dispatcher.call_count(), 2);

        source.registrations.store(1, Ordering::SeqCst);
        wait_until("the third send", || dispatcher.call_count() >= 3).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(dispatcher.call_count(), 3);
        assert_eq!(status_of(&jobs, "j1"), JobStatus::Dispatching);
    }

    #[tokio::test]
    async fn accepted_first_send_then_a_dead_node_ends_lost() {
        let jobs = new_store();
        jobs.submit_record(JobRecord::new("j1")).unwrap();
        let source = one_healthy_node();
        let (loop_, dispatcher) =
            adopting_loop(&jobs, Arc::clone(&source), not_sent(), Duration::ZERO);
        dispatcher.script.lock().unwrap().extend([Ok(())]);
        loop_.dispatch_pending().await;

        wait_until("the first send", || dispatcher.call_count() >= 1).await;
        source.healthy.lock().unwrap().clear();
        wait_until("the job to be lost", || {
            status_of(&jobs, "j1") == JobStatus::Lost
        })
        .await;
    }

    #[tokio::test]
    async fn forgotten_node_during_the_wait_requeues_at_once() {
        let jobs = new_store();
        seed_in_flight(&jobs, JobRecord::new("j1"), "n1");
        let source = split_source(Vec::new(), vec![node("n1", &[])], &["n1"]);
        let window = Duration::from_secs(60);
        let (loop_, dispatcher) = adopting_loop(&jobs, Arc::clone(&source), not_sent(), window);

        loop_.adopt_in_flight();
        wait_until("the send", || dispatcher.call_count() >= 1).await;
        source.may_return.lock().unwrap().remove("n1");
        wait_until("the job to be requeued", || {
            status_of(&jobs, "j1") == JobStatus::Pending
        })
        .await;
    }

    /// `j1` accepted by `n1`, whose heartbeats then go missing: passes every
    /// 10 s of paused time, and `then` answers every send after `script`.
    async fn accepted_then_unhealthy(
        script: Vec<Result<(), DispatchError>>,
        then: Result<(), DispatchError>,
    ) -> (Arc<JobStore>, Arc<SplitSource>, Arc<ScriptedDispatcher>) {
        let jobs = new_store();
        jobs.submit_record(JobRecord::new("j1")).unwrap();
        let source = one_healthy_node();
        let (loop_, dispatcher) = adopting_loop(&jobs, Arc::clone(&source), then, Duration::ZERO);
        let loop_ = loop_.with_resend_timing(Duration::from_secs(10), Duration::ZERO);
        dispatcher.script.lock().unwrap().extend(script);
        loop_.dispatch_pending().await;
        source.healthy.lock().unwrap().clear();
        (jobs, source, dispatcher)
    }

    #[tokio::test(start_paused = true)]
    async fn accepted_sends_to_an_unhealthy_node_back_off() {
        let (jobs, _source, dispatcher) = accepted_then_unhealthy(Vec::new(), Ok(())).await;

        // Sends at 0, 10, 20, 40, 80, 160, 320, 640, then every 600 s.
        tokio::time::sleep(Duration::from_secs(3605)).await;

        assert_eq!(dispatcher.call_count(), 12);
        assert_eq!(status_of(&jobs, "j1"), JobStatus::Dispatching);
    }

    #[tokio::test(start_paused = true)]
    async fn node_that_dies_during_a_backoff_still_ends_lost() {
        let script = (0..10).map(|_| Ok(())).collect();
        let (jobs, _source, _dispatcher) = accepted_then_unhealthy(script, not_sent()).await;

        // The first send that fails is at 2440 s, the tenth at 2530 s.
        tokio::time::sleep(Duration::from_secs(2400)).await;
        assert_eq!(status_of(&jobs, "j1"), JobStatus::Dispatching);

        tokio::time::sleep(Duration::from_secs(200)).await;
        assert_eq!(status_of(&jobs, "j1"), JobStatus::Lost);
    }

    #[tokio::test(start_paused = true)]
    async fn registration_or_recovery_ends_a_backoff() {
        let (_jobs, source, dispatcher) = accepted_then_unhealthy(Vec::new(), Ok(())).await;
        let interval = Duration::from_secs(10);

        tokio::time::sleep(Duration::from_secs(2005)).await;
        assert_eq!(dispatcher.call_count(), 10);

        source.registrations.store(1, Ordering::SeqCst);
        tokio::time::sleep(interval).await;
        assert_eq!(dispatcher.call_count(), 11);

        source.healthy.lock().unwrap().push(node("n1", &[]));
        tokio::time::sleep(interval).await;
        source.healthy.lock().unwrap().clear();
        tokio::time::sleep(interval).await;
        assert_eq!(dispatcher.call_count(), 12);

        // The hold-off started again at one interval.
        tokio::time::sleep(interval).await;
        assert_eq!(dispatcher.call_count(), 13);
    }

    // ── event bus publishing (#111) ─────────────────────────────────

    #[tokio::test]
    async fn unmatched_selector_publishes_job_unschedulable() {
        let jobs = new_store();
        let mut record = JobRecord::new("j1");
        record.spec = Some(helion_scheduler::record::JobSpec {
            node_selector: [("gpu".to_string(), "a100".to_string())].into(),
            ..Default::default()
        });
        jobs.submit_record(record).unwrap();

        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe(["job.unschedulable"]);
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_event_bus(bus);

        loop_.dispatch_pending().await;

        let evt = sub.recv().await.expect("expected job.unschedulable");
        assert_eq!(evt.topic, "job.unschedulable");
        assert_eq!(evt.data["job_id"], "j1");
        assert_eq!(evt.data["reason"], REASON_NO_MATCHING_LABEL);
    }

    #[tokio::test]
    async fn unschedulable_event_does_not_repeat_for_unchanged_reason() {
        // Mirrors the Go debounce's intent (no per-tick spam for a job
        // stuck on the same reason) via this port's stricter "reason
        // changed" gate — see `publish_unschedulable_event`'s doc comment.
        let jobs = new_store();
        let mut record = JobRecord::new("j1");
        record.spec = Some(helion_scheduler::record::JobSpec {
            node_selector: [("gpu".to_string(), "a100".to_string())].into(),
            ..Default::default()
        });
        jobs.submit_record(record).unwrap();

        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let bus = helion_events::EventBus::new(4);
        let mut sub = bus.subscribe(["job.unschedulable"]);
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            dispatcher as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_event_bus(bus);

        loop_.dispatch_pending().await;
        loop_.dispatch_pending().await;
        loop_.dispatch_pending().await;

        assert!(sub.recv().await.is_some(), "expected exactly one event");
        // try_recv (not recv, which would hang) — no second event queued.
        tokio::time::timeout(Duration::from_millis(50), sub.recv())
            .await
            .expect_err("expected no second job.unschedulable event");
    }

    #[tokio::test]
    async fn event_driven_retrigger_dispatches_newly_eligible_job_promptly() {
        // Workflow job "b" depends on "a"; "a" starts running so "b" is
        // not yet eligible. Once "a" completes, a `job.completed` publish
        // should trigger an extra dispatch_pending pass via run_event_trigger
        // without waiting for the (long) ticker interval.
        let dir = tempdir().unwrap();
        let bus = helion_events::EventBus::new(0);
        let jobs = Arc::new(
            JobStore::open(dir.path().join("jobs.redb"))
                .unwrap()
                .with_event_bus(bus.clone()),
        );
        let wf_store = Arc::new(
            helion_scheduler::workflow_store::WorkflowStore::open(dir.path().join("wf.redb"))
                .unwrap(),
        );
        let w = helion_scheduler::workflow::Workflow::new(
            "wf1",
            "pipeline",
            "owner-1",
            50,
            vec![
                helion_scheduler::workflow::WorkflowJob::new("a"),
                helion_scheduler::workflow::WorkflowJob::new("b").depends_on(["a"]),
            ],
        );
        wf_store.submit(w).unwrap();
        wf_store.start("wf1", &jobs).unwrap();

        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let loop_ = Arc::new(
            DispatchLoop::new(
                Arc::clone(&jobs),
                scheduler,
                dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
                Duration::from_secs(3600), // long enough the ticker never fires in this test
            )
            .with_workflows(Arc::clone(&wf_store))
            .with_event_bus(bus),
        );

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(Arc::clone(&loop_).run(shutdown_rx));
        // Let the startup dispatch_pending pass run and pick up "a".
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(jobs.get("wf1/a").unwrap().status(), JobStatus::Dispatching);
        assert_eq!(jobs.get("wf1/b").unwrap().status(), JobStatus::Pending);

        // Completing "a" publishes job.completed, which run_event_trigger
        // should react to well within the 3600s ticker interval.
        jobs.transition("wf1/a", JobStatus::Running, Default::default())
            .unwrap();
        jobs.transition("wf1/a", JobStatus::Completed, Default::default())
            .unwrap();
        wf_store.on_job_completed("wf1/a", JobStatus::Completed, &jobs);

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if jobs.get("wf1/b").unwrap().status() == JobStatus::Dispatching {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("expected wf1/b to be dispatched via the event-driven re-trigger");

        shutdown_tx.send(true).unwrap();
        handle.await.unwrap();
    }

    #[test]
    fn classify_unschedulable_distinguishes_stale_from_absent() {
        let selector: std::collections::HashMap<String, String> =
            [("gpu".to_string(), "a100".to_string())].into();

        assert_eq!(
            classify_unschedulable(&[], &selector),
            REASON_NO_MATCHING_LABEL
        );
        assert_eq!(
            classify_unschedulable(&[node("n1", &[("gpu", "a100")])], &selector),
            REASON_ALL_MATCHING_STALE,
        );
        assert_eq!(
            classify_unschedulable(&[node("n1", &[("gpu", "v100")])], &selector),
            REASON_NO_MATCHING_LABEL,
        );
    }

    /// Stages through a directory on this machine and reports every run as
    /// running.
    struct StagingBackend {
        dirs: helion_scheduler::backend::StageDirs,
    }

    impl helion_scheduler::backend::ComputeBackend for StagingBackend {
        fn submit(&self, _job: &JobRecord) -> Result<String, String> {
            Ok("h1".to_string())
        }
        fn poll(&self, _handle: &str) -> Result<BackendStatus, String> {
            Ok(BackendStatus::Running)
        }
        fn cancel(&self, _handle: &str) -> Result<(), String> {
            Ok(())
        }
        fn stage_dirs(&self) -> Option<helion_scheduler::backend::StageDirs> {
            Some(self.dirs.clone())
        }
    }

    #[tokio::test]
    async fn backend_dispatch_records_the_stage_directory() {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        let mut record = JobRecord::new("j1");
        record.spec = Some(helion_scheduler::record::JobSpec {
            backend: "fake".to_string(),
            outputs: vec![helion_scheduler::record::ArtifactBindingRecord {
                name: "MODEL".to_string(),
                local_path: Some("out/model.bin".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        });
        jobs.submit_record(record).unwrap();

        let mut backends = BackendRegistry::new();
        backends.register(
            "fake",
            Arc::new(StagingBackend {
                dirs: helion_scheduler::backend::StageDirs {
                    coordinator: root.path().to_path_buf(),
                    backend: root.path().to_path_buf(),
                },
            }),
        );
        let store = helion_artifacts::LocalStore::new(artifacts.path().to_str().unwrap())
            .await
            .unwrap();
        let source = Arc::new(FakeSource { nodes: vec![] });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let loop_ = DispatchLoop::new(
            Arc::clone(&jobs),
            scheduler,
            Arc::new(RecordingDispatcher::default()) as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_artifact_store(Arc::new(store))
        .with_backends(Arc::new(backends));

        loop_.dispatch_pending().await;
        // Stage-in and submit run on a spawned blocking task.
        tokio::time::timeout(Duration::from_secs(10), async {
            while jobs.get("j1").unwrap().backend_handle.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the backend handle was never stored");

        let job = jobs.get("j1").unwrap();
        let job_dir = root.path().join(backend_stage::job_dir_name(&job));
        let (dev, ino) = helion_artifacts::nofollow::dir_id(&job_dir).unwrap();
        assert_eq!(
            job.stage_dir,
            Some(helion_scheduler::record::StageDirRecord { dev, ino })
        );
    }

    // ── `from` resolution (#231) ─────────────────────────────────────

    /// Running workflow `wf-1` in which `b` takes input `IN` from output
    /// `OUT` of `a`, with `a` already `Completed` holding `resolved`.
    fn completed_upstream(
        jobs: &JobStore,
        backend: &str,
        resolved: Vec<helion_scheduler::record::ArtifactOutputRecord>,
    ) -> (tempfile::TempDir, Arc<WorkflowStore>) {
        use helion_scheduler::record::JobSpec;
        use helion_scheduler::workflow::{Workflow, WorkflowJob};

        let a = WorkflowJob::new("a").with_spec(JobSpec {
            outputs: vec![ArtifactBindingRecord {
                name: "OUT".to_string(),
                local_path: Some("out.bin".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let b = WorkflowJob::new("b").depends_on(["a"]).with_spec(JobSpec {
            backend: backend.to_string(),
            inputs: vec![ArtifactBindingRecord {
                name: "IN".to_string(),
                from: Some("a.OUT".to_string()),
                local_path: Some("in/data.bin".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let dir = tempdir().unwrap();
        let workflows = Arc::new(WorkflowStore::open(dir.path().join("wf.redb")).unwrap());
        workflows
            .submit(Workflow::new("wf-1", "p", "owner-1", 50, vec![a, b]))
            .unwrap();
        workflows.start("wf-1", jobs).unwrap();

        for status in [JobStatus::Dispatching, JobStatus::Running] {
            jobs.transition("wf-1/a", status, TransitionOptions::default())
                .unwrap();
        }
        assert!(jobs.set_resolved_outputs("wf-1/a", resolved).unwrap());
        jobs.transition("wf-1/a", JobStatus::Completed, TransitionOptions::default())
            .unwrap();
        workflows.on_job_completed("wf-1/a", JobStatus::Completed, jobs);
        (dir, workflows)
    }

    fn resolved_out(uri: &str, sha256: &str) -> helion_scheduler::record::ArtifactOutputRecord {
        helion_scheduler::record::ArtifactOutputRecord {
            name: "OUT".to_string(),
            uri: uri.to_string(),
            size: 3,
            sha256: Some(sha256.to_string()),
        }
    }

    fn node_loop(
        jobs: &Arc<JobStore>,
        dispatcher: &Arc<RecordingDispatcher>,
        workflows: Arc<WorkflowStore>,
    ) -> DispatchLoop {
        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        DispatchLoop::new(
            Arc::clone(jobs),
            scheduler,
            dispatcher.clone() as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_workflows(workflows)
    }

    #[tokio::test]
    async fn from_input_is_resolved_before_the_node_gets_it() {
        let jobs = new_store();
        let uri = "s3://b/jobs/wf-1/a/out.bin";
        let (_dir, workflows) = completed_upstream(&jobs, "", vec![resolved_out(uri, "abc")]);
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe([topics::ARTIFACT_DOWNLOADED]);

        node_loop(&jobs, &dispatcher, workflows)
            .with_event_bus(bus.clone())
            .dispatch_pending()
            .await;
        // The RPC fires on a spawned blocking task.
        tokio::time::timeout(Duration::from_secs(10), async {
            while dispatcher.seen.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the job was never sent to the node");

        let sent = dispatcher.seen.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        let input = &sent[0].spec.as_ref().unwrap().inputs[0];
        assert_eq!(input.uri.as_deref(), Some(uri));
        assert_eq!(input.sha256.as_deref(), Some("abc"));

        let stored = jobs.get("wf-1/b").unwrap().spec.unwrap().inputs.remove(0);
        assert_eq!(stored.uri.as_deref(), Some(uri));
        assert_eq!(stored.sha256.as_deref(), Some("abc"));
        assert_eq!(stored.from.as_deref(), Some("a.OUT"));

        assert_one_transfer(
            &mut sub,
            json!({"job_id": "wf-1/b", "uri": uri, "bytes": 0, "duration_ms": 0}),
        )
        .await;
    }

    /// Exactly one event arrives on `sub`, carrying `data`.
    async fn assert_one_transfer(sub: &mut helion_events::Subscription, data: serde_json::Value) {
        let event = tokio::time::timeout(Duration::from_secs(10), sub.recv())
            .await
            .expect("no transfer event")
            .unwrap();
        assert_eq!(event.data, data);
        tokio::time::timeout(Duration::from_millis(50), sub.recv())
            .await
            .expect_err("expected no second transfer event");
    }

    #[tokio::test]
    async fn transfer_event_failed_send_publishes_no_download() {
        let jobs = new_store();
        let uri = "s3://b/jobs/wf-1/a/out.bin";
        let (_dir, workflows) = completed_upstream(&jobs, "", vec![resolved_out(uri, "abc")]);
        let dispatcher = Arc::new(RecordingDispatcher {
            fail: true,
            ..Default::default()
        });
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe([topics::ARTIFACT_DOWNLOADED]);

        node_loop(&jobs, &dispatcher, workflows)
            .with_event_bus(bus.clone())
            .dispatch_pending()
            .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while jobs.get("wf-1/b").unwrap().status() != JobStatus::Failed {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the failed send never failed the job");

        tokio::time::timeout(Duration::from_millis(200), sub.recv())
            .await
            .expect_err("expected no artifact.downloaded event");
    }

    #[tokio::test]
    async fn from_input_is_staged_for_a_backend_job() {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        let store = helion_artifacts::LocalStore::new(artifacts.path().to_str().unwrap())
            .await
            .unwrap();
        let payload = b"upstream bytes".to_vec();
        let uri = store
            .put(
                "jobs/wf-1/a/out.bin",
                &mut std::io::Cursor::new(payload.clone()),
                Some(payload.len() as u64),
            )
            .await
            .unwrap();
        let sha256 = store.stat(&uri).await.unwrap().sha256;
        let (_dir, workflows) =
            completed_upstream(&jobs, "fake", vec![resolved_out(&uri.0, &sha256)]);

        let mut backends = BackendRegistry::new();
        backends.register(
            "fake",
            Arc::new(StagingBackend {
                dirs: helion_scheduler::backend::StageDirs {
                    coordinator: root.path().to_path_buf(),
                    backend: root.path().to_path_buf(),
                },
            }),
        );
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe([topics::ARTIFACT_DOWNLOADED]);
        let loop_ = node_loop(&jobs, &dispatcher, workflows)
            .with_artifact_store(Arc::new(store))
            .with_backends(Arc::new(backends))
            .with_event_bus(bus.clone());

        loop_.dispatch_pending().await;
        // Stage-in and submit run on a spawned blocking task.
        tokio::time::timeout(Duration::from_secs(10), async {
            while jobs.get("wf-1/b").unwrap().backend_handle.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the backend handle was never stored");

        let job = jobs.get("wf-1/b").unwrap();
        assert_eq!(
            job.spec.as_ref().unwrap().inputs[0].uri.as_deref(),
            Some(uri.0.as_str())
        );
        let staged = root
            .path()
            .join(backend_stage::job_dir_name(&job))
            .join("in/data.bin");
        assert_eq!(std::fs::read(staged).unwrap(), payload);

        assert_one_transfer(
            &mut sub,
            json!({"job_id": "wf-1/b", "uri": uri.0, "bytes": 0, "duration_ms": 0}),
        )
        .await;
    }

    #[tokio::test]
    async fn transfer_event_backend_upload_publishes_uploaded() {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        let mut record = JobRecord::new("j1");
        record.spec = Some(helion_scheduler::record::JobSpec {
            backend: "fake".to_string(),
            outputs: vec![helion_scheduler::record::ArtifactBindingRecord {
                name: "MODEL".to_string(),
                local_path: Some("out/model.bin".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        });
        jobs.submit_record(record).unwrap();

        let mut backends = BackendRegistry::new();
        backends.register(
            "fake",
            Arc::new(StagingBackend {
                dirs: helion_scheduler::backend::StageDirs {
                    coordinator: root.path().to_path_buf(),
                    backend: root.path().to_path_buf(),
                },
            }),
        );
        let store = helion_artifacts::LocalStore::new(artifacts.path().to_str().unwrap())
            .await
            .unwrap();
        let source = Arc::new(FakeSource { nodes: vec![] });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe([topics::ARTIFACT_UPLOADED]);
        let loop_ = DispatchLoop::new(
            Arc::clone(&jobs),
            scheduler,
            Arc::new(RecordingDispatcher::default()) as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_artifact_store(Arc::new(store))
        .with_backends(Arc::new(backends))
        .with_event_bus(bus.clone());

        loop_.dispatch_pending().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while jobs.get("j1").unwrap().backend_handle.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the backend handle was never stored");

        let job = jobs.get("j1").unwrap();
        let out = root
            .path()
            .join(backend_stage::job_dir_name(&job))
            .join("out/model.bin");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(&out, b"model").unwrap();

        loop_.apply_backend_status("j1", "h1", BackendStatus::Succeeded);
        let event = tokio::time::timeout(Duration::from_secs(10), sub.recv())
            .await
            .expect("no artifact.uploaded event")
            .unwrap();
        let uri = jobs.get("j1").unwrap().spec.unwrap().resolved_outputs[0]
            .uri
            .clone();
        assert_eq!(
            event.data,
            json!({"job_id": "j1", "uri": uri, "bytes": 5, "duration_ms": 0})
        );
        tokio::time::timeout(Duration::from_millis(50), sub.recv())
            .await
            .expect_err("expected no second artifact.uploaded event");
    }

    #[tokio::test]
    async fn unresolvable_from_fails_the_job_and_emits_ml_resolve_failed() {
        let jobs = new_store();
        let (_dir, workflows) = completed_upstream(&jobs, "", Vec::new());
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe([topics::ML_RESOLVE_FAILED]);
        let dispatcher = Arc::new(RecordingDispatcher::default());

        node_loop(&jobs, &dispatcher, Arc::clone(&workflows))
            .with_event_bus(bus.clone())
            .dispatch_pending()
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let job = jobs.get("wf-1/b").unwrap();
        assert_eq!(job.status(), JobStatus::Failed);
        let error = job.error.unwrap_or_default();
        assert!(error.contains("artifact resolution"), "{error}");
        assert!(dispatcher.calls.lock().unwrap().is_empty());

        let event = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .expect("no ml.resolve_failed event")
            .unwrap();
        assert_eq!(event.data["job_id"], "wf-1/b");
        assert_eq!(event.data["workflow_id"], "wf-1");
        assert_eq!(event.data["upstream"], "a");
        assert_eq!(event.data["output_name"], "OUT");
        assert!(!event.data["reason"].as_str().unwrap_or("").is_empty());
        tokio::time::timeout(Duration::from_millis(50), sub.recv())
            .await
            .expect_err("expected no second ml.resolve_failed event");

        assert_eq!(
            workflows.get("wf-1").unwrap().status(),
            helion_scheduler::workflow::WorkflowStatus::Failed
        );
    }

    // ── backend output upload (#233) ─────────────────────────────────

    /// Submits, and keeps the trait's default of no stage directory.
    struct PlainBackend;

    impl helion_scheduler::backend::ComputeBackend for PlainBackend {
        fn submit(&self, _job: &JobRecord) -> Result<String, String> {
            Ok("h1".to_string())
        }
        fn poll(&self, _handle: &str) -> Result<BackendStatus, String> {
            Ok(BackendStatus::Running)
        }
        fn cancel(&self, _handle: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// Stages, counts its calls and reports every run as running.
    struct CountingBackend {
        dirs: helion_scheduler::backend::StageDirs,
        submits: AtomicUsize,
        polls: AtomicUsize,
    }

    impl CountingBackend {
        fn new(root: &std::path::Path) -> Self {
            Self {
                dirs: stage_dirs_at(root),
                submits: AtomicUsize::new(0),
                polls: AtomicUsize::new(0),
            }
        }
    }

    impl helion_scheduler::backend::ComputeBackend for CountingBackend {
        fn submit(&self, _job: &JobRecord) -> Result<String, String> {
            self.submits.fetch_add(1, Ordering::SeqCst);
            Ok("h1".to_string())
        }
        fn poll(&self, _handle: &str) -> Result<BackendStatus, String> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            Ok(BackendStatus::Running)
        }
        fn cancel(&self, _handle: &str) -> Result<(), String> {
            Ok(())
        }
        fn stage_dirs(&self) -> Option<helion_scheduler::backend::StageDirs> {
            Some(self.dirs.clone())
        }
    }

    /// Stages and reports every run as succeeded.
    struct SucceededBackend {
        dirs: helion_scheduler::backend::StageDirs,
    }

    impl helion_scheduler::backend::ComputeBackend for SucceededBackend {
        fn submit(&self, _job: &JobRecord) -> Result<String, String> {
            Ok("h1".to_string())
        }
        fn poll(&self, _handle: &str) -> Result<BackendStatus, String> {
            Ok(BackendStatus::Succeeded)
        }
        fn cancel(&self, _handle: &str) -> Result<(), String> {
            Ok(())
        }
        fn stage_dirs(&self) -> Option<helion_scheduler::backend::StageDirs> {
            Some(self.dirs.clone())
        }
    }

    /// A store whose first `put` fails.
    struct FlakyStore {
        inner: LocalStore,
        failed: AtomicBool,
    }

    #[async_trait::async_trait]
    impl Store for FlakyStore {
        async fn put(
            &self,
            key: &str,
            reader: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            size: Option<u64>,
        ) -> helion_artifacts::Result<Uri> {
            if !self.failed.swap(true, Ordering::SeqCst) {
                return Err(ArtifactError::Other("store is down".to_string()));
            }
            self.inner.put(key, reader, size).await
        }
        async fn get(
            &self,
            uri: &Uri,
        ) -> helion_artifacts::Result<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>> {
            self.inner.get(uri).await
        }
        async fn stat(&self, uri: &Uri) -> helion_artifacts::Result<helion_artifacts::Metadata> {
            self.inner.stat(uri).await
        }
        async fn delete(&self, uri: &Uri) -> helion_artifacts::Result<()> {
            self.inner.delete(uri).await
        }
    }

    /// A store whose `put` waits for a permit of `gate`.
    struct GatedStore {
        inner: LocalStore,
        gate: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait::async_trait]
    impl Store for GatedStore {
        async fn put(
            &self,
            key: &str,
            reader: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            size: Option<u64>,
        ) -> helion_artifacts::Result<Uri> {
            let _permit = self.gate.acquire().await.unwrap();
            self.inner.put(key, reader, size).await
        }
        async fn get(
            &self,
            uri: &Uri,
        ) -> helion_artifacts::Result<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>> {
            self.inner.get(uri).await
        }
        async fn stat(&self, uri: &Uri) -> helion_artifacts::Result<helion_artifacts::Metadata> {
            self.inner.stat(uri).await
        }
        async fn delete(&self, uri: &Uri) -> helion_artifacts::Result<()> {
            self.inner.delete(uri).await
        }
    }

    fn stage_dirs_at(root: &std::path::Path) -> helion_scheduler::backend::StageDirs {
        helion_scheduler::backend::StageDirs {
            coordinator: root.to_path_buf(),
            backend: root.to_path_buf(),
        }
    }

    async fn local_store(dir: &std::path::Path) -> LocalStore {
        LocalStore::new(dir.to_str().unwrap()).await.unwrap()
    }

    fn submit_backend_job(
        jobs: &JobStore,
        id: &str,
        inputs: Vec<ArtifactBindingRecord>,
        outputs: Vec<ArtifactBindingRecord>,
    ) {
        let mut record = JobRecord::new(id);
        record.spec = Some(helion_scheduler::record::JobSpec {
            backend: "fake".to_string(),
            inputs,
            outputs,
            ..Default::default()
        });
        jobs.submit_record(record).unwrap();
    }

    fn model_output() -> Vec<ArtifactBindingRecord> {
        vec![ArtifactBindingRecord {
            name: "MODEL".to_string(),
            local_path: Some("out/model.bin".to_string()),
            ..Default::default()
        }]
    }

    /// A loop whose one backend is `fake`. A second one over the same `jobs`
    /// stands for a restarted coordinator.
    fn backend_loop(
        jobs: &Arc<JobStore>,
        backend: Arc<dyn helion_scheduler::backend::ComputeBackend>,
        store: Arc<dyn Store>,
    ) -> DispatchLoop {
        let mut backends = BackendRegistry::new();
        backends.register("fake", backend);
        let source = Arc::new(FakeSource { nodes: vec![] });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        DispatchLoop::new(
            Arc::clone(jobs),
            scheduler,
            Arc::new(RecordingDispatcher::default()) as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_artifact_store(store)
        .with_backends(Arc::new(backends))
    }

    /// Dispatches what is pending and waits until job `id` holds its handle.
    async fn submit_and_wait(loop_: &DispatchLoop, id: &str) {
        loop_.dispatch_pending().await;
        wait_until("the backend handle", || {
            !loop_.jobs.get(id).unwrap().backend_handle.is_empty()
        })
        .await;
    }

    fn write_model(root: &std::path::Path, jobs: &JobStore, id: &str) {
        let out = root
            .join(backend_stage::job_dir_name(&jobs.get(id).unwrap()))
            .join("out/model.bin");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(&out, b"model").unwrap();
    }

    fn status_of(jobs: &JobStore, id: &str) -> JobStatus {
        jobs.get(id).unwrap().status()
    }

    fn upload_error_count(loop_: &DispatchLoop, id: &str, handle: &str) -> Option<u32> {
        let map = loop_.upload_errors.lock().unwrap();
        map.get(&(id.to_string(), handle.to_string()))
            .map(|e| e.count)
    }

    /// One error short of giving up, the first of them `age` old.
    fn seed_upload_errors(loop_: &DispatchLoop, id: &str, handle: &str, age: Duration) {
        let first = std::time::Instant::now()
            .checked_sub(age)
            .expect("monotonic clock younger than the age");
        loop_.upload_errors.lock().unwrap().insert(
            (id.to_string(), handle.to_string()),
            PollErrors {
                count: 9,
                first,
                last_err: String::new(),
            },
        );
    }

    /// An age at which the give-up window has passed.
    const PAST_WINDOW: Duration = POLL_ERROR_GIVE_UP_AFTER.saturating_add(Duration::from_secs(1));

    /// Job `j1`, submitted by one loop, then a loop over the same records
    /// whose backend has no stage directory.
    async fn restarted_without_stage_dir() -> (DispatchLoop, [tempfile::TempDir; 2]) {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        submit_backend_job(&jobs, "j1", vec![], model_output());
        let first = backend_loop(
            &jobs,
            Arc::new(StagingBackend {
                dirs: stage_dirs_at(root.path()),
            }),
            Arc::new(local_store(artifacts.path()).await),
        );
        submit_and_wait(&first, "j1").await;
        let second = backend_loop(
            &jobs,
            Arc::new(PlainBackend),
            Arc::new(local_store(artifacts.path()).await),
        );
        (second, [root, artifacts])
    }

    #[tokio::test]
    async fn finished_job_without_stage_dir_after_restart_stays_running() {
        let (loop_, _dirs) = restarted_without_stage_dir().await;

        loop_.apply_backend_status("j1", "h1", BackendStatus::Succeeded);

        let job = loop_.jobs.get("j1").unwrap();
        assert_eq!(job.status(), JobStatus::Running);
        assert!(job.backend_finished);
        assert_eq!(upload_error_count(&loop_, "j1", "h1"), Some(1));
    }

    #[tokio::test]
    async fn finished_job_without_stage_dir_fails_after_window() {
        let (loop_, _dirs) = restarted_without_stage_dir().await;
        seed_upload_errors(&loop_, "j1", "h1", PAST_WINDOW);

        loop_.apply_backend_status("j1", "h1", BackendStatus::Succeeded);

        let job = loop_.jobs.get("j1").unwrap();
        assert_eq!(job.status(), JobStatus::Failed);
        let error = job.error.unwrap_or_default();
        assert!(error.contains("outputs not uploaded"), "{error}");
    }

    #[tokio::test]
    async fn finished_job_without_stage_dir_stays_running_inside_the_window() {
        let (loop_, _dirs) = restarted_without_stage_dir().await;
        seed_upload_errors(&loop_, "j1", "h1", Duration::ZERO);

        loop_.apply_backend_status("j1", "h1", BackendStatus::Succeeded);

        assert_eq!(status_of(&loop_.jobs, "j1"), JobStatus::Running);
        assert_eq!(upload_error_count(&loop_, "j1", "h1"), Some(10));
    }

    #[tokio::test]
    async fn upload_error_count_is_per_backend_handle() {
        let (loop_, _dirs) = restarted_without_stage_dir().await;
        seed_upload_errors(&loop_, "j1", "h0", PAST_WINDOW);

        loop_.apply_backend_status("j1", "h1", BackendStatus::Succeeded);

        assert_eq!(status_of(&loop_.jobs, "j1"), JobStatus::Running);
        assert_eq!(upload_error_count(&loop_, "j1", "h1"), Some(1));
    }

    #[tokio::test]
    async fn stage_in_failure_fails_job_without_submit() {
        use helion_artifacts::KeyUrier as _;

        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        let store = local_store(artifacts.path()).await;
        let missing = store.uri_for_key("jobs/none/x").unwrap();
        let input = ArtifactBindingRecord {
            name: "IN".to_string(),
            uri: Some(missing.0),
            local_path: Some("in/x".to_string()),
            ..Default::default()
        };
        submit_backend_job(&jobs, "j1", vec![input], vec![]);
        let backend = Arc::new(CountingBackend::new(root.path()));
        let loop_ = backend_loop(&jobs, backend.clone(), Arc::new(store));

        loop_.dispatch_pending().await;
        wait_until("the job to fail", || {
            status_of(&jobs, "j1") == JobStatus::Failed
        })
        .await;

        let error = jobs.get("j1").unwrap().error.unwrap_or_default();
        assert!(error.contains("stage-in failed"), "{error}");
        assert_eq!(backend.submits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn job_with_missing_output_fails_and_is_never_completed() {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        submit_backend_job(&jobs, "j1", vec![], model_output());
        let loop_ = backend_loop(
            &jobs,
            Arc::new(StagingBackend {
                dirs: stage_dirs_at(root.path()),
            }),
            Arc::new(local_store(artifacts.path()).await),
        );
        submit_and_wait(&loop_, "j1").await;

        loop_.apply_backend_status("j1", "h1", BackendStatus::Succeeded);
        wait_until("the job to end", || status_of(&jobs, "j1").is_terminal()).await;

        let job = jobs.get("j1").unwrap();
        assert_eq!(job.status(), JobStatus::Failed);
        let error = job.error.unwrap_or_default();
        assert!(error.contains("outputs not uploaded"), "{error}");
    }

    #[tokio::test]
    async fn success_with_outputs_records_them_then_completes() {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        submit_backend_job(&jobs, "j1", vec![], model_output());
        let loop_ = backend_loop(
            &jobs,
            Arc::new(StagingBackend {
                dirs: stage_dirs_at(root.path()),
            }),
            Arc::new(local_store(artifacts.path()).await),
        );
        submit_and_wait(&loop_, "j1").await;
        write_model(root.path(), &jobs, "j1");

        loop_.apply_backend_status("j1", "h1", BackendStatus::Succeeded);
        wait_until("the job to complete", || {
            status_of(&jobs, "j1") == JobStatus::Completed
        })
        .await;

        let outputs = jobs.get("j1").unwrap().spec.unwrap().resolved_outputs;
        assert_eq!(outputs.len(), 1);
        assert!(
            outputs[0].uri.ends_with("jobs/j1/out/model.bin"),
            "{}",
            outputs[0].uri
        );
    }

    #[tokio::test]
    async fn restart_after_success_retries_upload_without_polling() {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        submit_backend_job(&jobs, "j1", vec![], model_output());
        let first = backend_loop(
            &jobs,
            Arc::new(StagingBackend {
                dirs: stage_dirs_at(root.path()),
            }),
            Arc::new(local_store(artifacts.path()).await),
        );
        submit_and_wait(&first, "j1").await;
        write_model(root.path(), &jobs, "j1");
        jobs.transition("j1", JobStatus::Running, TransitionOptions::default())
            .unwrap();
        assert!(jobs.mark_backend_finished("j1", "h1").unwrap());

        let backend = Arc::new(CountingBackend::new(root.path()));
        let second = backend_loop(
            &jobs,
            backend.clone(),
            Arc::new(local_store(artifacts.path()).await),
        );
        second.poll_backends(&mut HashMap::new()).await;
        wait_until("the job to complete", || {
            status_of(&jobs, "j1") == JobStatus::Completed
        })
        .await;

        assert_eq!(backend.polls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn transient_upload_error_is_retried() {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        submit_backend_job(&jobs, "j1", vec![], model_output());
        let store = FlakyStore {
            inner: local_store(artifacts.path()).await,
            failed: AtomicBool::new(false),
        };
        let loop_ = backend_loop(
            &jobs,
            Arc::new(StagingBackend {
                dirs: stage_dirs_at(root.path()),
            }),
            Arc::new(store),
        );
        submit_and_wait(&loop_, "j1").await;
        write_model(root.path(), &jobs, "j1");

        loop_.apply_backend_status("j1", "h1", BackendStatus::Succeeded);
        // A second upload is ignored until the first one's guard has dropped.
        wait_until("the upload error to be counted", || {
            upload_error_count(&loop_, "j1", "h1").is_some()
                && loop_.finalizing.lock().unwrap().is_empty()
        })
        .await;
        assert_eq!(status_of(&jobs, "j1"), JobStatus::Running);

        loop_.poll_backends(&mut HashMap::new()).await;
        wait_until("the job to complete", || {
            status_of(&jobs, "j1") == JobStatus::Completed
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn slow_upload_does_not_hold_other_polls() {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        submit_backend_job(&jobs, "a", vec![], model_output());
        submit_backend_job(&jobs, "b", vec![], vec![]);
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let store = GatedStore {
            inner: local_store(artifacts.path()).await,
            gate: Arc::clone(&gate),
        };
        let loop_ = backend_loop(
            &jobs,
            Arc::new(SucceededBackend {
                dirs: stage_dirs_at(root.path()),
            }),
            Arc::new(store),
        );
        submit_and_wait(&loop_, "a").await;
        submit_and_wait(&loop_, "b").await;
        write_model(root.path(), &jobs, "a");

        // Opens the gate even if the upload runs inline, so this cannot hang.
        let opener = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            gate.add_permits(16);
        });
        loop_.poll_backends(&mut HashMap::new()).await;
        assert_eq!(status_of(&jobs, "b"), JobStatus::Completed);
        assert_ne!(status_of(&jobs, "a"), JobStatus::Completed);

        wait_until("job a to complete", || {
            status_of(&jobs, "a") == JobStatus::Completed
        })
        .await;
        opener.join().unwrap();
    }

    #[tokio::test]
    async fn a_restarted_coordinator_completes_the_in_flight_job() {
        use crate::coordinator_server::CoordinatorServer;
        use crate::PeerAuth;
        use helion_proto::coordinator_service_server::CoordinatorService;

        let dir = tempdir().unwrap();
        let path = dir.path().join("jobs.redb");
        {
            let before = JobStore::open(&path).unwrap();
            seed_in_flight(&before, JobRecord::new("j1"), "n1");
        }

        let jobs = Arc::new(JobStore::open(&path).unwrap());
        jobs.restore().unwrap();
        let outcome = helion_scheduler::recovery::recover_non_terminal_jobs(&jobs, "restart");
        assert_eq!(outcome.adopted, 1);
        let source = split_source(vec![node("n1", &[])], vec![node("n1", &[])], &["n1"]);
        let (loop_, dispatcher) = adopting_loop(&jobs, source, Ok(()), Duration::ZERO);

        loop_.adopt_in_flight();
        wait_until("the send", || dispatcher.call_count() >= 1).await;

        let mut request = tonic::Request::new(helion_proto::JobResult {
            job_id: "j1".into(),
            node_id: "n1".into(),
            success: true,
            ..Default::default()
        });
        request.extensions_mut().insert(PeerAuth {
            tls: true,
            node_cn: Some("n1".to_string()),
        });
        CoordinatorServer::new(jobs.clone())
            .report_result(request)
            .await
            .unwrap();

        assert_eq!(jobs.get("j1").unwrap().status(), JobStatus::Completed);
    }

    // ── in-flight cap and Lost slots (#60) ──────────────────────────

    type SubmitHook = Box<dyn Fn(&JobRecord) + Send + Sync>;

    /// Records every submit and cancel, and answers every poll with `answer`.
    struct SlotBackend {
        submitted: Mutex<Vec<JobRecord>>,
        cancelled: Mutex<Vec<String>>,
        answer: Mutex<Result<BackendStatus, String>>,
        /// Runs inside `submit`, before it returns the handle.
        on_submit: Option<SubmitHook>,
    }

    impl SlotBackend {
        fn new(on_submit: Option<SubmitHook>) -> Arc<Self> {
            Arc::new(Self {
                submitted: Mutex::new(Vec::new()),
                cancelled: Mutex::new(Vec::new()),
                answer: Mutex::new(Ok(BackendStatus::Running)),
                on_submit,
            })
        }

        fn submits(&self) -> usize {
            self.submitted.lock().unwrap().len()
        }
    }

    impl helion_scheduler::backend::ComputeBackend for SlotBackend {
        fn submit(&self, job: &JobRecord) -> Result<String, String> {
            self.submitted.lock().unwrap().push(job.clone());
            if let Some(hook) = &self.on_submit {
                hook(job);
            }
            Ok("h1".to_string())
        }
        fn poll(&self, _handle: &str) -> Result<BackendStatus, String> {
            self.answer.lock().unwrap().clone()
        }
        fn cancel(&self, handle: &str) -> Result<(), String> {
            self.cancelled.lock().unwrap().push(handle.to_string());
            Ok(())
        }
    }

    /// A loop over backend `fake`, which takes at most `cap` jobs at once.
    fn capped_loop(jobs: &Arc<JobStore>, backend: &Arc<SlotBackend>, cap: usize) -> DispatchLoop {
        let mut backends = BackendRegistry::new();
        backends.register_with_cap("fake", backend.clone(), cap);
        let source = Arc::new(FakeSource { nodes: vec![] });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        DispatchLoop::new(
            Arc::clone(jobs),
            scheduler,
            Arc::new(RecordingDispatcher::default()) as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_backends(Arc::new(backends))
    }

    /// The ids of `ids` that are still `Pending`.
    fn still_pending<'a>(jobs: &JobStore, ids: &[&'a str]) -> Vec<&'a str> {
        ids.iter()
            .copied()
            .filter(|id| status_of(jobs, id) == JobStatus::Pending)
            .collect()
    }

    fn slot_released(jobs: &JobStore, id: &str) -> bool {
        jobs.get(id).unwrap().backend_slot_released
    }

    #[tokio::test]
    async fn capped_backend_takes_the_next_job_only_after_one_ends() {
        let jobs = new_store();
        let ids = ["a", "b", "c"];
        for id in ids {
            submit_backend_job(&jobs, id, vec![], vec![]);
        }
        let backend = SlotBackend::new(None);
        let loop_ = capped_loop(&jobs, &backend, 2);

        loop_.dispatch_pending().await;
        let waiting = still_pending(&jobs, &ids);
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        wait_until("two handles", || {
            ids.iter()
                .filter(|id| !jobs.get(id).unwrap().backend_handle.is_empty())
                .count()
                == 2
        })
        .await;
        loop_.dispatch_pending().await;
        assert_eq!(still_pending(&jobs, &ids), waiting);

        let ended = ids.into_iter().find(|id| !waiting.contains(id)).unwrap();
        loop_.apply_backend_status(ended, "h1", BackendStatus::Succeeded);
        assert_eq!(status_of(&jobs, ended), JobStatus::Completed);
        loop_.dispatch_pending().await;
        assert!(still_pending(&jobs, &ids).is_empty());
        wait_until("the third submit", || backend.submits() == 3).await;
    }

    #[tokio::test]
    async fn full_backend_holds_back_no_other_job() {
        let jobs = new_store();
        let submit = |id: &str, backend: &str, priority: u32| {
            let mut record = JobRecord::new(id);
            record.priority = priority;
            record.spec = Some(helion_scheduler::record::JobSpec {
                backend: backend.to_string(),
                ..Default::default()
            });
            jobs.submit_record(record).unwrap();
        };
        let full = SlotBackend::new(None);
        let other = SlotBackend::new(None);
        let mut backends = BackendRegistry::new();
        backends.register_with_cap("full", full.clone(), 1);
        backends.register_with_cap("other", other.clone(), 1);
        let source = Arc::new(FakeSource {
            nodes: vec![node("n1", &[])],
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let loop_ = DispatchLoop::new(
            Arc::clone(&jobs),
            scheduler,
            Arc::new(RecordingDispatcher::default()) as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_backends(Arc::new(backends));
        submit("holder", "full", 50);
        loop_.dispatch_pending().await;

        submit("waits", "full", 90);
        submit("elsewhere", "other", 10);
        submit("on-node", "", 10);
        loop_.dispatch_pending().await;

        assert_eq!(status_of(&jobs, "waits"), JobStatus::Pending);
        assert_ne!(status_of(&jobs, "elsewhere"), JobStatus::Pending);
        assert_ne!(status_of(&jobs, "on-node"), JobStatus::Pending);
    }

    #[tokio::test]
    async fn pending_job_holding_a_handle_is_not_submitted() {
        let jobs = new_store();
        submit_backend_job(&jobs, "j1", vec![], vec![]);
        let backend = SlotBackend::new(None);
        let loop_ = capped_loop(&jobs, &backend, 1);
        let mut record = jobs.get("j1").unwrap();
        record.backend_handle = "h0".to_string();

        assert!(!loop_.route_to_backend(&record, "fake"));

        assert_eq!(status_of(&jobs, "j1"), JobStatus::Pending);
        assert_eq!(backend.submits(), 0);
    }

    #[tokio::test]
    async fn submit_gets_the_record_of_this_dispatch_attempt() {
        let jobs = new_store();
        submit_backend_job(&jobs, "j1", vec![], vec![]);
        let backend = SlotBackend::new(None);
        let loop_ = capped_loop(&jobs, &backend, 1);

        submit_and_wait(&loop_, "j1").await;

        let sent = backend.submitted.lock().unwrap()[0].clone();
        assert!(sent.dispatched_at_nanos.is_some());
        assert_eq!(
            sent.dispatched_at_nanos,
            jobs.get("j1").unwrap().dispatched_at_nanos
        );
    }

    #[tokio::test]
    async fn lost_job_keeps_its_slot_from_the_next_job() {
        let jobs = new_store();
        submit_backend_job(&jobs, "a", vec![], vec![]);
        let backend = SlotBackend::new(None);
        let loop_ = capped_loop(&jobs, &backend, 1);
        submit_and_wait(&loop_, "a").await;
        jobs.mark_lost("a", "gone").unwrap();
        assert_eq!(jobs.lost_slot_holders().len(), 1);

        submit_backend_job(&jobs, "b", vec![], vec![]);
        loop_.dispatch_pending().await;

        assert_eq!(status_of(&jobs, "b"), JobStatus::Pending);
        assert_eq!(backend.submits(), 1);
    }

    #[tokio::test]
    async fn poll_frees_a_lost_slot_only_once_the_run_has_ended() {
        let cases = [
            (Ok(BackendStatus::Succeeded), true),
            (Ok(BackendStatus::Failed("boom".to_string())), true),
            (Ok(BackendStatus::Cancelled), true),
            (Ok(BackendStatus::Running), false),
            (Err("unreachable".to_string()), false),
        ];
        for (answer, freed) in cases {
            let jobs = new_store();
            submit_backend_job(&jobs, "j1", vec![], vec![]);
            let backend = SlotBackend::new(None);
            let loop_ = capped_loop(&jobs, &backend, 1);
            submit_and_wait(&loop_, "j1").await;
            jobs.mark_lost("j1", "gone").unwrap();
            *backend.answer.lock().unwrap() = answer.clone();

            loop_.poll_backends(&mut HashMap::new()).await;

            assert_eq!(slot_released(&jobs, "j1"), freed, "{answer:?}");
            assert_eq!(status_of(&jobs, "j1"), JobStatus::Lost, "{answer:?}");
        }
    }

    #[tokio::test]
    async fn orphan_run_of_a_lost_job_is_cancelled_and_frees_the_slot() {
        let jobs = new_store();
        submit_backend_job(&jobs, "j1", vec![], vec![]);
        let store = Arc::clone(&jobs);
        let backend = SlotBackend::new(Some(Box::new(move |job: &JobRecord| {
            store.mark_lost(&job.id, "gone").unwrap();
        })));
        let loop_ = capped_loop(&jobs, &backend, 1);

        loop_.dispatch_pending().await;
        wait_until("the slot to be freed", || slot_released(&jobs, "j1")).await;

        assert_eq!(*backend.cancelled.lock().unwrap(), vec!["h1"]);
    }

    /// A store whose `get`, which stage-in reads inputs through, first marks
    /// job `j1` lost.
    struct LosingStore {
        inner: LocalStore,
        jobs: Arc<JobStore>,
    }

    #[async_trait::async_trait]
    impl Store for LosingStore {
        async fn put(
            &self,
            key: &str,
            reader: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            size: Option<u64>,
        ) -> helion_artifacts::Result<Uri> {
            self.inner.put(key, reader, size).await
        }
        async fn get(
            &self,
            uri: &Uri,
        ) -> helion_artifacts::Result<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>> {
            self.jobs.mark_lost("j1", "gone").unwrap();
            self.inner.get(uri).await
        }
        async fn stat(&self, uri: &Uri) -> helion_artifacts::Result<helion_artifacts::Metadata> {
            self.inner.stat(uri).await
        }
        async fn delete(&self, uri: &Uri) -> helion_artifacts::Result<()> {
            self.inner.delete(uri).await
        }
    }

    #[tokio::test]
    async fn job_lost_during_stage_in_frees_its_slot_without_a_submit() {
        let jobs = new_store();
        let root = tempdir().unwrap();
        let artifacts = tempdir().unwrap();
        let inner = local_store(artifacts.path()).await;
        let uri = inner
            .put("jobs/up/x", &mut &b"data"[..], Some(4))
            .await
            .unwrap();
        let input = ArtifactBindingRecord {
            name: "IN".to_string(),
            uri: Some(uri.0),
            local_path: Some("in/x".to_string()),
            ..Default::default()
        };
        submit_backend_job(&jobs, "j1", vec![input], vec![]);
        let backend = Arc::new(CountingBackend::new(root.path()));
        let store = LosingStore {
            inner,
            jobs: Arc::clone(&jobs),
        };
        let loop_ = backend_loop(&jobs, backend.clone(), Arc::new(store));

        loop_.dispatch_pending().await;
        wait_until("the slot to be freed", || slot_released(&jobs, "j1")).await;

        assert_eq!(status_of(&jobs, "j1"), JobStatus::Lost);
        assert_eq!(backend.submits.load(Ordering::SeqCst), 0);
    }

    // ── services (#304) ──────────────────────────────────────────────

    fn one_gpu_job(id: &str) -> JobRecord {
        let mut record = JobRecord::new(id);
        record.spec = Some(helion_scheduler::record::JobSpec {
            resources: Some(helion_scheduler::record::ResourceRequestRecord {
                gpus: 1,
                ..Default::default()
            }),
            ..Default::default()
        });
        record
    }

    /// Takes a pending record to `Running` on `n1`, then through `then`.
    fn run_on_n1(jobs: &JobStore, record: JobRecord, then: &[JobStatus]) {
        let id = record.id.clone();
        seed_in_flight(jobs, record, "n1");
        for status in [JobStatus::Running].iter().chain(then) {
            jobs.transition(&id, *status, TransitionOptions::default())
                .unwrap();
        }
    }

    #[tokio::test]
    async fn running_gpu_service_keeps_its_gpu_from_the_next_job() {
        let jobs = new_store();
        run_on_n1(&jobs, one_gpu_job("svc"), &[JobStatus::ServeReady]);
        assert!(jobs.get("svc").unwrap().service_running());
        jobs.submit_record(one_gpu_job("j1")).unwrap();
        let mut n1 = node("n1", &[]);
        n1.total_gpus = 1;
        let source = Arc::new(FakeSource { nodes: vec![n1] });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let loop_ = DispatchLoop::new(
            jobs.clone(),
            scheduler,
            Arc::new(RecordingDispatcher::default()) as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        );

        loop_.dispatch_pending().await;

        assert_eq!(status_of(&jobs, "j1"), JobStatus::Pending);
    }

    /// A loop whose node `n1` may return while `source` says so, with an
    /// endpoint registered for job `svc` on it.
    fn service_loop(
        jobs: &Arc<JobStore>,
        source: Arc<SplitSource>,
    ) -> (DispatchLoop, Arc<ServiceRegistry>) {
        let services = Arc::new(ServiceRegistry::new());
        services.upsert(helion_scheduler::service_registry::ServiceEndpoint {
            job_id: "svc".to_string(),
            node_id: "n1".to_string(),
            address: "n1".to_string(),
            port: 8080,
            health_path: "/healthz".to_string(),
            ready: true,
            updated_at: std::time::SystemTime::now(),
            owner_principal: String::new(),
        });
        let scheduler = Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let loop_ = DispatchLoop::new(
            Arc::clone(jobs),
            scheduler,
            Arc::new(RecordingDispatcher::default()) as Arc<dyn NodeDispatcher + Send + Sync>,
            Duration::from_secs(60),
        )
        .with_services(Arc::clone(&services));
        (loop_, services)
    }

    #[tokio::test]
    async fn cancelled_service_job_loses_its_endpoint() {
        let jobs = new_store();
        run_on_n1(&jobs, JobRecord::new("svc"), &[]);
        let (loop_, services) = service_loop(&jobs, one_healthy_node());
        loop_.dispatch_pending().await;
        assert_eq!(services.snapshot().len(), 1);

        jobs.cancel_job("svc", "stop").unwrap();
        loop_.dispatch_pending().await;

        assert!(services.snapshot().is_empty());
    }

    #[tokio::test]
    async fn service_on_a_revoked_node_is_marked_ended_and_loses_its_endpoint() {
        let jobs = new_store();
        run_on_n1(&jobs, JobRecord::new("svc"), &[JobStatus::ServeReady]);
        let source = one_healthy_node();
        let (loop_, services) = service_loop(&jobs, source.clone());
        loop_.dispatch_pending().await;
        assert_eq!(services.snapshot().len(), 1);

        source.may_return.lock().unwrap().clear();
        loop_.dispatch_pending().await;

        assert!(services.snapshot().is_empty());
        assert!(jobs.get("svc").unwrap().service_ended_at_nanos.is_some());
    }
}
