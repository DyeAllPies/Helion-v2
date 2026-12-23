//! Per-key secret-ACL policy rule admin CRUD REST handlers — ports
//! `internal/api/handlers_secretpolicy.go` (#128, part of #27's
//! key-level-ACL breakdown).
//!
//! ## Route map
//!
//!   POST   /admin/secret-policies            {action, key_pattern, group}
//!   GET    /admin/secret-policies             -> [PolicyRule...]
//!   DELETE /admin/secret-policies/{id}
//!
//! Every route runs `Action::Admin` against `Resource::system()`, matching
//! `groups_handlers`' handler-level-check convention.
//!
//! ## Narrower than the Go original
//!
//! This file only owns rule CRUD, same as the Go original (enforcement
//! lives elsewhere in Go too — `checkSecretSetPolicy`/`handleRevealSecret`
//! in `handlers_secretpolicy.go`/`handlers_admin.go`). Both enforcement
//! hooks are now wired on the Rust side in `job_handlers.rs`:
//! `check_secret_set_policy` (`POST /jobs`, #144) and
//! `check_secret_reveal_policy` (`POST /admin/jobs/{id}/reveal-secret`,
//! #165). [`helion_secretstore::check_policy`] is the shared enforcement
//! primitive both hooks call — see that crate's `policy` module.

use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::post;
use axum::Router;
use helion_authz::{Action, Resource};
use helion_secretstore::{PolicyAction, PolicyError, PolicyRule, PolicyStore};
use serde::{Deserialize, Serialize};

use helion_audit::Logger as AuditLogger;

use crate::auth::{authz_check, webauthn_tier_check, AuthState, AuthenticatedClaims};

#[derive(Clone)]
pub struct SecretPolicyApiState {
    pub policies: Arc<PolicyStore>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.audit != nil` guard.
    pub audit: Option<Arc<AuditLogger>>,
    /// `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement posture (feature 34, #142).
    pub webauthn_tier: helion_webauthn::Tier,
}

impl FromRef<SecretPolicyApiState> for AuthState {
    fn from_ref(state: &SecretPolicyApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: SecretPolicyApiState) -> Router {
    Router::new()
        .route(
            "/admin/secret-policies",
            post(create_policy).get(list_policies),
        )
        .route(
            "/admin/secret-policies/{id}",
            axum::routing::delete(delete_policy),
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
fn require_admin(principal: &helion_authz::Principal) -> Result<(), axum::response::Response> {
    authz_check(principal, Action::Admin, &Resource::system())
}

fn policy_error_response(err: PolicyError) -> axum::response::Response {
    match err {
        PolicyError::NotFound => {
            error_response(StatusCode::NOT_FOUND, "secret policy rule not found")
        }
        PolicyError::InvalidAction(_)
        | PolicyError::InvalidKeyPattern(_)
        | PolicyError::InvalidGroup(_) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
        PolicyError::Persistence(e) => {
            tracing::error!(error = %e, "secret policy persistence error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn iso8601(t: std::time::SystemTime) -> String {
    time::OffsetDateTime::from(t)
        .format(&time::format_description::well_known::Rfc3339)
        .expect("valid timestamp")
}

fn action_str(a: PolicyAction) -> &'static str {
    match a {
        PolicyAction::Set => "set",
        PolicyAction::Reveal => "reveal",
    }
}

#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
fn parse_action(s: &str) -> Result<PolicyAction, axum::response::Response> {
    match s {
        "set" => Ok(PolicyAction::Set),
        "reveal" => Ok(PolicyAction::Reveal),
        other => Err(error_response(
            StatusCode::BAD_REQUEST,
            format!("secretpolicy: invalid action: {other:?}"),
        )),
    }
}

#[derive(Serialize)]
struct SecretPolicyResponse {
    id: String,
    action: String,
    key_pattern: String,
    group: String,
    created_at: String,
    created_by: String,
}

fn policy_to_response(r: &PolicyRule) -> SecretPolicyResponse {
    SecretPolicyResponse {
        id: r.id.clone(),
        action: action_str(r.action).to_string(),
        key_pattern: r.key_pattern.clone(),
        group: r.group.clone(),
        created_at: iso8601(r.created_at),
        created_by: r.created_by.clone(),
    }
}

#[derive(Serialize)]
struct SecretPolicyListResponse {
    rules: Vec<SecretPolicyResponse>,
    total: usize,
}

#[derive(Deserialize)]
struct SecretPolicyCreateRequest {
    action: String,
    key_pattern: String,
    group: String,
}

async fn create_policy(
    State(state): State<SecretPolicyApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Json(req): Json<SecretPolicyCreateRequest>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/admin/secret-policies",
    )
    .await
    {
        return resp;
    }
    let action = match parse_action(&req.action) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    match state
        .policies
        .create(action, &req.key_pattern, &req.group, &principal.id())
    {
        Ok(r) => (StatusCode::CREATED, Json(policy_to_response(&r))).into_response(),
        Err(err) => policy_error_response(err),
    }
}

async fn list_policies(
    State(state): State<SecretPolicyApiState>,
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
        "/admin/secret-policies",
    )
    .await
    {
        return resp;
    }
    match state.policies.list() {
        Ok(all) => {
            let rules: Vec<SecretPolicyResponse> = all.iter().map(policy_to_response).collect();
            Json(SecretPolicyListResponse {
                total: rules.len(),
                rules,
            })
            .into_response()
        }
        Err(err) => policy_error_response(err),
    }
}

async fn delete_policy(
    State(state): State<SecretPolicyApiState>,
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
        &format!("/admin/secret-policies/{id}"),
    )
    .await
    {
        return resp;
    }
    match state.policies.delete(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => policy_error_response(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tempfile::tempdir;

    fn open_state() -> (
        tempfile::TempDir,
        SecretPolicyApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let policies = Arc::new(PolicyStore::open(dir.path().join("secretpolicy")).unwrap());
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = SecretPolicyApiState {
            policies,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        (dir, state, tokens)
    }

    async fn spawn(state: SecretPolicyApiState) -> SocketAddr {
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
    async fn create_then_list_round_trips() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/admin/secret-policies"))
            .json(&serde_json::json!({"action": "reveal", "key_pattern": "AWS_*", "group": "sre"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let created: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(created["group"], "sre");

        let resp = client
            .get(format!("http://{addr}/admin/secret-policies"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
    }

    #[tokio::test]
    async fn non_admin_is_forbidden() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/secret-policies"))
            .json(&serde_json::json!({"action": "set", "key_pattern": "TOKEN", "group": "sre"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn invalid_action_is_bad_request() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/secret-policies"))
            .json(&serde_json::json!({"action": "bogus", "key_pattern": "TOKEN", "group": "sre"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn delete_then_list_is_empty() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/admin/secret-policies"))
            .json(&serde_json::json!({"action": "set", "key_pattern": "TOKEN", "group": "sre"}))
            .send()
            .await
            .unwrap();
        let created: serde_json::Value = resp.json().await.unwrap();
        let id = created["id"].as_str().unwrap();

        let resp = client
            .delete(format!("http://{addr}/admin/secret-policies/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);

        let resp = client
            .get(format!("http://{addr}/admin/secret-policies"))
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
            .delete(format!("http://{addr}/admin/secret-policies/nope"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }
}
