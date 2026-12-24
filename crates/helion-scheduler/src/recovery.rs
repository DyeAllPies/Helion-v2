//! Crash recovery — mark-lost, and (now that #74's registry and #75's
//! scheduler exist) the redispatch half too.
//!
//! Ported from `internal/cluster/recovery.go`. The Go `RecoveryManager`
//! depends on a single `Dispatcher` interface that both picks a node
//! *and* sends the RPC (`recoverOne`'s `dispatcher.Dispatch` call). This
//! port splits that seam in two: [`crate::scheduler::Scheduler`] (already
//! ported, #75) does the picking, and [`NodeDispatcher`] here only sends —
//! mirroring `dispatch.go`'s `NodeDispatcher` interface rather than
//! `recovery.go`'s combined one, since the picking half already has a
//! home and duplicating it inside a recovery-only trait would be the
//! "interface doing real polymorphic work" exception's opposite: an
//! interface duplicating work a *different* abstraction already does.
//! [`NodeDispatcher`] has no production implementation yet — the actual
//! gRPC `Dispatch` RPC (`node_dispatcher.go`) needs a TLS-aware gRPC
//! client, which belongs to Phase 4 (`helion-api`), not this crate. Tests
//! inject a fake, same as the Go suite.
//!
//! [`recover_non_terminal_jobs`] always picks with an empty selector and
//! `gpus_requested: 0` — [`crate::record::JobRecord`] has no
//! `node_selector`/`Resources` fields yet (same Phase-4 gap
//! [`crate::scheduler`] and [`crate::usage`] already call out), so a
//! recovered GPU or label-constrained job is scheduled as if it were a
//! plain CPU job with no placement constraints. A Phase-4 follow-up
//! should thread the job's real selector/GPU request through once
//! `JobRecord` carries them. [`mark_in_flight_jobs_lost`] is kept
//! unchanged for callers with no scheduler/dispatcher wired up yet.
//!
//! A job whose spec names a compute backend (#61) is never sent to a node
//! here: a pending one is left to the dispatch loop, a non-pending one
//! holding a stored backend handle is left to the dispatch loop's poll task,
//! and a non-pending one without a handle is marked `Lost`.

use std::collections::HashMap;

use crate::node_record::NodeRecord;
use crate::record::JobRecord;
use crate::scheduler::Scheduler;
use crate::status::JobStatus;
use crate::store::{JobStore, JobStoreError, Result, TransitionOptions};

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
/// `NodeDispatcher` interface — the production implementation (dialing
/// the node's gRPC `NodeService.Dispatch`) belongs to Phase 4, not this
/// crate. See module doc comment.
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

/// Outcome counts for [`recover_non_terminal_jobs`]. Mirrors the
/// `dispatched`/`lost` counters `RecoveryManager.Run` logs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryOutcome {
    pub dispatched: usize,
    pub lost: usize,
}

/// Attempts to redispatch every non-terminal job in `store` via
/// `scheduler`/`dispatcher`, falling back to
/// [`crate::store::JobStore::mark_lost`] when no healthy node is
/// available or the dispatch RPC fails. Intended to run once, after
/// [`crate::store::JobStore::restore`] and an operator-controlled grace
/// period (this function does not wait one itself — callers that want
/// `RecoveryManager.Run`'s grace-period-before-dispatch behavior should
/// sleep before calling this). Mirrors `RecoveryManager.Run` +
/// `recoverOne`.
pub fn recover_non_terminal_jobs(
    store: &JobStore,
    scheduler: &Scheduler,
    dispatcher: &dyn NodeDispatcher,
    lost_reason_prefix: &str,
) -> RecoveryOutcome {
    let to_recover = store.non_terminal();
    let mut outcome = RecoveryOutcome::default();

    for job in &to_recover {
        // Re-fetch — the job might have changed since the snapshot (e.g.
        // a late report from the original node).
        let current = match store.get(&job.id) {
            Ok(c) => c,
            Err(_) => continue,
        };
        if current.status().is_terminal() {
            continue;
        }

        recover_one(
            store,
            scheduler,
            dispatcher,
            &current,
            lost_reason_prefix,
            &mut outcome,
        );
    }

    outcome
}

fn recover_one(
    store: &JobStore,
    scheduler: &Scheduler,
    dispatcher: &dyn NodeDispatcher,
    job: &JobRecord,
    lost_reason_prefix: &str,
    outcome: &mut RecoveryOutcome,
) {
    if job.spec.as_ref().is_some_and(|s| !s.backend.is_empty()) {
        if job.status() != JobStatus::Pending {
            if !job.backend_handle.is_empty() {
                // A stored handle: the dispatch loop's poll task owns this job.
                return;
            }
            let _ = store.mark_lost(
                &job.id,
                &format!(
                    "{lost_reason_prefix}: backend job cannot be recovered (no stored handle); it may still be running on the backend"
                ),
            );
            outcome.lost += 1;
        }
        return;
    }

    let node = match scheduler.pick_for_job(&HashMap::new(), 0) {
        Ok(node) => node,
        Err(err) => {
            let _ = store.mark_lost(&job.id, &format!("{lost_reason_prefix}: {err}"));
            outcome.lost += 1;
            return;
        }
    };

    if let Err(err) = dispatcher.dispatch_to_node(&node, job) {
        let _ = store.mark_lost(
            &job.id,
            &format!("{lost_reason_prefix}: dispatch failed: {err}"),
        );
        outcome.lost += 1;
        return;
    }

    if job.status() != JobStatus::Pending {
        if let Err(err) = store.reset_to_pending(&job.id) {
            let _ = store.mark_lost(
                &job.id,
                &format!("{lost_reason_prefix}: reset to pending failed: {err}"),
            );
            outcome.lost += 1;
            return;
        }
    }

    let opts = TransitionOptions {
        node_id: Some(node.node_id.clone()),
        ..Default::default()
    };
    match store.transition(&job.id, JobStatus::Dispatching, opts) {
        Ok(_) => outcome.dispatched += 1,
        Err(JobStoreError::AlreadyTerminal(..)) => {
            // Raced with something else (e.g. a cancel) between
            // reset_to_pending and here — not a recovery failure.
        }
        Err(err) => {
            let _ = store.mark_lost(
                &job.id,
                &format!("{lost_reason_prefix}: transition to dispatching failed: {err}"),
            );
            outcome.lost += 1;
        }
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

    struct FakeDispatcher {
        fail_for: Vec<String>,
    }

    impl NodeDispatcher for FakeDispatcher {
        fn dispatch_to_node(
            &self,
            _node: &NodeRecord,
            job: &JobRecord,
        ) -> std::result::Result<(), String> {
            if self.fail_for.contains(&job.id) {
                Err("node rejected job".to_string())
            } else {
                Ok(())
            }
        }
    }

    fn scheduler_with_nodes(nodes: Vec<NodeRecord>) -> Scheduler {
        Scheduler::new(
            std::sync::Arc::new(nodes),
            Box::new(crate::scheduler::RoundRobinPolicy::new()),
        )
    }

    #[test]
    fn recover_redispatches_in_flight_jobs_to_a_healthy_node() {
        let (_dir, store) = open_temp();
        store.submit("job-1").unwrap();
        store
            .transition(
                "job-1",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();

        let scheduler = scheduler_with_nodes(vec![NodeRecord::new("node-new", "10.0.0.2:9090")]);
        let dispatcher = FakeDispatcher { fail_for: vec![] };

        let outcome = recover_non_terminal_jobs(&store, &scheduler, &dispatcher, "crash recovery");
        assert_eq!(
            outcome,
            RecoveryOutcome {
                dispatched: 1,
                lost: 0
            }
        );

        let got = store.get("job-1").unwrap();
        assert_eq!(got.status(), JobStatus::Dispatching);
        assert_eq!(got.node_id.as_deref(), Some("node-new"));
    }

    #[test]
    fn recover_marks_lost_when_no_healthy_nodes() {
        let (_dir, store) = open_temp();
        store.submit("job-1").unwrap();
        store
            .transition(
                "job-1",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();

        let scheduler = scheduler_with_nodes(vec![]);
        let dispatcher = FakeDispatcher { fail_for: vec![] };

        let outcome = recover_non_terminal_jobs(&store, &scheduler, &dispatcher, "crash recovery");
        assert_eq!(
            outcome,
            RecoveryOutcome {
                dispatched: 0,
                lost: 1
            }
        );
        assert_eq!(store.get("job-1").unwrap().status(), JobStatus::Lost);
    }

    #[test]
    fn recover_marks_lost_when_dispatch_rpc_fails() {
        let (_dir, store) = open_temp();
        store.submit("job-1").unwrap();
        store
            .transition(
                "job-1",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();

        let scheduler = scheduler_with_nodes(vec![NodeRecord::new("node-new", "10.0.0.2:9090")]);
        let dispatcher = FakeDispatcher {
            fail_for: vec!["job-1".to_string()],
        };

        let outcome = recover_non_terminal_jobs(&store, &scheduler, &dispatcher, "crash recovery");
        assert_eq!(
            outcome,
            RecoveryOutcome {
                dispatched: 0,
                lost: 1
            }
        );
        let got = store.get("job-1").unwrap();
        assert_eq!(got.status(), JobStatus::Lost);
        assert!(got.error.as_deref().unwrap().contains("dispatch failed"));
    }

    #[test]
    fn recover_skips_jobs_already_terminal() {
        let (_dir, store) = open_temp();
        store.submit("job-done").unwrap();
        store
            .transition(
                "job-done",
                JobStatus::Dispatching,
                TransitionOptions::default(),
            )
            .unwrap();
        store
            .transition("job-done", JobStatus::Running, TransitionOptions::default())
            .unwrap();
        store
            .transition(
                "job-done",
                JobStatus::Completed,
                TransitionOptions::default(),
            )
            .unwrap();

        let scheduler = scheduler_with_nodes(vec![NodeRecord::new("node-new", "10.0.0.2:9090")]);
        let dispatcher = FakeDispatcher { fail_for: vec![] };

        let outcome = recover_non_terminal_jobs(&store, &scheduler, &dispatcher, "crash recovery");
        assert_eq!(
            outcome,
            RecoveryOutcome {
                dispatched: 0,
                lost: 0
            }
        );
        assert_eq!(
            store.get("job-done").unwrap().status(),
            JobStatus::Completed
        );
    }

    #[test]
    fn recover_pending_job_does_not_reset_before_transition() {
        let (_dir, store) = open_temp();
        store.submit("job-pending").unwrap();

        let scheduler = scheduler_with_nodes(vec![NodeRecord::new("node-new", "10.0.0.2:9090")]);
        let dispatcher = FakeDispatcher { fail_for: vec![] };

        let outcome = recover_non_terminal_jobs(&store, &scheduler, &dispatcher, "crash recovery");
        assert_eq!(
            outcome,
            RecoveryOutcome {
                dispatched: 1,
                lost: 0
            }
        );
        assert_eq!(
            store.get("job-pending").unwrap().status(),
            JobStatus::Dispatching
        );
    }
}
