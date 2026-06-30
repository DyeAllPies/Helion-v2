//! `helion-artifacts` — artifact-byte store abstraction for the Helion ML
//! pipeline. Replaces `internal/artifacts` (frozen on the `v2` branch).
//!
//! The store holds the *bytes* of ML artifacts (datasets, model
//! checkpoints, preprocessed features, metrics blobs). Metadata — names,
//! versions, lineage — lives in [`helion_registry`](../helion_registry);
//! this crate does not know about any of that. URIs returned by a
//! [`Store`] are opaque to callers — pass them back to `get`/`stat`/
//! `delete`, or hand them to a node so it can stage an input file before
//! running a job.
//!
//! [`store`] holds the backend-agnostic [`Store`] trait and its optional
//! capability traits ([`Multiparter`], [`PartPutter`], [`Presigner`],
//! [`KeyUrier`]), plus the checksum-verifying [`get_and_verify`] /
//! [`get_and_verify_to`] readers. [`local`] is the filesystem-backed
//! [`LocalStore`] — the default backend for dev/single-node deployments.
//! [`config`] is the env-var-driven `Store` factory and the
//! [`config::verify_store`] startup probe.
//!
//! Out of scope: the S3 backend (`s3.go`) — not yet ported, tracked as a
//! rust-rewrite follow-up issue. [`config::open`] fails loud on
//! `backend = "s3"` rather than silently downgrading to local.

pub mod config;
pub mod local;
pub mod store;

#[cfg(test)]
mod tests;

pub use config::{open, verify_store, Config};
pub use local::LocalStore;
pub use store::{
    get_and_verify, get_and_verify_to, ArtifactError, CompletedPart, KeyUrier, Metadata,
    Multiparter, PartPutter, Presigner, Result, Store, Uri, MAX_MULTIPART_PARTS,
};
