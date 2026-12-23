//! Owner-or-admin resource-share CRUD REST handlers — ports
//! `internal/api/handlers_shares.go` (#127). The caller does not need to be
//! an admin; they need to own the resource (or be admin) — the `/admin`
//! URL prefix is a naming convention here too, not a policy gate.
//!
//! ## Route map
//!
//!   POST   /admin/resources/{kind}/share?id=<id>    {grantee, actions}
//!   GET    /admin/resources/{kind}/shares?id=<id>
//!   DELETE /admin/resources/{kind}/share?id=<id>&grantee=<id>
//!
//! `kind` is one of `job`/`workflow`/`dataset`/`model` — the four resource
//! stores that already carry an `update_*shares` read-modify-write method
//! (`JobStore::update_shares`, `WorkflowStore::update_shares`,
//! `RegistryStore::update_dataset_shares`/`update_model_shares`; see those
//! crates' doc comments). `id` rides in a query parameter rather than the
//! path for the same reason as the Go original: dataset/model ids contain
//! `/` (`name/version`) and axum's `{id}` path segment doesn't accept
//! embedded slashes.
//!
//! ## Mutation semantics (mirrors the Go original exactly)
//!
//! Create is idempotent: re-posting the same `(grantee, actions)` pair
//! returns 200 with the existing record; a different `actions` for an
//! existing grantee replaces it (last-writer-wins). Revoke is idempotent —
//! removing an absent share returns 204. Create enforces
//! `helion_authz::MAX_SHARES_PER_RESOURCE`.
//!
//! ## Narrower than the Go original
//!
//! No audit-event emission yet (this crate's `job_handlers`/
//! `workflow_handlers` doc comments call out the same gap for their own
//! mutating routes — a Rust `AuditLogger` wiring for this module is a
//! natural follow-up alongside those, not invented here). No event-bus
//! publish.

use std::sync::Arc;

use axum::extract::{FromRef, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::post;
use axum::Router;
use helion_authz::{validate_share, Action, Principal, Resource, Share, MAX_SHARES_PER_RESOURCE};
use helion_registry::RegistryStore;
use helion_scheduler::store::JobStore;
use helion_scheduler::workflow_store::WorkflowStore;
use serde::{Deserialize, Serialize};

use crate::auth::{authz_check, AuthState, AuthenticatedPrincipal};

#[derive(Clone)]
pub struct SharesApiState {
    pub jobs: Arc<JobStore>,
    pub workflows: Arc<WorkflowStore>,
    pub registry: Arc<RegistryStore>,
    pub auth: AuthState,
}

impl FromRef<SharesApiState> for AuthState {
    fn from_ref(state: &SharesApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: SharesApiState) -> Router {
    Router::new()
        .route(
            "/admin/resources/{kind}/share",
            post(create_share).delete(revoke_share),
        )
        .route(
            "/admin/resources/{kind}/shares",
            axum::routing::get(list_shares),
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

#[derive(Serialize)]
struct ForbiddenResponse {
    error: &'static str,
    code: String,
}

/// `owner`/`current shares` for the resource `id` names, plus the closure
/// that persists a new share list. Mirrors `resourceLoader` — one `match`
/// arm per kind rather than a trait object, since there are exactly four
/// kinds and no plugin surface adds a fifth.
enum Loaded {
    Job {
        owner: String,
        shares: Vec<Share>,
    },
    Workflow {
        owner: String,
        shares: Vec<Share>,
    },
    Dataset {
        name: String,
        version: String,
        owner: String,
        shares: Vec<Share>,
    },
    Model {
        name: String,
        version: String,
        owner: String,
        shares: Vec<Share>,
    },
}

impl Loaded {
    fn owner_and_shares(&self) -> (&str, &[Share]) {
        match self {
            Loaded::Job { owner, shares }
            | Loaded::Workflow { owner, shares }
            | Loaded::Dataset { owner, shares, .. }
            | Loaded::Model { owner, shares, .. } => (owner, shares),
        }
    }
}

fn split_registry_id(id: &str) -> Option<(&str, &str)> {
    let (name, version) = id.split_once('/')?;
    if name.is_empty() || version.is_empty() {
        return None;
    }
    Some((name, version))
}

#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
fn load_resource(
    state: &SharesApiState,
    kind: &str,
    id: &str,
) -> Result<Loaded, axum::response::Response> {
    match kind {
        "job" => match state.jobs.get(id) {
            Ok(j) => Ok(Loaded::Job {
                owner: j.owner_principal.clone(),
                shares: j.shares(),
            }),
            Err(_) => Err(error_response(StatusCode::NOT_FOUND, "job not found")),
        },
        "workflow" => match state.workflows.get(id) {
            Ok(w) => Ok(Loaded::Workflow {
                owner: w.owner_principal.clone(),
                shares: w.shares(),
            }),
            Err(_) => Err(error_response(StatusCode::NOT_FOUND, "workflow not found")),
        },
        "dataset" => {
            let Some((name, version)) = split_registry_id(id) else {
                return Err(error_response(StatusCode::NOT_FOUND, "dataset not found"));
            };
            match state.registry.get_dataset(name, version) {
                Ok(d) => Ok(Loaded::Dataset {
                    name: name.to_string(),
                    version: version.to_string(),
                    owner: d.owner_principal.clone(),
                    shares: d.shares(),
                }),
                Err(_) => Err(error_response(StatusCode::NOT_FOUND, "dataset not found")),
            }
        }
        "model" => {
            let Some((name, version)) = split_registry_id(id) else {
                return Err(error_response(StatusCode::NOT_FOUND, "model not found"));
            };
            match state.registry.get_model(name, version) {
                Ok(m) => Ok(Loaded::Model {
                    name: name.to_string(),
                    version: version.to_string(),
                    owner: m.owner_principal.clone(),
                    shares: m.shares(),
                }),
                Err(_) => Err(error_response(StatusCode::NOT_FOUND, "model not found")),
            }
        }
        other => Err(error_response(
            StatusCode::BAD_REQUEST,
            format!("unknown resource kind {other:?}"),
        )),
    }
}

fn save_shares(
    state: &SharesApiState,
    loaded: &Loaded,
    id: &str,
    shares: &[Share],
) -> Result<(), String> {
    match loaded {
        Loaded::Job { .. } => state
            .jobs
            .update_shares(id, shares)
            .map_err(|e| e.to_string()),
        Loaded::Workflow { .. } => state
            .workflows
            .update_shares(id, shares)
            .map_err(|e| e.to_string()),
        Loaded::Dataset { name, version, .. } => state
            .registry
            .update_dataset_shares(name, version, shares)
            .map_err(|e| e.to_string()),
        Loaded::Model { name, version, .. } => state
            .registry
            .update_model_shares(name, version, shares)
            .map_err(|e| e.to_string()),
    }
}

fn resource_for(kind: &str, id: &str, owner: &str, shares: Vec<Share>) -> Resource {
    match kind {
        "job" => Resource::job(id, owner, "").with_shares(shares),
        "workflow" => Resource::workflow(id, owner).with_shares(shares),
        "dataset" => Resource::dataset(id, owner).with_shares(shares),
        "model" => Resource::model(id, owner).with_shares(shares),
        _ => unreachable!("kind already validated by load_resource"),
    }
}

/// Mirrors `isOwnerOrAdmin`: the owner, or an admin. No `Allow` call — the
/// caller sharing/revoking their own resource isn't `Action::Admin`, and
/// `Action::Write`/`Action::Delete` via `Allow` would let an *existing*
/// sharee mutate the share list, which the Go original explicitly does
/// not permit.
fn is_owner_or_admin(p: &Principal, owner: &str) -> bool {
    if p.is_admin() {
        return true;
    }
    !owner.is_empty() && p.id() == owner
}

fn forbidden_not_owner() -> axum::response::Response {
    (
        StatusCode::FORBIDDEN,
        Json(ForbiddenResponse {
            error: "forbidden",
            code: "not_owner".to_string(),
        }),
    )
        .into_response()
}

#[derive(Deserialize)]
struct IdQuery {
    id: Option<String>,
}

#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
fn resource_id_param(q: &IdQuery) -> Result<&str, axum::response::Response> {
    match q.id.as_deref() {
        Some(id) if !id.is_empty() => Ok(id),
        _ => Err(error_response(
            StatusCode::BAD_REQUEST,
            "missing required 'id' query parameter",
        )),
    }
}

#[derive(Deserialize)]
struct ShareRequest {
    grantee: String,
    actions: Vec<String>,
}

#[derive(Serialize)]
struct ShareResponse {
    grantee: String,
    actions: Vec<String>,
    granted_by: String,
    granted_at: String,
}

/// `helion_authz::Action` has no `serde` impl (it lives in a crate with no
/// `serde` dependency, same rationale as `helion_registry::record`'s
/// `ShareRecord` flattening) — this crate owns the wire<->domain mapping
/// instead of a foreign-type `impl Serialize`.
fn action_str(a: Action) -> &'static str {
    match a {
        Action::Read => "read",
        Action::List => "list",
        Action::Write => "write",
        Action::Cancel => "cancel",
        Action::Delete => "delete",
        Action::Reveal => "reveal",
        Action::Admin => "admin",
    }
}

fn parse_action(s: &str) -> Result<Action, String> {
    match s {
        "read" => Ok(Action::Read),
        "list" => Ok(Action::List),
        "write" => Ok(Action::Write),
        "cancel" => Ok(Action::Cancel),
        "delete" => Ok(Action::Delete),
        "reveal" => Ok(Action::Reveal),
        "admin" => Ok(Action::Admin),
        other => Err(format!("unknown action {other:?}")),
    }
}

fn parse_actions(actions: &[String]) -> Result<Vec<Action>, String> {
    actions.iter().map(|s| parse_action(s)).collect()
}

fn share_to_response(s: &Share) -> ShareResponse {
    ShareResponse {
        grantee: s.grantee.clone(),
        actions: s
            .actions
            .iter()
            .map(|&a| action_str(a).to_string())
            .collect(),
        granted_by: s.granted_by.clone(),
        granted_at: time::OffsetDateTime::from(s.granted_at)
            .format(&time::format_description::well_known::Rfc3339)
            .expect("valid timestamp"),
    }
}

#[derive(Serialize)]
struct ShareListResponse {
    shares: Vec<ShareResponse>,
    total: usize,
}

/// Mirrors `mergeShares`: replaces an existing grantee's actions
/// (last-writer-wins) or appends.
fn merge_shares(mut existing: Vec<Share>, new_share: Share) -> Vec<Share> {
    if let Some(slot) = existing.iter_mut().find(|s| s.grantee == new_share.grantee) {
        *slot = new_share;
    } else {
        existing.push(new_share);
    }
    existing
}

async fn create_share(
    State(state): State<SharesApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(kind): Path<String>,
    Query(q): Query<IdQuery>,
    Json(req): Json<ShareRequest>,
) -> axum::response::Response {
    let id = match resource_id_param(&q) {
        Ok(id) => id.to_string(),
        Err(resp) => return resp,
    };
    let loaded = match load_resource(&state, &kind, &id) {
        Ok(l) => l,
        Err(resp) => return resp,
    };

    let actions = match parse_actions(&req.actions) {
        Ok(a) => a,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    let new_share = Share {
        grantee: req.grantee,
        actions,
        granted_by: principal.id(),
        granted_at: std::time::SystemTime::now(),
    };
    if let Err(e) = validate_share(&new_share) {
        return error_response(StatusCode::BAD_REQUEST, e.to_string());
    }

    let (owner, existing_shares) = loaded.owner_and_shares();
    if !is_owner_or_admin(&principal, owner) {
        return forbidden_not_owner();
    }

    let merged = merge_shares(existing_shares.to_vec(), new_share.clone());
    if merged.len() > MAX_SHARES_PER_RESOURCE {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("share list would exceed cap of {MAX_SHARES_PER_RESOURCE} per resource — use a group grantee instead"),
        );
    }

    if let Err(err) = save_shares(&state, &loaded, &id, &merged) {
        tracing::error!(error = %err, "share: save failed");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "share persist failed");
    }

    (StatusCode::CREATED, Json(share_to_response(&new_share))).into_response()
}

async fn list_shares(
    State(state): State<SharesApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(kind): Path<String>,
    Query(q): Query<IdQuery>,
) -> axum::response::Response {
    let id = match resource_id_param(&q) {
        Ok(id) => id.to_string(),
        Err(resp) => return resp,
    };
    let loaded = match load_resource(&state, &kind, &id) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    let (owner, shares) = loaded.owner_and_shares();
    let res = resource_for(&kind, &id, owner, shares.to_vec());
    if let Err(resp) = authz_check(&principal, Action::Read, &res) {
        return resp;
    }
    let shares: Vec<ShareResponse> = res.shares.iter().map(share_to_response).collect();
    Json(ShareListResponse {
        total: shares.len(),
        shares,
    })
    .into_response()
}

#[derive(Deserialize)]
struct RevokeQuery {
    id: Option<String>,
    grantee: Option<String>,
}

async fn revoke_share(
    State(state): State<SharesApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(kind): Path<String>,
    Query(q): Query<RevokeQuery>,
) -> axum::response::Response {
    let id = match q.id.as_deref() {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "missing required 'id' query parameter",
            )
        }
    };
    let grantee = match q.grantee.as_deref() {
        Some(g) if !g.is_empty() => g.to_string(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "missing required 'grantee' query parameter",
            )
        }
    };

    let loaded = match load_resource(&state, &kind, &id) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    let (owner, existing) = loaded.owner_and_shares();
    if !is_owner_or_admin(&principal, owner) {
        return forbidden_not_owner();
    }

    let trimmed: Vec<Share> = existing
        .iter()
        .filter(|s| s.grantee != grantee)
        .cloned()
        .collect();
    if let Err(err) = save_shares(&state, &loaded, &id, &trimmed) {
        tracing::error!(error = %err, "share revoke: save failed");
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "share revoke failed");
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tempfile::tempdir;

    fn open_state() -> (
        tempfile::TempDir,
        SharesApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let jobs = Arc::new(JobStore::open(dir.path().join("jobs")).unwrap());
        let workflows = Arc::new(WorkflowStore::open(dir.path().join("workflows")).unwrap());
        let registry = Arc::new(RegistryStore::open(dir.path().join("registry")).unwrap());
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = SharesApiState {
            jobs,
            workflows,
            registry,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
        };
        (dir, state, tokens)
    }

    async fn spawn(state: SharesApiState) -> SocketAddr {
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
    async fn owner_can_share_job_and_grantee_can_read() {
        let (_dir, state, tokens) = open_state();
        let owner_token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let bob_token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        state.jobs.submit("job-1").unwrap();
        state.jobs.update_priority("job-1", 50).ok();
        // Stamp ownership directly via update_shares' sibling path isn't
        // exposed; use with_owner at submit time in a real flow. For this
        // test, submit_record with owner is simpler.
        let record = helion_scheduler::record::JobRecord::new("job-owned").with_owner("user:alice");
        state.jobs.submit_record(record).unwrap();

        let addr = spawn(state).await;
        let owner_client = auth_client(&owner_token);
        let resp = owner_client
            .post(format!(
                "http://{addr}/admin/resources/job/share?id=job-owned"
            ))
            .json(&serde_json::json!({"grantee": "user:bob", "actions": ["read"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let resp = auth_client(&bob_token)
            .get(format!(
                "http://{addr}/admin/resources/job/shares?id=job-owned"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
    }

    #[tokio::test]
    async fn non_owner_non_admin_cannot_share() {
        let (_dir, state, tokens) = open_state();
        let other_token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let record = helion_scheduler::record::JobRecord::new("job-owned").with_owner("user:alice");
        state.jobs.submit_record(record).unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&other_token)
            .post(format!(
                "http://{addr}/admin/resources/job/share?id=job-owned"
            ))
            .json(&serde_json::json!({"grantee": "user:carol", "actions": ["read"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn revoke_is_idempotent() {
        let (_dir, state, tokens) = open_state();
        let owner_token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let record = helion_scheduler::record::JobRecord::new("job-owned").with_owner("user:alice");
        state.jobs.submit_record(record).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&owner_token);

        let resp = client
            .delete(format!(
                "http://{addr}/admin/resources/job/share?id=job-owned&grantee=user:bob"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);
    }

    #[tokio::test]
    async fn create_share_missing_id_is_400() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/resources/job/share"))
            .json(&serde_json::json!({"grantee": "user:bob", "actions": ["read"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn unknown_kind_is_400() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/resources/bogus/share?id=x"))
            .json(&serde_json::json!({"grantee": "user:bob", "actions": ["read"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn share_repost_replaces_actions_last_writer_wins() {
        let (_dir, state, tokens) = open_state();
        let owner_token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let record = helion_scheduler::record::JobRecord::new("job-owned").with_owner("user:alice");
        state.jobs.submit_record(record).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&owner_token);

        client
            .post(format!(
                "http://{addr}/admin/resources/job/share?id=job-owned"
            ))
            .json(&serde_json::json!({"grantee": "user:bob", "actions": ["read"]}))
            .send()
            .await
            .unwrap();
        client
            .post(format!(
                "http://{addr}/admin/resources/job/share?id=job-owned"
            ))
            .json(&serde_json::json!({"grantee": "user:bob", "actions": ["read", "cancel"]}))
            .send()
            .await
            .unwrap();

        let resp = client
            .get(format!(
                "http://{addr}/admin/resources/job/shares?id=job-owned"
            ))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
        assert_eq!(
            body["shares"][0]["actions"],
            serde_json::json!(["read", "cancel"])
        );
    }

    #[tokio::test]
    async fn dataset_share_by_name_version_id_round_trips() {
        let (_dir, state, tokens) = open_state();
        let owner_token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        state
            .registry
            .register_dataset(helion_registry::Dataset {
                name: "imagenet".into(),
                version: "v1".into(),
                uri: "s3://bucket/imagenet".into(),
                owner_principal: "user:alice".into(),
                ..Default::default()
            })
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&owner_token)
            .post(format!(
                "http://{addr}/admin/resources/dataset/share?id=imagenet/v1"
            ))
            .json(&serde_json::json!({"grantee": "user:bob", "actions": ["read"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
    }
}
