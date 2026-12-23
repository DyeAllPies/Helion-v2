//! Per-kind action allow-lists for non-user principals (replaces
//! `internal/authz/rules.go`). A compile-time policy artifact — a new
//! entry is a policy decision that goes through code review, not a
//! runtime config flag. The absence of a rule means deny; there is no
//! implicit fall-through.

use crate::resource::{Action, ResourceKind};

/// Node principals never authorise against REST resources today. The
/// function exists (rather than `false` inlined at the call site) so a
/// future gRPC-over-authz migration has one place to add entries.
///
/// Before adding an entry here, ask: is the caller really a registered
/// node acting on the node-surface gRPC? If so, the gRPC handler is
/// probably the right enforcement point, not this REST `Allow` call.
pub(crate) fn node_allowed(_action: Action, _kind: ResourceKind) -> bool {
    false
}

/// The allow-list keyed by service name. Each service has a narrow set of
/// `(ResourceKind, Action)` pairs it may perform; a name not listed here
/// is implicitly denied on every action.
///
/// Naming invariant: these names MUST match the `Principal::service`
/// names used by `principal::service::*`. A rename there without a
/// matching rename here is a silent authz regression.
pub(crate) fn service_allowed(name: &str, action: Action, kind: ResourceKind) -> bool {
    use Action::*;
    use ResourceKind::*;

    matches!(
        (name, kind, action),
        // dispatcher — drives job state transitions. No delete, no reveal.
        ("dispatcher", Job, Read | List | Cancel)
        // workflow_runner — orchestrates workflow lifecycle, creates
        // child jobs.
        | ("workflow_runner", Job, Read | Write | List)
        | ("workflow_runner", Workflow, Read | List | Cancel)
        // retry_loop — re-enqueues failed jobs, gives up after max attempts.
        | ("retry_loop", Job, Read | List | Write | Cancel)
        // log_ingester — per-job log capture.
        | ("log_ingester", Job, Read)
        // log_reconciler — Badger-to-PG log flusher.
        | ("log_reconciler", Job, Read) // "retention" and "coordinator" are intentionally absent: retention
                                        // operates on its own analytics tables (not coordinator resources),
                                        // and coordinator-lifecycle events target the system resource,
                                        // which only admin principals may act on. Both names are still
                                        // valid Principal::service() values; they simply have no REST
                                        // allow-list entry.
    )
}
