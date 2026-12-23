//! Topic constants and family-glob helpers, mirroring Go's `internal/events/topics.go`.
//!
//! Topics stay plain `&str` (not a closed enum) because subscribers
//! include external WebSocket clients that pick patterns like `"job.*"`
//! at request time — a stringly-typed wire contract is the actual shape
//! here, not a Go-ism to fix away.

/// Job lifecycle.
pub const JOB_SUBMITTED: &str = "job.submitted";
pub const JOB_TRANSITION: &str = "job.transition";
pub const JOB_COMPLETED: &str = "job.completed";
pub const JOB_FAILED: &str = "job.failed";
pub const JOB_RETRYING: &str = "job.retrying";
pub const JOB_LOG: &str = "job.log";

/// `job.unschedulable` fires when the dispatch loop cannot find a
/// healthy node whose labels satisfy the job's node_selector. The job
/// stays in the pending queue — this is a diagnostic signal, not a
/// retry trigger.
pub const JOB_UNSCHEDULABLE: &str = "job.unschedulable";

/// Node lifecycle.
pub const NODE_REGISTERED: &str = "node.registered";
pub const NODE_STALE: &str = "node.stale";
pub const NODE_REVOKED: &str = "node.revoked";

/// Workflow lifecycle.
pub const WORKFLOW_COMPLETED: &str = "workflow.completed";
pub const WORKFLOW_FAILED: &str = "workflow.failed";

/// ML registry lifecycle — carry enough metadata for a subscriber
/// (analytics sink, dashboard, external webhook relay) to answer "what
/// got registered, by whom, when?" without a round-trip to the registry
/// API.
pub const DATASET_REGISTERED: &str = "dataset.registered";
pub const DATASET_DELETED: &str = "dataset.deleted";
pub const MODEL_REGISTERED: &str = "model.registered";
pub const MODEL_DELETED: &str = "model.deleted";

/// Fires when the dispatch loop's artifact resolver cannot materialise
/// an input URI from an upstream workflow job's resolved outputs.
/// Distinct from the generic `job.failed` so the dashboard's Pipelines
/// view can surface ML-specific pipeline breakage at a glance.
pub const ML_RESOLVE_FAILED: &str = "ml.resolve_failed";

/// Unified analytics sink (feature 28) — one topic per event family the
/// coordinator emits for the operational-window (analytics) store.
pub const SUBMISSION_RECORDED: &str = "submission.recorded";
pub const AUTH_OK: &str = "auth.ok";
pub const AUTH_FAIL: &str = "auth.fail";
pub const AUTH_RATE_LIMIT: &str = "auth.rate_limit";
pub const AUTH_TOKEN_MINT: &str = "auth.token_mint";
pub const ARTIFACT_UPLOADED: &str = "artifact.uploaded";
pub const ARTIFACT_DOWNLOADED: &str = "artifact.downloaded";

/// Mirrors feature 17's edge-triggered readiness state machine: one
/// event per ready <-> unhealthy flip.
pub const SERVICE_PROBE_TRANSITION: &str = "service.probe_transition";

/// Submission sources — stable wire values the analytics `source`
/// column compares against.
pub mod submission_source {
    pub const DASHBOARD: &str = "dashboard";
    pub const CLI: &str = "cli";
    pub const CI: &str = "ci";
    pub const UNKNOWN: &str = "unknown";
}

/// Reason values carried on `auth.fail` events.
pub mod auth_fail_reason {
    pub const MISSING_TOKEN: &str = "missing_token";
    pub const INVALID_SIGNATURE: &str = "invalid_signature";
    pub const EXPIRED: &str = "expired";
    pub const REVOKED: &str = "revoked";
    pub const INVALID_FORMAT: &str = "invalid_format";
}

/// Reason values carried on `job.unschedulable` events — stable wire
/// strings, renaming is a dashboard-breaking change.
pub mod unschedulable_reason {
    pub const NO_HEALTHY_NODE: &str = "no_healthy_node";
    pub const NO_MATCHING_LABEL: &str = "no_matching_label";
    pub const ALL_MATCHING_STALE: &str = "all_matching_unhealthy";
}

/// Returns true if `pattern` matches `topic`. Only a trailing `.*` glob
/// is supported (`"job.*"` matches `"job.completed"`); `"*"` matches
/// everything; anything else is an exact match.
pub fn matches(pattern: &str, topic: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    match pattern.strip_suffix(".*") {
        Some(prefix) => topic
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.')),
        None => pattern == topic,
    }
}

pub(crate) fn matches_any(topic: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| matches(p, topic))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matches_family() {
        assert!(matches("job.*", "job.completed"));
        assert!(matches("job.*", "job.failed"));
        assert!(!matches("job.*", "node.registered"));
        assert!(!matches("job.*", "job")); // no dot, not a member of the family
    }

    #[test]
    fn star_matches_everything() {
        assert!(matches("*", "anything.at.all"));
    }

    #[test]
    fn exact_match() {
        assert!(matches("job.completed", "job.completed"));
        assert!(!matches("job.completed", "job.failed"));
    }
}
