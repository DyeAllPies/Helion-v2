//! Snapshot metrics for `GET /metrics`. Mirrors `internal/metrics/provider.go`.

use serde::Serialize;

/// A job-status taxonomy this crate counts against. Kept narrow and
/// crate-local (rather than depending on `helion-scheduler::JobStatus`)
/// so the metrics crate doesn't need a hard dependency on the scheduler
/// crate — callers map their own status type into this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobStatusKind {
    Running,
    Pending,
    Completed,
    Failed,
}

/// Reports job counts. Implemented by the caller (typically a thin
/// adapter over `helion_scheduler::JobStore`) — kept as a trait because
/// the real implementation lives in a different crate and the call is
/// genuinely polymorphic per deployment (e.g. tests use an in-memory
/// fake), mirroring the Go interface's role.
pub trait JobCounter: Sync + Send {
    fn count_by_status(&self, status: JobStatusKind) -> usize;
    fn count_total(&self) -> usize;
}

/// Reports node counts. See [`JobCounter`] for why this is a trait.
pub trait NodeCounter: Sync + Send {
    fn count_total(&self) -> usize;
    fn count_healthy(&self) -> usize;
}

/// Per-node GPU allocation, as last reported on that node's heartbeat.
/// See [`JobCounter`] for why this is a trait rather than a concrete type.
pub trait GpuUsageSource: Sync + Send {
    /// One entry per registered node: `(node_id, gpus_in_use, total_gpus)`.
    fn gpu_usage_by_node(&self) -> Vec<(String, u32, u32)>;
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct NodeMetrics {
    pub total: usize,
    pub healthy: usize,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct JobMetrics {
    pub running: usize,
    pub pending: usize,
    pub completed: usize,
    pub failed: usize,
    pub total: usize,
}

/// Snapshot of cluster state. Mirrors Go's `ClusterMetrics`, except the
/// timestamp is unix nanos (matching `helion-audit`'s convention) rather
/// than a formatted `time.Time`.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct ClusterMetrics {
    pub nodes: NodeMetrics,
    pub jobs: JobMetrics,
    pub timestamp_unix_nanos: i64,
}

/// Computes [`ClusterMetrics`] from a [`JobCounter`] and [`NodeCounter`].
///
/// Unlike the Go `Provider`, this has no `context.Context`/`error` plumbing:
/// `helion-scheduler`'s in-memory stores can't fail on a read, so there's
/// nothing to propagate. If a future backing store can fail, change the
/// trait methods to return `Result` then — don't add unused error handling
/// now.
pub struct Provider<'a> {
    jobs: &'a dyn JobCounter,
    nodes: &'a dyn NodeCounter,
}

impl<'a> Provider<'a> {
    pub fn new(jobs: &'a dyn JobCounter, nodes: &'a dyn NodeCounter) -> Self {
        Self { jobs, nodes }
    }

    /// Mirrors `GetClusterMetrics`. `now_unix_nanos` is passed in rather
    /// than read from the clock here, so callers (and tests) control time.
    pub fn cluster_metrics(&self, now_unix_nanos: i64) -> ClusterMetrics {
        ClusterMetrics {
            nodes: NodeMetrics {
                total: self.nodes.count_total(),
                healthy: self.nodes.count_healthy(),
            },
            jobs: JobMetrics {
                running: self.jobs.count_by_status(JobStatusKind::Running),
                pending: self.jobs.count_by_status(JobStatusKind::Pending),
                completed: self.jobs.count_by_status(JobStatusKind::Completed),
                failed: self.jobs.count_by_status(JobStatusKind::Failed),
                total: self.jobs.count_total(),
            },
            timestamp_unix_nanos: now_unix_nanos,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct MockJobs(HashMap<JobStatusKind, usize>, usize);
    impl JobCounter for MockJobs {
        fn count_by_status(&self, status: JobStatusKind) -> usize {
            *self.0.get(&status).unwrap_or(&0)
        }
        fn count_total(&self) -> usize {
            self.1
        }
    }

    struct MockNodes {
        total: usize,
        healthy: usize,
    }
    impl NodeCounter for MockNodes {
        fn count_total(&self) -> usize {
            self.total
        }
        fn count_healthy(&self) -> usize {
            self.healthy
        }
    }

    #[test]
    fn cluster_metrics_returns_correct_counts() {
        let jobs = MockJobs(
            HashMap::from([
                (JobStatusKind::Running, 3),
                (JobStatusKind::Pending, 1),
                (JobStatusKind::Completed, 10),
                (JobStatusKind::Failed, 2),
            ]),
            16,
        );
        let nodes = MockNodes {
            total: 5,
            healthy: 4,
        };

        let provider = Provider::new(&jobs, &nodes);
        let m = provider.cluster_metrics(42);

        assert_eq!(
            m.nodes,
            NodeMetrics {
                total: 5,
                healthy: 4
            }
        );
        assert_eq!(
            m.jobs,
            JobMetrics {
                running: 3,
                pending: 1,
                completed: 10,
                failed: 2,
                total: 16,
            }
        );
        assert_eq!(m.timestamp_unix_nanos, 42);
    }

    #[test]
    fn cluster_metrics_defaults_missing_statuses_to_zero() {
        let jobs = MockJobs(HashMap::new(), 0);
        let nodes = MockNodes {
            total: 0,
            healthy: 0,
        };

        let provider = Provider::new(&jobs, &nodes);
        let m = provider.cluster_metrics(0);

        assert_eq!(m.jobs, JobMetrics::default());
        assert_eq!(m.nodes, NodeMetrics::default());
    }

    #[test]
    fn cluster_metrics_serializes_with_expected_shape() {
        let jobs = MockJobs(HashMap::from([(JobStatusKind::Running, 1)]), 1);
        let nodes = MockNodes {
            total: 1,
            healthy: 1,
        };
        let provider = Provider::new(&jobs, &nodes);
        let m = provider.cluster_metrics(7);

        let v = serde_json::to_value(m).unwrap();
        assert_eq!(v["jobs"]["running"], 1);
        assert_eq!(v["nodes"]["healthy"], 1);
        assert_eq!(v["timestamp_unix_nanos"], 7);
    }
}
