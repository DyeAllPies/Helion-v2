//! Crash recovery — the mark-lost half only.
//!
//! Ported from the *load-and-mark-lost* slice of `internal/cluster/recovery.go`.
//! The Go `RecoveryManager` also re-dispatches recovered jobs to
//! re-registered nodes after a grace period, via a `Dispatcher` interface
//! (`recoverOne`'s `dispatcher.Dispatch` call) — that half needs the node
//! registry and dispatch path, neither of which exist in this crate yet
//! (tracked as follow-up work alongside `dispatch.go`/`scheduler.go`, see
//! `lib.rs`'s scope doc comment). Porting a `Dispatcher` trait now, with
//! nothing real to implement it, would be exactly the "invent an
//! abstraction nobody asked for" anti-pattern this rewrite is trying to
//! avoid.
//!
//! What *is* in scope: on restart, after [`crate::store::JobStore::restore`]
//! has repopulated the in-memory index from disk, scan for jobs that were
//! in-flight (`Pending`/`Scheduled`/`Dispatching`/`Running`) when the
//! coordinator went down and mark them [`crate::status::JobStatus::Lost`]
//! via [`crate::store::JobStore::mark_lost`] — the same fate the Go
//! `recoverOne` gives a job when `dispatcher.Dispatch` fails, just without
//! ever attempting the dispatch in the first place (there is nothing to
//! dispatch *to* yet). A future `Dispatcher`/registry follow-up can change
//! this from "always lost" to "redispatch, falling back to lost" without
//! touching this function's signature.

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
            .transition("in-flight-2", JobStatus::Dispatching, TransitionOptions::default())
            .unwrap();

        store.submit("already-done").unwrap();
        store
            .transition("already-done", JobStatus::Dispatching, TransitionOptions::default())
            .unwrap();
        store
            .transition("already-done", JobStatus::Running, TransitionOptions::default())
            .unwrap();
        store
            .transition("already-done", JobStatus::Completed, TransitionOptions::default())
            .unwrap();

        let n = mark_in_flight_jobs_lost(&store, "coordinator restarted").unwrap();
        assert_eq!(n, 2);

        assert_eq!(store.get("in-flight-1").unwrap().status(), JobStatus::Lost);
        assert_eq!(store.get("in-flight-2").unwrap().status(), JobStatus::Lost);
        assert_eq!(store.get("already-done").unwrap().status(), JobStatus::Completed);
    }

    #[test]
    fn full_restart_cycle_restore_then_mark_lost() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");

        {
            let store = JobStore::open(&db_path).unwrap();
            store.submit("survivor").unwrap();
            store
                .transition("survivor", JobStatus::Dispatching, TransitionOptions::default())
                .unwrap();
        }

        // Simulate a coordinator restart.
        let store = JobStore::open(&db_path).unwrap();
        store.restore().unwrap();
        let n = mark_in_flight_jobs_lost(&store, "crash recovery: no healthy nodes").unwrap();

        assert_eq!(n, 1);
        let got = store.get("survivor").unwrap();
        assert_eq!(got.status(), JobStatus::Lost);
        assert_eq!(got.error.as_deref(), Some("crash recovery: no healthy nodes"));
    }
}
