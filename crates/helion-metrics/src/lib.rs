//! Cluster metrics: replaces `internal/metrics`.
//!
//! - [`provider`]: snapshot job/node counts for `GET /metrics` (the REST
//!   handler itself is wired up separately, in `helion-api`).
//! - [`counters`]: push-based Prometheus event counters
//!   (`helion_auth_fail_total`, `helion_submission_rejected_total`).
//! - [`collector`]: pull-based `prometheus::core::Collector` exposing
//!   job/node/duration gauges and the duration histogram.
//! - [`registry`]: wires the above into a `prometheus::Registry`.

pub mod collector;
pub mod counters;
pub mod provider;
pub mod registry;

pub use collector::{
    priority_tier, ClusterCollector, DurationSource, ExtraJobStatusCounts, JobUsageSample,
    RegistryCounter, ServiceCounter, UsageSource, CPU_BUCKETS, MEMORY_BUCKETS,
};
pub use counters::EventCounters;
pub use provider::{
    ClusterMetrics, GpuUsageSource, JobCounter, JobMetrics, JobStatusKind, NodeCounter,
    NodeMetrics, Provider,
};
pub use registry::build_registry;
