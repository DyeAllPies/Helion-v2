//! `helion-scheduler` — typestate job lifecycle, transition rules, and
//! retry policy. Replaces the in-scope-for-this-issue slice of
//! `internal/cluster` (frozen on the `v2` branch).
//!
//! ## Scope of this crate today
//!
//! Ported and tested: the typestate job lifecycle ([`job`]), the
//! normal-transition table and terminal-state rules ([`status`]), and
//! retry-policy/backoff evaluation ([`retry`]). [`dag`] re-exports
//! `helion-dag`, carved out as its own crate per the rewrite plan's
//! wasm-path rationale.
//!
//! **Deferred to follow-up issues** (this phase's scope was the
//! architectural typestate pattern, not a line-for-line port of every file
//! in `internal/cluster`): `JobStore`'s persistence/audit/event-bus
//! integration (`job.go`/`job_submit.go`/`job_read.go`/`mem_job_persister.go`),
//! crash recovery (`recovery.go`), node dispatch and the scheduler's
//! node-selection heuristics (`dispatch.go`, `node_dispatcher.go`,
//! `scheduler.go`, `priority.go`, `shares.go`, `usage.go`), the node/service
//! registry (`registry*.go`, `service_registry.go`), workflow-level
//! orchestration (`workflow*.go`), and `certpin.go`/`policy*.go`. Those need
//! `helion-persistence` (done, #68) wired in plus an async/tokio story this
//! issue didn't need to settle, so they're real follow-up work, not an
//! oversight.

pub mod job;
pub mod retry;
pub mod status;

pub use helion_dag as dag;
