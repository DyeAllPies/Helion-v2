//! Workflow CRUD REST handlers — ports `internal/api/handlers_workflows.go`'s
//! submit/get/list/cancel/retry routes, split out of #86 as issue #89.
//!
//! `handlers_workflows_lineage.go` (`GET /workflows/{id}/lineage`) is **not**
//! ported here: it joins workflow jobs against `helion-registry`'s model
//! store (Phase 5, not yet ported) — [`helion_scheduler::workflow`]'s module
//! doc comment already flags `BuildWorkflowLineage` as deferred for the same
//! reason. Tracked as a Phase-5-dependent follow-up.
//!
//! ## Narrower request/response shape than the Go handler
//!
//! `helion_scheduler::workflow::WorkflowJob` carries only the fields the
//! DAG/lifecycle machinery needs (name, dependencies, condition, priority,
//! job_id) — no `Command`/`Args`/`Env`/`Inputs`/`Outputs`/`NodeSelector`/
//! `SecretKeys`/`Service`, and `Workflow` itself has no `Tags`/`Params`.
//! Those land with the full job-spec proto fields a follow-up adds —
//! tracked in #167 (#77/#78/#88 all closed without adding them; the
//! pointer here was stale before #167 replaced it). This handler's
//! request/response types
//! are correspondingly narrower than `SubmitWorkflowRequest`/
//! `WorkflowResponse` in the Go original — they round-trip exactly what
//! `Workflow`/`WorkflowJob` can hold today, nothing more.
//!
//! ## Authn/authz (#92)
//!
//! Every route requires a valid bearer token (see [`crate::auth`]):
//! `owner_principal` is stamped from the authenticated [`helion_authz::Principal`]
//! on submit, never read from the request body; get/cancel/retry run the
//! resource through [`crate::authz_check`] (owner-or-share, mirroring
//! `handleGetWorkflow`/`handleCancelWorkflow`'s `authzCheck(ActionRead/
//! ActionCancel, ...)`); list filters per-row the same way
//! `handleListWorkflows` does. No audit-log persistence yet — denies are
//! `tracing::warn!`'d, not written to a durable trail (no Rust audit-log
//! port exists; see `crate::auth`'s doc comment).

use std::sync::Arc;

use axum::extract::{FromRef, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use helion_authz::{Action, Resource};
use helion_dag::DependencyCondition;
use helion_scheduler::store::JobStore;
use helion_scheduler::workflow::{Workflow, WorkflowError, WorkflowJob};
use helion_scheduler::workflow_store::WorkflowStore;
use serde::{Deserialize, Serialize};

use crate::auth::{authz_check, AuthState, AuthenticatedPrincipal};

/// Mirrors `handleSubmitWorkflow`'s `maxWorkflowJobs` cap.
const MAX_WORKFLOW_JOBS: usize = 100;

#[derive(Clone)]
pub struct WorkflowApiState {
    pub workflows: Arc<WorkflowStore>,
    pub jobs: Arc<JobStore>,
    pub auth: AuthState,
}

impl FromRef<WorkflowApiState> for AuthState {
    fn from_ref(state: &WorkflowApiState) -> AuthState {
        state.auth.clone()
    }
}

fn workflow_resource(wf: &Workflow) -> Resource {
    Resource::workflow(wf.id.clone(), wf.owner_principal.clone()).with_shares(wf.shares())
}

pub fn router(state: WorkflowApiState) -> Router {
    Router::new()
        .route("/workflows", post(submit_workflow).get(list_workflows))
        .route("/workflows/{id}", get(get_workflow).delete(cancel_workflow))
        .route("/workflows/{id}/retry", post(retry_workflow))
        .with_state(state)
}

// ── Request / response types ────────────────────────────────────────────

#[derive(Deserialize)]
struct WorkflowJobRequest {
    name: String,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    condition: Option<String>,
    #[serde(default)]
    priority: Option<u32>,
}

#[derive(Deserialize)]
struct SubmitWorkflowRequest {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    priority: Option<u32>,
    #[serde(default)]
    jobs: Vec<WorkflowJobRequest>,
}

#[derive(Serialize)]
struct WorkflowJobResponse {
    name: String,
    depends_on: Vec<String>,
    condition: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_status: Option<String>,
}

#[derive(Serialize)]
struct WorkflowResponse {
    id: String,
    name: String,
    status: String,
    jobs: Vec<WorkflowJobResponse>,
    created_at_nanos: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at_nanos: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at_nanos: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    owner_principal: String,
}

#[derive(Serialize)]
struct WorkflowListResponse {
    workflows: Vec<WorkflowResponse>,
    total: usize,
    page: usize,
    size: usize,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn error_response(status: StatusCode, message: impl Into<String>) -> axum::response::Response {
    (status, Json(ErrorResponse { error: message.into() })).into_response()
}

fn parse_condition(s: Option<&str>) -> DependencyCondition {
    match s.map(str::to_lowercase).as_deref() {
        Some("on_failure") => DependencyCondition::OnFailure,
        Some("on_complete") => DependencyCondition::OnComplete,
        _ => DependencyCondition::OnSuccess,
    }
}

/// `JobStatus` has no `Display` impl in `helion-scheduler` yet — mirrors
/// `coordinatorpb.JobStatus.String()`'s lower-snake-case rendering closely
/// enough for a status string the dashboard already treats opaquely.
fn job_status_str(s: helion_scheduler::status::JobStatus) -> &'static str {
    use helion_scheduler::status::JobStatus::*;
    match s {
        Unknown => "unknown",
        Pending => "pending",
        Dispatching => "dispatching",
        Running => "running",
        Completed => "completed",
        Failed => "failed",
        Timeout => "timeout",
        Lost => "lost",
        Retrying => "retrying",
        Scheduled => "scheduled",
        Cancelled => "cancelled",
        Skipped => "skipped",
        ServeReady => "serve_ready",
    }
}

fn workflow_status_str(s: helion_scheduler::workflow::WorkflowStatus) -> &'static str {
    use helion_scheduler::workflow::WorkflowStatus::*;
    match s {
        Pending => "pending",
        Running => "running",
        Completed => "completed",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

fn workflow_to_response(wf: &Workflow, jobs: &JobStore) -> WorkflowResponse {
    let job_responses = wf
        .jobs
        .iter()
        .map(|wj| {
            let job_status = wj
                .job_id
                .as_deref()
                .and_then(|id| jobs.get(id).ok())
                .map(|j| job_status_str(j.status()).to_string());
            WorkflowJobResponse {
                name: wj.name.clone(),
                depends_on: wj.depends_on.clone(),
                condition: wj.condition_value().to_string(),
                priority: wj.priority,
                job_id: wj.job_id.clone(),
                job_status,
            }
        })
        .collect();

    WorkflowResponse {
        id: wf.id.clone(),
        name: wf.name.clone(),
        status: workflow_status_str(wf.status()).to_string(),
        jobs: job_responses,
        created_at_nanos: wf.created_at_nanos,
        started_at_nanos: wf.started_at_nanos,
        finished_at_nanos: wf.finished_at_nanos,
        error: wf.error.clone(),
        owner_principal: wf.owner_principal.clone(),
    }
}

fn workflow_error_response(err: WorkflowError) -> axum::response::Response {
    match err {
        WorkflowError::NotFound(_) => error_response(StatusCode::NOT_FOUND, "workflow not found"),
        WorkflowError::AlreadyExists(_) => {
            error_response(StatusCode::CONFLICT, "workflow with this id already exists")
        }
        WorkflowError::AlreadyTerminal(..) => error_response(StatusCode::CONFLICT, err.to_string()),
        WorkflowError::Empty => {
            error_response(StatusCode::BAD_REQUEST, "at least one job is required")
        }
        WorkflowError::InvalidDag(_, dag_err) => {
            error_response(StatusCode::BAD_REQUEST, dag_err.to_string())
        }
        WorkflowError::CannotStart(..) => {
            tracing::error!(error = %err, "workflow start failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "workflow start failed")
        }
        WorkflowError::JobOperationFailed { .. } => {
            tracing::error!(error = %err, "workflow job operation failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "workflow submission failed")
        }
        WorkflowError::NotFailed(..) => error_response(StatusCode::CONFLICT, err.to_string()),
        WorkflowError::StepNotFound(_) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
        WorkflowError::Persistence(_) => {
            tracing::error!(error = %err, "workflow persistence error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
        WorkflowError::SecretEnv(_) => {
            tracing::error!(error = %err, "workflow secret env encrypt/decrypt error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

// ── Handlers ─────────────────────────────────────────────────────────────

async fn submit_workflow(
    State(state): State<WorkflowApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(req): Json<SubmitWorkflowRequest>,
) -> axum::response::Response {
    if req.id.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "id is required");
    }
    if req.jobs.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "at least one job is required");
    }
    if req.jobs.len() > MAX_WORKFLOW_JOBS {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("workflow must not exceed {MAX_WORKFLOW_JOBS} jobs"),
        );
    }
    for j in &req.jobs {
        if j.name.is_empty() {
            return error_response(StatusCode::BAD_REQUEST, "all jobs must have a name");
        }
    }

    let priority = req.priority.unwrap_or(0);
    let jobs: Vec<WorkflowJob> = req
        .jobs
        .into_iter()
        .map(|j| {
            let mut wj = WorkflowJob::new(j.name)
                .depends_on(j.depends_on)
                .condition(parse_condition(j.condition.as_deref()));
            if let Some(p) = j.priority {
                wj = wj.with_priority(p);
            }
            wj
        })
        .collect();

    let owner_principal = principal.id();
    let wf = Workflow::new(req.id.clone(), req.name, owner_principal.clone(), priority, jobs);

    if let Err(resp) = authz_check(&principal, Action::Write, &workflow_resource(&wf)) {
        return resp;
    }

    if let Err(err) = state.workflows.submit(wf) {
        return workflow_error_response(err);
    }
    if let Err(err) = state.workflows.start(&req.id, &state.jobs) {
        return workflow_error_response(err);
    }

    let wf = state.workflows.get(&req.id).expect("just submitted and started");
    (StatusCode::CREATED, Json(workflow_to_response(&wf, &state.jobs))).into_response()
}

async fn get_workflow(
    State(state): State<WorkflowApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(id): Path<String>,
) -> axum::response::Response {
    let wf = match state.workflows.get(&id) {
        Ok(wf) => wf,
        Err(err) => return workflow_error_response(err),
    };
    if let Err(resp) = authz_check(&principal, Action::Read, &workflow_resource(&wf)) {
        return resp;
    }
    Json(workflow_to_response(&wf, &state.jobs)).into_response()
}

#[derive(Deserialize, Default)]
struct ListQuery {
    page: Option<usize>,
    size: Option<usize>,
}

async fn list_workflows(
    State(state): State<WorkflowApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(q): Query<ListQuery>,
) -> axum::response::Response {
    let page = match q.page {
        Some(0) => return error_response(StatusCode::BAD_REQUEST, "page must be a positive integer"),
        Some(p) => p,
        None => 1,
    };
    let size = match q.size {
        Some(s) if !(1..=100).contains(&s) => {
            return error_response(StatusCode::BAD_REQUEST, "size must be an integer between 1 and 100")
        }
        Some(s) => s,
        None => 20,
    };

    let mut all = state.workflows.list();
    all.sort_by_key(|w| std::cmp::Reverse(w.created_at_nanos));

    // Per-row filter, not `authz_check` — a denial here is expected
    // behaviour (the caller just can't see someone else's workflow), not a
    // security event worth logging, mirroring `handleListWorkflows`'s
    // comment that per-row denials do NOT audit.
    let permitted: Vec<&Workflow> = all
        .iter()
        .filter(|wf| helion_authz::allow(&principal, Action::Read, &workflow_resource(wf)).is_ok())
        .collect();

    let total = permitted.len();
    let start = ((page - 1) * size).min(total);
    let end = (start + size).min(total);

    let responses: Vec<WorkflowResponse> =
        permitted[start..end].iter().map(|wf| workflow_to_response(wf, &state.jobs)).collect();

    Json(WorkflowListResponse { workflows: responses, total, page, size }).into_response()
}

async fn cancel_workflow(
    State(state): State<WorkflowApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(id): Path<String>,
) -> axum::response::Response {
    let wf = match state.workflows.get(&id) {
        Ok(wf) => wf,
        Err(err) => return workflow_error_response(err),
    };
    if let Err(resp) = authz_check(&principal, Action::Cancel, &workflow_resource(&wf)) {
        return resp;
    }

    match state.workflows.cancel(&id, &state.jobs) {
        Ok(()) => Json(serde_json::json!({
            "id": id,
            "status": "cancelled",
            "message": "workflow cancelled successfully",
        }))
        .into_response(),
        Err(err) => workflow_error_response(err),
    }
}

#[derive(Deserialize, Default)]
struct RetryQuery {
    from: Option<String>,
}

async fn retry_workflow(
    State(state): State<WorkflowApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(id): Path<String>,
    Query(q): Query<RetryQuery>,
) -> axum::response::Response {
    let from_step = match q.from {
        Some(f) if !f.is_empty() => f,
        _ => return error_response(StatusCode::BAD_REQUEST, "from query parameter is required"),
    };

    let wf = match state.workflows.get(&id) {
        Ok(wf) => wf,
        Err(err) => return workflow_error_response(err),
    };
    // Mirrors the Go original: retry is gated by `ActionCancel`, not a
    // distinct retry action — retrying is "cancel the failed run and
    // restart from a step," authority-wise the same as cancelling it.
    if let Err(resp) = authz_check(&principal, Action::Cancel, &workflow_resource(&wf)) {
        return resp;
    }

    match state.workflows.retry_from_step(&id, &from_step, &state.jobs) {
        Ok(()) => Json(serde_json::json!({
            "id": id,
            "status": "running",
            "from_step": from_step,
            "message": "workflow retry started",
        }))
        .into_response(),
        Err(err) => workflow_error_response(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header;
    use std::net::SocketAddr;
    use tempfile::tempdir;

    fn open_state() -> (tempfile::TempDir, WorkflowApiState, Arc<helion_auth::TokenManager>) {
        let dir = tempdir().unwrap();
        let workflows = Arc::new(WorkflowStore::open(dir.path().join("wf")).unwrap());
        let jobs = Arc::new(JobStore::open(dir.path().join("jobs")).unwrap());
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = WorkflowApiState { workflows, jobs, auth: AuthState { tokens: Arc::clone(&tokens), groups: None } };
        (dir, state, tokens)
    }

    async fn spawn(state: WorkflowApiState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        addr
    }

    /// A `reqwest::Client` that sends `token` as a bearer credential on
    /// every request — every route requires one since #92.
    fn auth_client(token: &str) -> reqwest::Client {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().expect("valid header value"),
        );
        reqwest::Client::builder().default_headers(headers).build().unwrap()
    }

    fn submit_body(id: &str, jobs: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "id": id, "name": "wf", "jobs": jobs })
    }

    #[tokio::test]
    async fn submit_and_get_round_trips() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body("wf-1", serde_json::json!([{"name": "a"}])))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["id"], "wf-1");
        assert_eq!(body["status"], "running");
        assert_eq!(body["jobs"][0]["name"], "a");
        assert!(body["jobs"][0]["job_id"].as_str().unwrap().contains("wf-1"));
        assert_eq!(body["owner_principal"], "user:alice");

        let resp = client.get(format!("http://{addr}/workflows/wf-1")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["id"], "wf-1");
    }

    #[tokio::test]
    async fn submit_without_bearer_token_is_401() {
        let (_dir, state, _tokens) = open_state();
        let addr = spawn(state).await;
        let client = reqwest::Client::new();

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body("wf-1", serde_json::json!([{"name": "a"}])))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn get_denies_a_non_owning_non_admin_caller() {
        let (_dir, state, tokens) = open_state();
        let owner_token = tokens.generate_token("alice", "user", helion_auth::TOKEN_EXPIRY).unwrap();
        let other_token = tokens.generate_token("bob", "user", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;

        let owner_client = auth_client(&owner_token);
        let resp = owner_client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body("wf-1", serde_json::json!([{"name": "a"}])))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let other_client = auth_client(&other_token);
        let resp = other_client.get(format!("http://{addr}/workflows/wf-1")).send().await.unwrap();
        assert_eq!(resp.status(), 403);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "not_owner");
    }

    #[tokio::test]
    async fn submit_rejects_empty_jobs() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body("wf-1", serde_json::json!([])))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_rejects_duplicate_id() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = submit_body("wf-1", serde_json::json!([{"name": "a"}]));
        client.post(format!("http://{addr}/workflows")).json(&body).send().await.unwrap();
        let resp = client.post(format!("http://{addr}/workflows")).json(&body).send().await.unwrap();
        assert_eq!(resp.status(), 409);
    }

    #[tokio::test]
    async fn submit_rejects_invalid_dag() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "a", "depends_on": ["missing"]}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn get_unknown_workflow_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let resp = client.get(format!("http://{addr}/workflows/missing")).send().await.unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn list_paginates_and_sorts_newest_first() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        for i in 0..3 {
            let body = submit_body(&format!("wf-{i}"), serde_json::json!([{"name": "a"}]));
            client.post(format!("http://{addr}/workflows")).json(&body).send().await.unwrap();
        }

        let resp = client.get(format!("http://{addr}/workflows?page=1&size=2")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 3);
        assert_eq!(body["workflows"].as_array().unwrap().len(), 2);
        // Newest submitted (wf-2) first.
        assert_eq!(body["workflows"][0]["id"], "wf-2");
    }

    #[tokio::test]
    async fn list_only_returns_workflows_the_caller_can_read() {
        let (_dir, state, tokens) = open_state();
        let alice_token = tokens.generate_token("alice", "user", helion_auth::TOKEN_EXPIRY).unwrap();
        let bob_token = tokens.generate_token("bob", "user", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;

        let alice = auth_client(&alice_token);
        alice
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body("wf-alice", serde_json::json!([{"name": "a"}])))
            .send()
            .await
            .unwrap();

        let bob = auth_client(&bob_token);
        let resp = bob.get(format!("http://{addr}/workflows")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 0);
        assert!(body["workflows"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_rejects_invalid_size() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let resp = client.get(format!("http://{addr}/workflows?size=0")).send().await.unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn cancel_transitions_to_cancelled() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = submit_body("wf-1", serde_json::json!([{"name": "a"}]));
        client.post(format!("http://{addr}/workflows")).json(&body).send().await.unwrap();

        let resp = client.delete(format!("http://{addr}/workflows/wf-1")).send().await.unwrap();
        assert_eq!(resp.status(), 200);

        let resp = client.get(format!("http://{addr}/workflows/wf-1")).send().await.unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "cancelled");
    }

    #[tokio::test]
    async fn cancel_unknown_workflow_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let resp = client.delete(format!("http://{addr}/workflows/missing")).send().await.unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn cancel_already_terminal_is_409() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = submit_body("wf-1", serde_json::json!([{"name": "a"}]));
        client.post(format!("http://{addr}/workflows")).json(&body).send().await.unwrap();
        client.delete(format!("http://{addr}/workflows/wf-1")).send().await.unwrap();

        let resp = client.delete(format!("http://{addr}/workflows/wf-1")).send().await.unwrap();
        assert_eq!(resp.status(), 409);
    }

    #[tokio::test]
    async fn retry_requires_from_param() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let resp = client.post(format!("http://{addr}/workflows/wf-1/retry")).send().await.unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn retry_rejects_non_failed_workflow() {
        let (_dir, state, tokens) = open_state();
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = submit_body("wf-1", serde_json::json!([{"name": "a"}]));
        client.post(format!("http://{addr}/workflows")).json(&body).send().await.unwrap();

        let resp = client
            .post(format!("http://{addr}/workflows/wf-1/retry?from=a"))
            .send()
            .await
            .unwrap();
        // wf-1 is Running, not Failed, after submit+start.
        assert_eq!(resp.status(), 409);
    }
}
