//! Tells a node to stop the process of a cancelled job (#307). The store is
//! cancelled by the caller; this only sends `NodeService::Cancel`.
//!
//! A cancel is a fresh connection, so it goes through while the Dispatch call
//! for the same job is still open. Retries live in memory only and are lost on
//! a coordinator restart.

use std::sync::Arc;
use std::time::Duration;

use helion_audit::{EventType, Logger as AuditLogger};
use helion_proto::node_service_client::NodeServiceClient;
use helion_scheduler::record::JobRecord;
use helion_scheduler::registry::NodeRegistry;
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::JobStore;

use crate::{GrpcNodeDispatcher, NodeDialConfig};

/// Bound on one attempt, dial included: a plaintext connect has no timeout of
/// its own, and an API request waits on the first attempt.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

/// Waits before each retry, about a minute in all.
const RETRY_DELAYS: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(32),
];

/// What one `Cancel` attempt came to.
enum Attempt {
    Stopped,
    /// The node's runtime has no such job, or not yet. `confirmed` when the
    /// answer shows that the node was asked and does not run it.
    NotRunning {
        confirmed: bool,
    },
    Failed(String),
}

/// Sends a cancelled job's node the `Cancel` RPC, over the same dial as
/// dispatch.
pub struct NodeCanceller {
    jobs: Arc<JobStore>,
    registry: Arc<NodeRegistry>,
    dial: NodeDialConfig,
    audit: Option<Arc<AuditLogger>>,
}

impl NodeCanceller {
    pub fn new(jobs: Arc<JobStore>, registry: Arc<NodeRegistry>, dial: NodeDialConfig) -> Self {
        Self {
            jobs,
            registry,
            dial,
            audit: None,
        }
    }

    pub fn with_audit(mut self, audit: Arc<AuditLogger>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Whether a node may still be running a process for `job` that should be
    /// stopped. A running service counts: `serve_ready` is terminal in the
    /// store while the service keeps running. Backend jobs are cancelled on
    /// their backend.
    pub(crate) fn holds(job: &JobRecord) -> bool {
        (matches!(job.status(), JobStatus::Cancelled | JobStatus::Lost) || job.service_running())
            && job.spec.as_ref().is_none_or(|s| s.backend.is_empty())
            && job.node_id.is_some()
            && job.dispatched_at_nanos.is_some()
    }

    /// Makes one attempt and, unless the node stopped the job, retries it.
    /// Returns the error of a failed first attempt, for the API answer. Does
    /// nothing unless [`NodeCanceller::holds`].
    ///
    /// The attempts run in a task of their own: a handler's future is dropped
    /// when its client disconnects, and the store is already cancelled by
    /// then, so the attempt, its audit and the retries must outlive it.
    pub(crate) async fn cancel(self: Arc<Self>, job: JobRecord, reason: String) -> Option<String> {
        if !Self::holds(&job) {
            return None;
        }
        let dispatched_at = job.dispatched_at_nanos;
        let node_id = job.node_id?;
        let job_id = job.id;

        let (tx, rx) = tokio::sync::oneshot::channel::<Option<String>>();
        tokio::spawn(async move {
            let (stopped, error) = match self.attempt(&node_id, &job_id, &reason).await {
                Attempt::Stopped => {
                    self.record(&job_id, &node_id, "sent", None);
                    (true, None)
                }
                Attempt::NotRunning { confirmed } => {
                    self.record(&job_id, &node_id, "not_running", None);
                    let ended = confirmed && self.service_ended(&job_id, &node_id, dispatched_at);
                    (ended, None)
                }
                Attempt::Failed(e) => {
                    self.record(&job_id, &node_id, "failed", Some(&e));
                    (false, Some(e))
                }
            };
            // A send error means the client is gone; there is no one to tell.
            let _ = tx.send(error);
            if !stopped {
                self.retry(job_id, node_id, dispatched_at, reason).await;
            }
        });
        rx.await
            .unwrap_or_else(|_| Some("node cancel task failed".to_string()))
    }

    async fn attempt(&self, node_id: &str, job_id: &str, reason: &str) -> Attempt {
        if self.registry.is_revoked(node_id) {
            return Attempt::Failed(format!("node {node_id} is revoked"));
        }
        // An unhealthy node is dialled too: its process may well be running.
        let Some(node) = self.registry.lookup(node_id) else {
            return Attempt::Failed(format!("node {node_id} is not registered"));
        };
        let call = async {
            let channel = match GrpcNodeDispatcher::connect_channel(&node, &self.dial).await {
                Ok(channel) => channel,
                Err(e) => return Attempt::Failed(e),
            };
            let request = helion_proto::CancelRequest {
                job_id: job_id.to_string(),
                reason: reason.to_string(),
            };
            match NodeServiceClient::new(channel).cancel(request).await {
                Ok(_) => Attempt::Stopped,
                // The Rust node answers the first code when it has no such
                // job. A Go node on the `rust` runtime answers the second,
                // also when it cannot reach that runtime. On its default `go`
                // runtime it answers OK for a job it does not have.
                Err(status)
                    if matches!(
                        status.code(),
                        tonic::Code::FailedPrecondition | tonic::Code::NotFound
                    ) =>
                {
                    Attempt::NotRunning {
                        confirmed: status.code() == tonic::Code::FailedPrecondition,
                    }
                }
                Err(status) => {
                    Attempt::Failed(format!("node {node_id}: cancel RPC failed: {status}"))
                }
            }
        };
        match tokio::time::timeout(ATTEMPT_TIMEOUT, call).await {
            Ok(attempt) => attempt,
            Err(_) => Attempt::Failed(format!("node {node_id}: cancel timed out")),
        }
    }

    /// Tries again after each of `RETRY_DELAYS`, for as long as the record is
    /// still the same cancelled run. `CancelRequest` names only the job id, so
    /// an old retry must never reach a re-run. `NotRunning` is retried as well:
    /// the Dispatch request may still be on its way to the node.
    async fn retry(
        self: Arc<Self>,
        job_id: String,
        node_id: String,
        dispatched_at: Option<i64>,
        reason: String,
    ) {
        let mut last = Attempt::NotRunning { confirmed: false };
        for delay in RETRY_DELAYS {
            tokio::time::sleep(delay).await;
            let Ok(job) = self.jobs.get(&job_id) else {
                return;
            };
            if !Self::holds(&job)
                || job.node_id.as_deref() != Some(node_id.as_str())
                || job.dispatched_at_nanos != dispatched_at
            {
                return;
            }
            match self.attempt(&node_id, &job_id, &reason).await {
                Attempt::Stopped => {
                    self.record(&job_id, &node_id, "sent", None);
                    return;
                }
                Attempt::NotRunning { confirmed: true }
                    if self.service_ended(&job_id, &node_id, dispatched_at) =>
                {
                    self.record(&job_id, &node_id, "not_running", None);
                    return;
                }
                other => last = other,
            }
        }
        match last {
            Attempt::Failed(e) => {
                let message = format!("the process may still be running on the node: {e}");
                self.record(&job_id, &node_id, "gave_up", Some(&message));
            }
            _ => tracing::info!(
                job_id = %job_id,
                node_id = %node_id,
                "node never had the job to cancel"
            ),
        }
    }

    /// Marks a running service ended once its node has said it does not run
    /// it. `false` for any other job, and when the mark could not be stored.
    fn service_ended(&self, job_id: &str, node_id: &str, dispatched_at: Option<i64>) -> bool {
        self.jobs
            .mark_service_ended(job_id, node_id, dispatched_at)
            .unwrap_or_else(|e| {
                tracing::warn!(job_id, node_id, error = %e, "marking the service ended failed");
                false
            })
    }

    fn record(&self, job_id: &str, node_id: &str, outcome: &str, error: Option<&str>) {
        if matches!(outcome, "failed" | "gave_up") {
            tracing::warn!(
                job_id,
                node_id,
                outcome,
                error = error.unwrap_or_default(),
                "node cancel did not go through"
            );
        } else {
            tracing::info!(job_id, node_id, outcome, "node cancel");
        }
        let Some(audit) = &self.audit else {
            return;
        };
        let details = serde_json::json!({
            "job_id": job_id,
            "node_id": node_id,
            "outcome": outcome,
            "error": error,
        });
        if let Err(e) = audit.log(EventType::JobNodeCancel, "coordinator", details, None) {
            tracing::warn!(job_id, error = %e, "audit of node cancel failed");
        }
    }
}
