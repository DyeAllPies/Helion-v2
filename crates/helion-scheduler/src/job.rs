//! Typestate job lifecycle — illegal transitions are compile errors rather
//! than a runtime table lookup.
//!
//! Ported from the *reachable* subset of `internal/cluster/job.go`'s
//! `allowedTransitions` (see [`crate::status`] for why `Retrying` and the
//! `Failed`/`Timeout` → `Retrying` edges are data-only, not typestate:
//! they're dead in the real Go control flow). `MarkLost` is modeled via
//! the [`NonTerminal`] marker trait so it stays reachable from every
//! non-terminal state without duplicating the method on each one.

use std::marker::PhantomData;
use std::time::{Duration, SystemTime};

/// Fields common to every lifecycle stage. Mirrors the DAG-relevant
/// subset of `coordinatorpb.Job` — env, args, secrets, etc. are out of
/// scope for the typestate itself and belong on whatever wraps `Job<S>`
/// once `helion-persistence` integration lands.
#[derive(Debug, Clone)]
pub struct JobData {
    pub id: String,
    pub node_id: Option<String>,
    pub created_at: SystemTime,
    pub dispatched_at: Option<SystemTime>,
    pub finished_at: Option<SystemTime>,
    pub exit_code: i32,
    pub error: Option<String>,
}

impl JobData {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            node_id: None,
            created_at: SystemTime::now(),
            dispatched_at: None,
            finished_at: None,
            exit_code: 0,
            error: None,
        }
    }
}

pub struct Pending;
pub struct Scheduled;
pub struct Dispatching;
pub struct Running;
pub struct Completed;
pub struct Failed;
pub struct Timeout;
pub struct Cancelled;
pub struct Skipped;
pub struct ServeReady;
pub struct Lost;

/// A job pinned to lifecycle stage `S`. Each stage exposes only the
/// transitions `internal/cluster/job.go`'s table allows from it — there is
/// no escape hatch, so `Job<Completed>.dispatch()` is a compile error, not
/// a runtime `ErrInvalidTransition`.
pub struct Job<S> {
    data: JobData,
    _state: PhantomData<S>,
}

impl<S> Job<S> {
    pub fn data(&self) -> &JobData {
        &self.data
    }

    fn retag<T>(self) -> Job<T> {
        Job {
            data: self.data,
            _state: PhantomData,
        }
    }
}

impl Job<Pending> {
    pub fn new(data: JobData) -> Self {
        Job {
            data,
            _state: PhantomData,
        }
    }

    pub fn schedule(mut self, node_id: impl Into<String>) -> Job<Scheduled> {
        self.data.node_id = Some(node_id.into());
        self.retag()
    }

    pub fn dispatch(mut self) -> Job<Dispatching> {
        self.data.dispatched_at = Some(SystemTime::now());
        self.retag()
    }

    pub fn cancel(mut self, reason: impl Into<String>) -> Job<Cancelled> {
        self.data.finished_at = Some(SystemTime::now());
        self.data.error = Some(reason.into());
        self.retag()
    }

    pub fn skip(mut self, reason: impl Into<String>) -> Job<Skipped> {
        self.data.finished_at = Some(SystemTime::now());
        self.data.error = Some(reason.into());
        self.retag()
    }

    /// Pre-dispatch validation failure (e.g. workflow artifact
    /// resolution) where no node was ever picked — see `job.go`'s note
    /// on why `Pending → Failed` is terminal: the node-report path that
    /// would normally trigger a retry never fires for these.
    pub fn fail(mut self, reason: impl Into<String>) -> Job<Failed> {
        self.data.finished_at = Some(SystemTime::now());
        self.data.error = Some(reason.into());
        self.retag()
    }
}

impl Job<Scheduled> {
    pub fn dispatch(mut self) -> Job<Dispatching> {
        self.data.dispatched_at = Some(SystemTime::now());
        self.retag()
    }

    pub fn cancel(mut self, reason: impl Into<String>) -> Job<Cancelled> {
        self.data.finished_at = Some(SystemTime::now());
        self.data.error = Some(reason.into());
        self.retag()
    }

    /// Reverts a scheduling decision (e.g. the chosen node became
    /// unhealthy before dispatch) without going through `Cancelled`.
    pub fn revert_to_pending(self) -> Job<Pending> {
        self.retag()
    }
}

impl Job<Dispatching> {
    pub fn start_running(self) -> Job<Running> {
        self.retag()
    }

    pub fn fail(mut self, reason: impl Into<String>) -> Job<Failed> {
        self.data.finished_at = Some(SystemTime::now());
        self.data.error = Some(reason.into());
        self.retag()
    }
}

impl Job<Running> {
    pub fn complete(mut self, exit_code: i32) -> Job<Completed> {
        self.data.finished_at = Some(SystemTime::now());
        self.data.exit_code = exit_code;
        self.retag()
    }

    pub fn fail(mut self, exit_code: i32, reason: impl Into<String>) -> Job<Failed> {
        self.data.finished_at = Some(SystemTime::now());
        self.data.exit_code = exit_code;
        self.data.error = Some(reason.into());
        self.retag()
    }

    pub fn timeout(mut self) -> Job<Timeout> {
        self.data.finished_at = Some(SystemTime::now());
        self.retag()
    }

    pub fn cancel(mut self, reason: impl Into<String>) -> Job<Cancelled> {
        self.data.finished_at = Some(SystemTime::now());
        self.data.error = Some(reason.into());
        self.retag()
    }

    /// Reached by a service job once its health prober confirms the
    /// underlying process is healthy; the service keeps running
    /// independently — this is terminal only for DAG/workflow purposes.
    pub fn serve_ready(self) -> Job<ServeReady> {
        self.retag()
    }
}

/// Implemented by every state `MarkLost` can apply to — the crash-recovery
/// path is reachable from any in-flight state, bypassing the normal
/// per-state transition methods, just as `JobStore.MarkLost` bypasses
/// `allowedTransitions` in the Go original.
pub trait NonTerminal {}
impl NonTerminal for Pending {}
impl NonTerminal for Scheduled {}
impl NonTerminal for Dispatching {}
impl NonTerminal for Running {}

impl<S: NonTerminal> Job<S> {
    pub fn mark_lost(mut self, reason: impl Into<String>) -> Job<Lost> {
        self.data.finished_at = Some(SystemTime::now());
        self.data.error = Some(reason.into());
        self.retag()
    }
}

/// Mirrors `JobStore.ResetForRerun`: forcibly moves a terminal job back to
/// pending, bypassing `RetryPolicy` — an operator-requested re-run, not
/// the automatic failure-triggered retry path. Attempt count resets to 0
/// since this is a fresh run.
pub trait Terminal {}
impl Terminal for Completed {}
impl Terminal for Failed {}
impl Terminal for Timeout {}
impl Terminal for Cancelled {}
impl Terminal for Skipped {}
impl Terminal for ServeReady {}
impl Terminal for Lost {}

impl<S: Terminal> Job<S> {
    pub fn reset_for_rerun(mut self) -> Job<Pending> {
        self.data.node_id = None;
        self.data.dispatched_at = None;
        self.data.finished_at = None;
        self.data.error = None;
        self.data.exit_code = 0;
        self.retag()
    }
}

/// Elapsed wall-clock time since creation, as of `finished_at` for a
/// terminal job — used by completion-event duration reporting in the Go
/// original (`JobStore.Transition`'s `JobCompleted` event).
pub fn duration_since_created(data: &JobData) -> Option<Duration> {
    data.finished_at
        .and_then(|f| f.duration_since(data.created_at).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(id: &str) -> Job<Pending> {
        Job::new(JobData::new(id))
    }

    #[test]
    fn pending_to_dispatching_to_running_to_completed() {
        let j = pending("j1").dispatch().start_running().complete(0);
        assert_eq!(j.data().exit_code, 0);
        assert!(j.data().finished_at.is_some());
    }

    #[test]
    fn pending_to_scheduled_to_dispatching() {
        let j = pending("j2").schedule("node-1").dispatch();
        assert_eq!(j.data().node_id.as_deref(), Some("node-1"));
        assert!(j.data().dispatched_at.is_some());
    }

    #[test]
    fn scheduled_can_revert_to_pending() {
        let j = pending("j3").schedule("node-1").revert_to_pending();
        // Still schedulable again from pending.
        let _ = j.schedule("node-2");
    }

    #[test]
    fn running_can_fail_with_exit_code() {
        let j = pending("j4").dispatch().start_running().fail(1, "boom");
        assert_eq!(j.data().exit_code, 1);
        assert_eq!(j.data().error.as_deref(), Some("boom"));
    }

    #[test]
    fn running_can_reach_serve_ready() {
        let _j = pending("j5").dispatch().start_running().serve_ready();
    }

    #[test]
    fn pending_can_fail_directly_without_dispatch() {
        // Mirrors job.go's note: Pending -> Failed is terminal because no
        // node was ever picked.
        let j = pending("j6").fail("artifact resolution failed");
        assert_eq!(
            j.data().error.as_deref(),
            Some("artifact resolution failed")
        );
    }

    #[test]
    fn mark_lost_reachable_from_any_non_terminal_state() {
        let _from_pending = pending("j7").mark_lost("crash");
        let _from_dispatching = pending("j8").dispatch().mark_lost("crash");
        let _from_running = pending("j9").dispatch().start_running().mark_lost("crash");
    }

    #[test]
    fn reset_for_rerun_clears_terminal_fields() {
        let terminal = pending("j10")
            .dispatch()
            .start_running()
            .fail(127, "not found");
        let pending_again = terminal.reset_for_rerun();
        assert!(pending_again.data().error.is_none());
        assert_eq!(pending_again.data().exit_code, 0);
        assert!(pending_again.data().finished_at.is_none());
    }

    #[test]
    fn duration_since_created_is_some_once_finished() {
        let j = pending("j11").dispatch().start_running().complete(0);
        assert!(duration_since_created(j.data()).is_some());
    }

    #[test]
    fn duration_since_created_is_none_while_in_flight() {
        let j = pending("j12").dispatch();
        assert!(duration_since_created(j.data()).is_none());
    }

    // ── Compile-time guarantees ──────────────────────────────────────
    //
    // These don't run — they document, at the type level, that illegal
    // transitions from job.go's table are unrepresentable. Uncomment any
    // line to see the compile error:
    //
    // let j: Job<Completed> = pending("x").dispatch().start_running().complete(0);
    // j.dispatch(); // ERROR: no method `dispatch` on Job<Completed>
    //
    // let j: Job<Pending> = pending("x");
    // j.complete(0); // ERROR: no method `complete` on Job<Pending>
}
