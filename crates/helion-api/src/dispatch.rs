//! The dispatch *loop* (#77) — periodic polling of `JobStore` for pending
//! jobs, workflow-eligibility gating, node selection, the
//! pending→scheduled→dispatching transitions, and firing the gRPC
//! `Dispatch` RPC. Ported from `internal/cluster/dispatch.go`'s
//! `DispatchLoop`/`dispatchPending`.
//!
//! Deferred, matching `helion-scheduler`'s lib.rs doc comment for why each
//! piece isn't ported here:
//! - **Artifact-reference resolution** (`ResolveJobInputs`/
//!   `workflow_resolve.go`/`job_update_inputs.go`'s `UpdateResolvedInputs`):
//!   jobs dispatch with `spec.inputs` exactly as recorded — `from:`
//!   references are not rewritten to concrete upstream URIs here. That
//!   rewrite lands with the follow-up tracking workflow parameter
//!   substitution / artifact resolution (#76). Because of this, the
//!   `ml.resolve_failed` event (which only fires on a resolution failure)
//!   and the per-`Input` `artifact.downloaded` emit in `sendToNode` (which
//!   walks `job.Inputs` post-resolution) stay unwired here too — #111 wires
//!   the `EventBus` itself but there's no resolver call site yet to
//!   publish from. Both land alongside #76's resolver port.
//! - **Live event-bus publishing for `job.unschedulable` + the
//!   `job.completed`/`job.failed` re-trigger** (#111): now wired — see
//!   [`DispatchLoop::with_event_bus`]. `tracing` spans remain alongside the
//!   publish calls, not as a substitute for them.
//! - **Retry backoff window**: `JobStore::retry_if_eligible` computes a
//!   delay but does not yet persist a `retry_after` timestamp onto
//!   `JobRecord` for this loop to check before re-picking a retrying job
//!   (see that method in `store.rs`) — out of scope here.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use helion_events::{topics, Event, EventBus};
use helion_scheduler::backend::BackendRegistry;
use helion_scheduler::node_record::NodeRecord;
use helion_scheduler::recovery::NodeDispatcher;
use helion_scheduler::scheduler::{Scheduler, SchedulerError};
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
}

impl DispatchLoop {
    pub fn new(
        jobs: Arc<JobStore>,
        scheduler: Arc<Scheduler>,
        dispatcher: Arc<dyn NodeDispatcher + Send + Sync>,
        interval: Duration,
    ) -> Self {
        Self { jobs, workflows: None, scheduler, dispatcher, interval, event_bus: None, backends: None }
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
    /// attached (mirrors `Run` spawning `runEventTrigger`).
    pub async fn run(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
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
    /// The backend's handle is not persisted and `poll`/`cancel` are not
    /// called yet; the next slice adds a handle field on `JobRecord`, the
    /// poll loop and cancel.
    fn route_to_backend(&self, job: &helion_scheduler::record::JobRecord, name: &str) {
        let backend = self.backends.as_ref().and_then(|r| r.get(name));
        let Some(backend) = backend else {
            tracing::warn!(job_id = %job.id, backend = name, "dispatch: backend unavailable, job stays pending");
            if job.unschedulable_reason.as_deref() != Some(REASON_BACKEND_UNAVAILABLE) {
                if let Err(err) =
                    self.jobs.set_unschedulable_reason(&job.id, Some(REASON_BACKEND_UNAVAILABLE))
                {
                    tracing::warn!(job_id = %job.id, %err, "dispatch: persist unschedulable reason failed");
                }
            }
            return;
        };

        if job.unschedulable_reason.is_some() {
            if let Err(err) = self.jobs.set_unschedulable_reason(&job.id, None) {
                tracing::warn!(job_id = %job.id, %err, "dispatch: clear unschedulable reason failed");
            }
        }

        let opts = TransitionOptions::default();
        if let Err(err) = self.jobs.transition(&job.id, JobStatus::Scheduled, opts.clone()) {
            tracing::warn!(job_id = %job.id, %err, "dispatch: schedule transition failed");
            return;
        }
        if let Err(err) = self.jobs.transition(&job.id, JobStatus::Dispatching, opts) {
            tracing::warn!(job_id = %job.id, %err, "dispatch: dispatching transition failed");
            return;
        }

        let jobs = Arc::clone(&self.jobs);
        let job = job.clone();
        let name = name.to_string();
        tokio::task::spawn_blocking(move || match backend.submit(&job) {
            Ok(handle) => {
                tracing::info!(job_id = %job.id, backend = %name, handle, "job submitted to backend");
            }
            Err(e) => {
                tracing::warn!(job_id = %job.id, backend = %name, err = %e, "dispatch: backend submit failed");
                let _ = jobs.transition(
                    &job.id,
                    JobStatus::Failed,
                    TransitionOptions {
                        err_msg: Some(format!("backend {name} submit failed: {e}")),
                        ..Default::default()
                    },
                );
            }
        });
    }

    /// One dispatch pass. Mirrors `dispatchPending` (minus the artifact
    /// resolution and event-publishing steps — see module doc comment).
    async fn dispatch_pending(&self) {
        self.scheduler.set_node_usage(compute_node_usage(&self.jobs.non_terminal()));

        let eligible = self.build_eligible_set();

        for job in self.jobs.pending_by_priority() {
            let spec = job.spec.as_ref();
            let workflow_id = spec.and_then(|s| s.workflow_id.as_deref());
            if let Some(workflow_id) = workflow_id {
                if !workflow_id.is_empty() {
                    let is_eligible =
                        eligible.as_ref().map(|e| e.contains(&job.id)).unwrap_or(false);
                    if !is_eligible {
                        continue;
                    }
                }
            }

            if let Some(name) = spec.map(|s| s.backend.as_str()).filter(|b| !b.is_empty()) {
                self.route_to_backend(&job, name);
                continue;
            }

            let empty_selector = std::collections::HashMap::new();
            let selector = spec.map(|s| &s.node_selector).unwrap_or(&empty_selector);
            let gpus = spec.and_then(|s| s.resources.as_ref()).map(|r| r.gpus).unwrap_or(0);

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
                        if let Err(err) =
                            self.jobs.set_unschedulable_reason(&job.id, Some(REASON_NO_HEALTHY_NODE))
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

            let opts = TransitionOptions { node_id: Some(node.node_id.clone()), ..Default::default() };
            if let Err(err) = self.jobs.transition(&job.id, JobStatus::Scheduled, opts.clone()) {
                tracing::warn!(job_id = %job.id, %err, "dispatch: schedule transition failed");
                continue;
            }
            if let Err(err) = self.jobs.transition(&job.id, JobStatus::Dispatching, opts) {
                tracing::warn!(job_id = %job.id, %err, "dispatch: dispatching transition failed");
                continue;
            }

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
            tokio::task::spawn_blocking(move || {
                send_to_node(&jobs, dispatcher.as_ref(), &node, &job);
            });
            tracing::debug!(job_id, node_id, node_addr, "dispatch: rpc fired");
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

/// Sends `job` to `node` via `dispatcher`, transitioning to `Failed` on
/// failure (the job is already persisted as `Dispatching`, so the next
/// tick won't re-pick it up). Mirrors `sendToNode`.
fn send_to_node(
    jobs: &JobStore,
    dispatcher: &(dyn NodeDispatcher + Send + Sync),
    node: &NodeRecord,
    job: &helion_scheduler::record::JobRecord,
) {
    if let Err(err) = dispatcher.dispatch_to_node(node, job) {
        tracing::warn!(job_id = %job.id, node_id = %node.node_id, %err, "dispatch: send to node failed");
        let _ = jobs.transition(
            &job.id,
            JobStatus::Failed,
            TransitionOptions { err_msg: Some(format!("dispatch failed: {err}")), ..Default::default() },
        );
        return;
    }
    tracing::info!(job_id = %job.id, node_id = %node.node_id, node_addr = %node.address, "job dispatched");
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
    use helion_scheduler::record::JobRecord;
    use helion_scheduler::scheduler::{NodeSource, RoundRobinPolicy};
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
            labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            total_gpus: 0,
            ..Default::default()
        }
    }

    #[derive(Default)]
    struct RecordingDispatcher {
        calls: Mutex<Vec<String>>,
        fail: bool,
    }

    impl NodeDispatcher for RecordingDispatcher {
        fn dispatch_to_node(&self, _node: &NodeRecord, job: &JobRecord) -> Result<(), String> {
            self.calls.lock().unwrap().push(job.id.clone());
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

        let source = Arc::new(FakeSource { nodes: vec![node("n1", &[])] });
        let scheduler =
            Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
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

        assert_eq!(dispatcher.calls.lock().unwrap().as_slice(), &["j1".to_string()]);
        let record = jobs.get("j1").unwrap();
        assert_eq!(record.status(), JobStatus::Dispatching);
        assert_eq!(record.node_id.as_deref(), Some("n1"));
    }

    #[tokio::test]
    async fn node_usage_from_dispatched_jobs_is_refreshed_each_tick() {
        // n1 has 1 GPU total, already claimed by a dispatched job — a
        // second GPU job should see it as full and stay unschedulable.
        // Exercises issue #78's `compute_node_usage` wiring end-to-end.
        let jobs = new_store();

        let mut already_dispatched = JobRecord::new("running");
        already_dispatched.spec = Some(helion_scheduler::record::JobSpec {
            resources: Some(helion_scheduler::record::ResourceRequestRecord { gpus: 1, ..Default::default() }),
            ..Default::default()
        });
        jobs.submit_record(already_dispatched).unwrap();
        jobs.transition(
            "running",
            JobStatus::Dispatching,
            TransitionOptions { node_id: Some("n1".to_string()), ..Default::default() },
        )
        .unwrap();
        jobs.transition("running", JobStatus::Running, TransitionOptions::default()).unwrap();

        let mut pending = JobRecord::new("j1");
        pending.spec = Some(helion_scheduler::record::JobSpec {
            resources: Some(helion_scheduler::record::ResourceRequestRecord { gpus: 1, ..Default::default() }),
            ..Default::default()
        });
        jobs.submit_record(pending).unwrap();

        let mut n1 = node("n1", &[]);
        n1.total_gpus = 1;
        let source = Arc::new(FakeSource { nodes: vec![n1] });
        let scheduler =
            Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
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

        let source = Arc::new(FakeSource { nodes: vec![node("n1", &[])] });
        let scheduler =
            Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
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
        assert_eq!(record.unschedulable_reason.as_deref(), Some(REASON_NO_MATCHING_LABEL));
    }

    #[tokio::test]
    async fn no_healthy_nodes_stops_the_pass() {
        let jobs = new_store();
        jobs.submit_record(JobRecord::new("j1")).unwrap();

        let source = Arc::new(FakeSource { nodes: vec![] });
        let scheduler =
            Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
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

        let source = Arc::new(FakeSource { nodes: vec![node("n1", &[])] });
        let scheduler =
            Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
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

        let source = Arc::new(FakeSource { nodes: vec![node("n1", &[])] });
        let scheduler =
            Arc::new(Scheduler::new(source, Box::new(RoundRobinPolicy::new())));
        let dispatcher = Arc::new(RecordingDispatcher { fail: true, ..Default::default() });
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

        let source = Arc::new(FakeSource { nodes: vec![node("n1", &[])] });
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

        let source = Arc::new(FakeSource { nodes: vec![node("n1", &[])] });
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
        let jobs = Arc::new(JobStore::open(dir.path().join("jobs.redb")).unwrap().with_event_bus(bus.clone()));
        let wf_store = Arc::new(
            helion_scheduler::workflow_store::WorkflowStore::open(dir.path().join("wf.redb")).unwrap(),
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

        let source = Arc::new(FakeSource { nodes: vec![node("n1", &[])] });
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
        jobs.transition("wf1/a", JobStatus::Running, Default::default()).unwrap();
        jobs.transition("wf1/a", JobStatus::Completed, Default::default()).unwrap();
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

        assert_eq!(classify_unschedulable(&[], &selector), REASON_NO_MATCHING_LABEL);
        assert_eq!(
            classify_unschedulable(&[node("n1", &[("gpu", "a100")])], &selector),
            REASON_ALL_MATCHING_STALE,
        );
        assert_eq!(
            classify_unschedulable(&[node("n1", &[("gpu", "v100")])], &selector),
            REASON_NO_MATCHING_LABEL,
        );
    }
}
