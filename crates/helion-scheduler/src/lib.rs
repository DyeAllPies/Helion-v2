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
//! - [`recovery`]: crash recovery. Ported from `recovery.go` — on restart,
//!   after `JobStore::restore()`, send nothing: requeue jobs that had not
//!   reached a node, leave those that may be on one for the dispatch loop to
//!   ask about, and mark `Lost` what nothing can follow up. Also holds the
//!   [`recovery::NodeDispatcher`] send seam (#75).
//! - [`scheduler`]: `Scheduler`, `Policy` (`RoundRobinPolicy`/
//!   `LeastLoadedPolicy`), label-selector and GPU-capacity filtering.
//!   Ported from `scheduler.go`/`policy.go` (#75).
//! - [`priority`]: `effective_priority`'s age-boosted priority
//!   calculation; `JobStore::pending_by_priority` lives on
//!   [`store::JobStore`] itself. Ported from `priority.go` (#75).
//! - [`usage`]: `NodeUsage`/`apply_usage`/`compute_node_usage`, all of
//!   `usage.go` — `compute_node_usage` is called once per `helion-api`
//!   dispatch tick and fed into [`scheduler::Scheduler::set_node_usage`]
//!   (#75, #78).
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
//! - [`workflow`]/[`workflow_store`]: `WorkflowStore` — workflow-level
//!   orchestration on top of `JobStore`/`helion_dag`. Ported from
//!   `workflow.go`/`workflow_submit.go`/`workflow_lifecycle.go`/
//!   `workflow_read.go`/`workflow_retry.go` (#73). Turned out not to need
//!   an async/tokio story after all — like `JobStore`, every persister
//!   call is synchronous redb I/O, not network I/O; the async need this
//!   crate's doc comment used to flag for #73 was actually node dispatch's
//!   (#75's territory), not workflow orchestration's.
//!
//! **Deferred to follow-up issues:**
//! - **Live event-bus publishing** (`events.Bus`/`publishEvent` in
//!   `job.go`/`job_transition.go`/`job_retry.go`/`workflow_lifecycle.go`):
//!   this crate has no event-bus abstraction to plug into yet, and none is
//!   invented here. Every Go call site that does `publishEvent` alongside
//!   `appendAuditAsync`/`persister.Save*` is ported as an audit-only write
//!   via `helion_persistence::Store::append_audit`. The audit write is
//!   also synchronous rather than Go's fire-and-forget goroutine — there
//!   is no async runtime in this crate to detach onto, so
//!   `auditWG`/`Close`'s drain logic has no equivalent here.
//! - **The dispatch *loop*** (`dispatch.go`'s `DispatchLoop`/
//!   `dispatchPending`) is now ported, but lives in `helion-api` rather
//!   than this crate — see that crate's `dispatch` module doc comment
//!   (#77). It needed `JobRecord`/`JobSpec` to carry `node_selector`,
//!   `resources`, `workflow_id`, and `inputs`, which landed via the full
//!   `coordinatorpb.Job`-equivalent proto in Phase 4 (#103/#106/#107);
//!   the *pieces* the loop assembles — node selection (`scheduler.rs`),
//!   priority ordering (`priority.rs`), and workflow eligibility
//!   (`workflow_store.rs`) — were already ported (#75/#73). Still
//!   deferred from the loop itself: artifact-reference resolution (next
//!   bullet) and event-bus publishing.
//! - **`shares.go`** (`UpdateShares` on `JobStore`/`WorkflowStore`): needs
//!   `internal/authz`'s `Share` type, which Phase 3 (#71) hasn't ported
//!   yet.
//! - **`job_update_inputs.go`'s `UpdateResolvedInputs`** (persisting a
//!   job's own outputs once it completes, the write-side counterpart to
//!   [`workflow_resolve`]'s read-side `resolve_job_inputs`): not covered
//!   by #76, still a follow-up.
//!
//! **Landed in #76** (params substitution, artifact resolution, lineage
//! join — previously deferred here pending `JobRecord`/`JobSpec` carrying
//! `Command`/`Inputs`/`Outputs`/`ResolvedOutputs`, which Phase 4's
//! #103/#106/#107 closed): see [`workflow_params`], [`workflow_resolve`],
//! [`workflow_lineage`].

pub mod backend;
pub mod certpin;
pub mod job;
pub mod join_policy;
pub mod node_record;
pub mod priority;
pub mod record;
pub mod recovery;
pub mod registry;
pub mod retry;
pub mod scheduler;
pub mod secret_env;
pub mod service_registry;
pub mod status;
pub mod store;
pub mod usage;
pub mod workflow;
pub mod workflow_lineage;
pub mod workflow_params;
pub mod workflow_resolve;
pub mod workflow_store;

pub use helion_dag as dag;
