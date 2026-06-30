//! Mirrors `NewRegistry`: wires the Helion collector, event counters, and
//! (on Linux) process/runtime collectors into one `prometheus::Registry`.
//!
//! The Go side also registers Go-runtime + process collectors
//! unconditionally; the Rust `prometheus` crate's process collector only
//! builds on Linux (it reads `/proc`), so it's gated the same way
//! `helion-runtime` already gates Unix-only code in this workspace.

use crate::collector::ClusterCollector;
use crate::counters::EventCounters;
use prometheus::Registry;

/// Builds a `Registry` with the Helion cluster collector and event
/// counters registered. Returns the registry and the `EventCounters`
/// handle callers use to increment push-based counters.
///
/// Doesn't return an HTTP handler the way the Go constructor does —
/// `helion-api` owns the HTTP framework choice; this crate only owns the
/// metrics themselves.
pub fn build_registry(
    collector: ClusterCollector,
) -> prometheus::Result<(Registry, EventCounters)> {
    let registry = Registry::new();

    #[cfg(target_os = "linux")]
    {
        registry.register(Box::new(prometheus::process_collector::ProcessCollector::for_self()))?;
    }

    registry.register(Box::new(collector))?;

    let event_counters = EventCounters::new()?;
    event_counters.register(&registry)?;

    Ok((registry, event_counters))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::ExtraJobStatusCounts;
    use crate::provider::{JobCounter, JobStatusKind, NodeCounter};
    use std::collections::HashMap;
    use std::sync::Arc;

    struct MockJobs(HashMap<JobStatusKind, usize>, usize);
    impl JobCounter for MockJobs {
        fn count_by_status(&self, status: JobStatusKind) -> usize {
            *self.0.get(&status).unwrap_or(&0)
        }
        fn count_total(&self) -> usize {
            self.1
        }
    }

    struct MockNodes;
    impl NodeCounter for MockNodes {
        fn count_total(&self) -> usize {
            0
        }
        fn count_healthy(&self) -> usize {
            0
        }
    }

    struct MockExtra;
    impl ExtraJobStatusCounts for MockExtra {
        fn count(&self, _status: &str) -> usize {
            0
        }
    }

    #[test]
    fn build_registry_registers_collector_and_event_counters() {
        let jobs = Arc::new(MockJobs(HashMap::new(), 0));
        let nodes = Arc::new(MockNodes);
        let extra = Arc::new(MockExtra);
        let collector = ClusterCollector::new(jobs, extra, nodes);

        let (registry, counters) = build_registry(collector).unwrap();
        counters.inc_auth_fail("expired");

        let families = registry.gather();
        let names: Vec<&str> = families.iter().map(|f| f.name()).collect();
        assert!(names.contains(&"helion_running_jobs"));
        assert!(names.contains(&"helion_auth_fail_total"));
    }
}
