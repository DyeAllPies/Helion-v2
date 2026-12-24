//! Embedded KV store wrapper + key schema for Helion's coordinator state.
//!
//! Replaces `internal/persistence` (frozen on the `v2` branch). Backed by
//! `redb` rather than BadgerDB — see `docs/architecture/rust-rewrite.md`
//! for the rationale.

mod error;
mod keys;
mod store;
mod sweeper;

pub use error::{Error, Result};
pub use keys::{
    audit_key, audit_sign_pub_key, audit_sign_seed_enc_key, ca_cert_key, ca_key_enc_key,
    ca_key_key, ca_mldsa_seed_enc_key, ca_mldsa_seed_key, cert_key, dataset_key, enrolled_key,
    group_key, job_key, jwt_secret_enc_key, jwt_secret_key, log_key, log_prefix, model_key,
    node_key, root_token_enc_key, root_token_key, secret_policy_key, token_key, webhook_key,
    workflow_key, PREFIX_AUDIT, PREFIX_AUTH, PREFIX_CERTS, PREFIX_DATASETS, PREFIX_ENROLLED,
    PREFIX_GROUPS, PREFIX_JOBS, PREFIX_LOGS, PREFIX_MODELS, PREFIX_NODES, PREFIX_SECRET_POLICY,
    PREFIX_TOKENS, PREFIX_WEBHOOKS, PREFIX_WORKFLOWS,
};
pub use store::Store;
pub use sweeper::Sweeper;
