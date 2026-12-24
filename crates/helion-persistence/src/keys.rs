//! BadgerDB-era key schema, ported 1:1 (the schema itself is not Go-shaped —
//! it is the wire contract the scheduler/auth/audit subsystems rely on).
//!
//! ```text
//! nodes/{addr}                  – Node record, written on every heartbeat.
//! jobs/{id}                     – Job record, written on every state transition.
//! workflows/{id}                – Workflow record, written on every state transition.
//! certs/{nodeID}                – X.509 DER bytes for a node's certificate.
//! audit/{unix-nano}-{eventID}   – Audit event; append-only, never mutated.
//! tokens/{jti}                  – JWT metadata for revocation; carries a TTL.
//! auth/jwt_secret                – HS256 signing key, sealed or plaintext.
//! auth/root_token                – Root token, sealed or plaintext.
//! datasets/{name}/{version}     – Registered dataset metadata record.
//! models/{name}/{version}       – Registered model metadata record.
//! logs/{jobID}/{seq}            – Job log chunk (stdout/stderr) with no run recorded.
//! logs/{jobID}/{runID}.{seq}    – Job log chunk of one run.
//! groups/{name}                 – Feature-38 group-membership record.
//! secretpolicy/rules/{id}       – Per-key secret-ACL policy rule record.
//! webhooks/{id}                 – Issue #9 webhook registration record.
//! enrolled/{nodeID}             – durable enrolment marker ("enrolled:<id>"/"revoked:<id>"); no TTL.
//! ```
//!
//! The separator is `/` so a byte-order prefix scan returns every key under a
//! prefix in a single sequential range query.

pub const PREFIX_NODES: &str = "nodes/";
pub const PREFIX_JOBS: &str = "jobs/";
pub const PREFIX_WORKFLOWS: &str = "workflows/";
pub const PREFIX_CERTS: &str = "certs/";
pub const PREFIX_AUDIT: &str = "audit/";
pub const PREFIX_TOKENS: &str = "tokens/";
pub const PREFIX_AUTH: &str = "auth/";
pub const PREFIX_DATASETS: &str = "datasets/";
pub const PREFIX_MODELS: &str = "models/";
pub const PREFIX_LOGS: &str = "logs/";
pub const PREFIX_GROUPS: &str = "groups/";
pub const PREFIX_SECRET_POLICY: &str = "secretpolicy/rules/";
pub const PREFIX_WEBHOOKS: &str = "webhooks/";
pub const PREFIX_ENROLLED: &str = "enrolled/";

/// Key for the JWT signing secret (plaintext form).
pub fn jwt_secret_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}jwt_secret").into_bytes()
}

/// Key for the JWT signing secret (envelope-encrypted form).
pub fn jwt_secret_enc_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}jwt_secret:enc").into_bytes()
}

/// Key for the root token (plaintext form).
pub fn root_token_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}root_token").into_bytes()
}

/// Key for the root token (envelope-encrypted form).
pub fn root_token_enc_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}root_token:enc").into_bytes()
}

/// Key for the mTLS CA certificate PEM (plaintext: the cert is public).
pub fn ca_cert_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}ca_cert").into_bytes()
}

/// Key for the mTLS CA private key PEM (plaintext form).
pub fn ca_key_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}ca_key").into_bytes()
}

/// Key for the mTLS CA private key PEM (envelope-encrypted form).
pub fn ca_key_enc_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}ca_key:enc").into_bytes()
}

/// Key for the mTLS CA ML-DSA key seed record (plaintext form; never written).
pub fn ca_mldsa_seed_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}ca_mldsa_seed").into_bytes()
}

/// Key for the mTLS CA ML-DSA key seed record (envelope-encrypted form).
pub fn ca_mldsa_seed_enc_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}ca_mldsa_seed:enc").into_bytes()
}

/// Key for the sealed audit signing seeds (envelope-encrypted blob).
pub fn audit_sign_seed_enc_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}audit_sign_key:enc").into_bytes()
}

/// Key for the published audit public keys (JSON, public).
pub fn audit_sign_pub_key() -> Vec<u8> {
    format!("{PREFIX_AUTH}audit_sign_pub").into_bytes()
}

/// Key for a node record. `addr` is the node's address, e.g. `"10.0.0.1:8080"`.
pub fn node_key(addr: &str) -> Vec<u8> {
    format!("{PREFIX_NODES}{addr}").into_bytes()
}

/// Key for a node's durable enrolment marker. `node_id` is its registration identifier.
pub fn enrolled_key(node_id: &str) -> Vec<u8> {
    format!("{PREFIX_ENROLLED}{node_id}").into_bytes()
}

/// Key for a job record. `id` is the job's unique string identifier.
pub fn job_key(id: &str) -> Vec<u8> {
    format!("{PREFIX_JOBS}{id}").into_bytes()
}

/// Key for a workflow record. `id` is the workflow's unique string identifier.
pub fn workflow_key(id: &str) -> Vec<u8> {
    format!("{PREFIX_WORKFLOWS}{id}").into_bytes()
}

/// Key for a node's X.509 certificate. `node_id` is its registration identifier.
pub fn cert_key(node_id: &str) -> Vec<u8> {
    format!("{PREFIX_CERTS}{node_id}").into_bytes()
}

/// Key for an audit event.
///
/// Left-padded with zeros (`{:020}`) so lexicographic byte order agrees with
/// numeric time order for any timestamp that fits in 64 bits (valid until
/// year 2554). `event_id` disambiguates events sharing a nanosecond.
pub fn audit_key(unix_nanos: i64, event_id: &str) -> Vec<u8> {
    format!("{PREFIX_AUDIT}{unix_nanos:020}-{event_id}").into_bytes()
}

/// Key for a JWT revocation record. `jti` is the token's `jti` claim.
pub fn token_key(jti: &str) -> Vec<u8> {
    format!("{PREFIX_TOKENS}{jti}").into_bytes()
}

/// Key for a registered dataset entry. The `(name, version)` pair is
/// nested directly into the key so a prefix scan on `datasets/{name}/`
/// returns every version of that dataset for free.
pub fn dataset_key(name: &str, version: &str) -> Vec<u8> {
    format!("{PREFIX_DATASETS}{name}/{version}").into_bytes()
}

/// Key for a registered model entry — see [`dataset_key`] for the layout
/// rationale.
pub fn model_key(name: &str, version: &str) -> Vec<u8> {
    format!("{PREFIX_MODELS}{name}/{version}").into_bytes()
}

/// Key for a single job log chunk with no run recorded (the log store builds
/// the key of a run's chunk from [`log_prefix`]). Zero-padded `seq` (`{:020}`) keeps
/// lexicographic byte order equal to numeric sequence order, mirroring
/// [`audit_key`]'s timestamp padding.
pub fn log_key(job_id: &str, seq: u64) -> Vec<u8> {
    format!("{PREFIX_LOGS}{job_id}/{seq:020}").into_bytes()
}

/// Key prefix for every log chunk belonging to `job_id`; a prefix scan
/// on this returns each run's chunks in sequence order.
pub fn log_prefix(job_id: &str) -> Vec<u8> {
    format!("{PREFIX_LOGS}{job_id}/").into_bytes()
}

/// Key for a group record. `name` is the group's unique, validated name.
pub fn group_key(name: &str) -> Vec<u8> {
    format!("{PREFIX_GROUPS}{name}").into_bytes()
}

/// Key for a secret-policy rule record. `id` is the server-generated
/// opaque rule ID.
pub fn secret_policy_key(id: &str) -> Vec<u8> {
    format!("{PREFIX_SECRET_POLICY}{id}").into_bytes()
}

/// Key for a webhook registration record. `id` is the server-generated UUID.
pub fn webhook_key(id: &str) -> Vec<u8> {
    format!("{PREFIX_WEBHOOKS}{id}").into_bytes()
}
