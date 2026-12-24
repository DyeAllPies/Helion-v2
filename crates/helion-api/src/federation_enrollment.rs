//! Federation cluster enrollment: an admin-managed store of the remote
//! coordinators the `federation/*` analytics routes fan out to, with each
//! cluster's bearer token sealed at rest.
//!
//! ## Route map
//!
//!   GET    /admin/federation/clusters         -> {clusters: [summary...], total}
//!   POST   /admin/federation/clusters         {name, base_url, bearer_token, ca_cert?} -> 201 summary
//!   PUT    /admin/federation/clusters/{name}  {bearer_token, base_url?, ca_cert?} -> 200 summary (rotation;
//!                                             an absent ca_cert keeps the stored one, "" clears it)
//!   DELETE /admin/federation/clusters/{name}  -> 204
//!
//! Every route requires `Action::Admin` against `Resource::system()` plus
//! the shared `webauthn_tier_check`, the same gate as every other
//! operator-set runtime record (webhooks, groups, secret policies). An
//! enrolled cluster's token is a credential the coordinator presents to
//! another coordinator, so enrolling one is admin-equivalent.
//!
//! ## Why the token is sealed and never returned
//!
//! `docs/security/federation.md` ("Cluster enrollment credential storage")
//! requires cluster tokens to be stored encrypted, never in plaintext. Each
//! record holds the token only as a `KeyRing` envelope
//! ([`helion_secretstore::EncryptedEnvValue`]); the plaintext exists only in
//! the in-memory [`EnrolledClusters`] list the outbound fan-out reads. No
//! response type, error message, log line or audit detail carries the
//! token: summaries name the cluster and its URL only. The
//! `POST /admin/secretstore/rotate` sweep rewraps these envelopes under the
//! active KEK version ([`FederationClusterStore::rewrap_all`]).
//!
//! ## No plaintext fallback, and why the router is keyring-only
//!
//! Unlike `helion_auth::sealed`, there is no unsealed mode: without a
//! `HELION_SECRETSTORE_KEK` keyring the store is not opened, these routes
//! are not mounted (the same posture as the secretstore admin routes), and
//! the federation cluster list stays empty, so the federation routes 501.

use std::path::Path as FsPath;
use std::sync::{Arc, Mutex, RwLock};

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::get;
use axum::Router;
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, Resource};
use helion_secretstore::KeyRing;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::analytics_handlers::ClusterConfig;
use crate::auth::{authz_check, webauthn_tier_check, AuthState, AuthenticatedClaims};

/// Key prefix for enrolled cluster records. Kept local to this module: the
/// store file is dedicated to federation enrollment, so no other module
/// needs to address these keys.
const PREFIX_FEDERATION_CLUSTERS: &str = "federation/clusters/";

fn cluster_key(name: &str) -> Vec<u8> {
    format!("{PREFIX_FEDERATION_CLUSTERS}{name}").into_bytes()
}

/// Longest accepted bearer token, in bytes. Generous for any JWT or opaque
/// token while keeping a single request header bounded.
const MAX_TOKEN_BYTES: usize = 4096;
/// Longest accepted cluster name.
const MAX_NAME_CHARS: usize = 64;

/// The persisted shape of one enrolled cluster, a hand-rolled
/// `prost::Message` like the webhook and group records. The token is only
/// ever held here as the `KeyRing` envelope, never as plaintext.
#[derive(Clone, PartialEq, ::prost::Message)]
struct ClusterRecord {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(string, tag = "2")]
    base_url: String,
    #[prost(message, optional, tag = "3")]
    token: Option<helion_secretstore::EncryptedEnvValue>,
    #[prost(int64, tag = "4")]
    created_at_nanos: i64,
    #[prost(string, tag = "5")]
    created_by: String,
    #[prost(int64, tag = "6")]
    updated_at_nanos: i64,
    #[prost(string, tag = "7")]
    updated_by: String,
    /// The CA certificate the peer's TLS chain is verified against, in place
    /// of the public roots. Empty = none. Public, so not sealed.
    #[prost(string, tag = "8")]
    ca_cert_pem: String,
}

fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// The live, unsealed cluster list the federation routes read. Shared
/// between the enrollment store (the only writer) and the analytics state.
/// The federation handlers take one snapshot per request, so an enrollment
/// change is live for the next request without a restart, and a request in
/// flight keeps the list it started with.
///
/// Deliberately not `Debug`: it holds plaintext bearer tokens.
pub struct EnrolledClusters {
    current: RwLock<Arc<Vec<ClusterConfig>>>,
}

impl EnrolledClusters {
    pub fn empty() -> Self {
        Self {
            current: RwLock::new(Arc::new(Vec::new())),
        }
    }

    /// The current list. A poisoned lock still holds a whole `Arc` (the
    /// writer only swaps it), so the value is used rather than panicking.
    pub fn snapshot(&self) -> Arc<Vec<ClusterConfig>> {
        match self.current.read() {
            Ok(guard) => guard.clone(),
            Err(e) => e.into_inner().clone(),
        }
    }

    fn replace(&self, clusters: Vec<ClusterConfig>) {
        let next = Arc::new(clusters);
        match self.current.write() {
            Ok(mut guard) => *guard = next,
            Err(e) => *e.into_inner() = next,
        }
    }
}

/// Enrollment store errors. No variant's message ever contains a token:
/// validation messages name the rule broken, not the value.
#[derive(Debug, thiserror::Error)]
pub enum FederationClusterError {
    #[error("federation: cluster not enrolled")]
    NotFound,
    #[error("federation: cluster already enrolled")]
    AlreadyEnrolled,
    #[error("federation: invalid request: {0}")]
    Validation(String),
    #[error("federation: cannot seal cluster token: {0}")]
    Seal(#[from] helion_secretstore::Error),
    #[error("federation: persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),
    /// The store write committed but refreshing the live cluster list
    /// failed. Carries the committed change's summary so the caller can
    /// still audit it; the change is live after the next successful
    /// change or a restart.
    #[error("federation: change saved but live cluster list not refreshed: {source}")]
    SavedNotLive {
        /// Boxed to keep every `Result` of this module small.
        summary: Box<ClusterSummary>,
        source: Box<FederationClusterError>,
    },
}

type Result<T> = std::result::Result<T, FederationClusterError>;

/// An enrolled cluster as shown to operators: everything but the token.
#[derive(Debug)]
pub struct ClusterSummary {
    pub name: String,
    pub base_url: String,
    pub created_at_nanos: i64,
    pub created_by: String,
    pub updated_at_nanos: i64,
    pub updated_by: String,
    /// Empty = the public roots.
    pub ca_cert_pem: String,
}

fn record_to_summary(r: &ClusterRecord) -> ClusterSummary {
    ClusterSummary {
        name: r.name.clone(),
        base_url: r.base_url.clone(),
        created_at_nanos: r.created_at_nanos,
        created_by: r.created_by.clone(),
        updated_at_nanos: r.updated_at_nanos,
        updated_by: r.updated_by.clone(),
        ca_cert_pem: r.ca_cert_pem.clone(),
    }
}

fn validate_name(name: &str) -> Result<()> {
    let len = name.chars().count();
    if len == 0 || len > MAX_NAME_CHARS {
        return Err(FederationClusterError::Validation(format!(
            "name must be 1-{MAX_NAME_CHARS} characters"
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(FederationClusterError::Validation(
            "name may contain only A-Z, a-z, 0-9, '.', '_' and '-'".into(),
        ));
    }
    Ok(())
}

/// Same SSRF rule `fetch_cluster_json` applies at call time, enforced at
/// enrollment too so a blocked target is refused up front.
///
/// A URL carrying userinfo (a username or a password) is refused: the
/// `base_url` is stored in plaintext and returned in GET responses and
/// audit details, so a credential embedded in it would sit outside the
/// sealing the bearer token gets. The error names the field and never
/// echoes the URL.
fn validate_base_url(base_url: &str) -> Result<()> {
    let url = url::Url::parse(base_url)
        .map_err(|_| FederationClusterError::Validation("base_url is not a valid URL".into()))?;
    if url.scheme() != "https" {
        return Err(FederationClusterError::Validation(
            "base_url scheme must be https".into(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FederationClusterError::Validation(
            "base_url must not contain a username or password".into(),
        ));
    }
    let blocked = match url.host() {
        None => {
            return Err(FederationClusterError::Validation(
                "base_url must have a host".into(),
            ))
        }
        Some(url::Host::Ipv4(v4)) => helion_webhooks::is_blocked_target(v4.into()),
        Some(url::Host::Ipv6(v6)) => helion_webhooks::is_blocked_target(v6.into()),
        Some(url::Host::Domain(_)) => false,
    };
    if blocked {
        return Err(FederationClusterError::Validation(
            "base_url targets a blocked network address".into(),
        ));
    }
    Ok(())
}

/// A header-safe bearer value: non-empty, bounded, visible ASCII only (no
/// whitespace or control bytes that could split or corrupt the header).
fn validate_token(token: &str) -> Result<()> {
    if token.is_empty() {
        return Err(FederationClusterError::Validation(
            "bearer_token must not be empty".into(),
        ));
    }
    if token.len() > MAX_TOKEN_BYTES {
        return Err(FederationClusterError::Validation(format!(
            "bearer_token must be at most {MAX_TOKEN_BYTES} bytes"
        )));
    }
    if !token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(FederationClusterError::Validation(
            "bearer_token must contain only visible ASCII characters".into(),
        ));
    }
    Ok(())
}

/// The canonical PEM of the one CA certificate in `raw`. The reason is fixed
/// text, so a private key pasted here is never echoed or audited.
fn validate_ca_cert(raw: &str) -> Result<String> {
    helion_pqcrypto::outbound::canonical_ca_pem(raw).map_err(|_| {
        FederationClusterError::Validation("ca_cert must be one PEM CA certificate".into())
    })
}

/// The redb-backed enrollment store. Every mutation runs under
/// `write_lock` and ends with [`Self::reload`], so the shared
/// [`EnrolledClusters`] matches what is on disk unless that reload fails
/// (reported as [`FederationClusterError::SavedNotLive`]).
pub struct FederationClusterStore {
    persistence: helion_persistence::Store,
    ring: Arc<KeyRing>,
    live: Arc<EnrolledClusters>,
    write_lock: Mutex<()>,
}

impl FederationClusterStore {
    /// Opens the store and loads every enrolled cluster into `live`, so the
    /// federation routes see the persisted list from boot.
    pub fn open(
        path: impl AsRef<FsPath>,
        ring: Arc<KeyRing>,
        live: Arc<EnrolledClusters>,
    ) -> Result<Self> {
        let store = Self {
            persistence: helion_persistence::Store::open(path)?,
            ring,
            live,
            write_lock: Mutex::new(()),
        };
        store.reload()?;
        Ok(store)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn load(&self, name: &str) -> Result<ClusterRecord> {
        self.persistence
            .get::<ClusterRecord>(&cluster_key(name))
            .map_err(|err| match err {
                helion_persistence::Error::NotFound => FederationClusterError::NotFound,
                other => FederationClusterError::Persistence(other),
            })
    }

    /// Unseals every record and swaps the result into `live`. A record that
    /// cannot be unsealed (missing envelope, KEK version not loaded,
    /// tampered bytes) is skipped with an error log and left on disk, so
    /// one bad record never stops the coordinator from booting.
    fn reload(&self) -> Result<()> {
        let records = self
            .persistence
            .list::<ClusterRecord>(PREFIX_FEDERATION_CLUSTERS.as_bytes())?;
        let mut clusters = Vec::with_capacity(records.len());
        for record in records {
            let Some(env) = record.token.as_ref() else {
                tracing::error!(cluster = %record.name, "federation cluster record has no sealed token; skipped");
                continue;
            };
            let unsealed = self
                .ring
                .decrypt(env)
                .map_err(|e| e.to_string())
                .and_then(|bytes| {
                    String::from_utf8(bytes).map_err(|_| "unsealed token is not UTF-8".to_string())
                });
            match unsealed {
                Ok(bearer_token) => clusters.push(ClusterConfig {
                    name: record.name,
                    base_url: record.base_url,
                    bearer_token,
                    ca_cert_pem: (!record.ca_cert_pem.is_empty()).then_some(record.ca_cert_pem),
                }),
                Err(e) => {
                    tracing::error!(
                        cluster = %record.name,
                        kek_version = env.kek_version,
                        error = %e,
                        "cannot unseal federation cluster token; cluster skipped"
                    );
                }
            }
        }
        clusters.sort_by(|a, b| a.name.cmp(&b.name));
        self.live.replace(clusters);
        Ok(())
    }

    /// Refreshes `live` after a committed write. A reload failure is
    /// returned as [`FederationClusterError::SavedNotLive`] carrying
    /// `summary`, so the caller can tell a committed change (to be
    /// audited) from one that never reached disk.
    fn reload_after_commit(&self, summary: ClusterSummary) -> Result<ClusterSummary> {
        match self.reload() {
            Ok(()) => Ok(summary),
            Err(e) => Err(FederationClusterError::SavedNotLive {
                summary: Box::new(summary),
                source: Box::new(e),
            }),
        }
    }

    /// Every enrolled cluster, sorted by name. Reads records only; nothing
    /// is unsealed.
    pub fn list(&self) -> Result<Vec<ClusterSummary>> {
        let mut records = self
            .persistence
            .list::<ClusterRecord>(PREFIX_FEDERATION_CLUSTERS.as_bytes())?;
        records.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(records.iter().map(record_to_summary).collect())
    }

    /// Enrolls a new cluster read through the public roots, sealing
    /// `bearer_token` under the active KEK.
    pub fn enroll(
        &self,
        name: &str,
        base_url: &str,
        bearer_token: &str,
        actor: &str,
    ) -> Result<ClusterSummary> {
        self.enroll_with_ca(name, base_url, bearer_token, None, actor)
    }

    /// [`Self::enroll`] with the peer's CA certificate; `None` or `""` means
    /// the public roots.
    pub fn enroll_with_ca(
        &self,
        name: &str,
        base_url: &str,
        bearer_token: &str,
        ca_cert: Option<&str>,
        actor: &str,
    ) -> Result<ClusterSummary> {
        validate_name(name)?;
        validate_base_url(base_url)?;
        validate_token(bearer_token)?;
        let ca_cert_pem = match ca_cert {
            None | Some("") => String::new(),
            Some(pem) => validate_ca_cert(pem)?,
        };
        let _guard = self.lock();
        match self.load(name) {
            Ok(_) => return Err(FederationClusterError::AlreadyEnrolled),
            Err(FederationClusterError::NotFound) => {}
            Err(other) => return Err(other),
        }
        let now = now_nanos();
        let record = ClusterRecord {
            name: name.to_string(),
            base_url: base_url.to_string(),
            token: Some(self.ring.encrypt(bearer_token.as_bytes())?),
            created_at_nanos: now,
            created_by: actor.to_string(),
            updated_at_nanos: now,
            updated_by: actor.to_string(),
            ca_cert_pem,
        };
        self.persistence.put(&cluster_key(name), &record)?;
        self.reload_after_commit(record_to_summary(&record))
    }

    /// Replaces an enrolled cluster's token (and its URL when given),
    /// sealing the new token under the active KEK. The stored CA stays.
    pub fn rotate(
        &self,
        name: &str,
        base_url: Option<&str>,
        bearer_token: &str,
        actor: &str,
    ) -> Result<ClusterSummary> {
        self.rotate_with_ca(name, base_url, bearer_token, None, actor)
    }

    /// [`Self::rotate`] that can also change the CA certificate: `None` keeps
    /// the stored one, so a token rotation cannot drop it by omission, `""`
    /// clears it, and a PEM replaces it.
    pub fn rotate_with_ca(
        &self,
        name: &str,
        base_url: Option<&str>,
        bearer_token: &str,
        ca_cert: Option<&str>,
        actor: &str,
    ) -> Result<ClusterSummary> {
        validate_name(name)?;
        if let Some(url) = base_url {
            validate_base_url(url)?;
        }
        validate_token(bearer_token)?;
        let new_ca = match ca_cert {
            None => None,
            Some("") => Some(String::new()),
            Some(pem) => Some(validate_ca_cert(pem)?),
        };
        let _guard = self.lock();
        let mut record = self.load(name)?;
        record.token = Some(self.ring.encrypt(bearer_token.as_bytes())?);
        if let Some(url) = base_url {
            record.base_url = url.to_string();
        }
        if let Some(pem) = new_ca {
            record.ca_cert_pem = pem;
        }
        record.updated_at_nanos = now_nanos();
        record.updated_by = actor.to_string();
        self.persistence.put(&cluster_key(name), &record)?;
        self.reload_after_commit(record_to_summary(&record))
    }

    /// Removes an enrolled cluster. Returns the removed cluster's summary
    /// so the caller can audit its URL.
    pub fn remove(&self, name: &str) -> Result<ClusterSummary> {
        let _guard = self.lock();
        let record = self.load(name)?;
        self.persistence.delete(&cluster_key(name))?;
        self.reload_after_commit(record_to_summary(&record))
    }

    /// Rewraps every cluster token not already under the keyring's active
    /// KEK version, for the `POST /admin/secretstore/rotate` sweep, so the
    /// version that sealed a token can be dropped once the sweep reports
    /// zero scanned records. Returns `(rewrapped_envelopes, scanned_records)`.
    ///
    /// Follows `JobStore::rewrap_all`'s rules: a record with nothing sealed
    /// or already under the active version is skipped, and a rewrap error
    /// is propagated. Runs under `write_lock` so a concurrent enroll or
    /// rotate cannot write a fresh token that this sweep then overwrites
    /// with a rewrapped stale one. A token that cannot be rewrapped stops
    /// the sweep with an error log naming the cluster and KEK version, so
    /// the operator removes or re-enrolls that cluster (or loads its KEK)
    /// before dropping the old version, rather than the sweep reporting
    /// success while a token is still pinned to it.
    pub fn rewrap_all(&self) -> Result<(usize, usize)> {
        let _guard = self.lock();
        let active = self.ring.active_version().get();
        let records = self
            .persistence
            .list::<ClusterRecord>(PREFIX_FEDERATION_CLUSTERS.as_bytes())?;

        let mut rewrapped = 0usize;
        let mut scanned = 0usize;
        for mut record in records {
            // No envelope: nothing to rewrap; `reload` already logs it.
            let Some(env) = record.token.as_ref() else {
                continue;
            };
            let version = env.kek_version;
            if version == active {
                continue;
            }
            match self.ring.rewrap(env) {
                Ok(new_env) => {
                    // `updated_at_nanos`/`updated_by` stay as they are: a
                    // rewrap re-seals the same token, it is not an operator
                    // change of it.
                    record.token = Some(new_env);
                    self.persistence.put(&cluster_key(&record.name), &record)?;
                    rewrapped += 1;
                    scanned += 1;
                }
                Err(e) => {
                    tracing::error!(
                        cluster = %record.name,
                        kek_version = version,
                        error = %e,
                        "cannot rewrap federation cluster token; rotate sweep stopped"
                    );
                    return Err(e.into());
                }
            }
        }
        // The plaintext is unchanged, so the live list is too; reloading
        // keeps the "every write ends with a reload" invariant.
        self.reload()?;
        Ok((rewrapped, scanned))
    }
}

// ── admin REST ──────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct FederationEnrollmentApiState {
    pub store: Arc<FederationClusterStore>,
    pub auth: AuthState,
    /// `None` skips auditing, same as the other admin routers.
    pub audit: Option<Arc<AuditLogger>>,
    /// `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement posture.
    pub webauthn_tier: helion_webauthn::Tier,
}

impl FromRef<FederationEnrollmentApiState> for AuthState {
    fn from_ref(state: &FederationEnrollmentApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: FederationEnrollmentApiState) -> Router {
    Router::new()
        .route(
            "/admin/federation/clusters",
            get(list_clusters).post(enroll_cluster),
        )
        .route(
            "/admin/federation/clusters/{name}",
            axum::routing::put(rotate_cluster).delete(remove_cluster),
        )
        .with_state(state)
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn error_response(status: StatusCode, message: impl Into<String>) -> axum::response::Response {
    (
        status,
        Json(ErrorResponse {
            error: message.into(),
        }),
    )
        .into_response()
}

#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
fn require_admin(
    principal: &helion_authz::Principal,
) -> std::result::Result<(), axum::response::Response> {
    authz_check(principal, Action::Admin, &Resource::system())
}

fn cluster_error_response(err: FederationClusterError) -> axum::response::Response {
    match err {
        FederationClusterError::Validation(m) => error_response(StatusCode::BAD_REQUEST, m),
        FederationClusterError::NotFound => {
            error_response(StatusCode::NOT_FOUND, "cluster not enrolled")
        }
        FederationClusterError::AlreadyEnrolled => {
            error_response(StatusCode::CONFLICT, "cluster already enrolled")
        }
        e @ (FederationClusterError::Seal(_) | FederationClusterError::Persistence(_)) => {
            tracing::error!(error = %e, "federation cluster store error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
        FederationClusterError::SavedNotLive { summary, source } => {
            tracing::error!(
                cluster = %summary.name,
                error = %source,
                "federation cluster change saved but live cluster list reload failed"
            );
            error_response(StatusCode::INTERNAL_SERVER_ERROR, SAVED_NOT_LIVE_MESSAGE)
        }
    }
}

const SAVED_NOT_LIVE_MESSAGE: &str = "change saved but not live: the cluster list could not be \
     refreshed; it takes effect on the next successful change or a restart";

/// Turns a store mutation's result into a response. A committed change is
/// audited on both paths: on success, and when the write committed but the
/// live-list reload failed (`SavedNotLive`, answered 500 with the reload
/// error logged by [`cluster_error_response`]).
fn mutation_response(
    state: &FederationEnrollmentApiState,
    event: EventType,
    principal: &helion_authz::Principal,
    result: Result<ClusterSummary>,
    ok: impl FnOnce(&ClusterSummary) -> axum::response::Response,
) -> axum::response::Response {
    match result {
        Ok(summary) => {
            audit_change(state, event, principal, &summary);
            ok(&summary)
        }
        Err(err) => {
            if let FederationClusterError::SavedNotLive { summary, .. } = &err {
                audit_change(state, event, principal, summary);
            }
            cluster_error_response(err)
        }
    }
}

fn iso8601(nanos: i64) -> String {
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(nanos.max(0) as u64);
    time::OffsetDateTime::from(t)
        .format(&time::format_description::well_known::Rfc3339)
        .expect("valid timestamp")
}

/// An enrolled cluster in a response. There is no token field: the token
/// is write-only through this API.
#[derive(Serialize)]
struct ClusterResponse {
    name: String,
    base_url: String,
    created_at: String,
    created_by: String,
    updated_at: String,
    updated_by: String,
    /// A certificate is public, so it is shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    ca_cert: Option<String>,
}

fn summary_to_response(s: &ClusterSummary) -> ClusterResponse {
    ClusterResponse {
        name: s.name.clone(),
        base_url: s.base_url.clone(),
        created_at: iso8601(s.created_at_nanos),
        created_by: s.created_by.clone(),
        updated_at: iso8601(s.updated_at_nanos),
        updated_by: s.updated_by.clone(),
        ca_cert: (!s.ca_cert_pem.is_empty()).then(|| s.ca_cert_pem.clone()),
    }
}

#[derive(Serialize)]
struct ClusterListResponse {
    clusters: Vec<ClusterResponse>,
    total: usize,
}

/// Request bodies derive `Deserialize` only, never `Debug`, so the token
/// cannot reach a `{:?}` format.
#[derive(Deserialize)]
struct EnrollRequest {
    name: String,
    base_url: String,
    bearer_token: String,
    #[serde(default)]
    ca_cert: Option<String>,
}

#[derive(Deserialize)]
struct RotateRequest {
    bearer_token: String,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    ca_cert: Option<String>,
}

/// Audits a successful mutation with the cluster's name, URL and whether it
/// has its own CA, never the PEM. An
/// audit write failure is logged and the success still returned, as the
/// secretstore admin routes do: the mutation has already happened.
fn audit_change(
    state: &FederationEnrollmentApiState,
    event: EventType,
    principal: &helion_authz::Principal,
    summary: &ClusterSummary,
) {
    if let Some(audit) = &state.audit {
        if let Err(err) = audit.log(
            event,
            &principal.id(),
            json!({
                "name": summary.name,
                "base_url": summary.base_url,
                "custom_ca": !summary.ca_cert_pem.is_empty(),
            }),
            Some(principal),
        ) {
            tracing::error!(error = %err, "audit log federation cluster change failed");
        }
    }
}

/// The audit reason for a refused enroll or rotate, or `None` when the
/// request was not refused. A store fault is not a refusal.
fn refusal_reason(result: &Result<ClusterSummary>) -> Option<String> {
    match result {
        Err(FederationClusterError::Validation(reason)) => Some(reason.clone()),
        Err(FederationClusterError::AlreadyEnrolled) => Some("cluster already enrolled".into()),
        Err(FederationClusterError::NotFound) => Some("cluster not enrolled".into()),
        _ => None,
    }
}

/// Audits a refused enroll or rotate (400, 409 or 404). Every reason is fixed
/// text, so it carries no token or URL; the name is attacker-chosen, so it is
/// truncated. An audit write failure is logged and the refusal still returned.
fn audit_refusal(
    state: &FederationEnrollmentApiState,
    principal: &helion_authz::Principal,
    operation: &str,
    name: &str,
    reason: &str,
) {
    if let Some(audit) = &state.audit {
        if let Err(err) = audit.log(
            EventType::FederationClusterRejected,
            &principal.id(),
            json!({
                "operation": operation,
                "name": name.chars().take(MAX_NAME_CHARS).collect::<String>(),
                "reason": reason,
            }),
            Some(principal),
        ) {
            tracing::error!(error = %err, "audit log federation cluster refusal failed");
        }
    }
}

async fn list_clusters(
    State(state): State<FederationEnrollmentApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/admin/federation/clusters",
    )
    .await
    {
        return resp;
    }
    match state.store.list() {
        Ok(all) => {
            let clusters: Vec<ClusterResponse> = all.iter().map(summary_to_response).collect();
            Json(ClusterListResponse {
                total: clusters.len(),
                clusters,
            })
            .into_response()
        }
        Err(err) => cluster_error_response(err),
    }
}

async fn enroll_cluster(
    State(state): State<FederationEnrollmentApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Json(req): Json<EnrollRequest>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/admin/federation/clusters",
    )
    .await
    {
        return resp;
    }
    let result = state.store.enroll_with_ca(
        &req.name,
        &req.base_url,
        &req.bearer_token,
        req.ca_cert.as_deref(),
        &principal.id(),
    );
    if let Some(reason) = refusal_reason(&result) {
        audit_refusal(&state, &principal, "enroll", &req.name, &reason);
    }
    mutation_response(
        &state,
        EventType::FederationClusterEnrolled,
        &principal,
        result,
        |summary| (StatusCode::CREATED, Json(summary_to_response(summary))).into_response(),
    )
}

async fn rotate_cluster(
    State(state): State<FederationEnrollmentApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Path(name): Path<String>,
    Json(req): Json<RotateRequest>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        &format!("/admin/federation/clusters/{name}"),
    )
    .await
    {
        return resp;
    }
    let result = state.store.rotate_with_ca(
        &name,
        req.base_url.as_deref(),
        &req.bearer_token,
        req.ca_cert.as_deref(),
        &principal.id(),
    );
    if let Some(reason) = refusal_reason(&result) {
        audit_refusal(&state, &principal, "rotate", &name, &reason);
    }
    mutation_response(
        &state,
        EventType::FederationClusterRotated,
        &principal,
        result,
        |summary| Json(summary_to_response(summary)).into_response(),
    )
}

async fn remove_cluster(
    State(state): State<FederationEnrollmentApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Path(name): Path<String>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        &format!("/admin/federation/clusters/{name}"),
    )
    .await
    {
        return resp;
    }
    let result = state.store.remove(&name);
    mutation_response(
        &state,
        EventType::FederationClusterRemoved,
        &principal,
        result,
        |_| StatusCode::NO_CONTENT.into_response(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::num::NonZeroU32;
    use std::path::PathBuf;
    use tempfile::tempdir;

    const URL_A: &str = "https://cluster-a.example.com";
    const TOK: &str = "tok-s3cr3t-AAAA";

    fn new_ring() -> Arc<KeyRing> {
        Arc::new(
            KeyRing::new(
                NonZeroU32::new(1).unwrap(),
                &[7u8; helion_secretstore::KEK_SIZE],
            )
            .unwrap(),
        )
    }

    fn open_store() -> (
        tempfile::TempDir,
        Arc<FederationClusterStore>,
        Arc<EnrolledClusters>,
        Arc<KeyRing>,
        PathBuf,
    ) {
        let dir = tempdir().unwrap();
        let ring = new_ring();
        let live = Arc::new(EnrolledClusters::empty());
        let path = dir.path().join("federation");
        let store =
            Arc::new(FederationClusterStore::open(&path, ring.clone(), live.clone()).unwrap());
        (dir, store, live, ring, path)
    }

    fn open_state() -> (
        tempfile::TempDir,
        FederationEnrollmentApiState,
        Arc<helion_auth::TokenManager>,
        Arc<EnrolledClusters>,
    ) {
        let (dir, store, live, _ring, _path) = open_store();
        let auth_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(auth_store, None).unwrap());
        let state = FederationEnrollmentApiState {
            store,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        (dir, state, tokens, live)
    }

    async fn spawn(state: FederationEnrollmentApiState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        addr
    }

    fn auth_client(token: &str) -> reqwest::Client {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {token}")
                .parse()
                .expect("valid header value"),
        );
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap()
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    async fn body_of(resp: reqwest::Response) -> (u16, String) {
        let status = resp.status().as_u16();
        (status, resp.text().await.unwrap())
    }

    #[test]
    fn store_refuses_http_base_url() {
        let (_dir, store, live, _ring, _path) = open_store();
        let http_url = "http://cluster-a.example.com";
        let refused = |err: FederationClusterError| {
            assert!(
                matches!(&err, FederationClusterError::Validation(m)
                    if m.contains("base_url scheme must be https")),
                "{err}"
            );
        };

        refused(store.enroll("a", http_url, "tok-a", "alice").unwrap_err());
        assert!(store.list().unwrap().is_empty());

        store.enroll("a", URL_A, "tok-a", "alice").unwrap();
        refused(
            store
                .rotate("a", Some(http_url), "tok-b", "alice")
                .unwrap_err(),
        );
        assert_eq!(store.list().unwrap()[0].base_url, URL_A);
        assert_eq!(live.snapshot()[0].bearer_token, "tok-a");
    }

    #[test]
    fn store_enroll_list_remove_round_trip() {
        let (_dir, store, live, _ring, _path) = open_store();
        store.enroll("a", URL_A, "tok-a", "alice").unwrap();
        store
            .enroll("b", "https://cluster-b.example.com", "tok-b", "alice")
            .unwrap();

        let listed = store.list().unwrap();
        let names: Vec<&str> = listed.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert!(listed.iter().all(|c| c.created_by == "alice"));
        let snap = live.snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].name, "a");
        assert_eq!(snap[0].bearer_token, "tok-a");
        assert_eq!(snap[1].name, "b");
        assert_eq!(snap[1].bearer_token, "tok-b");

        let removed = store.remove("a").unwrap();
        assert_eq!(removed.name, "a");
        assert_eq!(removed.base_url, URL_A);
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "b");
        let snap = live.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].name, "b");

        assert!(matches!(
            store.remove("a"),
            Err(FederationClusterError::NotFound)
        ));
    }

    #[test]
    fn store_enroll_twice_is_already_enrolled() {
        let (_dir, store, live, _ring, _path) = open_store();
        store.enroll("a", URL_A, "first-tok", "alice").unwrap();
        let second = store.enroll("a", URL_A, "second-tok", "bob");
        assert!(matches!(
            second,
            Err(FederationClusterError::AlreadyEnrolled)
        ));
        let snap = live.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].bearer_token, "first-tok");
    }

    #[test]
    fn store_rotate_replaces_token_and_optionally_url() {
        let (_dir, store, live, _ring, _path) = open_store();
        store.enroll("a", URL_A, "old-tok", "alice").unwrap();

        let s = store.rotate("a", None, "new-tok-1", "bob").unwrap();
        assert_eq!(s.updated_by, "bob");
        assert_eq!(s.created_by, "alice");
        let snap = live.snapshot();
        assert_eq!(snap[0].bearer_token, "new-tok-1");
        assert_eq!(snap[0].base_url, URL_A);

        let new_url = "https://cluster-a2.example.com";
        store
            .rotate("a", Some(new_url), "new-tok-2", "carol")
            .unwrap();
        let snap = live.snapshot();
        assert_eq!(snap[0].bearer_token, "new-tok-2");
        assert_eq!(snap[0].base_url, new_url);
        assert_eq!(store.list().unwrap()[0].updated_by, "carol");

        assert!(matches!(
            store.rotate("nope", None, "tok", "bob"),
            Err(FederationClusterError::NotFound)
        ));
    }

    #[test]
    fn store_token_is_sealed_on_disk_never_plaintext() {
        let (_dir, store, _live, ring, path) = open_store();
        store.enroll("a", URL_A, TOK, "alice").unwrap();

        let record = store
            .persistence
            .get::<ClusterRecord>(&cluster_key("a"))
            .unwrap();
        let env = record.token.as_ref().expect("token is sealed");
        assert!(!contains(&env.ciphertext, TOK.as_bytes()));
        assert!(!contains(&env.wrapped_dek, TOK.as_bytes()));
        let encoded = prost::Message::encode_to_vec(&record);
        assert!(!contains(&encoded, TOK.as_bytes()));

        drop(store);
        let raw = std::fs::read(&path).unwrap();
        assert!(
            !contains(&raw, TOK.as_bytes()),
            "token found in the db file"
        );
        assert!(
            contains(&raw, b"federation/clusters/a"),
            "scan is vacuous: record key not found in the db file"
        );

        let live2 = Arc::new(EnrolledClusters::empty());
        let _reopened = FederationClusterStore::open(&path, ring, live2.clone()).unwrap();
        let snap = live2.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].bearer_token, TOK);
    }

    #[test]
    fn store_refuses_userinfo_base_url() {
        let (_dir, store, live, _ring, _path) = open_store();
        for url in [
            "https://user:pw@cluster-a.example.com",
            "https://user@cluster-a.example.com",
            "https://:pw@cluster-a.example.com",
        ] {
            let err = store.enroll("a", url, TOK, "alice").unwrap_err();
            assert!(
                matches!(err, FederationClusterError::Validation(_)),
                "{url}"
            );
            let msg = err.to_string();
            for bad in ["@", "pw", "cluster-a"] {
                assert!(
                    !msg.contains(bad),
                    "{url}: message {msg:?} contains {bad:?}"
                );
            }
        }
        assert!(store.list().unwrap().is_empty());
        assert!(live.snapshot().is_empty());

        store.enroll("a", URL_A, TOK, "alice").unwrap();
        let err = store
            .rotate(
                "a",
                Some("https://user:pw@cluster-b.example.com"),
                "tok-2",
                "bob",
            )
            .unwrap_err();
        assert!(matches!(err, FederationClusterError::Validation(_)));
        assert_eq!(live.snapshot()[0].base_url, URL_A);
        assert_eq!(store.list().unwrap()[0].base_url, URL_A);
    }

    #[test]
    fn store_validation_errors_never_echo_the_token() {
        let (_dir, store, _live, _ring, _path) = open_store();
        let err = store
            .enroll("a", URL_A, "bad token\twith-space", "alice")
            .unwrap_err();
        assert!(matches!(err, FederationClusterError::Validation(_)));
        assert!(!err.to_string().contains("bad token"));

        let err = store.enroll("a", URL_A, "", "alice").unwrap_err();
        assert!(matches!(err, FederationClusterError::Validation(_)));
        let long = "x".repeat(4097);
        let err = store.enroll("a", URL_A, &long, "alice").unwrap_err();
        assert!(matches!(err, FederationClusterError::Validation(_)));
        assert!(!err.to_string().contains(&long));
    }

    #[tokio::test]
    async fn http_enroll_list_rotate_delete_round_trip() {
        let (_dir, state, tokens, live) = open_state();
        let admin = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let c = auth_client(&admin);
        let base = format!("http://{addr}/admin/federation/clusters");

        let resp = c
            .post(&base)
            .json(&json!({"name": "a", "base_url": URL_A, "bearer_token": TOK}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["name"], "a");
        assert_eq!(body["base_url"], URL_A);

        let resp = c.get(&base).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);

        let resp = c
            .post(&base)
            .json(&json!({"name": "a", "base_url": URL_A, "bearer_token": "other-tok"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);

        let resp = c
            .put(format!("{base}/a"))
            .json(&json!({"bearer_token": "new-tok-BBBB"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(live.snapshot()[0].bearer_token, "new-tok-BBBB");

        let resp = c.delete(format!("{base}/a")).send().await.unwrap();
        assert_eq!(resp.status(), 204);
        assert!(live.snapshot().is_empty());

        let resp = c.delete(format!("{base}/a")).send().await.unwrap();
        assert_eq!(resp.status(), 404);

        let resp = c
            .put(format!("{base}/ghost"))
            .json(&json!({"bearer_token": "tok-zzz"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn http_responses_never_carry_the_token() {
        let (_dir, state, tokens, _live) = open_state();
        let admin = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let c = auth_client(&admin);
        let base = format!("http://{addr}/admin/federation/clusters");
        let rotated = "rotated-tok-CCCC";

        let post = c
            .post(&base)
            .json(&json!({"name": "a", "base_url": URL_A, "bearer_token": TOK}))
            .send()
            .await
            .unwrap();
        let post = body_of(post).await;
        assert_eq!(post.0, 201);
        let list = body_of(c.get(&base).send().await.unwrap()).await;
        assert_eq!(list.0, 200);
        let put = c
            .put(format!("{base}/a"))
            .json(&json!({"bearer_token": rotated}))
            .send()
            .await
            .unwrap();
        let put = body_of(put).await;
        assert_eq!(put.0, 200);
        let bad_name = c
            .post(&base)
            .json(&json!({"name": "bad name!", "base_url": URL_A, "bearer_token": TOK}))
            .send()
            .await
            .unwrap();
        let bad_name = body_of(bad_name).await;
        assert_eq!(bad_name.0, 400);
        let bad_token = c
            .post(&base)
            .json(&json!({"name": "b", "base_url": URL_A, "bearer_token": "leak me"}))
            .send()
            .await
            .unwrap();
        let bad_token = body_of(bad_token).await;
        assert_eq!(bad_token.0, 400);

        for (status, text) in [&post, &list, &put, &bad_name, &bad_token] {
            for secret in [TOK, rotated, "leak me"] {
                assert!(
                    !text.contains(secret),
                    "{status} response leaks {secret:?}: {text}"
                );
            }
            let v: serde_json::Value = serde_json::from_str(text).unwrap();
            assert!(v.get("bearer_token").is_none());
            if let Some(items) = v["clusters"].as_array() {
                assert!(items.iter().all(|e| e.get("bearer_token").is_none()));
            }
        }
    }

    #[tokio::test]
    async fn http_userinfo_base_url_is_400_and_not_echoed() {
        let (_dir, state, tokens, _live) = open_state();
        let admin = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let c = auth_client(&admin);
        let base = format!("http://{addr}/admin/federation/clusters");

        let resp = c
            .post(&base)
            .json(&json!({
                "name": "a",
                "base_url": "https://user:pw@cluster-a.example.com",
                "bearer_token": TOK,
            }))
            .send()
            .await
            .unwrap();
        let (status, text) = body_of(resp).await;
        assert_eq!(status, 400);
        for bad in ["@", "pw", "cluster-a"] {
            assert!(!text.contains(bad), "body {text:?} contains {bad:?}");
        }

        let resp = c.get(&base).send().await.unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 0);
    }

    #[tokio::test]
    async fn http_non_admin_is_forbidden_and_anonymous_is_unauthorized() {
        let (_dir, state, tokens, live) = open_state();
        let user = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let admin = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let c = auth_client(&user);
        let base = format!("http://{addr}/admin/federation/clusters");

        assert_eq!(c.get(&base).send().await.unwrap().status(), 403);
        let resp = c
            .post(&base)
            .json(&json!({"name": "a", "base_url": URL_A, "bearer_token": TOK}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        let resp = c
            .put(format!("{base}/a"))
            .json(&json!({"bearer_token": "new-tok"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        assert_eq!(
            c.delete(format!("{base}/a")).send().await.unwrap().status(),
            403
        );

        let anon = reqwest::Client::new().get(&base).send().await.unwrap();
        assert_eq!(anon.status(), 401);

        assert!(live.snapshot().is_empty());
        let body: serde_json::Value = auth_client(&admin)
            .get(&base)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["total"], 0);
    }

    #[test]
    fn empty_enrolled_clusters_snapshot_is_empty() {
        assert!(EnrolledClusters::empty().snapshot().is_empty());
    }

    /// [`open_state`] with an audit logger on a store of its own.
    fn open_state_with_audit() -> (
        tempfile::TempDir,
        FederationEnrollmentApiState,
        Arc<helion_auth::TokenManager>,
        Arc<AuditLogger>,
    ) {
        let (dir, mut state, tokens, _live) = open_state();
        let audit_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("audit")).unwrap());
        let audit = Arc::new(AuditLogger::new(audit_store, None));
        state.audit = Some(audit.clone());
        (dir, state, tokens, audit)
    }

    #[tokio::test]
    async fn http_enroll_with_ca_cert_audits_the_flag_and_not_the_pem() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", std::time::Duration::from_secs(60))
            .unwrap();
        let addr = spawn(state).await;
        let base = format!("http://{addr}/admin/federation/clusters");

        let resp = auth_client(&token)
            .post(&base)
            .json(
                &json!({"name": "a", "base_url": URL_A, "bearer_token": TOK, "ca_cert": ca_pem()}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 201);

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::FederationClusterEnrolled);
        assert_eq!(events[0].details["custom_ca"], true);
        let raw = serde_json::to_string(&events[0]).unwrap();
        assert!(!raw.contains("BEGIN CERTIFICATE"), "{raw}");
    }

    #[tokio::test]
    async fn http_refused_enroll_is_audited_without_token_or_address() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", std::time::Duration::from_secs(60))
            .unwrap();
        let addr = spawn(state).await;
        let base = format!("http://{addr}/admin/federation/clusters");

        let resp = auth_client(&token)
            .post(&base)
            .json(&json!({"name": "a", "base_url": "https://127.0.0.1", "bearer_token": TOK}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400);

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::FederationClusterRejected);
        assert_eq!(
            serde_json::to_value(events[0].event_type).unwrap(),
            "federation.cluster_rejected"
        );
        assert_eq!(events[0].actor, "user:alice");
        assert_eq!(events[0].details["operation"], "enroll");
        assert_eq!(events[0].details["name"], "a");
        assert_eq!(
            events[0].details["reason"],
            "base_url targets a blocked network address"
        );
        let raw = serde_json::to_string(&events[0]).unwrap();
        assert!(!raw.contains(TOK), "{raw}");
        assert!(!raw.contains("127.0.0.1"), "{raw}");
    }

    #[tokio::test]
    async fn http_refused_rotate_is_audited() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", std::time::Duration::from_secs(60))
            .unwrap();
        state.store.enroll("a", URL_A, TOK, "alice").unwrap();
        let addr = spawn(state).await;
        let base = format!("http://{addr}/admin/federation/clusters");

        let resp = auth_client(&token)
            .put(format!("{base}/a"))
            .json(&json!({"bearer_token": "leak me"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400);

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::FederationClusterRejected);
        assert_eq!(events[0].actor, "user:alice");
        assert_eq!(events[0].details["operation"], "rotate");
        assert_eq!(events[0].details["name"], "a");
        assert_eq!(
            events[0].details["reason"],
            "bearer_token must contain only visible ASCII characters"
        );
        let raw = serde_json::to_string(&events[0]).unwrap();
        assert!(!raw.contains("leak me"), "{raw}");
        assert!(!raw.contains(TOK), "{raw}");
    }

    #[tokio::test]
    async fn http_refused_enroll_records_a_truncated_name() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", std::time::Duration::from_secs(60))
            .unwrap();
        let addr = spawn(state).await;
        let base = format!("http://{addr}/admin/federation/clusters");

        let resp = auth_client(&token)
            .post(&base)
            .json(&json!({"name": "n".repeat(200), "base_url": URL_A, "bearer_token": TOK}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400);

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::FederationClusterRejected);
        assert_eq!(events[0].actor, "user:alice");
        assert_eq!(events[0].details["operation"], "enroll");
        assert_eq!(events[0].details["name"], "n".repeat(64));
    }

    #[tokio::test]
    async fn http_enroll_of_an_enrolled_name_is_audited() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", std::time::Duration::from_secs(60))
            .unwrap();
        state.store.enroll("a", URL_A, TOK, "alice").unwrap();
        let addr = spawn(state).await;
        let base = format!("http://{addr}/admin/federation/clusters");

        let resp = auth_client(&token)
            .post(&base)
            .json(&json!({"name": "a", "base_url": URL_A, "bearer_token": TOK}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 409);

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::FederationClusterRejected);
        assert_eq!(events[0].actor, "user:alice");
        assert_eq!(events[0].details["operation"], "enroll");
        assert_eq!(events[0].details["name"], "a");
        assert_eq!(events[0].details["reason"], "cluster already enrolled");
        let raw = serde_json::to_string(&events[0]).unwrap();
        assert!(!raw.contains(TOK), "{raw}");
        assert!(!raw.contains("cluster-a"), "{raw}");
    }

    #[tokio::test]
    async fn http_rotate_of_an_unknown_name_is_audited() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", std::time::Duration::from_secs(60))
            .unwrap();
        let addr = spawn(state).await;
        let base = format!("http://{addr}/admin/federation/clusters");

        let resp = auth_client(&token)
            .put(format!("{base}/nope"))
            .json(&json!({"bearer_token": TOK}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 404);

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::FederationClusterRejected);
        assert_eq!(events[0].actor, "user:alice");
        assert_eq!(events[0].details["operation"], "rotate");
        assert_eq!(events[0].details["name"], "nope");
        assert_eq!(events[0].details["reason"], "cluster not enrolled");
        let raw = serde_json::to_string(&events[0]).unwrap();
        assert!(!raw.contains(TOK), "{raw}");
    }

    fn ca_pem() -> String {
        let ca = helion_pqcrypto::ca::CA::new(None).unwrap();
        helion_pqcrypto::outbound::canonical_ca_pem(ca.cert_pem()).unwrap()
    }

    #[test]
    fn store_keeps_replaces_and_clears_the_ca() {
        let (_dir, store, live, ring, path) = open_store();
        let (first, second) = (ca_pem(), ca_pem());
        let live_ca = |live: &EnrolledClusters| live.snapshot()[0].ca_cert_pem.clone();

        let s = store
            .enroll_with_ca("a", URL_A, TOK, Some(&first), "alice")
            .unwrap();
        assert_eq!(s.ca_cert_pem, first);
        assert_eq!(live_ca(&live), Some(first.clone()));

        drop(store);
        let live = Arc::new(EnrolledClusters::empty());
        let store = FederationClusterStore::open(&path, ring, live.clone()).unwrap();
        assert_eq!(live_ca(&live), Some(first.clone()));

        store
            .rotate_with_ca("a", None, "tok-2", None, "bob")
            .unwrap();
        assert_eq!(live_ca(&live), Some(first));

        store
            .rotate_with_ca("a", None, "tok-3", Some(&second), "bob")
            .unwrap();
        assert_eq!(live_ca(&live), Some(second));

        let s = store
            .rotate_with_ca("a", None, "tok-4", Some(""), "bob")
            .unwrap();
        assert_eq!(s.ca_cert_pem, "");
        assert_eq!(live_ca(&live), None);
    }

    /// The record as it was stored before `ca_cert_pem` existed.
    #[derive(Clone, PartialEq, ::prost::Message)]
    struct RecordWithoutCa {
        #[prost(string, tag = "1")]
        name: String,
        #[prost(string, tag = "2")]
        base_url: String,
        #[prost(message, optional, tag = "3")]
        token: Option<helion_secretstore::EncryptedEnvValue>,
        #[prost(int64, tag = "4")]
        created_at_nanos: i64,
        #[prost(string, tag = "5")]
        created_by: String,
        #[prost(int64, tag = "6")]
        updated_at_nanos: i64,
        #[prost(string, tag = "7")]
        updated_by: String,
    }

    #[test]
    fn a_record_stored_before_ca_cert_still_loads() {
        let (_dir, store, live, ring, _path) = open_store();
        let record = RecordWithoutCa {
            name: "a".into(),
            base_url: URL_A.into(),
            token: Some(ring.encrypt(TOK.as_bytes()).unwrap()),
            created_at_nanos: 1,
            created_by: "alice".into(),
            updated_at_nanos: 1,
            updated_by: "alice".into(),
        };
        store.persistence.put(&cluster_key("a"), &record).unwrap();
        store.reload().unwrap();
        let snap = live.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].ca_cert_pem, None);
        assert_eq!(snap[0].bearer_token, TOK);
    }

    #[tokio::test]
    async fn http_enroll_with_ca_cert_returns_it_and_refuses_a_key() {
        let (_dir, state, tokens, live) = open_state();
        let admin = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let c = auth_client(&admin);
        let base = format!("http://{addr}/admin/federation/clusters");
        let pem = ca_pem();
        let key = helion_pqcrypto::ca::CA::new(None)
            .unwrap()
            .key_pem()
            .unwrap();

        let resp = c
            .post(&base)
            .json(&json!({"name": "k", "base_url": URL_A, "bearer_token": TOK, "ca_cert": key}))
            .send()
            .await
            .unwrap();
        let (status, body) = body_of(resp).await;
        assert_eq!(status, 400, "{body}");
        let secret_line = key.lines().nth(1).unwrap();
        assert!(!body.contains(secret_line), "{body}");

        let resp = c
            .post(&base)
            .json(&json!({"name": "a", "base_url": URL_A, "bearer_token": TOK, "ca_cert": pem}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["ca_cert"], pem.as_str());

        let resp = c
            .put(format!("{base}/a"))
            .json(&json!({"bearer_token": "new-tok", "ca_cert": ""}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert!(body.get("ca_cert").is_none(), "{body}");
        assert_eq!(live.snapshot()[0].ca_cert_pem, None);
    }
}
