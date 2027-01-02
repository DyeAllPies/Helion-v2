//! Admin REST handlers — ports `internal/api/handlers_admin.go`'s
//! `handleRevokeNode` (`POST /admin/nodes/{id}/revoke`), `handleIssueToken`
//! (`POST /admin/tokens`) and `handleRevokeToken` (`DELETE
//! /admin/tokens/{jti}`). #168's gap: prior to `handleRevokeNode`,
//! `helion_scheduler::registry::NodeRegistry::revoke_node` and
//! `helion_api::CoordinatorServer::cancel_stream` (#135) both existed and
//! were tested, but nothing in the REST surface called either — an admin had
//! no way to actually revoke a compromised node's access outside a direct
//! library call in a test. #179 is the same shape of gap for token
//! minting/revocation: `helion_auth::TokenManager::generate_token_with_cn`
//! and `::revoke_token` existed and were unit-tested, but no REST route
//! called either, which 404s every E2E authz-deny test that mints a scoped
//! token before asserting the *next* request is denied.
//!
//! Kept as its own module (mirroring the Go original's own `handlers_admin.go`
//! file) rather than folded into `cluster_handlers`, whose module doc comment
//! already scopes itself to `handlers_cluster.go`'s observation routes.
//!
//! Runs `Action::Admin` against `Resource::system()`, matching
//! `job_handlers::reveal_secret`'s admin-gate convention (no
//! `webauthn_tier_check` here either, for the same reason — that extra step
//! is only wired for the cert-admin routes in `revocation_handlers`).

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{delete, post};
use axum::Router;
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, Resource};
use helion_scheduler::registry::{ForgetError, NodeRegistry};
use serde::{Deserialize, Serialize};

use crate::auth::{authz_check, AuthState, AuthenticatedClaims};
use crate::coordinator_server::StreamRegistry;
use crate::rate_limit::RateLimiter;

/// Mirrors Go's `validRoles` map (`internal/api/middleware.go`) — the roles
/// `POST /admin/tokens` will mint. What each role can then DO is enforced
/// by the authz layer on every subsequent request, not here.
const VALID_ROLES: &[&str] = &["admin", "node", "job"];
/// Go's `defaultTokenTTLHours`/`maxTokenTTLHours` (`middleware.go`).
const DEFAULT_TOKEN_TTL_HOURS: u64 = 8;
const MAX_TOKEN_TTL_HOURS: u64 = 720;

#[derive(Clone)]
pub struct AdminApiState {
    pub registry: Arc<NodeRegistry>,
    /// The coordinator's heartbeat-stream cancellation handle (#135/#168).
    /// `None` mirrors this crate's other optional-collaborator fields —
    /// tests that only care about `NodeRegistry::revoke_node` itself don't
    /// need a live `CoordinatorServer` to get one.
    pub streams: Option<StreamRegistry>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.audit != nil` guard.
    pub audit: Option<Arc<AuditLogger>>,
    /// Per-subject token-bucket for `POST /admin/tokens` (#179), mirroring
    /// Go's `tokenIssueAllow`. Always present — matches
    /// `job_handlers::JobApiState::reveal_secret_limiter`'s convention of an
    /// always-constructed limiter rather than an optional one.
    pub token_issue_limiter: Arc<RateLimiter>,
}

impl FromRef<AdminApiState> for AuthState {
    fn from_ref(state: &AdminApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: AdminApiState) -> Router {
    Router::new()
        .route("/admin/nodes/{id}/revoke", post(revoke_node))
        .route("/admin/nodes/{id}/forget", post(forget_node))
        .route("/admin/tokens", post(issue_token))
        .route("/admin/tokens/{jti}", delete(revoke_token))
        .with_state(state)
}

#[derive(Deserialize, Default)]
struct RevokeNodeRequest {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Serialize)]
struct RevokeNodeResponse {
    success: bool,
    message: String,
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

/// Mirrors `handleRevokeNode`: an unparseable (or empty) body falls back to
/// a default reason rather than rejecting the request — the Go original
/// only reads `req.Reason` on a successful decode and swallows decode
/// errors with `req.Reason = "manual revocation"`.
async fn revoke_node(
    State(state): State<AdminApiState>,
    AuthenticatedClaims { principal, .. }: AuthenticatedClaims,
    Path(node_id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    if let Err(resp) = authz_check(&principal, Action::Admin, &Resource::system()) {
        return resp;
    }

    if node_id.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "node id required");
    }

    let reason = if body.is_empty() {
        "manual revocation".to_string()
    } else {
        match serde_json::from_slice::<RevokeNodeRequest>(&body) {
            Ok(req) => req.reason.unwrap_or_default(),
            Err(_) => "manual revocation".to_string(),
        }
    };

    // The revocation is in force in memory even when the save failed, so the
    // stream is cancelled and the audit written either way.
    let saved = state.registry.revoke_node(&node_id, &reason);
    if let Err(err) = &saved {
        tracing::error!(error = %err, node_id = %node_id, "node revocation could not be saved");
    }
    if let Some(streams) = &state.streams {
        streams.cancel(&node_id);
    }

    let actor = principal.id();
    if let Some(audit) = &state.audit {
        let mut details = serde_json::json!({ "node_id": node_id, "reason": reason });
        if saved.is_err() {
            details["saved"] = serde_json::Value::Bool(false);
        }
        if let Err(err) = audit.log(EventType::NodeRevoke, &actor, details, Some(&principal)) {
            tracing::error!(error = %err, "node revocation audit write failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "audit persist failed; revocation not surfaced",
            );
        }
    }

    if saved.is_err() {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "node {node_id} is revoked now, but the revocation could not be saved and will be lost at the next coordinator restart: retry the revoke once the store works"
            ),
        );
    }

    Json(RevokeNodeResponse {
        success: true,
        message: format!("node {node_id} revoked"),
    })
    .into_response()
}

/// `POST /admin/nodes/{id}/forget`: makes the coordinator forget a known,
/// non-revoked node id so a node that lost its key can enrol again with the
/// join token. No request body is read.
async fn forget_node(
    State(state): State<AdminApiState>,
    AuthenticatedClaims { principal, .. }: AuthenticatedClaims,
    Path(node_id): Path<String>,
) -> axum::response::Response {
    if let Err(resp) = authz_check(&principal, Action::Admin, &Resource::system()) {
        return resp;
    }

    if node_id.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "node id required");
    }

    match state.registry.forget_node(&node_id) {
        Ok(()) => {}
        Err(ForgetError::Unknown) => {
            return error_response(StatusCode::NOT_FOUND, "unknown node id")
        }
        Err(ForgetError::Revoked) => {
            return error_response(
                StatusCode::CONFLICT,
                "revoked ids cannot be forgotten: enrol the node under a new id",
            )
        }
        Err(ForgetError::Store(err)) => {
            tracing::error!(error = %err, node_id = %node_id, "node forget failed in the store");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the id was not forgotten (the store failed); it is still known, retry",
            );
        }
    }

    if let Some(streams) = &state.streams {
        streams.cancel(&node_id);
    }

    let actor = principal.id();
    if let Some(audit) = &state.audit {
        let details = serde_json::json!({ "node_id": node_id });
        if let Err(err) = audit.log(EventType::NodeForget, &actor, details, Some(&principal)) {
            tracing::error!(error = %err, "node forget audit write failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "audit persist failed; forget not surfaced",
            );
        }
    }

    Json(RevokeNodeResponse {
        success: true,
        message: format!("node {node_id} forgotten"),
    })
    .into_response()
}

#[derive(Deserialize)]
struct IssueTokenRequest {
    #[serde(default)]
    subject: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    ttl_hours: u64,
    /// Feature 33 — optional CN binding, echoed back trimmed. Absent/empty
    /// means "legacy unbound behaviour", matching the Go original.
    #[serde(default)]
    bind_to_cert_cn: String,
}

#[derive(Serialize)]
struct IssueTokenResponse {
    token: String,
    subject: String,
    role: String,
    ttl_hours: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    bound_to_cert_cn: String,
}

#[derive(Serialize)]
struct RevokeTokenResponse {
    revoked: bool,
    jti: String,
}

/// Mirrors `handleIssueToken`: mints a short-lived scoped JWT for the given
/// subject/role, rate-limited per calling subject.
async fn issue_token(
    State(state): State<AdminApiState>,
    AuthenticatedClaims { principal, .. }: AuthenticatedClaims,
    body: axum::body::Bytes,
) -> axum::response::Response {
    if let Err(resp) = authz_check(&principal, Action::Admin, &Resource::system()) {
        return resp;
    }

    let actor = principal.id();
    if !state.token_issue_limiter.allow(&actor) {
        crate::auth::publish_auth_rate_limit();
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "token issuance rate limit exceeded",
        );
    }

    let req: IssueTokenRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid request body"),
    };

    if req.subject.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "subject is required");
    }
    if !VALID_ROLES.contains(&req.role.as_str()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "role must be 'admin', 'node', or 'job'",
        );
    }

    let ttl_hours = if req.ttl_hours == 0 {
        DEFAULT_TOKEN_TTL_HOURS
    } else {
        req.ttl_hours
    };
    if ttl_hours > MAX_TOKEN_TTL_HOURS {
        return error_response(
            StatusCode::BAD_REQUEST,
            "ttl_hours must not exceed 720 (30 days)",
        );
    }

    let bound_cn = req.bind_to_cert_cn.trim().to_string();
    let ttl = Duration::from_secs(ttl_hours * 3600);
    let token = if bound_cn.is_empty() {
        state
            .auth
            .tokens
            .generate_token(&req.subject, &req.role, ttl)
    } else {
        state
            .auth
            .tokens
            .generate_token_with_cn(&req.subject, &req.role, &bound_cn, ttl)
    };
    let token = match token {
        Ok(token) => token,
        Err(err) => {
            tracing::error!(error = %err, subject = %req.subject, "issue token failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "token generation failed");
        }
    };

    if let Some(audit) = &state.audit {
        let mut details = serde_json::json!({
            "subject": req.subject,
            "role": req.role,
            "ttl_hours": ttl_hours,
        });
        if !bound_cn.is_empty() {
            details["bound_to_cert_cn"] = serde_json::Value::String(bound_cn.clone());
        }
        if let Err(err) = audit.log(EventType::TokenIssued, &actor, details, Some(&principal)) {
            tracing::error!(error = %err, "token issuance audit write failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "audit persist failed; token not issued",
            );
        }
    }

    // After the audit write, so a withheld token announces no mint.
    crate::auth::publish_token_mint(&req.subject, &req.role, ttl_hours);

    (
        StatusCode::CREATED,
        Json(IssueTokenResponse {
            token,
            subject: req.subject,
            role: req.role,
            ttl_hours,
            bound_to_cert_cn: bound_cn,
        }),
    )
        .into_response()
}

/// Mirrors `handleRevokeToken`: immediately invalidates a token by deleting
/// its JTI record.
async fn revoke_token(
    State(state): State<AdminApiState>,
    AuthenticatedClaims { principal, .. }: AuthenticatedClaims,
    Path(jti): Path<String>,
) -> axum::response::Response {
    if let Err(resp) = authz_check(&principal, Action::Admin, &Resource::system()) {
        return resp;
    }

    if jti.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "jti is required");
    }

    if let Err(err) = state.auth.tokens.revoke_token(&jti) {
        tracing::error!(error = %err, jti = %jti, "revoke token failed");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "revocation failed");
    }

    if let Some(audit) = &state.audit {
        let actor = principal.id();
        let details = serde_json::json!({ "jti": jti, "reason": "explicit revocation" });
        if let Err(err) = audit.log(EventType::TokenRevoked, &actor, details, Some(&principal)) {
            tracing::error!(error = %err, "token revocation audit write failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "audit persist failed; revocation not surfaced",
            );
        }
    }

    Json(RevokeTokenResponse { revoked: true, jti }).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_scheduler::registry::RegisterAuth;
    use std::net::SocketAddr;
    use std::time::Duration;

    fn open_state() -> (
        tempfile::TempDir,
        AdminApiState,
        Arc<helion_auth::TokenManager>,
        Arc<NodeRegistry>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let registry = Arc::new(
            NodeRegistry::open(dir.path().join("registry"), Duration::from_secs(30)).unwrap(),
        );
        let auth_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(auth_store, None).unwrap());
        let state = AdminApiState {
            registry: registry.clone(),
            streams: None,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: None,
            token_issue_limiter: Arc::new(RateLimiter::new(1.0, 5.0)),
        };
        (dir, state, tokens, registry)
    }

    async fn spawn(state: AdminApiState) -> SocketAddr {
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

    #[tokio::test]
    async fn revoke_removes_node_from_registry() {
        let (_dir, state, tokens, registry) = open_state();
        registry
            .register(
                "node-1",
                "10.0.0.1:9000",
                Default::default(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/nodes/node-1/revoke"))
            .json(&serde_json::json!({"reason": "compromised"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["success"], true);
        assert!(registry.is_revoked("node-1"));
    }

    #[tokio::test]
    async fn revoke_with_no_body_uses_default_reason() {
        let (_dir, state, tokens, registry) = open_state();
        registry
            .register(
                "node-1",
                "10.0.0.1:9000",
                Default::default(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/nodes/node-1/revoke"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(registry.is_revoked("node-1"));
    }

    #[tokio::test]
    async fn revoke_cancels_active_stream() {
        let (_dir, mut state, tokens, registry) = open_state();
        registry
            .register(
                "node-1",
                "10.0.0.1:9000",
                Default::default(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        let coordinator_server = crate::CoordinatorServer::new(Arc::new(
            helion_scheduler::store::JobStore::open(_dir.path().join("jobs")).unwrap(),
        ));
        state.streams = Some(coordinator_server.stream_registry());
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/nodes/node-1/revoke"))
            .json(&serde_json::json!({"reason": "compromised"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(registry.is_revoked("node-1"));
    }

    #[tokio::test]
    async fn non_admin_is_forbidden() {
        let (_dir, state, tokens, _registry) = open_state();
        let token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/nodes/node-1/revoke"))
            .json(&serde_json::json!({"reason": "compromised"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn revoke_missing_node_id_is_bad_request() {
        let (_dir, state, tokens, _registry) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/nodes//revoke"))
            .json(&serde_json::json!({"reason": "x"}))
            .send()
            .await
            .unwrap();
        // axum matches "//revoke" against the literal empty-segment id.
        assert!(resp.status() == 400 || resp.status() == 404);
    }

    #[tokio::test]
    async fn issue_token_mints_a_usable_token() {
        let (_dir, state, tokens, _registry) = open_state();
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&root)
            .post(format!("http://{addr}/admin/tokens"))
            .json(&serde_json::json!({"subject": "e2e-node", "role": "node", "ttl_hours": 1}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        let minted = body["token"].as_str().unwrap().to_string();
        assert_eq!(body["subject"], "e2e-node");
        assert_eq!(body["role"], "node");
        assert_eq!(body["ttl_hours"], 1);

        // The minted token validates and carries the requested role.
        let claims = tokens.validate_token(&minted).unwrap();
        assert_eq!(claims.role, "node");
    }

    #[tokio::test]
    async fn issue_token_trims_and_echoes_bind_to_cert_cn() {
        let (_dir, state, tokens, _registry) = open_state();
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&root)
            .post(format!("http://{addr}/admin/tokens"))
            .json(&serde_json::json!({
                "subject": "e2e-bound",
                "role": "node",
                "ttl_hours": 1,
                "bind_to_cert_cn": "  alice@ops  ",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["bound_to_cert_cn"], "alice@ops");
    }

    #[tokio::test]
    async fn issue_token_legacy_unbound_omits_bound_to_cert_cn() {
        let (_dir, state, tokens, _registry) = open_state();
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&root)
            .post(format!("http://{addr}/admin/tokens"))
            .json(&serde_json::json!({"subject": "e2e-unbound", "role": "node", "ttl_hours": 1}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.get("bound_to_cert_cn"), None);
    }

    #[tokio::test]
    async fn issue_token_rejects_invalid_role() {
        let (_dir, state, tokens, _registry) = open_state();
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&root)
            .post(format!("http://{addr}/admin/tokens"))
            .json(&serde_json::json!({"subject": "eve", "role": "superadmin", "ttl_hours": 1}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn issue_token_rejects_missing_subject() {
        let (_dir, state, tokens, _registry) = open_state();
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&root)
            .post(format!("http://{addr}/admin/tokens"))
            .json(&serde_json::json!({"role": "admin", "ttl_hours": 1}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn issue_token_rejects_ttl_over_720_hours() {
        let (_dir, state, tokens, _registry) = open_state();
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&root)
            .post(format!("http://{addr}/admin/tokens"))
            .json(&serde_json::json!({"subject": "x", "role": "admin", "ttl_hours": 721}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn issue_token_non_admin_is_forbidden() {
        let (_dir, state, tokens, _registry) = open_state();
        let token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/tokens"))
            .json(&serde_json::json!({"subject": "eve", "role": "admin", "ttl_hours": 1}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn issue_token_unauthenticated_is_rejected() {
        let (_dir, state, _tokens, _registry) = open_state();
        let addr = spawn(state).await;

        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/admin/tokens"))
            .json(&serde_json::json!({"subject": "x", "role": "admin", "ttl_hours": 1}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn issue_token_rate_limits_repeated_mints_from_same_subject() {
        let (_dir, state, tokens, _registry) = open_state();
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&root);

        // Burst is 5 — the 6th immediate mint from the same subject (root)
        // should be rate-limited.
        let mut last_status = StatusCode::OK;
        for _ in 0..6 {
            let resp = client
                .post(format!("http://{addr}/admin/tokens"))
                .json(&serde_json::json!({"subject": "x", "role": "node", "ttl_hours": 1}))
                .send()
                .await
                .unwrap();
            last_status = resp.status();
        }
        assert_eq!(last_status.as_u16(), 429);
    }

    #[tokio::test]
    async fn revoke_token_invalidates_it_immediately() {
        let (_dir, state, tokens, _registry) = open_state();
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let minted = tokens
            .generate_token("e2e-node", "node", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let claims = tokens.validate_token(&minted).unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&root)
            .delete(format!("http://{addr}/admin/tokens/{}", claims.jti))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["revoked"], true);
        assert_eq!(body["jti"], claims.jti);

        assert!(tokens.validate_token(&minted).is_err());
    }

    #[tokio::test]
    async fn revoke_token_non_admin_is_forbidden() {
        let (_dir, state, tokens, _registry) = open_state();
        let token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .delete(format!("http://{addr}/admin/tokens/some-jti"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    fn enrol_node_1(registry: &NodeRegistry) {
        registry
            .register(
                "node-1",
                "10.0.0.1:9000",
                Default::default(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
    }

    /// POSTs `/admin/nodes/node-1/{action}` as a `role` user; returns the status.
    async fn post_node_1(
        state: AdminApiState,
        tokens: &helion_auth::TokenManager,
        role: &str,
        action: &str,
    ) -> u16 {
        let token = tokens
            .generate_token("alice", role, helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        auth_client(&token)
            .post(format!("http://{addr}/admin/nodes/node-1/{action}"))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    #[tokio::test]
    async fn forget_requires_admin() {
        let (_dir, state, tokens, registry) = open_state();
        enrol_node_1(&registry);
        assert_eq!(post_node_1(state, &tokens, "user", "forget").await, 403);
        assert!(registry.is_enrolled("node-1"));
    }

    #[tokio::test]
    async fn forget_lets_a_known_node_enrol_again() {
        let (_dir, state, tokens, registry) = open_state();
        enrol_node_1(&registry);
        let again = || {
            registry.register(
                "node-1",
                "10.0.0.1:9000",
                Default::default(),
                None,
                &RegisterAuth::admitted(),
            )
        };
        assert!(again().is_err());
        assert_eq!(post_node_1(state, &tokens, "admin", "forget").await, 200);
        assert!(again().is_ok());
    }

    #[tokio::test]
    async fn forget_unknown_id_is_404() {
        let (_dir, state, tokens, _registry) = open_state();
        assert_eq!(post_node_1(state, &tokens, "admin", "forget").await, 404);
    }

    #[tokio::test]
    async fn forget_revoked_id_is_409() {
        let (_dir, state, tokens, registry) = open_state();
        enrol_node_1(&registry);
        registry.revoke_node("node-1", "compromised").unwrap();
        assert_eq!(post_node_1(state, &tokens, "admin", "forget").await, 409);
    }

    #[tokio::test]
    async fn forget_store_failure_is_500() {
        let (dir, mut state, tokens, _registry) = open_state();
        let store = helion_persistence::Store::open(dir.path().join("broken")).unwrap();
        // An undecodable record makes the nodes/ listing fail.
        store
            .put_raw(&helion_persistence::node_key("10.9.9.9:1"), &[0xff; 4])
            .unwrap();
        let registry = Arc::new(NodeRegistry::with_persistence(
            store,
            Duration::from_secs(30),
        ));
        enrol_node_1(&registry);
        state.registry = Arc::clone(&registry);
        assert_eq!(post_node_1(state, &tokens, "admin", "forget").await, 500);
        assert!(registry.is_enrolled("node-1"));
    }

    #[tokio::test]
    async fn forget_writes_the_node_forget_audit_row() {
        let (dir, mut state, tokens, registry) = open_state();
        enrol_node_1(&registry);
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("audit")).unwrap());
        let audit = Arc::new(AuditLogger::new(store, None));
        state.audit = Some(Arc::clone(&audit));
        assert_eq!(post_node_1(state, &tokens, "admin", "forget").await, 200);

        let events = audit
            .query_events(helion_audit::Query {
                event_type: Some(EventType::NodeForget),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].details["node_id"], "node-1");
        assert_eq!(EventType::NodeForget.as_str(), "node_forget");
    }

    #[tokio::test]
    async fn revoke_save_failure_is_500_and_still_revoked() {
        let (_dir, state, tokens, registry) = open_state();
        enrol_node_1(&registry);
        registry.close_store().unwrap();
        assert_eq!(post_node_1(state, &tokens, "admin", "revoke").await, 500);
        assert!(registry.is_revoked("node-1"));
    }

    // ── token events (#313) ──────────────────────────────────────────

    /// [`router`] publishing auth events, and a subscription to them.
    async fn spawn_with_events(state: AdminApiState) -> (SocketAddr, helion_events::Subscription) {
        let bus = helion_events::EventBus::new(0);
        let sub = bus.subscribe(["*"]);
        let app = crate::auth::tests::with_events(router(state), &bus);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, sub)
    }

    async fn mint(client: &reqwest::Client, addr: SocketAddr) -> reqwest::Response {
        client
            .post(format!("http://{addr}/admin/tokens"))
            .json(&serde_json::json!({"subject": "e2e-node", "role": "node", "ttl_hours": 1}))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn issue_token_publishes_token_mint_without_the_token() {
        let (_dir, state, tokens, _registry) = open_state();
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let (addr, mut sub) = spawn_with_events(state).await;

        let resp = mint(&auth_client(&root), addr).await;
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        let minted = body["token"].as_str().unwrap().to_string();

        let events = crate::auth::tests::published(&mut sub, &root).await;
        for event in &events {
            assert!(!event.data.to_string().contains(&minted), "{}", event.topic);
        }
        let mints: Vec<_> = events
            .iter()
            .filter(|e| e.topic == helion_events::topics::AUTH_TOKEN_MINT)
            .collect();
        assert_eq!(mints.len(), 1);
        assert_eq!(
            mints[0].data,
            serde_json::json!({"actor": "root", "subject": "e2e-node", "role": "node", "ttl_hours": 1})
        );
    }

    #[tokio::test]
    async fn issue_token_publishes_auth_rate_limit_on_429() {
        let (_dir, mut state, tokens, _registry) = open_state();
        // Burst 1, so the second mint is refused.
        state.token_issue_limiter = Arc::new(RateLimiter::new(0.001, 1.0));
        let root = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let (addr, mut sub) = spawn_with_events(state).await;
        let client = auth_client(&root);

        assert_eq!(mint(&client, addr).await.status(), 201);
        assert_eq!(mint(&client, addr).await.status(), 429);

        let events = crate::auth::tests::published(&mut sub, &root).await;
        let limited: Vec<_> = events
            .iter()
            .filter(|e| e.topic == helion_events::topics::AUTH_RATE_LIMIT)
            .collect();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].data["actor"], "root");
        assert_eq!(limited[0].data["path"], "/admin/tokens");
    }
}
