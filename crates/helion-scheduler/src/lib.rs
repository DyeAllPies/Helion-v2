//! `helion-scheduler` — typestate job lifecycle, transition rules, retry
//! policy, and the persistence-backed `JobStore`. Replaces the
//! in-scope-for-this-issue slice of `internal/cluster` (frozen on the `v2`
//! branch).
//!
//! ## Scope of this crate today
//!
//! Ported and tested:
//! - The typestate job lifecycle ([`job`]), the normal-transition table
//!   and terminal-state rules ([`status`]), and retry-policy/backoff
//!   evaluation ([`retry`]) — the pure, no-I/O half (#70).
//! - [`store`]: `JobStore`, the I/O-coupled half — submit, get/list,
//!   transition, cancel, mark-lost, reset-for-rerun, the stateful half of
//!   retry (`retry_if_eligible`, built on [`retry`]'s pure functions),
//!   priority updates, and the unschedulable-reason annotation. Ported
//!   from `job.go`/`job_submit.go`/`job_read.go`/`job_cancel.go`/
//!   `job_transition.go`/`job_retry.go`/`job_update_priority.go`/
//!   `job_unschedulable_reason.go`, backed by `helion-persistence::Store`
//!   directly (no `JobPersister` trait — see `store.rs`'s module doc
//!   comment for why a trait-for-one-impl doesn't make the cut here) (#72).
//! - [`record`]: the runtime-tagged `JobRecord` persisted shape that
//!   bridges the compile-time typestate (`job.rs`) and the `HashMap`
//!   `JobStore` needs to hold jobs of differing lifecycle stages in one
//!   collection.
//! - [`recovery`]: the mark-lost half of crash recovery only — on
//!   restart, after `JobStore::restore()`, scan for in-flight jobs and
//!   mark them `Lost`. Ported from the relevant slice of `recovery.go`.
//! - [`registry`]: `NodeRegistry` — node registration, heartbeat
//!   processing, stale-node pruning, and revocation. Ported from
//!   `registry.go`/`registry_node.go`/`registry_register.go`/
//!   `registry_heartbeat.go`/`registry_read.go`/`registry_revoke.go` (#74).
//! - [`certpin`]: certificate fingerprint pinning (`certpin.go`'s
//!   `CertPinner`/`MemCertPinner` half only — ML-DSA verification and cert
//!   issuance are deferred, see `registry.rs`'s module doc comment) (#74).
//! - [`service_registry`]: `ServiceRegistry`, the in-memory live
//!   inference-service-endpoint map. Ported from `service_registry.go`
//!   (#74).
//! - [`dag`] re-exports `helion-dag`, carved out as its own crate per the
//!   rewrite plan's wasm-path rationale.
//!
//! **Deferred to follow-up issues:**
//! - **Live event-bus publishing** (`events.Bus`/`publishEvent` in
//!   `job.go`/`job_transition.go`/`job_retry.go`): this crate has no
//!   event-bus abstraction to plug into yet, and none is invented here.
//!   Every Go call site that does `publishEvent` alongside
//!   `appendAuditAsync` is ported as an audit-only write via
//!   `helion_persistence::Store::append_audit`. The audit write is also
//!   synchronous rather than Go's fire-and-forget goroutine — there is no
//!   async runtime in this crate to detach onto, so `auditWG`/`Close`'s
//!   drain logic has no equivalent here.
//! - **`RecoveryManager`'s dispatch half** (`recovery.go`'s `Dispatcher`
//!   interface, grace-period wait, and `recoverOne`'s re-dispatch
//!   attempt): needs the dispatch path (#75), which doesn't exist yet.
//!   Only the mark-lost half (what happens when there is nothing to
//!   redispatch to) is ported — see `recovery.rs`'s module doc comment.
//! - **Node dispatch and the scheduler's node-selection heuristics**
//!   (`dispatch.go`, `node_dispatcher.go`, `scheduler.go`, `priority.go`,
//!   `shares.go`, `usage.go`) and **workflow-level orchestration**
//!   (`workflow*.go`). These need an async/tokio story this crate hasn't
//!   settled yet — tracked as #75 and #73 respectively.
//! - **`UpdateResolvedInputs`** (`job_update_inputs.go`): workflow
//!   artifact-rewrite plumbing that depends on the not-yet-ported
//!   `ArtifactBinding`/workflow-resolution types (#73's territory) —
//!   skipped rather than ported against a placeholder type.

pub mod certpin;
pub mod job;
pub mod node_record;
pub mod record;
pub mod recovery;
pub mod registry;
pub mod retry;
pub mod service_registry;
pub mod status;
pub mod store;

pub use helion_dag as dag;
