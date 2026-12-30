//! Dataset upload REST handlers — ports `internal/api/handlers_dataset_upload.go`'s
//! 6 routes (issue #126, the `helion-artifacts` (#0 scope note: crate landed
//! with no consuming router yet) follow-up flagged in `helion-coordinator`'s
//! `main.rs` doc comment).
//!
//!   POST /api/datasets/upload-url        — presigned-URL issuance (S3) or
//!                                            proxy-token issuance (local)
//!   PUT  /api/datasets/upload-proxy      — proxy upload for backends with
//!                                            no out-of-band signing
//!   POST /api/datasets/multipart-init    — start a multipart upload
//!   PUT  /api/datasets/multipart-part    — proxy one part's bytes (local only)
//!   POST /api/datasets/multipart-complete
//!   POST /api/datasets/multipart-abort
//!
//! ## Idiomatic deviations from the Go original
//!
//! Go type-asserts `s.artifactStore` against `artifacts.Presigner`/
//! `artifacts.KeyURIer`/`artifacts.Multiparter`/`artifacts.PartPutter` at
//! request time, since a single `Store` interface value could be any
//! backend. This module instead takes an [`ArtifactBackend`] enum, fixed at
//! `helion-coordinator` startup once the concrete `Store` type is known —
//! the "does this backend support presigning" question is answered by
//! matching on the enum variant, not by a runtime capability probe. This
//! also sidesteps a real gap in `helion-artifacts`' trait design: with only
//! `Box<dyn Store>` in hand (as `helion_artifacts::config::open` returns),
//! there would be no way to downcast to call `S3Store::presign_upload_part`
//! (an inherent method, not a trait method — see that method's doc comment
//! in `s3.rs`) or `LocalStore`'s multipart methods. Threading the concrete
//! `Arc<LocalStore>`/`Arc<S3Store>` through instead avoids needing
//! `Any`/downcasting entirely.
//!
//! Upload/multipart session tokens reuse `helion_persistence::Store`'s
//! `put_raw_with_ttl`/`get_raw`/`delete` (JSON-encoded records) rather than
//! introducing a new `TokenStore` trait — Go's `auth.TokenStore` is a
//! narrow single-purpose interface here served just as well by the same
//! `helion_persistence::Store` every other subsystem already uses, keyed
//! under a distinct prefix exactly as Go's `uploadTokenPrefix`/
//! `multipartTokenPrefix` do.
//!
//! ## Narrower than the Go original
//!
//! No
//! `registryPreflight`-style rate limiting (Go's dataset-upload handlers
//! don't call it either — only the read-heavy registry GETs do). Uses
//! `AuthenticatedPrincipal` (JWT bearer) for the two `POST .../init` routes
//! exactly as Go's `registryPreflight` does; the proxy PUT routes remain
//! token-gated only, matching Go's comment that a single-use upload token
//! already encodes the same authorization a bearer token would. Both POST
//! routes require `Action::Write` on a dataset the caller would own, the rule
//! dataset registration applies, so job and node tokens are refused before
//! anything is minted (#288).

use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{FromRef, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{post, put};
use axum::Router;
use futures_util::TryStreamExt;
use helion_artifacts::{
    ArtifactError, CompletedPart, KeyUrier, LocalStore, Multiparter, PartPutter, Presigner, S3Store,
};
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, Resource};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio_util::io::StreamReader;

use crate::auth::{authz_check, AuthState, AuthenticatedPrincipal};
use crate::cluster_handlers::rfc3339_from_nanos;

/// Mirrors `uploadURLTTL`: bounds how long a minted single-shot upload
/// URL/token remains valid.
const UPLOAD_URL_TTL: Duration = Duration::from_secs(15 * 60);
/// Mirrors `multipartUploadTTL`: longer than [`UPLOAD_URL_TTL`] since a
/// multipart session spans a whole sequence of part PUTs.
const MULTIPART_UPLOAD_TTL: Duration = Duration::from_secs(24 * 3600);

/// Mirrors `uploadTokenPrefix`.
const UPLOAD_TOKEN_PREFIX: &str = "upload:dataset:";
/// Mirrors `multipartTokenPrefix`.
const MULTIPART_TOKEN_PREFIX: &str = "upload:multipart:";

/// Chooses which artifact-store backend this router is wired to. Replaces
/// Go's `s.artifactStore.(artifacts.Presigner)`-style type assertions —
/// see this module's doc comment.
#[derive(Clone)]
pub enum ArtifactBackend {
    Local(Arc<LocalStore>),
    S3(Arc<S3Store>),
}

#[derive(Clone)]
pub struct ArtifactApiState {
    pub backend: ArtifactBackend,
    /// Session-token store for the proxy-upload flows. Mirrors Go's
    /// `s.uploadTokens auth.TokenStore` — `None` disables the proxy PUT
    /// routes (mirrors the Go `s.uploadTokens == nil` guard), matching this
    /// module's `artifact_store_configured`-equivalent gating.
    pub upload_tokens: Option<Arc<helion_persistence::Store>>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.audit != nil` guard.
    pub audit: Option<Arc<AuditLogger>>,
}

impl FromRef<ArtifactApiState> for AuthState {
    fn from_ref(state: &ArtifactApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: ArtifactApiState) -> Router {
    Router::new()
        .route("/api/datasets/upload-url", post(upload_url))
        .route("/api/datasets/upload-proxy", put(upload_proxy))
        .route("/api/datasets/multipart-init", post(multipart_init))
        .route("/api/datasets/multipart-part", put(multipart_part))
        .route("/api/datasets/multipart-complete", post(multipart_complete))
        .route("/api/datasets/multipart-abort", post(multipart_abort))
        .with_state(state)
}

// ── Request / response types ────────────────────────────────────────────

#[derive(Deserialize)]
struct UploadUrlRequest {
    name: String,
    version: String,
}

#[derive(Serialize)]
struct UploadUrlResponse {
    method: &'static str,
    url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    uri: String,
    expires_at: String,
}

#[derive(Deserialize)]
struct MultipartInitRequest {
    name: String,
    version: String,
    parts: u32,
}

#[derive(Serialize)]
struct MultipartPart {
    part_number: u32,
    method: &'static str,
    url: String,
    expires_at: String,
}

#[derive(Serialize)]
struct MultipartInitResponse {
    token: String,
    parts: Vec<MultipartPart>,
}

#[derive(Deserialize)]
struct MultipartPartTagRequest {
    part_number: u32,
    etag: String,
}

#[derive(Serialize)]
struct MultipartPartTagResponse {
    part_number: u32,
    etag: String,
}

#[derive(Deserialize)]
struct MultipartCompleteRequest {
    token: String,
    parts: Vec<MultipartPartTagRequest>,
}

#[derive(Deserialize)]
struct MultipartAbortRequest {
    token: String,
}

#[derive(Deserialize)]
struct ProxyQuery {
    token: Option<String>,
}

#[derive(Deserialize)]
struct PartProxyQuery {
    token: Option<String>,
    part: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct UploadTokenRecord {
    subject: String,
    key: String,
}

#[derive(Serialize, Deserialize)]
struct MultipartTokenRecord {
    subject: String,
    key: String,
    upload_id: String,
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

/// Mirrors `datasetUploadKey`.
fn dataset_upload_key(name: &str, version: &str) -> String {
    format!("datasets/{name}/{version}/upload")
}

#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
fn validate_name_version(name: &str, version: &str) -> Result<(), axum::response::Response> {
    helion_registry::validate::validate_name(name)
        .map_err(|e| error_response(StatusCode::BAD_REQUEST, format!("name: {e}")))?;
    helion_registry::validate::validate_version(version)
        .map_err(|e| error_response(StatusCode::BAD_REQUEST, format!("version: {e}")))?;
    Ok(())
}

fn artifact_error_response(err: ArtifactError) -> axum::response::Response {
    match err {
        ArtifactError::NotFound => error_response(StatusCode::NOT_FOUND, "artifact not found"),
        ArtifactError::InvalidKey | ArtifactError::InvalidPart | ArtifactError::InvalidUri => {
            error_response(StatusCode::BAD_REQUEST, err.to_string())
        }
        other => {
            tracing::error!(error = %other, "artifact store error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "artifact store error")
        }
    }
}

fn random_token() -> String {
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    hex_lower(&buf)
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn now_plus_nanos(ttl: Duration) -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (now + ttl).as_nanos() as i64
}

/// Issues a single-use proxy-upload token, mirrors `issueUploadToken`.
#[allow(clippy::result_large_err)] // see validate_name_version's annotation above
fn issue_upload_token(
    tokens: &helion_persistence::Store,
    subject: &str,
    key: &str,
) -> Result<String, axum::response::Response> {
    let token = random_token();
    let rec = UploadTokenRecord {
        subject: subject.to_string(),
        key: key.to_string(),
    };
    let data = serde_json::to_vec(&rec).map_err(|_| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "issue upload token failed",
        )
    })?;
    tokens
        .put_raw_with_ttl(
            format!("{UPLOAD_TOKEN_PREFIX}{token}").as_bytes(),
            &data,
            UPLOAD_URL_TTL,
        )
        .map_err(|_| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "issue upload token failed",
            )
        })?;
    Ok(token)
}

/// Mirrors `issueMultipartToken`.
#[allow(clippy::result_large_err)] // see validate_name_version's annotation above
fn issue_multipart_token(
    tokens: &helion_persistence::Store,
    subject: &str,
    key: &str,
    upload_id: &str,
) -> Result<String, axum::response::Response> {
    let token = random_token();
    let rec = MultipartTokenRecord {
        subject: subject.to_string(),
        key: key.to_string(),
        upload_id: upload_id.to_string(),
    };
    let data = serde_json::to_vec(&rec).map_err(|_| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "issue multipart token failed",
        )
    })?;
    tokens
        .put_raw_with_ttl(
            format!("{MULTIPART_TOKEN_PREFIX}{token}").as_bytes(),
            &data,
            MULTIPART_UPLOAD_TTL,
        )
        .map_err(|_| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "issue multipart token failed",
            )
        })?;
    Ok(token)
}

/// Mirrors `resolveMultipartToken`.
#[allow(clippy::result_large_err)] // see validate_name_version's annotation above
fn resolve_multipart_token(
    tokens: &helion_persistence::Store,
    token: &str,
) -> Result<MultipartTokenRecord, axum::response::Response> {
    if token.is_empty() {
        return Err(error_response(StatusCode::BAD_REQUEST, "missing token"));
    }
    let data = tokens
        .get_raw(format!("{MULTIPART_TOKEN_PREFIX}{token}").as_bytes())
        .map_err(|_| {
            error_response(
                StatusCode::UNAUTHORIZED,
                "invalid or expired multipart token",
            )
        })?;
    serde_json::from_slice(&data).map_err(|_| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "corrupt multipart token record",
        )
    })
}

/// Adapts an axum request `Body` into an `AsyncRead`, so it can be handed
/// straight to `Store::put`/`PartPutter::put_part` without buffering the
/// whole upload in memory first.
fn body_reader(body: Body) -> impl tokio::io::AsyncRead + Send + Unpin {
    let stream = body
        .into_data_stream()
        .map_err(|e| io::Error::other(e.to_string()));
    StreamReader::new(stream)
}

// ── POST /api/datasets/upload-url ───────────────────────────────────────

async fn upload_url(
    State(state): State<ArtifactApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(req): Json<UploadUrlRequest>,
) -> axum::response::Response {
    if let Err(resp) = validate_name_version(&req.name, &req.version) {
        return resp;
    }
    let upload_res = Resource::dataset(format!("{}/{}", req.name, req.version), principal.id());
    if let Err(resp) = authz_check(&principal, Action::Write, &upload_res) {
        return resp;
    }
    let key = dataset_upload_key(&req.name, &req.version);
    let expires_at = rfc3339_from_nanos(now_plus_nanos(UPLOAD_URL_TTL));
    let actor = principal.id();

    let response = match &state.backend {
        ArtifactBackend::S3(s3) => {
            let url = match s3.presign_put(&key, UPLOAD_URL_TTL).await {
                Ok(u) => u,
                Err(err) => return artifact_error_response(err),
            };
            let uri = match s3.uri_for_key(&key) {
                Ok(u) => u.to_string(),
                Err(err) => return artifact_error_response(err),
            };
            Json(UploadUrlResponse {
                method: "PUT",
                url,
                uri,
                expires_at,
            })
            .into_response()
        }
        ArtifactBackend::Local(_) => {
            let Some(tokens) = &state.upload_tokens else {
                return error_response(
                    StatusCode::NOT_FOUND,
                    "upload proxy is not configured on this coordinator",
                );
            };
            let token = match issue_upload_token(tokens, &actor, &key) {
                Ok(t) => t,
                Err(resp) => return resp,
            };
            Json(UploadUrlResponse {
                method: "PUT",
                url: format!("/api/datasets/upload-proxy?token={token}"),
                uri: String::new(),
                expires_at,
            })
            .into_response()
        }
    };

    if let Some(audit) = &state.audit {
        let details = serde_json::json!({ "name": req.name, "version": req.version });
        if let Err(err) = audit.log(
            EventType::DatasetUploadUrlIssued,
            &actor,
            details,
            Some(&principal),
        ) {
            tracing::warn!(error = %err, "audit log datasets.upload_url_issued failed");
        }
    }

    response
}

// ── PUT /api/datasets/upload-proxy ──────────────────────────────────────

async fn upload_proxy(
    State(state): State<ArtifactApiState>,
    Query(q): Query<ProxyQuery>,
    body: Body,
) -> axum::response::Response {
    let ArtifactBackend::Local(store) = &state.backend else {
        return error_response(
            StatusCode::NOT_FOUND,
            "upload proxy is not supported by this coordinator's artifact backend",
        );
    };
    let Some(tokens) = &state.upload_tokens else {
        return error_response(
            StatusCode::NOT_FOUND,
            "upload proxy is not configured on this coordinator",
        );
    };
    let Some(token) = q.token.filter(|t| !t.is_empty()) else {
        return error_response(StatusCode::BAD_REQUEST, "missing token");
    };

    let store_key = format!("{UPLOAD_TOKEN_PREFIX}{token}");
    let data = match tokens.get_raw(store_key.as_bytes()) {
        Ok(d) => d,
        Err(_) => {
            return error_response(StatusCode::UNAUTHORIZED, "invalid or expired upload token")
        }
    };
    // Single-use: redeem before doing the (potentially slow) put so a
    // racing second PUT with the same token cannot also succeed.
    let _ = tokens.delete(store_key.as_bytes());

    let rec: UploadTokenRecord = match serde_json::from_slice(&data) {
        Ok(r) => r,
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "corrupt upload token record",
            )
        }
    };

    let mut reader = body_reader(body);
    let uri = match helion_artifacts::Store::put(store.as_ref(), &rec.key, &mut reader, None).await
    {
        Ok(u) => u,
        Err(err) => return artifact_error_response(err),
    };

    if let Some(audit) = &state.audit {
        let details = serde_json::json!({ "key": rec.key, "uri": uri.to_string() });
        if let Err(err) = audit.log(
            EventType::DatasetUploadProxyPut,
            &rec.subject,
            details,
            None,
        ) {
            tracing::warn!(error = %err, "audit log datasets.upload_proxy_put failed");
        }
    }

    Json(serde_json::json!({ "uri": uri.to_string() })).into_response()
}

// ── POST /api/datasets/multipart-init ───────────────────────────────────

async fn multipart_init(
    State(state): State<ArtifactApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(req): Json<MultipartInitRequest>,
) -> axum::response::Response {
    if let Err(resp) = validate_name_version(&req.name, &req.version) {
        return resp;
    }
    // A single part should use POST /api/datasets/upload-url instead;
    // requiring at least 2 here keeps the two endpoints from overlapping.
    if !(2..=helion_artifacts::MAX_MULTIPART_PARTS).contains(&req.parts) {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!(
                "parts: must be between 2 and {}",
                helion_artifacts::MAX_MULTIPART_PARTS
            ),
        );
    }
    let init_res = Resource::dataset(format!("{}/{}", req.name, req.version), principal.id());
    if let Err(resp) = authz_check(&principal, Action::Write, &init_res) {
        return resp;
    }
    let Some(tokens) = &state.upload_tokens else {
        return error_response(
            StatusCode::NOT_FOUND,
            "upload proxy is not configured on this coordinator",
        );
    };

    let key = dataset_upload_key(&req.name, &req.version);
    let actor = principal.id();

    let upload_id = match &state.backend {
        ArtifactBackend::S3(s3) => s3.create_multipart_upload(&key).await,
        ArtifactBackend::Local(local) => local.create_multipart_upload(&key).await,
    };
    let upload_id = match upload_id {
        Ok(id) => id,
        Err(err) => return artifact_error_response(err),
    };

    let token = match issue_multipart_token(tokens, &actor, &key, &upload_id) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let expires_at = rfc3339_from_nanos(now_plus_nanos(MULTIPART_UPLOAD_TTL));
    let mut parts = Vec::with_capacity(req.parts as usize);
    match &state.backend {
        ArtifactBackend::S3(s3) => {
            for i in 0..req.parts {
                let part_number = i + 1;
                let url = match s3
                    .presign_upload_part(&key, &upload_id, part_number, MULTIPART_UPLOAD_TTL)
                    .await
                {
                    Ok(u) => u,
                    Err(err) => return artifact_error_response(err),
                };
                parts.push(MultipartPart {
                    part_number,
                    method: "PUT",
                    url,
                    expires_at: expires_at.clone(),
                });
            }
        }
        ArtifactBackend::Local(_) => {
            for i in 0..req.parts {
                let part_number = i + 1;
                parts.push(MultipartPart {
                    part_number,
                    method: "PUT",
                    url: format!("/api/datasets/multipart-part?token={token}&part={part_number}"),
                    expires_at: expires_at.clone(),
                });
            }
        }
    }

    if let Some(audit) = &state.audit {
        let details =
            serde_json::json!({ "name": req.name, "version": req.version, "parts": req.parts });
        if let Err(err) = audit.log(
            EventType::DatasetMultipartInit,
            &actor,
            details,
            Some(&principal),
        ) {
            tracing::warn!(error = %err, "audit log datasets.multipart_init failed");
        }
    }

    Json(MultipartInitResponse { token, parts }).into_response()
}

// ── PUT /api/datasets/multipart-part ────────────────────────────────────

async fn multipart_part(
    State(state): State<ArtifactApiState>,
    Query(q): Query<PartProxyQuery>,
    body: Body,
) -> axum::response::Response {
    let ArtifactBackend::Local(store) = &state.backend else {
        return error_response(
            StatusCode::NOT_FOUND,
            "multipart part proxy is not supported by this coordinator's artifact backend",
        );
    };
    let Some(tokens) = &state.upload_tokens else {
        return error_response(
            StatusCode::NOT_FOUND,
            "upload proxy is not configured on this coordinator",
        );
    };
    let Some(token) = q.token.filter(|t| !t.is_empty()) else {
        return error_response(StatusCode::BAD_REQUEST, "missing token");
    };
    let rec = match resolve_multipart_token(tokens, &token) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let Some(part_number) = q.part.filter(|p| *p >= 1) else {
        return error_response(StatusCode::BAD_REQUEST, "missing or invalid part number");
    };

    let mut reader = body_reader(body);
    let etag = match store
        .put_part(&rec.key, &rec.upload_id, part_number, &mut reader, None)
        .await
    {
        Ok(e) => e,
        Err(err) => return artifact_error_response(err),
    };

    Json(MultipartPartTagResponse { part_number, etag }).into_response()
}

// ── POST /api/datasets/multipart-complete ───────────────────────────────

async fn multipart_complete(
    State(state): State<ArtifactApiState>,
    Json(req): Json<MultipartCompleteRequest>,
) -> axum::response::Response {
    let Some(tokens) = &state.upload_tokens else {
        return error_response(
            StatusCode::NOT_FOUND,
            "upload proxy is not configured on this coordinator",
        );
    };
    let rec = match resolve_multipart_token(tokens, &req.token) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if req.parts.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "parts: must be non-empty");
    }
    let _ = tokens.delete(format!("{MULTIPART_TOKEN_PREFIX}{}", req.token).as_bytes());

    let parts: Vec<CompletedPart> = req
        .parts
        .iter()
        .map(|p| CompletedPart {
            part_number: p.part_number,
            etag: p.etag.clone(),
        })
        .collect();

    let uri = match &state.backend {
        ArtifactBackend::S3(s3) => {
            s3.complete_multipart_upload(&rec.key, &rec.upload_id, &parts)
                .await
        }
        ArtifactBackend::Local(local) => {
            local
                .complete_multipart_upload(&rec.key, &rec.upload_id, &parts)
                .await
        }
    };
    let uri = match uri {
        Ok(u) => u,
        Err(err) => return artifact_error_response(err),
    };

    if let Some(audit) = &state.audit {
        let details = serde_json::json!({ "key": rec.key, "uri": uri.to_string() });
        if let Err(err) = audit.log(
            EventType::DatasetMultipartComplete,
            &rec.subject,
            details,
            None,
        ) {
            tracing::warn!(error = %err, "audit log datasets.multipart_complete failed");
        }
    }

    Json(serde_json::json!({ "uri": uri.to_string() })).into_response()
}

// ── POST /api/datasets/multipart-abort ──────────────────────────────────

async fn multipart_abort(
    State(state): State<ArtifactApiState>,
    Json(req): Json<MultipartAbortRequest>,
) -> axum::response::Response {
    let Some(tokens) = &state.upload_tokens else {
        return error_response(
            StatusCode::NOT_FOUND,
            "upload proxy is not configured on this coordinator",
        );
    };
    let rec = match resolve_multipart_token(tokens, &req.token) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let _ = tokens.delete(format!("{MULTIPART_TOKEN_PREFIX}{}", req.token).as_bytes());

    let result = match &state.backend {
        ArtifactBackend::S3(s3) => s3.abort_multipart_upload(&rec.key, &rec.upload_id).await,
        ArtifactBackend::Local(local) => {
            local.abort_multipart_upload(&rec.key, &rec.upload_id).await
        }
    };
    if let Err(err) = result {
        return artifact_error_response(err);
    }

    if let Some(audit) = &state.audit {
        let details = serde_json::json!({ "key": rec.key });
        if let Err(err) = audit.log(
            EventType::DatasetMultipartAbort,
            &rec.subject,
            details,
            None,
        ) {
            tracing::warn!(error = %err, "audit log datasets.multipart_abort failed");
        }
    }

    Json(serde_json::json!({ "status": "aborted" })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tempfile::tempdir;

    async fn open_state_local() -> (
        tempfile::TempDir,
        ArtifactApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let local = LocalStore::new(dir.path().join("artifacts")).await.unwrap();
        let auth_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(auth_store, None).unwrap());
        let upload_tokens =
            Arc::new(helion_persistence::Store::open(dir.path().join("upload-tokens")).unwrap());
        let audit_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("audit")).unwrap());
        let state = ArtifactApiState {
            backend: ArtifactBackend::Local(Arc::new(local)),
            upload_tokens: Some(upload_tokens),
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: Some(Arc::new(AuditLogger::new(audit_store, None))),
        };
        (dir, state, tokens)
    }

    async fn spawn(state: ArtifactApiState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        addr
    }

    /// [`spawn`] inside the audit scope the coordinator puts around every
    /// router: an `authz_deny` row is written only there.
    async fn spawn_audited(state: ArtifactApiState) -> SocketAddr {
        let audit = state.audit.clone().expect("state carries a logger");
        let app = router(state).layer(axum::middleware::from_fn(move |req, next| {
            let audit = audit.clone();
            async move { crate::auth::auth_audit_scope(audit, req, next).await }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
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

    #[tokio::test]
    async fn upload_url_local_backend_issues_proxy_token() {
        let (_dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets/upload-url"))
            .json(&serde_json::json!({"name": "iris", "version": "v1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["method"], "PUT");
        assert!(body["url"]
            .as_str()
            .unwrap()
            .starts_with("/api/datasets/upload-proxy?token="));
        // `uri` is omitted entirely for the local-backend proxy flow
        // (`skip_serializing_if = "String::is_empty"`), mirroring Go's
        // `omitempty` — the coordinator only learns the real URI once the
        // proxied PUT completes.
        assert!(body.get("uri").is_none());
    }

    #[tokio::test]
    async fn upload_proxy_round_trips_bytes_to_local_store() {
        let (_dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets/upload-url"))
            .json(&serde_json::json!({"name": "iris", "version": "v1"}))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        let url = body["url"].as_str().unwrap();

        let put_resp = reqwest::Client::new()
            .put(format!("http://{addr}{url}"))
            .body("hello dataset")
            .send()
            .await
            .unwrap();
        assert_eq!(put_resp.status(), 200);
        let put_body: serde_json::Value = put_resp.json().await.unwrap();
        assert!(put_body["uri"].as_str().unwrap().starts_with("file://"));

        // Single-use: replaying the same URL fails.
        let replay = reqwest::Client::new()
            .put(format!("http://{addr}{url}"))
            .body("again")
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), 401);
    }

    #[tokio::test]
    async fn upload_proxy_missing_token_is_400() {
        let (_dir, state, _tokens) = open_state_local().await;
        let addr = spawn(state).await;
        let resp = reqwest::Client::new()
            .put(format!("http://{addr}/api/datasets/upload-proxy"))
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn upload_url_invalid_name_is_400() {
        let (_dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets/upload-url"))
            .json(&serde_json::json!({"name": "Invalid Name!", "version": "v1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn upload_url_without_bearer_token_is_401() {
        let (_dir, state, _tokens) = open_state_local().await;
        let addr = spawn(state).await;
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/api/datasets/upload-url"))
            .json(&serde_json::json!({"name": "iris", "version": "v1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn multipart_full_flow_completes_and_assembles_object() {
        let (_dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets/multipart-init"))
            .json(&serde_json::json!({"name": "iris", "version": "v1", "parts": 2}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        let session_token = body["token"].as_str().unwrap().to_string();
        let parts = body["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);

        let mut tags = Vec::new();
        for (i, p) in parts.iter().enumerate() {
            let url = p["url"].as_str().unwrap();
            let payload = if i == 0 {
                "a".repeat(5 * 1024 * 1024)
            } else {
                "b".repeat(1024)
            };
            let put_resp = reqwest::Client::new()
                .put(format!("http://{addr}{url}"))
                .body(payload)
                .send()
                .await
                .unwrap();
            assert_eq!(put_resp.status(), 200);
            let put_body: serde_json::Value = put_resp.json().await.unwrap();
            tags.push(serde_json::json!({
                "part_number": put_body["part_number"],
                "etag": put_body["etag"],
            }));
        }

        let complete_resp = client
            .post(format!("http://{addr}/api/datasets/multipart-complete"))
            .json(&serde_json::json!({"token": session_token, "parts": tags}))
            .send()
            .await
            .unwrap();
        assert_eq!(complete_resp.status(), 200);
        let complete_body: serde_json::Value = complete_resp.json().await.unwrap();
        assert!(complete_body["uri"]
            .as_str()
            .unwrap()
            .starts_with("file://"));

        // Session token is single-use: completing twice fails.
        let replay = client
            .post(format!("http://{addr}/api/datasets/multipart-complete"))
            .json(&serde_json::json!({"token": session_token, "parts": tags}))
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), 401);
    }

    #[tokio::test]
    async fn multipart_init_rejects_single_part() {
        let (_dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets/multipart-init"))
            .json(&serde_json::json!({"name": "iris", "version": "v1", "parts": 1}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn multipart_abort_discards_session() {
        let (_dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets/multipart-init"))
            .json(&serde_json::json!({"name": "iris", "version": "v1", "parts": 2}))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        let session_token = body["token"].as_str().unwrap().to_string();

        let abort_resp = client
            .post(format!("http://{addr}/api/datasets/multipart-abort"))
            .json(&serde_json::json!({"token": session_token}))
            .send()
            .await
            .unwrap();
        assert_eq!(abort_resp.status(), 200);

        // Aborted session token can't be reused.
        let replay = client
            .post(format!("http://{addr}/api/datasets/multipart-abort"))
            .json(&serde_json::json!({"token": session_token}))
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), 401);
    }

    /// Asserts `value` is an RFC 3339 time `ttl` after some instant of the request.
    fn assert_expiry(
        value: &serde_json::Value,
        ttl: Duration,
        before: time::OffsetDateTime,
        after: time::OffsetDateTime,
    ) {
        let expires_at = time::OffsetDateTime::parse(
            value.as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        assert!(before + ttl <= expires_at && expires_at <= after + ttl);
    }

    #[tokio::test]
    async fn rest_time_upload_url_expiry() {
        let (_dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let before = time::OffsetDateTime::now_utc();
        let resp = client
            .post(format!("http://{addr}/api/datasets/upload-url"))
            .json(&serde_json::json!({"name": "iris", "version": "v1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        let after = time::OffsetDateTime::now_utc();
        assert_expiry(&body["expires_at"], UPLOAD_URL_TTL, before, after);
        assert!(body.get("expires_at_nanos").is_none());
    }

    #[tokio::test]
    async fn rest_time_multipart_expiry() {
        let (_dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let before = time::OffsetDateTime::now_utc();
        let resp = client
            .post(format!("http://{addr}/api/datasets/multipart-init"))
            .json(&serde_json::json!({"name": "iris", "version": "v1", "parts": 3}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        let after = time::OffsetDateTime::now_utc();
        let parts = body["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        for part in parts {
            assert_expiry(&part["expires_at"], MULTIPART_UPLOAD_TTL, before, after);
            assert!(part.get("expires_at_nanos").is_none());
        }
    }

    /// A refused caller gets 403 with `code`, nothing is minted or created,
    /// and the only audit row is the deny (#288).
    async fn assert_link_refused(
        route: &str,
        request: serde_json::Value,
        subject: &str,
        role: &str,
        code: &str,
    ) {
        let (dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token(subject, role, helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let upload_tokens = state.upload_tokens.clone().unwrap();
        let audit = state.audit.clone().unwrap();
        let addr = spawn_audited(state).await;

        let resp = auth_client(&token)
            .post(format!("http://{addr}/api/datasets/{route}"))
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["code"], code);

        assert!(upload_tokens.scan_raw(b"upload:", 0).unwrap().is_empty());
        let multipart = dir.path().join("artifacts").join(".multipart");
        assert!(!multipart.exists() || std::fs::read_dir(multipart).unwrap().next().is_none());

        let rows = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event_type, EventType::AuthzDeny);
        assert_eq!(rows[0].details["code"], code);
        assert_eq!(rows[0].details["action"], "write");
        assert_eq!(rows[0].details["resource_id"], "iris/v1");
    }

    async fn assert_link_allowed(route: &str, request: serde_json::Value, role: &str) {
        let (_dir, state, tokens) = open_state_local().await;
        let token = tokens
            .generate_token("alice", role, helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn_audited(state).await;

        let resp = auth_client(&token)
            .post(format!("http://{addr}/api/datasets/{route}"))
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    fn url_request() -> serde_json::Value {
        serde_json::json!({"name": "iris", "version": "v1"})
    }

    fn init_request() -> serde_json::Value {
        serde_json::json!({"name": "iris", "version": "v1", "parts": 2})
    }

    #[tokio::test]
    async fn upload_url_refuses_job_token() {
        assert_link_refused(
            "upload-url",
            url_request(),
            "workflow:wf-1",
            "job",
            "job_scope_mismatch",
        )
        .await;
    }

    #[tokio::test]
    async fn upload_url_refuses_node_token() {
        assert_link_refused(
            "upload-url",
            url_request(),
            "node-1",
            "node",
            "node_not_allowed",
        )
        .await;
    }

    #[tokio::test]
    async fn upload_url_allows_user() {
        assert_link_allowed("upload-url", url_request(), "user").await;
    }

    #[tokio::test]
    async fn upload_url_allows_admin() {
        assert_link_allowed("upload-url", url_request(), "admin").await;
    }

    #[tokio::test]
    async fn multipart_init_refuses_job_token() {
        assert_link_refused(
            "multipart-init",
            init_request(),
            "workflow:wf-1",
            "job",
            "job_scope_mismatch",
        )
        .await;
    }

    #[tokio::test]
    async fn multipart_init_refuses_node_token() {
        assert_link_refused(
            "multipart-init",
            init_request(),
            "node-1",
            "node",
            "node_not_allowed",
        )
        .await;
    }

    #[tokio::test]
    async fn multipart_init_allows_user() {
        assert_link_allowed("multipart-init", init_request(), "user").await;
    }

    #[tokio::test]
    async fn multipart_init_allows_admin() {
        assert_link_allowed("multipart-init", init_request(), "admin").await;
    }
}
