//! Mirrors `NewRegistry`: wires the Helion collector and (on Linux)
//! process/runtime collectors into one `prometheus::Registry`.
//!
//! The Go side also registers Go-runtime + process collectors
//! unconditionally; the Rust `prometheus` crate's process collector only
//! builds on Linux (it reads `/proc`), so it's gated the same way
//! `helion-runtime` already gates Unix-only code in this workspace.
//!
//! ## `EventCounters` deliberately not auto-registered here (#166)
//!
//! An earlier version of this function also created and registered a fresh
//! [`crate::counters::EventCounters`] on every call. `helion-api`'s
//! `/metrics/prometheus` scrape route (the only caller) builds a brand new
//! `ClusterCollector`/`Registry` per HTTP request, so that discarded
//! `EventCounters` handle was never threaded anywhere a handler could
//! actually call `inc_auth_fail`/`inc_submission_rejected` — the counters
//! it registered would always read zero, a metric that lies about "nothing
//! ever happening" rather than erroring or being absent. Wiring a single
//! process-lifetime `EventCounters` instance through every state that
//! could push to it (auth failures span every ported route's extractor;
//! submission rejections span every early-return in `job_handlers::
//! submit_job`/`workflow_handlers::submit_workflow`, which have no single
//! terminal checkpoint the way Go's `recordSubmission` does) touches on
//! the order of 60 call sites for a metric with no confirmed consumer.
//! Given that, and that this is explicitly non-urgent, the counters were
//! dropped from the auto-registered set here rather than left presenting a
//! metric that can never move. [`EventCounters`] itself is untouched
//! (still constructible/testable directly) for whenever real wiring is
//! worth the blast radius.

use crate::collector::ClusterCollector;
use prometheus::Registry;

/// Builds a `Registry` with the Helion cluster collector registered.
///
/// Doesn't return an HTTP handler the way the Go constructor does —
/// `helion-api` owns the HTTP framework choice; this crate only owns the
/// metrics themselves.
pub fn build_registry(collector: ClusterCollector) -> prometheus::Result<Registry> {
    let registry = Registry::new();

    #[cfg(target_os = "linux")]
    {
        registry.register(Box::new(
            prometheus::process_collector::ProcessCollector::for_self(),
        ))?;
    }

    registry.register(Box::new(collector))?;

    Ok(registry)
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
    fn build_registry_registers_collector() {
        let jobs = Arc::new(MockJobs(HashMap::new(), 0));
        let nodes = Arc::new(MockNodes);
        let extra = Arc::new(MockExtra);
        let collector = ClusterCollector::new(jobs, extra, nodes);

        let registry = build_registry(collector).unwrap();

        let families = registry.gather();
        let names: Vec<&str> = families.iter().map(|f| f.name()).collect();
        assert!(names.contains(&"helion_running_jobs"));
        // #166 — EventCounters is deliberately not auto-registered here
        // anymore (it was never wired to anything that could increment
        // it, so it only ever presented a metric stuck at zero).
        assert!(!names.contains(&"helion_auth_fail_total"));
    }
}
