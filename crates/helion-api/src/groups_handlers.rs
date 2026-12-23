//! Operator-group admin CRUD REST handlers — ports
//! `internal/api/handlers_groups.go`'s group membership routes (#127).
//!
//! ## Route map
//!
//!   POST   /admin/groups                      {name, members?}
//!   GET    /admin/groups                       -> [Group...]
//!   GET    /admin/groups/{name}                 -> Group
//!   DELETE /admin/groups/{name}
//!   POST   /admin/groups/{name}/members         {principal_id}
//!   DELETE /admin/groups/{name}/members/{principal}
//!
//! Every route runs through `Action::Admin` against `Resource::system()` —
//! group management is coordinator-wide admin knowledge, same gate
//! `webauthn_handlers`' bootstrap-adjacent routes use. Unlike the Go
//! original, there is no separate `adminMiddleware` — `authz_check` is
//! called directly in each handler, matching this crate's existing
//! handler-level-check convention (`job_handlers`, `registry_handlers`).
//!
//! ## Narrower than the Go original
//!
//! Deleting a group does not sweep `group:{name}` shares off resources —
//! matches the Go original's documented behaviour (see that module's doc
//! comment): a share referencing a deleted group is simply inert, since
//! `Principal.groups()` can never contain the name again.

use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use helion_authz::{Action, Resource};
use helion_groups::{Group, GroupError, GroupStore};
use serde::{Deserialize, Serialize};

use helion_audit::Logger as AuditLogger;

use crate::auth::{authz_check, webauthn_tier_check, AuthState, AuthenticatedClaims};

#[derive(Clone)]
pub struct GroupsApiState {
    pub groups: Arc<GroupStore>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.audit != nil` guard.
    pub audit: Option<Arc<AuditLogger>>,
    /// `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement posture (feature 34, #142).
    pub webauthn_tier: helion_webauthn::Tier,
}

impl FromRef<GroupsApiState> for AuthState {
    fn from_ref(state: &GroupsApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: GroupsApiState) -> Router {
    Router::new()
        .route("/admin/groups", post(create_group).get(list_groups))
        .route("/admin/groups/{name}", get(get_group).delete(delete_group))
        .route("/admin/groups/{name}/members", post(add_member))
        .route(
            "/admin/groups/{name}/members/{principal}",
            axum::routing::delete(remove_member),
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

fn group_error_response(err: GroupError) -> axum::response::Response {
    match err {
        GroupError::NotFound => error_response(StatusCode::NOT_FOUND, "group not found"),
        GroupError::AlreadyExists => error_response(StatusCode::CONFLICT, "group already exists"),
        GroupError::Validation(e) => error_response(StatusCode::BAD_REQUEST, e.to_string()),
        GroupError::Persistence(e) => {
            tracing::error!(error = %e, "group persistence error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

/// Mirrors `groupToResponse`'s `time.RFC3339` formatting via the `time`
/// crate already pulled in for `webauthn_handlers`.
fn iso8601(t: std::time::SystemTime) -> String {
    time::OffsetDateTime::from(t)
        .format(&time::format_description::well_known::Rfc3339)
        .expect("valid timestamp")
}

#[derive(Serialize)]
struct GroupResponse {
    name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    members: Vec<String>,
    created_at: String,
    created_by: String,
    updated_at: String,
}

fn group_to_response(g: &Group) -> GroupResponse {
    GroupResponse {
        name: g.name.clone(),
        members: g.members.clone(),
        created_at: iso8601(g.created_at),
        created_by: g.created_by.clone(),
        updated_at: iso8601(g.updated_at),
    }
}

#[derive(Serialize)]
struct GroupListResponse {
    groups: Vec<GroupResponse>,
    total: usize,
}

#[derive(Deserialize)]
struct GroupCreateRequest {
    name: String,
    #[serde(default)]
    members: Vec<String>,
}

#[derive(Deserialize)]
struct GroupAddMemberRequest {
    principal_id: String,
}

async fn create_group(
    State(state): State<GroupsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Json(req): Json<GroupCreateRequest>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/admin/groups",
    )
    .await
    {
        return resp;
    }
    match state
        .groups
        .create(&req.name, &req.members, &principal.id())
    {
        Ok(g) => (StatusCode::CREATED, Json(group_to_response(&g))).into_response(),
        Err(err) => group_error_response(err),
    }
}

async fn get_group(
    State(state): State<GroupsApiState>,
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
        &format!("/admin/groups/{name}"),
    )
    .await
    {
        return resp;
    }
    match state.groups.get(&name) {
        Ok(g) => Json(group_to_response(&g)).into_response(),
        Err(err) => group_error_response(err),
    }
}

async fn list_groups(
    State(state): State<GroupsApiState>,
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
        "/admin/groups",
    )
    .await
    {
        return resp;
    }
    match state.groups.list() {
        Ok(all) => {
            let groups: Vec<GroupResponse> = all.iter().map(group_to_response).collect();
            Json(GroupListResponse {
                total: groups.len(),
                groups,
            })
            .into_response()
        }
        Err(err) => group_error_response(err),
    }
}

async fn delete_group(
    State(state): State<GroupsApiState>,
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
        &format!("/admin/groups/{name}"),
    )
    .await
    {
        return resp;
    }
    match state.groups.delete(&name) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => group_error_response(err),
    }
}

async fn add_member(
    State(state): State<GroupsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Path(name): Path<String>,
    Json(req): Json<GroupAddMemberRequest>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        &format!("/admin/groups/{name}/members"),
    )
    .await
    {
        return resp;
    }
    match state.groups.add_member(&name, &req.principal_id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => group_error_response(err),
    }
}

async fn remove_member(
    State(state): State<GroupsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Path((name, principal_id)): Path<(String, String)>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        &format!("/admin/groups/{name}/members/{principal_id}"),
    )
    .await
    {
        return resp;
    }
    match state.groups.remove_member(&name, &principal_id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => group_error_response(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tempfile::tempdir;

    fn open_state() -> (
        tempfile::TempDir,
        GroupsApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let groups = Arc::new(GroupStore::open(dir.path().join("groups")).unwrap());
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = GroupsApiState {
            groups,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        (dir, state, tokens)
    }

    async fn spawn(state: GroupsApiState) -> SocketAddr {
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
    async fn create_then_get_round_trips() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/admin/groups"))
            .json(&serde_json::json!({"name": "ml-team"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let resp = client
            .get(format!("http://{addr}/admin/groups/ml-team"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["name"], "ml-team");
    }

    #[tokio::test]
    async fn non_admin_is_forbidden() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/groups"))
            .json(&serde_json::json!({"name": "ml-team"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn member_add_and_remove_round_trip() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        client
            .post(format!("http://{addr}/admin/groups"))
            .json(&serde_json::json!({"name": "ml-team"}))
            .send()
            .await
            .unwrap();
        let resp = client
            .post(format!("http://{addr}/admin/groups/ml-team/members"))
            .json(&serde_json::json!({"principal_id": "user:bob"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);

        let resp = client
            .get(format!("http://{addr}/admin/groups/ml-team"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["members"], serde_json::json!(["user:bob"]));

        let resp = client
            .delete(format!(
                "http://{addr}/admin/groups/ml-team/members/user:bob"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);
        let resp = client
            .get(format!("http://{addr}/admin/groups/ml-team"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        // `members` is `skip_serializing_if = "Vec::is_empty"` (mirrors
        // Go's `json:"members,omitempty"`), so an empty list is omitted
        // entirely rather than serialized as `[]`.
        assert_eq!(body.get("members"), None);
    }

    #[tokio::test]
    async fn delete_group_then_get_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        client
            .post(format!("http://{addr}/admin/groups"))
            .json(&serde_json::json!({"name": "ml-team"}))
            .send()
            .await
            .unwrap();
        let resp = client
            .delete(format!("http://{addr}/admin/groups/ml-team"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);
        let resp = client
            .get(format!("http://{addr}/admin/groups/ml-team"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn create_duplicate_is_409() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let body = serde_json::json!({"name": "ml-team"});

        client
            .post(format!("http://{addr}/admin/groups"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let resp = client
            .post(format!("http://{addr}/admin/groups"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
    }

    #[tokio::test]
    async fn list_returns_created_groups() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        for name in ["a-team", "b-team"] {
            client
                .post(format!("http://{addr}/admin/groups"))
                .json(&serde_json::json!({"name": name}))
                .send()
                .await
                .unwrap();
        }
        let resp = client
            .get(format!("http://{addr}/admin/groups"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 2);
    }
}
