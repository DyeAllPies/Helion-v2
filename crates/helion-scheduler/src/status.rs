//! `JobStatus` and the normal-lifecycle transition table.
//!
//! Ported from `internal/cluster/job.go`'s `allowedTransitions` map and
//! `coordinatorpb.JobStatus.IsTerminal`. The table is kept as data (rather
//! than folded entirely into the typestate in [`crate::job`]) because it's
//! also the parity baseline this file's tests check against, and because
//! `Failed`/`Timeout` → `Retrying` and `Retrying` → `Pending` are present in
//! the Go table but are dead in practice: `JobStore.Transition` rejects any
//! transition out of a terminal status before consulting this table, and
//! `Failed`/`Timeout` are terminal — the real retry path
//! (`JobStore.RetryIfEligible`) goes straight from `Failed`/`Timeout` to
//! `Pending`, bypassing both this table and the `Retrying` status entirely.
//! [`crate::job`]'s typestate models the *reachable* graph, not this one.

/// Mirrors `coordinatorpb.JobStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobStatus {
    Unknown,
    Pending,
    Dispatching,
    Running,
    Completed,
    Failed,
    Timeout,
    Lost,
    Retrying,
    Scheduled,
    Cancelled,
    Skipped,
    ServeReady,
}

impl JobStatus {
    /// The lower-case wire name, the same strings the Go API returns.
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Unknown => "unknown",
            JobStatus::Pending => "pending",
            JobStatus::Dispatching => "dispatching",
            JobStatus::Running => "running",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Timeout => "timeout",
            JobStatus::Lost => "lost",
            JobStatus::Retrying => "retrying",
            JobStatus::Scheduled => "scheduled",
            JobStatus::Cancelled => "cancelled",
            JobStatus::Skipped => "skipped",
            JobStatus::ServeReady => "serve_ready",
        }
    }

    /// Mirrors `JobStatus.IsTerminal()`. `ServeReady` counts as terminal
    /// even though the underlying service process keeps running — see
    /// `coordinatorpb`'s doc comment on the enum value.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JobStatus::Completed
                | JobStatus::Failed
                | JobStatus::Timeout
                | JobStatus::Lost
                | JobStatus::Cancelled
                | JobStatus::Skipped
                | JobStatus::ServeReady
        )
    }
}

fn allowed_transitions(from: JobStatus) -> &'static [JobStatus] {
    use JobStatus::*;
    match from {
        Pending => &[Scheduled, Dispatching, Cancelled, Skipped, Failed],
        Scheduled => &[Dispatching, Cancelled, Pending],
        Dispatching => &[Running, Failed],
        Running => &[Completed, Failed, Timeout, Cancelled, ServeReady],
        Failed => &[Retrying],
        Timeout => &[Retrying],
        Retrying => &[Pending],
        _ => &[],
    }
}

/// Mirrors `isAllowed`: true if `to` appears in `from`'s transition-table
/// row. Does **not** check `from.is_terminal()` — callers (the Go
/// `JobStore.Transition` and this crate's typestate) apply that check
/// first, since a terminal `from` short-circuits before the table is
/// even consulted.
pub fn is_allowed(from: JobStatus, to: JobStatus) -> bool {
    allowed_transitions(from).contains(&to)
}

/// Mirrors `isRetryable`: true if `status` is one a retry can fire from.
pub fn is_retryable(status: JobStatus) -> bool {
    matches!(status, JobStatus::Failed | JobStatus::Timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use JobStatus::*;

    #[test]
    fn is_terminal_terminal_statuses() {
        for s in [
            Completed, Failed, Timeout, Lost, Cancelled, Skipped, ServeReady,
        ] {
            assert!(s.is_terminal(), "{s:?} should be terminal");
        }
    }

    #[test]
    fn is_terminal_non_terminal_statuses() {
        for s in [Unknown, Pending, Dispatching, Running, Retrying, Scheduled] {
            assert!(!s.is_terminal(), "{s:?} should not be terminal");
        }
    }

    #[test]
    fn is_allowed_matches_go_table() {
        assert!(is_allowed(Pending, Dispatching));
        assert!(is_allowed(Pending, Cancelled));
        assert!(is_allowed(Dispatching, Running));
        assert!(is_allowed(Running, Completed));
        assert!(is_allowed(Running, ServeReady));
        assert!(!is_allowed(Pending, Completed));
        assert!(!is_allowed(Completed, Running));
        assert!(!is_allowed(Running, Pending));
    }

    #[test]
    fn is_retryable_matches_go() {
        assert!(is_retryable(Failed));
        assert!(is_retryable(Timeout));
        assert!(!is_retryable(Completed));
        assert!(!is_retryable(Pending));
    }
}
