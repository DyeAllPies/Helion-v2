//! Federation cluster enrollment: an admin-managed store of the remote
//! coordinators the `federation/*` analytics routes fan out to, with each
//! cluster's bearer token sealed at rest.
//!
//! ## Route map
//!
//!   GET    /admin/federation/clusters         -> {clusters: [summary...], total}
//!   POST   /admin/federation/clusters         {name, base_url, bearer_token} -> 201 summary
//!   PUT    /admin/federation/clusters/{name}  {bearer_token, base_url?} -> 200 summary (rotation)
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
//! `docs/security/auth.md` ("Cluster enrollment credential storage")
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
        summary: ClusterSummary,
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
}

fn record_to_summary(r: &ClusterRecord) -> ClusterSummary {
    ClusterSummary {
        name: r.name.clone(),
        base_url: r.base_url.clone(),
        created_at_nanos: r.created_at_nanos,
        created_by: r.created_by.clone(),
        updated_at_nanos: r.updated_at_nanos,
        updated_by: r.updated_by.clone(),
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
    if !matches!(url.scheme(), "http" | "https") {
        return Err(FederationClusterError::Validation(
            "base_url scheme must be http or https".into(),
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
                summary,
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

    /// Enrolls a new cluster, sealing `bearer_token` under the active KEK.
    pub fn enroll(
        &self,
        name: &str,
        base_url: &str,
        bearer_token: &str,
        actor: &str,
    ) -> Result<ClusterSummary> {
        validate_name(name)?;
        validate_base_url(base_url)?;
        validate_token(bearer_token)?;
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
        };
        self.persistence.put(&cluster_key(name), &record)?;
        self.reload_after_commit(record_to_summary(&record))
    }

    /// Replaces an enrolled cluster's token (and its URL when given),
    /// sealing the new token under the active KEK.
    pub fn rotate(
        &self,
        name: &str,
        base_url: Option<&str>,
        bearer_token: &str,
        actor: &str,
    ) -> Result<ClusterSummary> {
        validate_name(name)?;
        if let Some(url) = base_url {
            validate_base_url(url)?;
        }
        validate_token(bearer_token)?;
        let _guard = self.lock();
        let mut record = self.load(name)?;
        record.token = Some(self.ring.encrypt(bearer_token.as_bytes())?);
        if let Some(url) = base_url {
            record.base_url = url.to_string();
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
            let Some(env) = record.token.as_ref() else { continue };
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
}

fn summary_to_response(s: &ClusterSummary) -> ClusterResponse {
    ClusterResponse {
        name: s.name.clone(),
        base_url: s.base_url.clone(),
        created_at: iso8601(s.created_at_nanos),
        created_by: s.created_by.clone(),
        updated_at: iso8601(s.updated_at_nanos),
        updated_by: s.updated_by.clone(),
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
}

#[derive(Deserialize)]
struct RotateRequest {
    bearer_token: String,
    #[serde(default)]
    base_url: Option<String>,
}

/// Audits a successful mutation with the cluster's name and URL only. An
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
            json!({"name": summary.name, "base_url": summary.base_url}),
            Some(principal),
        ) {
            tracing::error!(error = %err, "audit log federation cluster change failed");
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
    let result = state
        .store
        .enroll(&req.name, &req.base_url, &req.bearer_token, &principal.id());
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
    let result = state.store.rotate(
        &name,
        req.base_url.as_deref(),
        &req.bearer_token,
        &principal.id(),
    );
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
