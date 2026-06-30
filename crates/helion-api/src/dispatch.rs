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
//!   substitution / artifact resolution (#76).
//! - **Event-bus publishing** (`job.unschedulable`, `ml.resolve_failed`,
//!   `artifact.downloaded`): no event-bus crate exists yet in this
//!   rewrite (see `helion-scheduler`'s lib.rs doc comment on
//!   `events.Bus`/`publishEvent`) — `tracing` spans stand in here, the
//!   same substitution every other ported call site in this crate makes.
//! - **Event-driven re-trigger** (`runEventTrigger` subscribing to
//!   `job.completed`/`job.failed` for low-latency re-dispatch): also
//!   blocked on the event bus. The ticker alone drives this loop, so a
//!   newly-eligible downstream workflow job becomes dispatchable within
//!   one `interval`, not immediately.
//! - **Per-node usage refresh** (`ComputeNodeUsage`, issue #78):
//!   `helion-scheduler`'s `usage.rs` doc comment already calls out that
//!   `JobRecord` doesn't carry the per-job resource-request fields it
//!   would sum from `non_terminal()` — `Scheduler::pick_for_job` runs
//!   without a fresh per-tick usage refresh until #78 lands.
//! - **Retry backoff window**: `JobStore::retry_if_eligible` computes a
//!   delay but does not yet persist a `retry_after` timestamp onto
//!   `JobRecord` for this loop to check before re-picking a retrying job
//!   (see that method in `store.rs`) — out of scope here.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use helion_scheduler::node_record::NodeRecord;
use helion_scheduler::recovery::NodeDispatcher;
use helion_scheduler::scheduler::{Scheduler, SchedulerError};
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::{JobStore, TransitionOptions};
use helion_scheduler::workflow_store::WorkflowStore;

/// Mirrors `events.UnschedulableReason*` — kept local since no event-bus
/// crate exists to own these constants yet (see module doc comment).
const REASON_NO_HEALTHY_NODE: &str = "no_healthy_node";
const REASON_NO_MATCHING_LABEL: &str = "no_matching_label";
const REASON_ALL_MATCHING_STALE: &str = "all_matching_unhealthy";

/// Periodically polls `jobs` for pending work, picks a node via
/// `scheduler`, and dispatches via `dispatcher`. Mirrors `dispatch.go`'s
/// `DispatchLoop`.
pub struct DispatchLoop {
    jobs: Arc<JobStore>,
    workflows: Option<Arc<WorkflowStore>>,
    scheduler: Arc<Scheduler>,
    dispatcher: Arc<dyn NodeDispatcher + Send + Sync>,
    interval: Duration,
}

impl DispatchLoop {
    pub fn new(
        jobs: Arc<JobStore>,
        scheduler: Arc<Scheduler>,
        dispatcher: Arc<dyn NodeDispatcher + Send + Sync>,
        interval: Duration,
    ) -> Self {
        Self { jobs, workflows: None, scheduler, dispatcher, interval }
    }

    /// Attaches a `WorkflowStore`, enabling dependency-aware dispatch for
    /// workflow jobs. Mirrors `SetWorkflowStore`.
    pub fn with_workflows(mut self, workflows: Arc<WorkflowStore>) -> Self {
        self.workflows = Some(workflows);
        self
    }

    /// Runs until `shutdown` is set to `true`. Mirrors `Run`: dispatches
    /// immediately on start, then on every tick.
    pub async fn run(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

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

    /// One dispatch pass. Mirrors `dispatchPending` (minus the artifact
    /// resolution and event-publishing steps — see module doc comment).
    async fn dispatch_pending(&self) {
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
