//! Workflow CRUD REST handlers — ports `internal/api/handlers_workflows.go`'s
//! submit/get/list/cancel/retry routes, split out of #86 as issue #89.
//!
//! `GET /workflows/{id}/lineage` ports `handlers_workflows_lineage.go`: each
//! job's live status and resolved outputs, the registry models produced by it
//! and the `from:` artifact edges, joined by
//! [`helion_scheduler::workflow_lineage`]. Unlike the Go handler it applies
//! the same per-workflow read check as `GET /workflows/{id}`, because the
//! response carries the workflow's commands and artifact URIs, and lists only
//! the models that pass the read check of `GET /api/models/{name}/{version}`,
//! because `source_job_id` is supplied by whoever registers a model.
//! `GET /workflows?has_registered_model=true` keeps only workflows with a job
//! that produced a model the caller may read.
//!
//! ## Job-spec parity with `POST /jobs` (#167)
//!
//! `helion_scheduler::workflow::WorkflowJob::spec` (a full `JobSpec`, added
//! pre-#167) and `Workflow::{tags,params}` already carried the fields —
//! this module's request/response types were the actual gap. `submit_workflow`
//! now builds a `JobSpec` per child job (`command`/`args`/`env`/`secret_keys`/
//! `service`/`inputs`/`outputs`/`node_selector`/`timeout_seconds`/
//! `working_dir`) and reuses `job_handlers`' validators (env-var shape/
//! denylist, artifact bindings, node selector, service-leaf check,
//! secret-key declarations, `check_secret_set_policy`'s key-level ACL) in a
//! per-job loop mirroring `handleSubmitWorkflow`'s. `?dry_run=` (#170) reuses
//! `job_handlers::parse_dry_run`/`SubmitQuery` — every per-job validator
//! above still runs, then `helion_dag::validate_dag` (the same DAG check
//! `WorkflowStore::submit` runs internally) confirms the workflow itself
//! would be accepted, without calling `submit`/`start` or persisting
//! anything. Not ported: Go's per-child `runtime` field (no Rust `JobSpec`
//! equivalent).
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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{FromRef, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use helion_audit::Logger as AuditLogger;
use helion_authz::{Action, Principal, Resource};
use helion_dag::DependencyCondition;
use helion_registry::{Model, RegistryStore};
use helion_scheduler::record::{JobSpec, ServiceSpecRecord};
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::JobStore;
use helion_scheduler::workflow::{Workflow, WorkflowError, WorkflowJob};
use helion_scheduler::workflow_lineage::{
    build_workflow_lineage, LineageError, LineageJob, LineageJobReader, LineageModelReader,
    LineageWorkflowReader, ProducedModel, WorkflowLineage,
};
use helion_scheduler::workflow_store::WorkflowStore;
use helion_secretstore::PolicyStore;
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::auth::{authz_check, AuthState, AuthenticatedPrincipal};
use crate::cluster_handlers::rfc3339_from_nanos;
use crate::job_handlers::{
    backend_stages, check_secret_set_policy, convert_bindings, created_at_rfc3339, parse_dry_run,
    record_submission, redact_secret_env, validate_artifact_bindings, validate_backend,
    validate_backend_job_fields, validate_backend_working_dir, validate_node_selector,
    validate_secret_keys, validate_service_spec, validate_submit_id, ArtifactBindingRequest,
    ServiceSpecRequest, SubmitQuery, FORBIDDEN_COMMAND_CHARS, MAX_ARGS_LEN, MAX_ENV_LEN,
    MAX_TIMEOUT_SECONDS, MAX_WORKING_DIR_LEN,
};

/// Mirrors `handleSubmitWorkflow`'s `maxWorkflowJobs` cap.
const MAX_WORKFLOW_JOBS: usize = 100;
/// Mirrors `maxWorkflowTagEntries`/`maxWorkflowParamEntries` (feature 40/1
/// — same shape of map, same bounds).
const MAX_WORKFLOW_TAG_ENTRIES: usize = 16;
const MAX_WORKFLOW_TAG_BYTES: usize = 128;
const MAX_WORKFLOW_PARAM_ENTRIES: usize = 16;
const MAX_WORKFLOW_PARAM_BYTES: usize = 128;

#[derive(Clone)]
pub struct WorkflowApiState {
    pub workflows: Arc<WorkflowStore>,
    pub jobs: Arc<JobStore>,
    pub auth: AuthState,
    /// Optional so tests/callers that don't care about audit trails don't
    /// need to stand up a `Store` — mirrors `JobApiState::audit`.
    pub audit: Option<Arc<AuditLogger>>,
    /// Key-level secret-ACL rules (#128), reused for #167's per-child
    /// `secret_keys` "set" enforcement the same way `job_handlers::
    /// submit_job` uses it for `POST /jobs`.
    pub secret_policy: Option<Arc<PolicyStore>>,
    /// Parsed `HELION_ENV_DENYLIST_EXCEPTIONS` rules, mirrors
    /// `JobApiState::env_denylist_exceptions`.
    pub env_denylist_exceptions: Vec<crate::env_denylist::EnvDenylistException>,
    /// `None` mirrors `s.eventBus == nil`, same as `JobApiState::events`
    /// (#171).
    pub events: Option<Arc<helion_events::EventBus>>,
    /// `None` mirrors `s.metrics == nil`, same as
    /// `JobApiState::event_counters` (#171).
    pub event_counters: Option<Arc<helion_metrics::EventCounters>>,
    /// Configured compute backends (#61), same as `JobApiState::backends`.
    pub backends: Arc<helion_scheduler::backend::BackendRegistry>,
    /// Model registry joined into lineage; `None` serves lineage without
    /// `models_produced`.
    pub models: Option<Arc<RegistryStore>>,
    /// Same as `JobApiState::nodes` (#307).
    pub nodes: Option<Arc<crate::NodeCanceller>>,
}

impl FromRef<WorkflowApiState> for AuthState {
    fn from_ref(state: &WorkflowApiState) -> AuthState {
        state.auth.clone()
    }
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn workflow_resource(wf: &Workflow) -> Resource {
    Resource::workflow(wf.id.clone(), wf.owner_principal.clone()).with_shares(wf.shares())
}

pub fn router(state: WorkflowApiState) -> Router {
    Router::new()
        .route("/workflows", post(submit_workflow).get(list_workflows))
        .route("/workflows/{id}", get(get_workflow).delete(cancel_workflow))
        .route("/workflows/{id}/retry", post(retry_workflow))
        .route("/workflows/{id}/lineage", get(get_workflow_lineage))
        .with_state(state)
}

// ── Request / response types ────────────────────────────────────────────

#[derive(Deserialize)]
struct WorkflowJobRequest {
    name: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    timeout_seconds: u32,
    #[serde(default)]
    working_dir: String,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    condition: Option<String>,
    #[serde(default)]
    priority: Option<u32>,
    #[serde(default)]
    inputs: Vec<ArtifactBindingRequest>,
    #[serde(default)]
    outputs: Vec<ArtifactBindingRequest>,
    #[serde(default)]
    node_selector: HashMap<String, String>,
    /// Feature 26 — per-child secret env keys, flows onto the materialized
    /// job's `JobSpec::secret_keys` at `Start()` time.
    #[serde(default)]
    secret_keys: Vec<String>,
    #[serde(default)]
    service: Option<ServiceSpecRequest>,
    #[serde(default)]
    backend: String,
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
    /// Feature 40 — free-form tags propagated onto the workflow record.
    #[serde(default)]
    tags: HashMap<String, String>,
    /// Feature 1 — workflow parameters substituted into each job's
    /// `Command`/`Args`/`Env` at `Start()` time (substitution pass itself
    /// remains a follow-up per `helion_scheduler::workflow`'s module doc).
    #[serde(default)]
    params: HashMap<String, String>,
}

#[derive(Serialize)]
struct WorkflowJobResponse {
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    command: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
    /// Redacted the same way `JobResponse::env` is — values whose key
    /// appears in `secret_keys` render as `[REDACTED]`.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    env: HashMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    secret_keys: Vec<String>,
    #[serde(skip_serializing_if = "is_zero_u32")]
    timeout_seconds: u32,
    depends_on: Vec<String>,
    condition: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_status: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    backend: String,
}

#[derive(Serialize)]
struct WorkflowResponse {
    id: String,
    name: String,
    status: String,
    jobs: Vec<WorkflowJobResponse>,
    created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    owner_principal: String,
    /// Feature 1 — echoed back so the dashboard can show what params a
    /// workflow was started with.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    params: HashMap<String, String>,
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
    (
        status,
        Json(ErrorResponse {
            error: message.into(),
        }),
    )
        .into_response()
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

/// Go formats a workflow's times without a fraction; dropping it before formatting keeps the
/// two servers' rows identical. `rem_euclid` rounds down on both sides of the epoch.
fn whole_second(nanos: i64) -> i64 {
    nanos - nanos.rem_euclid(1_000_000_000)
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
            let spec = wj.spec.clone().unwrap_or_default();
            WorkflowJobResponse {
                name: wj.name.clone(),
                command: spec.command,
                args: spec.args,
                env: redact_secret_env(&spec.env, &spec.secret_keys),
                secret_keys: spec.secret_keys,
                timeout_seconds: spec.timeout_seconds,
                depends_on: wj.depends_on.clone(),
                condition: wj.condition_value().to_string(),
                priority: wj.priority,
                job_id: wj.job_id.clone(),
                job_status,
                backend: spec.backend,
            }
        })
        .collect();

    WorkflowResponse {
        id: wf.id.clone(),
        name: wf.name.clone(),
        status: workflow_status_str(wf.status()).to_string(),
        jobs: job_responses,
        created_at: created_at_rfc3339(whole_second(wf.created_at_nanos)),
        started_at: wf
            .started_at_nanos
            .filter(|n| *n != 0)
            .map(|n| rfc3339_from_nanos(whole_second(n))),
        finished_at: wf
            .finished_at_nanos
            .filter(|n| *n != 0)
            .map(|n| rfc3339_from_nanos(whole_second(n))),
        error: wf.error.clone(),
        owner_principal: wf.owner_principal.clone(),
        params: wf.params.clone(),
    }
}

/// Mirrors `validateWorkflowTags`: ≤16 entries, keys/values ≤128 bytes,
/// no control bytes, reserved `system.`-prefixed keys rejected (sink-
/// injected tags like `system.duration_ms_bucket` the operator should
/// never overwrite from the submit surface).
fn validate_workflow_tags(tags: &HashMap<String, String>) -> Result<(), String> {
    if tags.is_empty() {
        return Ok(());
    }
    if tags.len() > MAX_WORKFLOW_TAG_ENTRIES {
        return Err(format!(
            "tags: at most {MAX_WORKFLOW_TAG_ENTRIES} entries (got {})",
            tags.len()
        ));
    }
    for (k, v) in tags {
        if k.is_empty() {
            return Err("tags: empty key not allowed".to_string());
        }
        if k.len() > MAX_WORKFLOW_TAG_BYTES {
            return Err(format!("tags: key {k:?} > {MAX_WORKFLOW_TAG_BYTES} bytes"));
        }
        if v.len() > MAX_WORKFLOW_TAG_BYTES {
            return Err(format!(
                "tags: value for {k:?} > {MAX_WORKFLOW_TAG_BYTES} bytes"
            ));
        }
        if k.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!("tags: control byte in key {k:?}"));
        }
        if v.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!("tags: control byte in value for key {k:?}"));
        }
        if k.starts_with("system.") {
            return Err(format!("tags: reserved prefix 'system.' in key {k:?}"));
        }
    }
    Ok(())
}

/// Mirrors `validateWorkflowParams`: same bounds as tags, plus values are
/// rejected if they contain [`FORBIDDEN_COMMAND_CHARS`] — params are
/// substituted verbatim into each job's `Command`/`Args` at `Start()`
/// time, so a value containing shell metacharacters would let a submitter
/// smuggle them past the earlier per-job `command` check.
fn validate_workflow_params(params: &HashMap<String, String>) -> Result<(), String> {
    if params.is_empty() {
        return Ok(());
    }
    if params.len() > MAX_WORKFLOW_PARAM_ENTRIES {
        return Err(format!(
            "params: at most {MAX_WORKFLOW_PARAM_ENTRIES} entries (got {})",
            params.len()
        ));
    }
    for (k, v) in params {
        if k.is_empty() {
            return Err("params: empty key not allowed".to_string());
        }
        if k.len() > MAX_WORKFLOW_PARAM_BYTES {
            return Err(format!(
                "params: key {k:?} > {MAX_WORKFLOW_PARAM_BYTES} bytes"
            ));
        }
        if v.len() > MAX_WORKFLOW_PARAM_BYTES {
            return Err(format!(
                "params: value for {k:?} > {MAX_WORKFLOW_PARAM_BYTES} bytes"
            ));
        }
        if k.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!("params: control byte in key {k:?}"));
        }
        if v.contains(FORBIDDEN_COMMAND_CHARS) {
            return Err(format!(
                "params: value for {k:?} must not contain path separators or shell metacharacters"
            ));
        }
    }
    Ok(())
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
        WorkflowError::JobOperationFailed {
            source: helion_scheduler::store::JobStoreError::ServiceRunning(_),
            ..
        } => error_response(StatusCode::CONFLICT, err.to_string()),
        WorkflowError::JobOperationFailed { .. } => {
            tracing::error!(error = %err, "workflow job operation failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "workflow submission failed",
            )
        }
        WorkflowError::NotFailed(..) | WorkflowError::StepCannotRun { .. } => {
            error_response(StatusCode::CONFLICT, err.to_string())
        }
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

// ── Lineage ──────────────────────────────────────────────────────────────

// The reader traits and the stores both live in other crates, so the orphan
// rule requires a local type to join them.
struct LineageWorkflows<'a>(&'a WorkflowStore);
struct LineageJobs<'a>(&'a JobStore);
struct LineageModels<'a>(&'a RegistryStore, &'a Principal);

impl LineageWorkflowReader for LineageWorkflows<'_> {
    fn get(&self, workflow_id: &str) -> Option<Workflow> {
        self.0.get(workflow_id).ok()
    }
}

impl LineageJobReader for LineageJobs<'_> {
    fn get(&self, job_id: &str) -> Option<helion_scheduler::record::JobRecord> {
        self.0.get(job_id).ok()
    }
}

impl LineageModelReader for LineageModels<'_> {
    fn list_by_source_job(&self, source_job_id: &str) -> Result<Vec<ProducedModel>, String> {
        let models = self
            .0
            .list_by_source_job(source_job_id)
            .map_err(|e| e.to_string())?;
        Ok(models
            .into_iter()
            .filter(|m| model_readable(self.1, m))
            .map(|m| ProducedModel {
                name: m.name,
                version: m.version,
            })
            .collect())
    }
}

fn model_readable(principal: &Principal, m: &Model) -> bool {
    // `list_by_source_job`, unlike `get_model`, leaves the owner of a legacy
    // record empty.
    let owner = if m.owner_principal.is_empty() {
        helion_authz::owner_from_legacy(&m.created_by)
    } else {
        m.owner_principal.clone()
    };
    let res = Resource::model(format!("{}/{}", m.name, m.version), owner).with_shares(m.shares());
    // `allow`, not `authz_check`: a model left out of the list is not a
    // denied request and must write no `authz_deny` audit event.
    helion_authz::allow(principal, Action::Read, &res).is_ok()
}

/// The ids of the jobs that produced a model the caller may read. A registry
/// read error yields none.
fn producing_job_ids(
    listed: helion_registry::Result<Vec<Model>>,
    principal: &Principal,
) -> HashSet<String> {
    listed
        .unwrap_or_default()
        .into_iter()
        .filter(|m| !m.source_job_id.is_empty() && model_readable(principal, m))
        .map(|m| m.source_job_id)
        .collect()
}

/// Keeps the workflows with a job that produced a model the caller may read.
/// The models are listed once per request, not once per job.
fn retain_producing_workflows(
    workflows: &mut Vec<&Workflow>,
    principal: &Principal,
    list_models: impl Fn() -> helion_registry::Result<Vec<Model>>,
) {
    let producers = producing_job_ids(list_models(), principal);
    workflows.retain(|wf| {
        wf.jobs
            .iter()
            .filter_map(|j| j.job_id.as_deref())
            .any(|id| producers.contains(id))
    });
}

// The JSON keys and omission rules follow the Go `WorkflowLineage` tags,
// which the dashboard reads.

#[derive(Serialize)]
struct LineageResponse {
    workflow_id: String,
    name: String,
    status: String,
    jobs: Vec<LineageJobResponse>,
    /// Always serialized: the dashboard types it as an array.
    artifact_edges: Vec<ArtifactEdgeResponse>,
}

#[derive(Serialize)]
struct LineageJobResponse {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    outputs: Vec<LineageOutputResponse>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    models_produced: Vec<LineageModelResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dispatched_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_diagnostic: Option<String>,
}

#[derive(Serialize)]
struct LineageOutputResponse {
    name: String,
    uri: String,
    #[serde(skip_serializing_if = "is_zero_i64")]
    size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

#[derive(Serialize)]
struct LineageModelResponse {
    name: String,
    version: String,
}

#[derive(Serialize)]
struct ArtifactEdgeResponse {
    from_job: String,
    from_output: String,
    to_job: String,
    to_input: String,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.is_empty())
}

/// RFC 3339, the shape Go's `time.Time` marshals to.
fn nanos_to_rfc3339(nanos: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp_nanos(nanos as i128)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

fn lineage_job_response(job: LineageJob) -> LineageJobResponse {
    LineageJobResponse {
        name: job.name,
        job_id: non_empty(job.job_id),
        status: job.status,
        command: non_empty(job.command),
        depends_on: job.depends_on,
        outputs: job
            .outputs
            .into_iter()
            .map(|o| LineageOutputResponse {
                name: o.name,
                uri: o.uri,
                size: o.size,
                sha256: non_empty(o.sha256),
            })
            .collect(),
        models_produced: job
            .models_produced
            .into_iter()
            .map(|m| LineageModelResponse {
                name: m.name,
                version: m.version,
            })
            .collect(),
        node_id: non_empty(job.node_id),
        dispatched_at: job.dispatched_at_nanos.and_then(nanos_to_rfc3339),
        finished_at: job.finished_at_nanos.and_then(nanos_to_rfc3339),
        error: non_empty(job.error),
        pending_diagnostic: non_empty(job.pending_diagnostic),
    }
}

fn lineage_response(lineage: WorkflowLineage) -> LineageResponse {
    LineageResponse {
        workflow_id: lineage.workflow_id,
        name: lineage.name,
        status: lineage.status,
        jobs: lineage.jobs.into_iter().map(lineage_job_response).collect(),
        artifact_edges: lineage
            .artifact_edges
            .into_iter()
            .map(|e| ArtifactEdgeResponse {
                from_job: e.from_job,
                from_output: e.from_output,
                to_job: e.to_job,
                to_input: e.to_input,
            })
            .collect(),
    }
}

// ── Handlers ─────────────────────────────────────────────────────────────

async fn submit_workflow(
    State(state): State<WorkflowApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    crate::mtls::MaybeVerifiedPeerCert(peer_cert): crate::mtls::MaybeVerifiedPeerCert,
    headers: axum::http::HeaderMap,
    Query(q): Query<SubmitQuery>,
    Json(req): Json<SubmitWorkflowRequest>,
) -> axum::response::Response {
    let operator_cn = peer_cert.as_ref().map(|c| c.cn.as_str());
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // Feature 24 — parsed before any other validation so an obvious typo
    // (?dry_run=maybe) rejects cheap, mirroring `job_handlers::submit_job`.
    let dry_run = match parse_dry_run(&q) {
        Ok(d) => d,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };

    if req.id.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "id is required");
    }
    if let Err(msg) = validate_submit_id("id", &req.id) {
        return error_response(StatusCode::BAD_REQUEST, msg);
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
    // Issue 38 — names with at least one downstream dependent, so the
    // per-job loop below can reject a `service` block on anything that
    // isn't a DAG leaf.
    let mut depended_on = std::collections::HashSet::with_capacity(req.jobs.len());
    for j in &req.jobs {
        for dep in &j.depends_on {
            depended_on.insert(dep.clone());
        }
    }

    for j in &req.jobs {
        if j.name.is_empty() {
            return error_response(StatusCode::BAD_REQUEST, "all jobs must have a name");
        }
        if let Err(msg) = validate_submit_id("job name", &j.name) {
            return error_response(StatusCode::BAD_REQUEST, msg);
        }
        if j.command.is_empty() {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!("job {:?}: command is required", j.name),
            );
        }
        if j.command.contains(FORBIDDEN_COMMAND_CHARS) {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!(
                    "job {:?}: command must not contain path separators or shell metacharacters",
                    j.name
                ),
            );
        }
        if j.args.len() > MAX_ARGS_LEN {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!(
                    "job {:?}: args must not exceed {MAX_ARGS_LEN} entries",
                    j.name
                ),
            );
        }
        if j.env.len() > MAX_ENV_LEN {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!(
                    "job {:?}: env must not exceed {MAX_ENV_LEN} entries",
                    j.name
                ),
            );
        }
        for (k, v) in &j.env {
            if k.is_empty() {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    format!("job {:?}: env keys must not be empty", j.name),
                );
            }
            if k.contains('=') || k.contains('\0') {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    format!("job {:?}: env keys must not contain '=' or NUL", j.name),
                );
            }
            if v.contains('\0') {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    format!("job {:?}: env values must not contain NUL", j.name),
                );
            }
        }
        if j.timeout_seconds > MAX_TIMEOUT_SECONDS {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!(
                    "job {:?}: timeout_seconds must be in [0, {MAX_TIMEOUT_SECONDS}]",
                    j.name
                ),
            );
        }
        if j.working_dir.len() > MAX_WORKING_DIR_LEN || j.working_dir.contains('\0') {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!("job {:?}: invalid working_dir", j.name),
            );
        }
        if let Err(msg) =
            crate::job_handlers::validate_artifact_bindings_ctx("inputs", &j.inputs, true, true)
        {
            return error_response(StatusCode::BAD_REQUEST, format!("job {:?}: {msg}", j.name));
        }
        if let Err(msg) = validate_artifact_bindings("outputs", &j.outputs, false) {
            return error_response(StatusCode::BAD_REQUEST, format!("job {:?}: {msg}", j.name));
        }
        if let Err(msg) = validate_node_selector(&j.node_selector) {
            return error_response(StatusCode::BAD_REQUEST, format!("job {:?}: {msg}", j.name));
        }
        let stages = backend_stages(&j.backend, &state.backends);
        if let Err(msg) = validate_backend(&j.backend, &state.backends)
            .and_then(|()| {
                validate_backend_job_fields(
                    &j.backend,
                    &j.secret_keys,
                    !j.inputs.is_empty() && !stages,
                    !j.outputs.is_empty() && !stages,
                    j.service.is_some(),
                    false,
                    !j.node_selector.is_empty(),
                    j.timeout_seconds,
                )
            })
            .and_then(|()| {
                validate_backend_working_dir(
                    &j.backend,
                    !j.inputs.is_empty() || !j.outputs.is_empty(),
                    &j.working_dir,
                )
            })
        {
            return error_response(StatusCode::BAD_REQUEST, format!("job {:?}: {msg}", j.name));
        }
        // Issue 38 — a service job is only safe as a DAG leaf: anything
        // depending on it would otherwise wait on a terminal state
        // (Completed) ServeReady never produces.
        if let Some(svc) = &j.service {
            if depended_on.contains(&j.name) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    format!("job {:?}: service jobs may only be workflow leaves (no downstream dependents)", j.name),
                );
            }
            if let Err(msg) = validate_service_spec(svc) {
                return error_response(StatusCode::BAD_REQUEST, format!("job {:?}: {msg}", j.name));
            }
        }
        // Feature 25 — env-var dynamic-loader denylist on each child job.
        // Child-job env flows verbatim into the materialized job's
        // JobSpec::env at Start(), so validating here is load-bearing —
        // without it a workflow could sneak LD_PRELOAD past the same
        // check that already guards POST /jobs.
        let env_check = crate::env_denylist::denylist_check(
            &j.env,
            &j.node_selector,
            &state.env_denylist_exceptions,
        );
        if let Some(err) = env_check.err {
            if let (Some(blocked_key), Some(audit)) = (&env_check.blocked_key, &state.audit) {
                let details = serde_json::json!({
                    "workflow_id": req.id,
                    "job_name": j.name,
                    "blocked_key": blocked_key,
                });
                if let Err(e) = audit.log(
                    helion_audit::EventType::EnvDenylistReject,
                    &principal.id(),
                    details,
                    Some(&principal),
                ) {
                    tracing::warn!(error = %e, "audit log env_denylist_reject failed");
                }
            }
            return error_response(StatusCode::BAD_REQUEST, format!("job {:?}: {err}", j.name));
        }
        for k in &env_check.overridden_keys {
            if let Some(audit) = &state.audit {
                let details = serde_json::json!({
                    "workflow_id": req.id,
                    "job_name": j.name,
                    "env_key": k,
                });
                if let Err(e) = audit.log(
                    helion_audit::EventType::EnvDenylistOverride,
                    &principal.id(),
                    details,
                    Some(&principal),
                ) {
                    tracing::warn!(error = %e, "audit log env_denylist_override failed");
                }
            }
        }
        // Feature 26 — secret-key declarations on each child: every
        // flagged key must exist in the child's env, no duplicates, no
        // empty entries, count capped. Mirrors the POST /jobs check.
        if let Err(msg) = validate_secret_keys(&j.env, &j.secret_keys) {
            return error_response(StatusCode::BAD_REQUEST, format!("job {:?}: {msg}", j.name));
        }
        // Issue #48 — key-level secret ACL, same check as POST /jobs.
        if let Err(resp) = check_secret_set_policy(
            state.secret_policy.as_deref(),
            state.audit.as_deref(),
            &principal,
            &j.secret_keys,
        )
        .await
        {
            return resp;
        }
    }

    if let Err(msg) = validate_workflow_tags(&req.tags) {
        return error_response(StatusCode::BAD_REQUEST, msg);
    }
    if let Err(msg) = validate_workflow_params(&req.params) {
        return error_response(StatusCode::BAD_REQUEST, msg);
    }

    let priority = req.priority.unwrap_or(0);
    let jobs: Vec<WorkflowJob> = req
        .jobs
        .into_iter()
        .map(|j| {
            let spec = JobSpec {
                command: j.command,
                args: j.args,
                env: j.env,
                secret_keys: j.secret_keys,
                service: j.service.map(|s| ServiceSpecRecord {
                    port: s.port,
                    health_path: s.health_path,
                    health_initial_ms: s.health_initial_ms,
                }),
                inputs: convert_bindings(j.inputs),
                outputs: convert_bindings(j.outputs),
                resolved_outputs: Vec::new(),
                resources: None,
                node_selector: j.node_selector,
                workflow_id: None,
                timeout_seconds: j.timeout_seconds,
                working_dir: j.working_dir,
                limits: None,
                encrypted_env: HashMap::new(),
                backend: j.backend,
            };
            let mut wj = WorkflowJob::new(j.name)
                .depends_on(j.depends_on)
                .condition(parse_condition(j.condition.as_deref()))
                .with_spec(spec);
            if let Some(p) = j.priority {
                wj = wj.with_priority(p);
            }
            wj
        })
        .collect();

    let owner_principal = principal.id();
    let mut wf = Workflow::new(
        req.id.clone(),
        req.name,
        owner_principal.clone(),
        priority,
        jobs,
    );
    wf.tags = req.tags;
    wf.params = req.params;

    if let Err(resp) = authz_check(&principal, Action::Write, &workflow_resource(&wf)) {
        return resp;
    }

    // Feature 24 — dry-run short-circuit. Every validator above (including
    // the authz check) has already run; DAG validation is the one thing
    // `submit` would still catch, so run it directly (the same validator
    // `submit` uses internally) without persisting or materializing jobs.
    // Mirrors `handleSubmitWorkflow`'s dry-run branch: unlike the real
    // path, duplicate-ID conflicts are deliberately not checked here — a
    // dry-run doesn't reserve the ID, so surfacing 409 would only leak
    // whether an ID exists without giving the caller anything actionable.
    if dry_run {
        if let Err(e) = wf.validate_dag() {
            return error_response(StatusCode::BAD_REQUEST, e.to_string());
        }
        if let Some(audit) = &state.audit {
            let mut details = serde_json::json!({
                "workflow_id": wf.id,
                "name": wf.name,
                "job_count": wf.jobs.len(),
            });
            if !wf.owner_principal.is_empty() {
                details["resource_owner"] = serde_json::Value::String(wf.owner_principal.clone());
            }
            if let Err(e) = audit.log(
                helion_audit::EventType::WorkflowDryRun,
                &principal.id(),
                details,
                Some(&principal),
            ) {
                tracing::warn!(error = %e, "audit log workflow_dry_run failed");
            }
        }
        record_submission(
            state.events.as_ref(),
            state.event_counters.as_ref(),
            &principal,
            operator_cn,
            user_agent,
            "workflow",
            &wf.id,
            true,
            true,
            "",
        );
        let mut body = serde_json::to_value(workflow_to_response(&wf, &state.jobs))
            .expect("WorkflowResponse serializes");
        body["dry_run"] = serde_json::Value::Bool(true);
        return (StatusCode::OK, Json(body)).into_response();
    }

    // A workflow id and a standalone job id are one namespace: both name `jobs/<id>/` and `logs/<id>/`.
    if wf.validate_dag().is_ok() && state.jobs.reserve_workflow_id(&wf.id).is_err() {
        return error_response(StatusCode::CONFLICT, "id is already used by a job");
    }

    if let Err(err) = state.workflows.submit(wf) {
        return workflow_error_response(err);
    }
    if let Err(err) = state.workflows.start(&req.id, &state.jobs) {
        return workflow_error_response(err);
    }

    let wf = state
        .workflows
        .get(&req.id)
        .expect("just submitted and started");
    // Go defines `workflow_submit` in its event registry but its REST
    // handler never wrote it; this writes it with the dry-run event's
    // fields so a real submit is as visible in the audit log as its dry run.
    if let Some(audit) = &state.audit {
        let mut details = serde_json::json!({
            "workflow_id": wf.id,
            "name": wf.name,
            "job_count": wf.jobs.len(),
        });
        if !wf.owner_principal.is_empty() {
            details["resource_owner"] = serde_json::Value::String(wf.owner_principal.clone());
        }
        if let Err(e) = audit.log(
            helion_audit::EventType::WorkflowSubmit,
            &principal.id(),
            details,
            Some(&principal),
        ) {
            tracing::warn!(error = %e, "audit log workflow_submit failed");
        }
    }
    record_submission(
        state.events.as_ref(),
        state.event_counters.as_ref(),
        &principal,
        operator_cn,
        user_agent,
        "workflow",
        &wf.id,
        false,
        true,
        "",
    );
    (
        StatusCode::CREATED,
        Json(workflow_to_response(&wf, &state.jobs)),
    )
        .into_response()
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

async fn get_workflow_lineage(
    State(state): State<WorkflowApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(id): Path<String>,
) -> axum::response::Response {
    let wf = match state.workflows.get(&id) {
        Ok(wf) => wf,
        Err(err) => return workflow_error_response(err),
    };
    if let Err(denied) = authz_check(&principal, Action::Read, &workflow_resource(&wf)) {
        return denied;
    }
    let models = state
        .models
        .as_deref()
        .map(|store| LineageModels(store, &principal));
    let lineage = build_workflow_lineage(
        &id,
        &LineageWorkflows(&state.workflows),
        &LineageJobs(&state.jobs),
        models.as_ref().map(|m| m as &dyn LineageModelReader),
    );
    match lineage {
        Ok(lineage) => Json(lineage_response(lineage)).into_response(),
        Err(LineageError::NotFound(id)) => workflow_error_response(WorkflowError::NotFound(id)),
        Err(err @ LineageError::Models(_)) => {
            tracing::error!(error = %err, "workflow lineage failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

#[derive(Deserialize, Default)]
struct ListQuery {
    page: Option<usize>,
    size: Option<usize>,
    has_registered_model: Option<String>,
}

async fn list_workflows(
    State(state): State<WorkflowApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(q): Query<ListQuery>,
) -> axum::response::Response {
    let page = match q.page {
        Some(0) => {
            return error_response(StatusCode::BAD_REQUEST, "page must be a positive integer")
        }
        Some(p) => p,
        None => 1,
    };
    let size = match q.size {
        Some(s) if !(1..=100).contains(&s) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "size must be an integer between 1 and 100",
            )
        }
        Some(s) => s,
        None => 20,
    };

    let mut all = state.workflows.list();
    // Newest first; the id breaks ties so that pages neither overlap nor skip rows.
    all.sort_by(|a, b| {
        b.created_at_nanos
            .cmp(&a.created_at_nanos)
            .then_with(|| a.id.cmp(&b.id))
    });

    // Per-row filter, not `authz_check` — a denial here is expected
    // behaviour (the caller just can't see someone else's workflow), not a
    // security event worth logging, mirroring `handleListWorkflows`'s
    // comment that per-row denials do NOT audit.
    let mut permitted: Vec<&Workflow> = all
        .iter()
        .filter(|wf| helion_authz::allow(&principal, Action::Read, &workflow_resource(wf)).is_ok())
        .collect();

    // Only the exact value `true` filters, and a coordinator without a model
    // registry ignores the parameter.
    let registry = state
        .models
        .as_deref()
        .filter(|_| q.has_registered_model.as_deref() == Some("true"));
    if let Some(store) = registry {
        // A model the caller may not read does not count, as in lineage.
        retain_producing_workflows(&mut permitted, &principal, || {
            store.list_models(1, usize::MAX).map(|(all, _)| all)
        });
    }

    let total = permitted.len();
    let start = ((page - 1) * size).min(total);
    let end = (start + size).min(total);

    let responses: Vec<WorkflowResponse> = permitted[start..end]
        .iter()
        .map(|wf| workflow_to_response(wf, &state.jobs))
        .collect();

    Json(WorkflowListResponse {
        workflows: responses,
        total,
        page,
        size,
    })
    .into_response()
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

    // Backend jobs (#61) that are still live and name a backend. Only the ids
    // are collected here: the handle is read AFTER the cancel below, because
    // one read before it misses a handle that `set_backend_handle` stores
    // between the read and the cancel, and then nobody cancels that run.
    // After the store cancel the job is terminal, so a later
    // `set_backend_handle` returns Ok(false) and the submit task cancels the
    // run itself.
    let backend_job_ids: Vec<String> = wf
        .jobs
        .iter()
        .filter_map(|j| j.job_id.clone())
        .filter(|job_id| {
            state.jobs.get(job_id).is_ok_and(|r| {
                !r.status().is_terminal() && r.spec.as_ref().is_some_and(|s| !s.backend.is_empty())
            })
        })
        .collect();

    // Jobs a node may be running (#307). Non-terminal rather than dispatched,
    // so a job that turns dispatching between this read and the cancel is
    // covered; `ServeReady` because a ready service is still running.
    let node_job_ids: Vec<String> = wf
        .jobs
        .iter()
        .filter_map(|j| j.job_id.clone())
        .filter(|job_id| {
            state.jobs.get(job_id).is_ok_and(|r| {
                (!r.status().is_terminal() || r.status() == JobStatus::ServeReady)
                    && r.spec.as_ref().is_none_or(|s| s.backend.is_empty())
            })
        })
        .collect();

    match state.workflows.cancel(&id, &state.jobs) {
        Ok(()) => {
            let mut backend_errors: Vec<String> = Vec::new();
            for job_id in &backend_job_ids {
                let Ok(rec) = state.jobs.get(job_id) else {
                    continue;
                };
                let backend = rec.spec.as_ref().map(|s| s.backend.as_str()).unwrap_or("");
                if backend.is_empty() || rec.backend_handle.is_empty() {
                    continue;
                }
                if let Err(e) = crate::job_handlers::cancel_on_backend(
                    &state.backends,
                    backend,
                    &rec.backend_handle,
                )
                .await
                {
                    tracing::error!(job_id = %job_id, handle = %rec.backend_handle, %e, "backend cancel failed; the run may still be live");
                    backend_errors.push(format!("{job_id}: {e}"));
                }
            }
            let mut body = serde_json::json!({
                "id": id,
                "status": "cancelled",
                "message": "workflow cancelled successfully",
            });
            if !backend_errors.is_empty() {
                body["backend_cancel_errors"] = serde_json::json!(backend_errors);
            }
            if let Some(nodes) = &state.nodes {
                let records: Vec<_> = node_job_ids
                    .iter()
                    .filter_map(|job_id| state.jobs.get(job_id).ok())
                    .collect();
                // All at once, so several unreachable nodes cost one timeout.
                let sends = records.into_iter().map(|rec| {
                    let nodes = Arc::clone(nodes);
                    async move {
                        let job_id = rec.id.clone();
                        let error = nodes.cancel(rec, "workflow cancelled".into()).await;
                        error.map(|e| format!("{job_id}: {e}"))
                    }
                });
                let node_errors: Vec<String> = futures_util::future::join_all(sends)
                    .await
                    .into_iter()
                    .flatten()
                    .collect();
                if !node_errors.is_empty() {
                    body["node_cancel_errors"] = serde_json::json!(node_errors);
                }
            }
            Json(body).into_response()
        }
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

    match state
        .workflows
        .retry_from_step(&id, &from_step, &state.jobs)
    {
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

    fn open_state() -> (
        tempfile::TempDir,
        WorkflowApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let workflows = Arc::new(WorkflowStore::open(dir.path().join("wf")).unwrap());
        let jobs = Arc::new(JobStore::open(dir.path().join("jobs")).unwrap());
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = WorkflowApiState {
            workflows,
            jobs,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: None,
            secret_policy: None,
            env_denylist_exceptions: Vec::new(),
            events: None,
            event_counters: None,
            backends: Arc::new(Default::default()),
            models: Some(Arc::new(
                RegistryStore::open(dir.path().join("registry")).unwrap(),
            )),
            nodes: None,
        };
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

    #[tokio::test]
    async fn submitter_can_read_and_cancel_its_workflow_jobs_and_others_cannot() {
        let (_dir, state, tokens) = open_state();
        let job_state = crate::job_handlers::JobApiState {
            jobs: Arc::clone(&state.jobs),
            auth: state.auth.clone(),
            audit: None,
            env_denylist_exceptions: Vec::new(),
            secret_policy: None,
            reveal_secret_limiter: Arc::new(crate::RateLimiter::new(1.0, 3.0)),
            events: None,
            event_counters: None,
            backends: Arc::clone(&state.backends),
            nodes: None,
            workflows: Some(Arc::clone(&state.workflows)),
        };
        let app = router(state).merge(crate::job_handlers::router(job_state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = |name: &str| {
            let token = tokens
                .generate_token(name, "user", helion_auth::TOKEN_EXPIRY)
                .unwrap();
            auth_client(&token)
        };
        let (alice, bob) = (client("alice"), client("bob"));
        let resp = alice
            .post(format!("http://{addr}/workflows"))
            .json(&serde_json::json!({
                "id": "wf-own",
                "name": "x",
                "jobs": [{"name": "a", "command": "echo"}],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        // The job id holds a slash, so it is percent-encoded in the path.
        let job = format!("http://{addr}/jobs/wf-own%2Fa");
        for (who, client, want) in [("bob", &bob, 403), ("alice", &alice, 200)] {
            let got = client.get(&job).send().await.unwrap();
            assert_eq!(got.status(), want, "{who} get");
            let cancelled = client.post(format!("{job}/cancel")).send().await.unwrap();
            assert_eq!(cancelled.status(), want, "{who} cancel");
        }
    }

    /// A `reqwest::Client` that sends `token` as a bearer credential on
    /// every request — every route requires one since #92.
    fn auth_client(token: &str) -> reqwest::Client {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}")
                .parse()
                .expect("valid header value"),
        );
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap()
    }

    fn submit_body(id: &str, jobs: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "id": id, "name": "wf", "jobs": jobs })
    }

    #[tokio::test]
    async fn submit_and_get_round_trips() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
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

        let resp = client
            .get(format!("http://{addr}/workflows/wf-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["id"], "wf-1");
    }

    fn open_state_with_audit() -> (
        tempfile::TempDir,
        WorkflowApiState,
        Arc<helion_auth::TokenManager>,
        Arc<AuditLogger>,
    ) {
        let (dir, mut state, tokens) = open_state();
        let audit_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("audit")).unwrap());
        let audit = Arc::new(AuditLogger::new(audit_store, None));
        state.audit = Some(audit.clone());
        (dir, state, tokens, audit)
    }

    #[tokio::test]
    async fn submit_writes_workflow_submit_audit_event() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let events = audit
            .query_events(helion_audit::Query {
                event_type: Some(helion_audit::EventType::WorkflowSubmit),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        let details = &events[0].details;
        assert_eq!(details["workflow_id"], "wf-1");
        assert_eq!(details["name"], "wf");
        assert_eq!(details["job_count"], 1);
        assert_eq!(details["resource_owner"], "user:alice");
    }

    #[tokio::test]
    async fn submit_dry_run_writes_no_workflow_submit() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows?dry_run=true"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let dry = audit
            .query_events(helion_audit::Query {
                event_type: Some(helion_audit::EventType::WorkflowDryRun),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(dry.len(), 1);
        let submits = audit
            .query_events(helion_audit::Query {
                event_type: Some(helion_audit::EventType::WorkflowSubmit),
                ..Default::default()
            })
            .unwrap();
        assert!(submits.is_empty());
    }

    #[tokio::test]
    async fn submit_without_bearer_token_is_401() {
        let (_dir, state, _tokens) = open_state();
        let addr = spawn(state).await;
        let client = reqwest::Client::new();

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn get_denies_a_non_owning_non_admin_caller() {
        let (_dir, state, tokens) = open_state();
        let owner_token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let other_token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let owner_client = auth_client(&owner_token);
        let resp = owner_client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let other_client = auth_client(&other_token);
        let resp = other_client
            .get(format!("http://{addr}/workflows/wf-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "not_owner");
    }

    #[tokio::test]
    async fn lineage_of_completed_workflow_carries_output_uri_and_model() {
        use helion_scheduler::record::ArtifactOutputRecord;
        use helion_scheduler::status::JobStatus;

        let (_dir, state, tokens) = open_state();
        let workflows = Arc::clone(&state.workflows);
        let jobs = Arc::clone(&state.jobs);
        let models = Arc::clone(state.models.as_ref().unwrap());
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "train", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let job_id = workflows.get("wf-1").unwrap().jobs[0]
            .job_id
            .clone()
            .unwrap();
        let uri = "s3://bucket/jobs/x/model.joblib";
        jobs.transition(&job_id, JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition(&job_id, JobStatus::Running, Default::default())
            .unwrap();
        assert!(jobs
            .set_resolved_outputs(
                &job_id,
                vec![ArtifactOutputRecord {
                    name: "MODEL".to_string(),
                    uri: uri.to_string(),
                    size: 0,
                    sha256: None,
                }],
            )
            .unwrap());
        jobs.transition(&job_id, JobStatus::Completed, Default::default())
            .unwrap();
        workflows.on_job_completed(&job_id, JobStatus::Completed, &jobs);
        models
            .register_model(helion_registry::Model {
                name: "iris-logreg".to_string(),
                version: "v1".to_string(),
                uri: uri.to_string(),
                source_job_id: job_id,
                owner_principal: "user:alice".to_string(),
                ..Default::default()
            })
            .unwrap();

        let resp = client
            .get(format!("http://{addr}/workflows/wf-1/lineage"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "completed");
        assert_eq!(body["jobs"][0]["status"], "completed");
        assert_eq!(body["jobs"][0]["outputs"][0]["uri"], uri);
        assert_eq!(body["jobs"][0]["models_produced"][0]["name"], "iris-logreg");
        assert!(body["jobs"][0]["finished_at"]
            .as_str()
            .unwrap()
            .contains('T'));
        assert!(body["artifact_edges"].is_array());
    }

    #[tokio::test]
    async fn lineage_lists_only_models_the_caller_may_read() {
        let (_dir, state, tokens) = open_state();
        let workflows = Arc::clone(&state.workflows);
        let models = Arc::clone(state.models.as_ref().unwrap());
        let alice = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let admin = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&alice)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "train", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let job_id = workflows.get("wf-1").unwrap().jobs[0]
            .job_id
            .clone()
            .unwrap();
        // The last record predates `owner_principal`: its owner comes from
        // `created_by`.
        for (name, owner_principal, created_by) in [
            ("alice-model", "user:alice", ""),
            ("bob-model", "user:bob", ""),
            ("legacy-model", "", "alice"),
        ] {
            models
                .register_model(helion_registry::Model {
                    name: name.to_string(),
                    version: "v1".to_string(),
                    uri: "s3://bucket/model".to_string(),
                    source_job_id: job_id.clone(),
                    owner_principal: owner_principal.to_string(),
                    created_by: created_by.to_string(),
                    ..Default::default()
                })
                .unwrap();
        }

        for (token, want) in [
            (&alice, vec!["alice-model", "legacy-model"]),
            (&admin, vec!["alice-model", "bob-model", "legacy-model"]),
        ] {
            let resp = auth_client(token)
                .get(format!("http://{addr}/workflows/wf-1/lineage"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            let body: serde_json::Value = resp.json().await.unwrap();
            let mut names: Vec<&str> = body["jobs"][0]["models_produced"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["name"].as_str().unwrap())
                .collect();
            names.sort_unstable();
            assert_eq!(names, want);
        }
    }

    #[tokio::test]
    async fn lineage_unknown_workflow_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/workflows/nope/lineage"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        // An unrouted path also answers 404, but with an empty body.
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "workflow not found");
    }

    #[tokio::test]
    async fn lineage_denies_a_non_owning_caller() {
        let (_dir, state, tokens) = open_state();
        let owner_token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let other_token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&owner_token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let resp = auth_client(&other_token)
            .get(format!("http://{addr}/workflows/wf-1/lineage"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "not_owner");
    }

    #[tokio::test]
    async fn submit_rejects_empty_jobs() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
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
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = submit_body(
            "wf-1",
            serde_json::json!([{"name": "a", "command": "echo"}]),
        );
        client
            .post(format!("http://{addr}/workflows"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
    }

    #[tokio::test]
    async fn submit_publishes_submission_recorded_on_dry_run_and_accept() {
        let (_dir, mut state, tokens) = open_state();
        let bus = helion_events::EventBus::new(16);
        state.events = Some(Arc::new(bus.clone()));
        let mut sub = bus.subscribe([helion_events::topics::SUBMISSION_RECORDED]);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows?dry_run=true"))
            .json(&submit_body(
                "wf-events",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let evt = sub
            .recv()
            .await
            .expect("submission.recorded published on dry-run accept");
        assert_eq!(evt.data["kind"], "workflow");
        assert_eq!(evt.data["resource_id"], "wf-events");
        assert_eq!(evt.data["dry_run"], true);
        assert_eq!(evt.data["accepted"], true);

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-events",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let evt = sub
            .recv()
            .await
            .expect("submission.recorded published on real accept");
        assert_eq!(evt.data["kind"], "workflow");
        assert_eq!(evt.data["resource_id"], "wf-events");
        assert_eq!(evt.data["dry_run"], false);
        assert_eq!(evt.data["accepted"], true);
    }

    #[tokio::test]
    async fn submit_dry_run_does_not_persist() {
        let (_dir, state, tokens) = open_state();
        let workflows = state.workflows.clone();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows?dry_run=true"))
            .json(&submit_body(
                "wf-dry",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["dry_run"], true);
        assert_eq!(body["id"], "wf-dry");
        assert!(
            workflows.get("wf-dry").is_err(),
            "dry run must not persist the workflow"
        );
    }

    #[tokio::test]
    async fn submit_dry_run_still_validates_the_dag() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows?dry_run=true"))
            .json(&submit_body(
                "wf-dry-cycle",
                serde_json::json!([
                    {"name": "a", "command": "echo", "depends_on": ["b"]},
                    {"name": "b", "command": "echo", "depends_on": ["a"]},
                ]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_dry_run_permits_a_repeat_id_since_it_never_reserved_one() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let body = submit_body(
            "wf-dry-repeat",
            serde_json::json!([{"name": "a", "command": "echo"}]),
        );

        let first = client
            .post(format!("http://{addr}/workflows?dry_run=true"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200);

        let second = client
            .post(format!("http://{addr}/workflows?dry_run=true"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 200);
    }

    #[tokio::test]
    async fn submit_rejects_invalid_dry_run_value() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows?dry_run=maybe"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_rejects_invalid_dag() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{"name": "a", "command": "echo", "depends_on": ["missing"]}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn get_unknown_workflow_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let resp = client
            .get(format!("http://{addr}/workflows/missing"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn list_paginates_and_sorts_newest_first() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        for i in 0..3 {
            let body = submit_body(
                &format!("wf-{i}"),
                serde_json::json!([{"name": "a", "command": "echo"}]),
            );
            client
                .post(format!("http://{addr}/workflows"))
                .json(&body)
                .send()
                .await
                .unwrap();
        }

        let resp = client
            .get(format!("http://{addr}/workflows?page=1&size=2"))
            .send()
            .await
            .unwrap();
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
        let alice_token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let bob_token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let alice = auth_client(&alice_token);
        alice
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-alice",
                serde_json::json!([{"name": "a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();

        let bob = auth_client(&bob_token);
        let resp = bob
            .get(format!("http://{addr}/workflows"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 0);
        assert!(body["workflows"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_rejects_invalid_size() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let resp = client
            .get(format!("http://{addr}/workflows?size=0"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    async fn submit_one_job(client: &reqwest::Client, addr: SocketAddr, id: &str) {
        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                id,
                serde_json::json!([{"name": "train", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
    }

    fn register_model_for(
        workflows: &WorkflowStore,
        models: &RegistryStore,
        workflow_id: &str,
        owner_principal: &str,
    ) {
        let job_id = workflows.get(workflow_id).unwrap().jobs[0]
            .job_id
            .clone()
            .unwrap();
        models
            .register_model(helion_registry::Model {
                name: "iris-logreg".to_string(),
                version: "v1".to_string(),
                uri: "s3://bucket/model".to_string(),
                source_job_id: job_id,
                owner_principal: owner_principal.to_string(),
                ..Default::default()
            })
            .unwrap();
    }

    async fn list_body(
        client: &reqwest::Client,
        addr: SocketAddr,
        query: &str,
    ) -> serde_json::Value {
        let resp = client
            .get(format!("http://{addr}/workflows{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        resp.json().await.unwrap()
    }

    #[tokio::test]
    async fn list_has_registered_model_keeps_only_producing_workflows() {
        let (_dir, state, tokens) = open_state();
        let workflows = Arc::clone(&state.workflows);
        let models = Arc::clone(state.models.as_ref().unwrap());
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        submit_one_job(&client, addr, "wf-model").await;
        submit_one_job(&client, addr, "wf-plain").await;
        register_model_for(&workflows, &models, "wf-model", "user:alice");

        // `wf-plain` is newest, so a page of one holds `wf-model` only if the
        // filter runs before paging.
        let body = list_body(&client, addr, "?has_registered_model=true&size=1").await;
        assert_eq!(body["total"], 1);
        assert_eq!(body["workflows"][0]["id"], "wf-model");

        for query in ["", "?has_registered_model=false"] {
            let body = list_body(&client, addr, query).await;
            assert_eq!(body["total"], 2, "query {query:?}");
        }
    }

    #[tokio::test]
    async fn list_has_registered_model_counts_only_models_the_caller_may_read() {
        let (_dir, state, tokens) = open_state();
        let workflows = Arc::clone(&state.workflows);
        let models = Arc::clone(state.models.as_ref().unwrap());
        let alice = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let admin = tokens
            .generate_token("root", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        submit_one_job(&auth_client(&alice), addr, "wf-1").await;
        register_model_for(&workflows, &models, "wf-1", "user:bob");

        for (token, want) in [(&alice, 0), (&admin, 1)] {
            let body = list_body(&auth_client(token), addr, "?has_registered_model=true").await;
            assert_eq!(body["total"], want);
        }
    }

    #[tokio::test]
    async fn list_has_registered_model_is_ignored_without_a_registry() {
        let (_dir, mut state, tokens) = open_state();
        state.models = None;
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        submit_one_job(&client, addr, "wf-1").await;

        let body = list_body(&client, addr, "?has_registered_model=true").await;
        assert_eq!(body["total"], 1);
    }

    fn workflow_with_jobs(id: &str, job_ids: &[&str]) -> Workflow {
        let mut wf = Workflow::default();
        wf.id = id.to_string();
        wf.jobs = job_ids
            .iter()
            .map(|job_id| {
                let mut job = WorkflowJob::default();
                job.job_id = Some(job_id.to_string());
                job
            })
            .collect();
        wf
    }

    fn alice_model(source_job_id: &str) -> Model {
        Model {
            name: "iris-logreg".to_string(),
            version: "v1".to_string(),
            source_job_id: source_job_id.to_string(),
            owner_principal: "user:alice".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn registered_model_filter_lists_models_once() {
        let plain = workflow_with_jobs("wf-plain", &["plain-a", "plain-b"]);
        let producing = workflow_with_jobs("wf-model", &["model-a", "model-b"]);
        let mut workflows = vec![&plain, &producing];
        let reads = std::cell::Cell::new(0_usize);

        retain_producing_workflows(&mut workflows, &Principal::user("alice", "user"), || {
            reads.set(reads.get() + 1);
            Ok(vec![alice_model("model-b")])
        });

        assert_eq!(reads.get(), 1);
        assert_eq!(workflows.len(), 1);
        assert_eq!(workflows[0].id, "wf-model");
    }

    #[test]
    fn registered_model_filter_ignores_a_model_without_a_source_job() {
        let wf = workflow_with_jobs("wf-1", &[""]);
        let mut workflows = vec![&wf];

        retain_producing_workflows(&mut workflows, &Principal::user("alice", "user"), || {
            Ok(vec![alice_model("")])
        });

        assert!(workflows.is_empty());
    }

    #[tokio::test]
    async fn cancel_transitions_to_cancelled() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = submit_body(
            "wf-1",
            serde_json::json!([{"name": "a", "command": "echo"}]),
        );
        client
            .post(format!("http://{addr}/workflows"))
            .json(&body)
            .send()
            .await
            .unwrap();

        let resp = client
            .delete(format!("http://{addr}/workflows/wf-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let resp = client
            .get(format!("http://{addr}/workflows/wf-1"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "cancelled");
    }

    #[tokio::test]
    async fn cancel_unknown_workflow_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let resp = client
            .delete(format!("http://{addr}/workflows/missing"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn cancel_already_terminal_is_409() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = submit_body(
            "wf-1",
            serde_json::json!([{"name": "a", "command": "echo"}]),
        );
        client
            .post(format!("http://{addr}/workflows"))
            .json(&body)
            .send()
            .await
            .unwrap();
        client
            .delete(format!("http://{addr}/workflows/wf-1"))
            .send()
            .await
            .unwrap();

        let resp = client
            .delete(format!("http://{addr}/workflows/wf-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
    }

    #[tokio::test]
    async fn retry_requires_from_param() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let resp = client
            .post(format!("http://{addr}/workflows/wf-1/retry"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn retry_rejects_non_failed_workflow() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = submit_body(
            "wf-1",
            serde_json::json!([{"name": "a", "command": "echo"}]),
        );
        client
            .post(format!("http://{addr}/workflows"))
            .json(&body)
            .send()
            .await
            .unwrap();

        let resp = client
            .post(format!("http://{addr}/workflows/wf-1/retry?from=a"))
            .send()
            .await
            .unwrap();
        // wf-1 is Running, not Failed, after submit+start.
        assert_eq!(resp.status(), 409);
    }

    #[tokio::test]
    async fn retry_of_a_step_that_cannot_run_is_409_with_the_reason() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let workflows = Arc::clone(&state.workflows);
        let jobs = Arc::clone(&state.jobs);
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = submit_body(
            "wf-1",
            serde_json::json!([
                {"name": "a", "command": "echo"},
                {"name": "b", "command": "echo", "depends_on": ["a"]},
            ]),
        );
        client
            .post(format!("http://{addr}/workflows"))
            .json(&body)
            .send()
            .await
            .unwrap();
        jobs.mark_lost("wf-1/a", "node crashed").unwrap();
        workflows.on_job_completed("wf-1/a", helion_scheduler::status::JobStatus::Lost, &jobs);

        let resp = client
            .post(format!("http://{addr}/workflows/wf-1/retry?from=b"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(
            body["error"],
            "workflow: step \"b\" cannot run: its dependency \"a\" is Lost, which does not \
             meet the step's condition; retry from an earlier step"
        );
    }

    // ── #167: per-child job-spec fields ─────────────────────────────────

    #[tokio::test]
    async fn submit_without_command_is_bad_request() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body("wf-1", serde_json::json!([{"name": "a"}])))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_round_trips_command_args_env_and_redacts_secret_keys() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{
                    "name": "a",
                    "command": "echo",
                    "args": ["hi"],
                    "env": {"TOKEN": "sekrit", "PLAIN": "visible"},
                    "secret_keys": ["TOKEN"],
                }]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        let job = &body["jobs"][0];
        assert_eq!(job["command"], "echo");
        assert_eq!(job["args"][0], "hi");
        assert_eq!(job["env"]["TOKEN"], "[REDACTED]");
        assert_eq!(job["env"]["PLAIN"], "visible");
        assert_eq!(job["secret_keys"][0], "TOKEN");
    }

    #[tokio::test]
    async fn submit_rejects_undeclared_secret_key() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{
                    "name": "a",
                    "command": "echo",
                    "secret_keys": ["MISSING"],
                }]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_round_trips_tags_and_params() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&serde_json::json!({
                "id": "wf-1",
                "name": "wf",
                "jobs": [{"name": "a", "command": "echo"}],
                "tags": {"team": "sre"},
                "params": {"greeting": "hi"},
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["params"]["greeting"], "hi");
    }

    #[tokio::test]
    async fn submit_rejects_reserved_tag_prefix() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&serde_json::json!({
                "id": "wf-1",
                "name": "wf",
                "jobs": [{"name": "a", "command": "echo"}],
                "tags": {"system.injected": "x"},
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_rejects_service_job_with_dependents() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([
                    {"name": "svc", "command": "echo", "service": {"port": 8080, "health_path": "/healthz"}},
                    {"name": "b", "command": "echo", "depends_on": ["svc"]},
                ]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_enforces_secret_set_policy() {
        let (dir, mut state, tokens) = open_state();
        let policies = Arc::new(PolicyStore::open(dir.path().join("secretpolicy")).unwrap());
        policies
            .create(
                helion_secretstore::PolicyAction::Set,
                "TOKEN",
                "sre",
                "user:admin",
            )
            .unwrap();
        state.secret_policy = Some(policies);
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([{
                    "name": "a",
                    "command": "echo",
                    "env": {"TOKEN": "sekrit"},
                    "secret_keys": ["TOKEN"],
                }]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn submit_id_workflow_rejects_unsafe_id() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let workflows = Arc::clone(&state.workflows);
        let addr = spawn(state).await;
        let client = auth_client(&token);
        for id in crate::job_handlers::unsafe_ids() {
            let resp = client
                .post(format!("http://{addr}/workflows"))
                .json(&submit_body(
                    &id,
                    serde_json::json!([{"name": "a", "command": "echo"}]),
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 400, "{id:?}");
            assert!(workflows.get(&id).is_err(), "{id:?}");
        }
    }

    #[tokio::test]
    async fn submit_id_workflow_rejects_unsafe_job_name() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let workflows = Arc::clone(&state.workflows);
        let addr = spawn(state).await;
        let client = auth_client(&token);
        for (n, id) in crate::job_handlers::unsafe_ids().into_iter().enumerate() {
            let wf = format!("wf-{n}");
            let resp = client
                .post(format!("http://{addr}/workflows"))
                .json(&submit_body(
                    &wf,
                    serde_json::json!([{"name": id, "command": "echo"}]),
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 400, "{id:?}");
            assert!(workflows.get(&wf).is_err(), "{id:?}");
        }
    }

    #[tokio::test]
    async fn submit_id_workflow_refuses_a_job_id() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let jobs = Arc::clone(&state.jobs);
        let workflows = Arc::clone(&state.workflows);
        jobs.submit("w").unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "w",
                serde_json::json!([{"name": "step", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "id is already used by a job");
        assert!(workflows.get("w").is_err());
        assert!(jobs.get("w/step").is_err());
    }

    #[tokio::test]
    async fn submit_id_workflow_accepts() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let jobs = Arc::clone(&state.jobs);
        let addr = spawn(state).await;
        let wf = "x".repeat(128);
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                &wf,
                serde_json::json!([{"name": "step 1:a", "command": "echo"}]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        assert!(jobs.get(&format!("{wf}/step 1:a")).is_ok());
    }

    #[tokio::test]
    async fn workflow_input_with_from_is_accepted() {
        let (_dir, state, tokens) = open_state();
        let jobs = Arc::clone(&state.jobs);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body(
                "wf-1",
                serde_json::json!([
                    {
                        "name": "a",
                        "command": "echo",
                        "outputs": [{"name": "OUT", "local_path": "out.bin"}],
                    },
                    {
                        "name": "b",
                        "command": "echo",
                        "depends_on": ["a"],
                        "inputs": [{"name": "IN", "from": "a.OUT", "local_path": "in.bin"}],
                    },
                ]),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let input = jobs.get("wf-1/b").unwrap().spec.unwrap().inputs.remove(0);
        assert_eq!(input.from.as_deref(), Some("a.OUT"));
        assert_eq!(input.uri, None);
    }

    const LIST_BASE_NANOS: i64 = 1_700_000_000_123_456_789;

    fn list_workflow(id: &str) -> Workflow {
        let mut wf = Workflow::new(id, "wf", "user:alice", 50, vec![WorkflowJob::new("a")]);
        wf.created_at_nanos = LIST_BASE_NANOS;
        wf
    }

    async fn get_json(client: &reqwest::Client, url: String) -> serde_json::Value {
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        resp.json().await.unwrap()
    }

    #[tokio::test]
    async fn list_contract_workflows_equal_times_by_id() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        for i in 0..30 {
            let wf = list_workflow(&format!("wf-{i:02}"));
            state.workflows.submit(wf).unwrap();
        }
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let body = get_json(&client, format!("http://{addr}/workflows?page=1&size=25")).await;
        let ids: Vec<&str> = body["workflows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["id"].as_str().unwrap())
            .collect();
        let want: Vec<String> = (0..25).map(|i| format!("wf-{i:02}")).collect();
        assert_eq!(ids, want);
    }

    #[tokio::test]
    async fn list_contract_workflow_time_fields() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let mut set = list_workflow("wf-set");
        set.started_at_nanos = Some(LIST_BASE_NANOS + 1_000_000_000);
        set.finished_at_nanos = Some(LIST_BASE_NANOS + 2_000_000_000);
        let mut unset = list_workflow("wf-unset");
        unset.started_at_nanos = None;
        unset.finished_at_nanos = None;
        for wf in [set, unset] {
            state.workflows.submit(wf).unwrap();
        }
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let set = get_json(&client, format!("http://{addr}/workflows/wf-set")).await;
        assert_eq!(set["created_at"], "2023-11-14T22:13:20Z");
        assert_eq!(set["started_at"], "2023-11-14T22:13:21Z");
        assert_eq!(set["finished_at"], "2023-11-14T22:13:22Z");
        let unset = get_json(&client, format!("http://{addr}/workflows/wf-unset")).await;
        assert!(unset.get("started_at").is_none());
        assert!(unset.get("finished_at").is_none());
        for body in [&set, &unset] {
            assert!(body.get("created_at_nanos").is_none());
            assert!(body.get("started_at_nanos").is_none());
            assert!(body.get("finished_at_nanos").is_none());
        }
    }

    // ── backend staging ──────────────────────────────────────────────

    /// A backend that accepts every submit; `stages` picks whether it
    /// offers stage directories.
    struct SubmitStubBackend {
        stages: bool,
    }

    impl helion_scheduler::backend::ComputeBackend for SubmitStubBackend {
        fn submit(&self, _: &helion_scheduler::record::JobRecord) -> Result<String, String> {
            Ok("h1".to_string())
        }

        fn poll(&self, _: &str) -> Result<helion_scheduler::backend::BackendStatus, String> {
            Ok(helion_scheduler::backend::BackendStatus::Running)
        }

        fn cancel(&self, _: &str) -> Result<(), String> {
            Ok(())
        }

        fn stage_dirs(&self) -> Option<helion_scheduler::backend::StageDirs> {
            self.stages.then(|| helion_scheduler::backend::StageDirs {
                coordinator: "/unused".into(),
                backend: "/unused".into(),
            })
        }
    }

    fn state_with_backend(
        stages: bool,
    ) -> (
        tempfile::TempDir,
        WorkflowApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let (dir, mut state, tokens) = open_state();
        let mut registry = helion_scheduler::backend::BackendRegistry::new();
        registry.register("fake", Arc::new(SubmitStubBackend { stages }));
        state.backends = Arc::new(registry);
        (dir, state, tokens)
    }

    fn input_bindings() -> serde_json::Value {
        serde_json::json!([{"name": "IN", "uri": "s3://bucket/in", "local_path": "in/data"}])
    }

    fn output_bindings() -> serde_json::Value {
        serde_json::json!([{"name": "OUT", "local_path": "out/result"}])
    }

    /// Submits a one-job workflow on backend "fake" with `extra` merged into
    /// the job, and returns the status and the response JSON.
    async fn submit_backend_job(
        stages: bool,
        extra: serde_json::Value,
    ) -> (reqwest::StatusCode, serde_json::Value) {
        let (_dir, state, tokens) = state_with_backend(stages);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let mut job = serde_json::json!({"name": "a", "command": "echo", "backend": "fake"});
        job.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let resp = auth_client(&token)
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body("wf-1", serde_json::json!([job])))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        (status, resp.json().await.unwrap())
    }

    #[tokio::test]
    async fn workflow_on_a_staging_backend_may_carry_inputs_and_outputs() {
        let (status, body) = submit_backend_job(
            true,
            serde_json::json!({"inputs": input_bindings(), "outputs": output_bindings()}),
        )
        .await;
        assert_eq!(status, 201, "{body}");
    }

    #[tokio::test]
    async fn workflow_on_a_backend_without_staging_refuses_inputs_and_outputs() {
        for (field, bindings) in [("inputs", input_bindings()), ("outputs", output_bindings())] {
            let (status, body) =
                submit_backend_job(false, serde_json::json!({ field: bindings })).await;
            assert_eq!(status, 400, "{body}");
            let error = body["error"].as_str().unwrap();
            assert!(
                error.contains(&format!(
                    "{field} is not supported for a job that names a backend"
                )),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn workflow_on_a_staging_backend_refuses_working_dir_with_bindings() {
        let (status, body) = submit_backend_job(
            true,
            serde_json::json!({"outputs": output_bindings(), "working_dir": "/work"}),
        )
        .await;
        assert_eq!(status, 400, "{body}");
        let error = body["error"].as_str().unwrap();
        assert!(
            error.contains(
                "working_dir is not supported for a job that names a backend and carries inputs or outputs"
            ),
            "{error}"
        );
    }

    /// Submits `jobs` as workflow `wf-1` and returns the jobs of its GET.
    async fn submitted_jobs(jobs: serde_json::Value) -> Vec<serde_json::Value> {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let resp = client
            .post(format!("http://{addr}/workflows"))
            .json(&submit_body("wf-1", jobs))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body = get_json(&client, format!("http://{addr}/workflows/wf-1")).await;
        body["jobs"].as_array().unwrap().clone()
    }

    #[tokio::test]
    async fn three_job_chain_is_listed_pending() {
        let jobs = submitted_jobs(serde_json::json!([
            {"name": "a", "command": "echo"},
            {"name": "b", "command": "echo", "depends_on": ["a"]},
            {"name": "c", "command": "echo", "depends_on": ["b"]},
        ]))
        .await;

        assert_eq!(jobs.len(), 3);
        for (job, name) in jobs.iter().zip(["a", "b", "c"]) {
            assert_eq!(job["job_id"], format!("wf-1/{name}"), "{job}");
            assert_eq!(job["job_status"], "pending", "{job}");
        }
    }

    #[tokio::test]
    async fn dependency_conditions_round_trip() {
        let jobs = submitted_jobs(serde_json::json!([
            {"name": "a", "command": "echo"},
            {"name": "b", "command": "echo", "depends_on": ["a"]},
            {"name": "c", "command": "echo", "depends_on": ["a"], "condition": "on_failure"},
            {"name": "d", "command": "echo", "depends_on": ["a"], "condition": "on_complete"},
        ]))
        .await;

        let conditions: Vec<&str> = jobs
            .iter()
            .map(|j| j["condition"].as_str().unwrap())
            .collect();
        assert_eq!(
            conditions,
            ["on_success", "on_success", "on_failure", "on_complete"]
        );
    }
}
