//! Webhook admin CRUD REST handlers — ports
//! `internal/api/handlers_webhooks.go` (issue #9).
//!
//! ## Route map
//!
//!   POST   /webhooks        {url, topics, secret} -> Webhook (secret omitted)
//!   GET    /webhooks                              -> [Webhook...] (secrets omitted)
//!   DELETE /webhooks/{id}
//!
//! Every route requires `Action::Admin` against `Resource::system()`,
//! matching the Go original's `adminMiddleware` wrap (registering a
//! webhook lets an operator-controlled URL see a copy of every matching
//! coordinator event, which is admin-equivalent visibility into cluster
//! activity — the same trust tier as group management). Kept at the
//! Go original's literal `/webhooks` path rather than `/admin/webhooks`
//! (unlike `groups_handlers`/`secret_policy_handlers`) since that's the
//! actual Go route and this crate's rewrite otherwise preserves route
//! paths byte-for-byte for Playwright E2E parity.
//!
//! Per-route `webauthn_tier_check` wiring (#142) — same shared gate every
//! other admin-surface handler ported so far uses (`groups_handlers`,
//! `secret_policy_handlers`, `secretstore_admin_handlers`,
//! `revocation_handlers`).

use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::post;
use axum::Router;
use helion_audit::Logger as AuditLogger;
use helion_authz::{Action, Resource};
use helion_webhooks::{Webhook, WebhookError, WebhookStore};
use serde::{Deserialize, Serialize};

use crate::auth::{authz_check, webauthn_tier_check, AuthState, AuthenticatedClaims};

#[derive(Clone)]
pub struct WebhooksApiState {
    pub webhooks: Arc<WebhookStore>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.audit != nil` guard.
    pub audit: Option<Arc<AuditLogger>>,
    /// `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement posture (feature 34, #142).
    pub webauthn_tier: helion_webauthn::Tier,
}

impl FromRef<WebhooksApiState> for AuthState {
    fn from_ref(state: &WebhooksApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: WebhooksApiState) -> Router {
    Router::new()
        .route("/webhooks", post(create_webhook).get(list_webhooks))
        .route("/webhooks/{id}", axum::routing::delete(delete_webhook))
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
fn require_admin(principal: &helion_authz::Principal) -> Result<(), axum::response::Response> {
    authz_check(principal, Action::Admin, &Resource::system())
}

fn webhook_error_response(err: WebhookError) -> axum::response::Response {
    match err {
        WebhookError::NotFound => error_response(StatusCode::NOT_FOUND, "webhook not found"),
        WebhookError::Validation(e) => error_response(StatusCode::BAD_REQUEST, e.to_string()),
        WebhookError::Persistence(e) => {
            tracing::error!(error = %e, "webhook persistence error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
        e @ (WebhookError::SecretLocked(_)
        | WebhookError::Secretstore { .. }
        | WebhookError::SecretNotUtf8(_)
        | WebhookError::BothSecretForms(_)) => {
            tracing::error!(error = %e, "webhook secret error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn iso8601(t: std::time::SystemTime) -> String {
    time::OffsetDateTime::from(t)
        .format(&time::format_description::well_known::Rfc3339)
        .expect("valid timestamp")
}

/// Mirrors `WebhookResponse` — deliberately omits the signing secret.
#[derive(Serialize)]
struct WebhookResponse {
    id: String,
    url: String,
    topics: Vec<String>,
    enabled: bool,
    consecutive_failures: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_delivery_at: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    last_error: String,
    created_at: String,
    created_by: String,
    updated_at: String,
    /// True when the stored secret is shorter than the 32-byte minimum
    /// (registered before #208); it still signs, but should be re-registered.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    weak_secret: bool,
}

fn webhook_to_response(w: &Webhook) -> WebhookResponse {
    WebhookResponse {
        id: w.id.clone(),
        url: w.url.clone(),
        topics: w.topics.clone(),
        enabled: w.enabled,
        consecutive_failures: w.consecutive_failures,
        last_delivery_at: w.last_delivery_at.map(iso8601),
        last_error: w.last_error.clone(),
        created_at: iso8601(w.created_at),
        created_by: w.created_by.clone(),
        updated_at: iso8601(w.updated_at),
        weak_secret: w.secret.len() < helion_webhooks::MIN_SECRET_BYTES,
    }
}

#[derive(Serialize)]
struct WebhookListResponse {
    webhooks: Vec<WebhookResponse>,
    total: usize,
}

#[derive(Deserialize)]
struct WebhookCreateRequest {
    url: String,
    #[serde(default)]
    topics: Vec<String>,
    secret: String,
}

async fn create_webhook(
    State(state): State<WebhooksApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Json(req): Json<WebhookCreateRequest>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/webhooks",
    )
    .await
    {
        return resp;
    }
    match state
        .webhooks
        .create(&req.url, &req.topics, &req.secret, &principal.id())
    {
        Ok(w) => (StatusCode::CREATED, Json(webhook_to_response(&w))).into_response(),
        Err(err) => webhook_error_response(err),
    }
}

async fn list_webhooks(
    State(state): State<WebhooksApiState>,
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
        "/webhooks",
    )
    .await
    {
        return resp;
    }
    match state.webhooks.list() {
        Ok(all) => {
            let webhooks: Vec<WebhookResponse> = all.iter().map(webhook_to_response).collect();
            Json(WebhookListResponse {
                total: webhooks.len(),
                webhooks,
            })
            .into_response()
        }
        Err(err) => webhook_error_response(err),
    }
}

async fn delete_webhook(
    State(state): State<WebhooksApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        &format!("/webhooks/{id}"),
    )
    .await
    {
        return resp;
    }
    match state.webhooks.delete(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => webhook_error_response(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tempfile::tempdir;

    const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn open_state() -> (
        tempfile::TempDir,
        WebhooksApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let webhooks = Arc::new(WebhookStore::open(dir.path().join("webhooks")).unwrap());
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = WebhooksApiState {
            webhooks,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        (dir, state, tokens)
    }

    async fn spawn(state: WebhooksApiState) -> SocketAddr {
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
    async fn create_then_list_round_trips_without_secret() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/webhooks"))
            .json(&serde_json::json!({"url": "https://example.com/hook", "topics": ["job.*"], "secret": TEST_SECRET}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["url"], "https://example.com/hook");
        assert!(body.get("secret").is_none());

        let resp = client
            .get(format!("http://{addr}/webhooks"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
    }

    #[tokio::test]
    async fn create_rejects_31_byte_secret_and_accepts_32() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let post = |secret: String| {
            client
                .post(format!("http://{addr}/webhooks"))
                .json(&serde_json::json!({"url": "https://example.com/hook", "topics": ["job.*"], "secret": secret}))
                .send()
        };
        let resp = post("a".repeat(31)).await.unwrap();
        assert_eq!(resp.status(), 400);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("at least 32 bytes"));
        let resp = post("a".repeat(32)).await.unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert!(body.get("weak_secret").is_none());
    }

    fn webhook_with_secret(secret: &str) -> Webhook {
        Webhook {
            id: "w1".to_string(),
            url: "https://example.com/hook".to_string(),
            topics: vec!["job.*".to_string()],
            secret: secret.to_string(),
            enabled: true,
            consecutive_failures: 0,
            last_delivery_at: None,
            last_error: String::new(),
            created_at: std::time::UNIX_EPOCH,
            created_by: "legacy".to_string(),
            updated_at: std::time::UNIX_EPOCH,
        }
    }

    #[test]
    fn response_flags_weak_secret_without_leaking_it() {
        let weak = serde_json::to_value(webhook_to_response(&webhook_with_secret("shh"))).unwrap();
        assert_eq!(weak["weak_secret"], true);
        assert!(weak.get("secret").is_none());
        let strong =
            serde_json::to_value(webhook_to_response(&webhook_with_secret(TEST_SECRET))).unwrap();
        assert!(strong.get("weak_secret").is_none());
    }

    #[tokio::test]
    async fn non_admin_is_forbidden() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/webhooks"))
            .json(&serde_json::json!({"url": "https://example.com/hook", "topics": ["job.*"], "secret": TEST_SECRET}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn create_rejects_invalid_url() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/webhooks"))
            .json(&serde_json::json!({"url": "not-a-url", "topics": ["job.*"], "secret": TEST_SECRET}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn delete_webhook_then_list_is_empty() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/webhooks"))
            .json(&serde_json::json!({"url": "https://example.com/hook", "topics": ["job.*"], "secret": TEST_SECRET}))
            .send()
            .await
            .unwrap();
        let created: serde_json::Value = resp.json().await.unwrap();
        let id = created["id"].as_str().unwrap();

        let resp = client
            .delete(format!("http://{addr}/webhooks/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);

        let resp = client
            .get(format!("http://{addr}/webhooks"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 0);
    }

    #[tokio::test]
    async fn delete_unknown_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .delete(format!("http://{addr}/webhooks/nope"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }
}
