//! Embedded KV store wrapper + key schema for Helion's coordinator state.
//!
//! Replaces `internal/persistence` (frozen on the `v2` branch). Backed by
//! `redb` rather than BadgerDB — see `docs/architecture/rust-rewrite.md`
//! for the rationale.

mod error;
mod keys;
mod store;

pub use error::{Error, Result};
pub use keys::{
    audit_key, cert_key, job_key, node_key, token_key, workflow_key, PREFIX_AUDIT, PREFIX_CERTS,
    PREFIX_JOBS, PREFIX_NODES, PREFIX_TOKENS, PREFIX_WORKFLOWS,
};
pub use store::Store;
