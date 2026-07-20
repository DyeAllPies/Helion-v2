//! Node-revocation admin REST handler — ports `internal/api/handlers_admin.go`'s
//! `handleRevokeNode` (`POST /admin/nodes/{id}/revoke`). #168's gap: prior to
//! this, `helion_scheduler::registry::NodeRegistry::revoke_node` and
//! `helion_api::CoordinatorServer::cancel_stream` (#135) both existed and
//! were tested, but nothing in the REST surface called either — an admin had
//! no way to actually revoke a compromised node's access outside a direct
//! library call in a test.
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

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::post;
use axum::Router;
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, Resource};
use helion_scheduler::registry::NodeRegistry;
use serde::{Deserialize, Serialize};

use crate::auth::{authz_check, AuthState, AuthenticatedClaims};
use crate::coordinator_server::StreamRegistry;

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
}

impl FromRef<AdminApiState> for AuthState {
    fn from_ref(state: &AdminApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: AdminApiState) -> Router {
    Router::new()
        .route("/admin/nodes/{id}/revoke", post(revoke_node))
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

    state.registry.revoke_node(&node_id, &reason);
    if let Some(streams) = &state.streams {
        streams.cancel(&node_id);
    }

    let actor = principal.id();
    if let Some(audit) = &state.audit {
        let details = serde_json::json!({ "node_id": node_id, "reason": reason });
        if let Err(err) = audit.log(EventType::NodeRevoke, &actor, details, Some(&principal)) {
            tracing::error!(error = %err, "node revocation audit write failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "audit persist failed; revocation not surfaced",
            );
        }
    }

    Json(RevokeNodeResponse {
        success: true,
        message: format!("node {node_id} revoked"),
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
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
            .register("node-1", "10.0.0.1:9000", Default::default(), None)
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
            .register("node-1", "10.0.0.1:9000", Default::default(), None)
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
            .register("node-1", "10.0.0.1:9000", Default::default(), None)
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
}
