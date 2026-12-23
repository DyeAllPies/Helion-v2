//! Push-based event counters (feature-28 analytics). Mirrors
//! `internal/metrics/counters.go`.
//!
//! Unlike the Go side's package-level `var`s, these are owned by an
//! [`EventCounters`] value the caller constructs once and threads through
//! (e.g. into `helion-api`'s app state) rather than reached for as global
//! mutable state — `CounterVec` is cheap to clone (it's an `Arc` internally)
//! so sharing it doesn't need an extra `Arc<Mutex<_>>` wrapper.

use prometheus::{CounterVec, Opts, Registry};

pub struct EventCounters {
    pub auth_fail_total: CounterVec,
    pub submission_rejected_total: CounterVec,
}

impl EventCounters {
    pub fn new() -> prometheus::Result<Self> {
        Ok(Self {
            auth_fail_total: CounterVec::new(
                Opts::new(
                    "helion_auth_fail_total",
                    "Total number of failed authentication attempts by reason.",
                ),
                &["reason"],
            )?,
            submission_rejected_total: CounterVec::new(
                Opts::new(
                    "helion_submission_rejected_total",
                    "Total number of rejected job/workflow submissions by kind.",
                ),
                &["kind"],
            )?,
        })
    }

    /// Mirrors `IncAuthFail`.
    pub fn inc_auth_fail(&self, reason: &str) {
        self.auth_fail_total.with_label_values(&[reason]).inc();
    }

    /// Mirrors `IncSubmissionRejected`.
    pub fn inc_submission_rejected(&self, kind: &str) {
        self.submission_rejected_total
            .with_label_values(&[kind])
            .inc();
    }

    /// Mirrors `RegisterEventCounters`.
    pub fn register(&self, registry: &Registry) -> prometheus::Result<()> {
        registry.register(Box::new(self.auth_fail_total.clone()))?;
        registry.register(Box::new(self.submission_rejected_total.clone()))?;
        Ok(())
    }
}

impl Default for EventCounters {
    fn default() -> Self {
        Self::new().expect("static counter definitions are well-formed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inc_auth_fail_increments_labeled_counter() {
        let counters = EventCounters::new().unwrap();
        counters.inc_auth_fail("expired");
        counters.inc_auth_fail("expired");
        counters.inc_auth_fail("invalid_signature");

        assert_eq!(
            counters
                .auth_fail_total
                .with_label_values(&["expired"])
                .get(),
            2.0
        );
        assert_eq!(
            counters
                .auth_fail_total
                .with_label_values(&["invalid_signature"])
                .get(),
            1.0
        );
    }

    #[test]
    fn inc_submission_rejected_increments_labeled_counter() {
        let counters = EventCounters::new().unwrap();
        counters.inc_submission_rejected("job");

        assert_eq!(
            counters
                .submission_rejected_total
                .with_label_values(&["job"])
                .get(),
            1.0
        );
    }

    #[test]
    fn register_wires_counters_into_registry() {
        let counters = EventCounters::new().unwrap();
        let registry = Registry::new();
        counters.register(&registry).unwrap();
        counters.inc_auth_fail("missing_token");
        counters.inc_submission_rejected("job");

        let families = registry.gather();
        let names: Vec<&str> = families.iter().map(|f| f.name()).collect();
        assert!(names.contains(&"helion_auth_fail_total"));
        assert!(names.contains(&"helion_submission_rejected_total"));
    }
}
