//! Crash recovery: what a restarted coordinator does with the jobs that were
//! not terminal when it stopped.
//!
//! Ported from `internal/cluster/recovery.go`, with one difference in
//! timing. [`recover_non_terminal_jobs`] runs before any node has been
//! heard from (a restored node is unhealthy until its next heartbeat), so it
//! picks no node and sends nothing. A pending job is left to the dispatch
//! loop, which places it by its selector and GPU count; a job that was
//! scheduled but not yet sent, or waiting on a retry, goes back to pending;
//! a job that may be on a node keeps its record, and `helion-api`'s dispatch
//! loop asks that node about it. [`mark_in_flight_jobs_lost`] is kept for
//! callers that run no dispatch loop.
//!
//! A job whose spec names a compute backend (#61) is never sent to a node:
//! a pending one is left to the dispatch loop, a non-pending one holding a
//! stored backend handle is left to the dispatch loop's poll task, and a
//! non-pending one without a handle is marked `Lost`.
//!
//! [`NodeDispatcher`] is the send seam the dispatch loop uses. The gRPC
//! implementation needs a TLS-aware client and lives in `helion-api`.

use crate::node_record::NodeRecord;
use crate::record::JobRecord;
use crate::status::JobStatus;
use crate::store::{JobStore, Result};

/// Marks every in-flight job in `store` as `Lost`, recording `reason` as
/// the loss cause. Returns the number of jobs marked. Intended to run
/// once, immediately after `JobStore::restore()`, before the coordinator
/// starts serving RPCs — mirrors `RecoveryManager.Run`'s call to
/// `jobs.NonTerminal()` as its starting snapshot, minus the grace-period
/// wait and the dispatch attempt (see module doc comment for why).
pub fn mark_in_flight_jobs_lost(store: &JobStore, reason: &str) -> Result<usize> {
    let in_flight = store.non_terminal();
    for job in &in_flight {
        store.mark_lost(&job.id, reason)?;
    }
    Ok(in_flight.len())
}

/// Why a node did not answer a `Dispatch` call with an acceptance. The
/// variants differ in what they prove about the node, which decides whether
/// the job may be failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// The call never reached the node.
    NotSent(String),
    /// The node answered that it did not take the job.
    Refused(String),
    /// The call was sent and no usable answer came back: the node may be
    /// running the job.
    Broken(String),
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(msg) | Self::Refused(msg) | Self::Broken(msg) => f.write_str(msg),
        }
    }
}

/// Sends a job to a specific node. Mirrors `dispatch.go`'s
/// `NodeDispatcher` interface. See module doc comment.
pub trait NodeDispatcher {
    fn dispatch_to_node(
        &self,
        node: &NodeRecord,
        job: &JobRecord,
    ) -> std::result::Result<(), String>;

    /// [`NodeDispatcher::dispatch_to_node`] with the kind of failure kept.
    /// The default reads every failure as a refusal, for dispatchers that
    /// cannot tell them apart.
    fn try_dispatch(
        &self,
        node: &NodeRecord,
        job: &JobRecord,
    ) -> std::result::Result<(), DispatchError> {
        self.dispatch_to_node(node, job)
            .map_err(DispatchError::Refused)
    }
}

/// Outcome counts for [`recover_non_terminal_jobs`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryOutcome {
    /// Put back to `Pending` for the dispatch loop to place.
    pub requeued: usize,
    /// Left on the node they may be running on.
    pub adopted: usize,
    pub lost: usize,
}

/// Settles every non-terminal job in `store` without contacting a node. Runs
/// once, after [`crate::store::JobStore::restore`] and before the dispatch
/// loop starts. See the module doc comment for the rule per job.
pub fn recover_non_terminal_jobs(store: &JobStore, lost_reason_prefix: &str) -> RecoveryOutcome {
    let mut outcome = RecoveryOutcome::default();
    for job in &store.non_terminal() {
        recover_one(store, job, lost_reason_prefix, &mut outcome);
    }
    outcome
}

fn recover_one(
    store: &JobStore,
    job: &JobRecord,
    lost_reason_prefix: &str,
    outcome: &mut RecoveryOutcome,
) {
    let mut lose = |why: &str| {
        let _ = store.mark_lost(&job.id, &format!("{lost_reason_prefix}: {why}"));
        outcome.lost += 1;
    };

    if job.spec.as_ref().is_some_and(|s| !s.backend.is_empty()) {
        // With a stored handle the dispatch loop's poll task owns the job.
        if job.status() != JobStatus::Pending && job.backend_handle.is_empty() {
            lose("backend job cannot be recovered (no stored handle); it may still be running on the backend");
        }
        return;
    }

    match job.status() {
        JobStatus::Scheduled | JobStatus::Retrying => match store.reset_to_pending(&job.id) {
            Ok(_) => outcome.requeued += 1,
            Err(err) => lose(&format!("reset to pending failed: {err}")),
        },
        JobStatus::Dispatching | JobStatus::Running => {
            if job.node_id.is_some() {
                outcome.adopted += 1;
            } else {
                lose("no node recorded for the job");
            }
        }
        // Pending is already where the dispatch loop looks. No transition
        // leads to `Unknown`, and `non_terminal` returns no terminal job.
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::JobStatus;
    use crate::store::TransitionOptions;

    fn open_temp() -> (tempfile::TempDir, JobStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = JobStore::open(dir.path().join("db")).expect("open");
        (dir, store)
    }

    #[test]
    fn no_jobs_marks_nothing() {
        let (_dir, store) = open_temp();
        let n = mark_in_flight_jobs_lost(&store, "crash").unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn marks_only_non_terminal_jobs_lost() {
        let (_dir, store) = open_temp();
        store.submit("in-flight-1").unwrap();
        store.submit("in-flight-2").unwrap();
        store
            .transition(
                "in-flight-2",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();

        store.submit("already-done").unwrap();
        store
            .transition(
                "already-done",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "already-done",
                JobStatus::Running,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition(
                "already-done",
                JobStatus::Completed,
                TransitionOptions::default(),
            )
            .unwrap();

        let n = mark_in_flight_jobs_lost(&store, "coordinator restarted").unwrap();
        assert_eq!(n, 2);

        assert_eq!(store.get("in-flight-1").unwrap().status(), JobStatus::Lost);
        assert_eq!(store.get("in-flight-2").unwrap().status(), JobStatus::Lost);
        assert_eq!(
            store.get("already-done").unwrap().status(),
            JobStatus::Completed
        );
    }

    #[test]
    fn full_restart_cycle_restore_then_mark_lost() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");

        {
            let store = JobStore::open(&db_path).unwrap();
            store.submit("survivor").unwrap();
            store
                .transition(
                    "survivor",
                    JobStatus::Dispatching,
                    TransitionOptions::default(),
                )
                .unwrap();
        }

        // Simulate a coordinator restart.
        let store = JobStore::open(&db_path).unwrap();
        store.restore().unwrap();
        let n = mark_in_flight_jobs_lost(&store, "crash recovery: no healthy nodes").unwrap();

        assert_eq!(n, 1);
        let got = store.get("survivor").unwrap();
        assert_eq!(got.status(), JobStatus::Lost);
        assert_eq!(
            got.error.as_deref(),
            Some("crash recovery: no healthy nodes")
        );
    }

    // ── recover_non_terminal_jobs ────────────────────────────────────

    /// Submits `id` and walks it through `path`, recording `node_id`.
    fn seed(store: &JobStore, id: &str, path: &[JobStatus], node_id: Option<&str>) {
        store.submit(id).unwrap();
        for status in path {
            let opts = TransitionOptions {
                node_id: node_id.map(str::to_string),
                ..Default::default()
            };
            store.transition(id, *status, opts).unwrap();
        }
    }

    fn counts(requeued: usize, adopted: usize, lost: usize) -> RecoveryOutcome {
        RecoveryOutcome {
            requeued,
            adopted,
            lost,
        }
    }

    #[test]
    fn recover_keeps_an_in_flight_job_on_its_node() {
        let (_dir, store) = open_temp();
        seed(&store, "job-1", &[JobStatus::Dispatching], Some("node-1"));
        let before = store.get("job-1").unwrap();
        assert!(before.dispatched_at_nanos.is_some());

        let outcome = recover_non_terminal_jobs(&store, "crash recovery");
        assert_eq!(outcome, counts(0, 1, 0));

        let got = store.get("job-1").unwrap();
        assert_eq!(got.status(), JobStatus::Dispatching);
        assert_eq!(got.node_id.as_deref(), Some("node-1"));
        assert_eq!(got.dispatched_at_nanos, before.dispatched_at_nanos);
    }

    #[test]
    fn recover_marks_lost_an_in_flight_job_with_no_node() {
        let (_dir, store) = open_temp();
        seed(&store, "job-1", &[JobStatus::Dispatching], None);

        let outcome = recover_non_terminal_jobs(&store, "crash recovery");
        assert_eq!(outcome, counts(0, 0, 1));
        assert_eq!(store.get("job-1").unwrap().status(), JobStatus::Lost);
    }

    #[test]
    fn recover_skips_jobs_already_terminal() {
        let (_dir, store) = open_temp();
        seed(
            &store,
            "job-done",
            &[
                JobStatus::Dispatching,
                JobStatus::Running,
                JobStatus::Completed,
            ],
            Some("node-1"),
        );

        let outcome = recover_non_terminal_jobs(&store, "crash recovery");
        assert_eq!(outcome, counts(0, 0, 0));
        assert_eq!(
            store.get("job-done").unwrap().status(),
            JobStatus::Completed
        );
    }

    #[test]
    fn recover_leaves_a_pending_job_pending() {
        let (_dir, store) = open_temp();
        store.submit("job-pending").unwrap();

        let outcome = recover_non_terminal_jobs(&store, "crash recovery");
        assert_eq!(outcome, counts(0, 0, 0));
        assert_eq!(
            store.get("job-pending").unwrap().status(),
            JobStatus::Pending
        );
    }

    #[test]
    fn recover_requeues_a_scheduled_job() {
        let (_dir, store) = open_temp();
        seed(&store, "job-1", &[JobStatus::Scheduled], Some("node-1"));

        let outcome = recover_non_terminal_jobs(&store, "crash recovery");
        assert_eq!(outcome, counts(1, 0, 0));

        let got = store.get("job-1").unwrap();
        assert_eq!(got.status(), JobStatus::Pending);
        assert!(got.node_id.is_none());
    }
}
