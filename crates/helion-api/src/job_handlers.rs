//! Job CRUD REST handlers — ports `internal/api/handlers_jobs.go`'s
//! submit/get/cancel/patch/list routes, the largest slice of #86 split
//! out as issue #88.
//!
//! ## Narrower than the Go original
//!
//! #106 closed the `timeout_seconds`/`working_dir`/cgroup `ResourceLimits`
//! gap and ported the `?dry_run=` preflight (feature 24). #108 ported the
//! env-var dynamic-loader denylist (feature 25, `crate::env_denylist`),
//! including per-node `HELION_ENV_DENYLIST_EXCEPTIONS` overrides — this is
//! this module's first `Arc<AuditLogger>` wiring (`JobApiState::audit`),
//! emitting `EnvDenylistReject`/`EnvDenylistOverride` only. `secret_keys`
//! declaration shape validation and GET-time redaction (feature 26) are
//! pure functions with no external policy dependency. The key-level
//! secret-ACL "set" enforcement hook (`checkSecretSetPolicy`, issue #48) is
//! wired via `check_secret_set_policy`/`JobApiState::secret_policy` (#144).
//! The "reveal" hook (`POST /admin/jobs/{id}/reveal-secret`, feature 26) is
//! ported as `reveal_secret`/`check_secret_reveal_policy` (#165), mirroring
//! Go's `handlers_admin.go::handleRevealSecret`.
//!
//! A successful submit writes `job_submit` (and `?dry_run=true` writes
//! `job_dry_run` instead) with Go's detail fields: `job_id`, `command`,
//! the declared `secret_keys` names (never their values), `resource_owner`
//! and, when the request carried a verified client cert, `operator_cn`.
//! Rejected submits write no `job_submit`. Audit is optional (`audit`
//! field) and a log failure is a `tracing::warn!`, never a request
//! failure, mirroring `workflow_handlers.rs`. `job_priority_edit` is still
//! not written.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{FromRef, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, Resource};
use helion_scheduler::record::{
    ArtifactBindingRecord, JobRecord, JobSpec, ResourceLimitsRecord, ResourceRequestRecord,
    ServiceSpecRecord,
};
use helion_scheduler::retry::{Backoff, RetryPolicy};
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::{JobStore, JobStoreError};
use helion_scheduler::workflow_store::WorkflowStore;
use helion_secretstore::{check_policy, PolicyAction, PolicyStore};
use serde::{Deserialize, Serialize};

use crate::auth::{authz_check, AuthState, AuthenticatedPrincipal};
use crate::cluster_handlers::rfc3339_from_nanos;
use crate::rate_limit::RateLimiter;

/// Mirrors `maxArgsLen`/`maxEnvLen`/`maxGPUs`/`maxArtifactBindings`/
/// `maxArtifactNameLen`/`maxArtifactLocalPath`/`maxArtifactURILen`/
/// `maxNodeSelectorEntries`/`maxNodeSelectorKeyLen`/`maxNodeSelectorValLen`/
/// `maxHealthPathLen`/`maxServiceHealthInitialMs`/`maxSecretKeys`/
/// `maxNonAdminPriority`/`forbiddenCommandChars`.
pub(crate) const MAX_ARGS_LEN: usize = 512;
pub(crate) const MAX_ENV_LEN: usize = 128;
const MAX_GPUS: u32 = 16;
const MAX_ARTIFACT_BINDINGS: usize = 64;
const MAX_ARTIFACT_NAME_LEN: usize = 64;
const MAX_ARTIFACT_LOCAL_PATH: usize = 512;
const MAX_ARTIFACT_URI_LEN: usize = 2048;
const MAX_ARTIFACT_FROM_LEN: usize = 256;
const MAX_NODE_SELECTOR_ENTRIES: usize = 32;
const MAX_NODE_SELECTOR_KEY_LEN: usize = 63;
const MAX_NODE_SELECTOR_VAL_LEN: usize = 253;
const MAX_HEALTH_PATH_LEN: usize = 256;
const MAX_SERVICE_HEALTH_INITIAL_MS: u32 = 30 * 60 * 1000;
const MAX_SECRET_KEYS: usize = 32;
const MAX_NON_ADMIN_PRIORITY: u32 = 70;
pub(crate) const FORBIDDEN_COMMAND_CHARS: &[char] =
    &['/', '\\', '`', '$', '|', '&', ';', '<', '>', '\0'];
const REDACTION_PLACEHOLDER: &str = "[REDACTED]";
/// Mirrors `maxRevealSecretKeyLen`/`maxRevealSecretReasonLen`.
const MAX_REVEAL_SECRET_KEY_LEN: usize = 256;
const MAX_REVEAL_SECRET_REASON_LEN: usize = 512;

/// Mirrors `maxTimeoutSeconds`.
pub(crate) const MAX_TIMEOUT_SECONDS: u32 = 3600;
/// Mirrors `maxWorkingDirLen`.
pub(crate) const MAX_WORKING_DIR_LEN: usize = 512;
/// Mirrors `minMemoryBytes`.
const MIN_MEMORY_BYTES: u64 = 4 << 20;
/// Mirrors `minCPUPeriodUS`/`maxCPUPeriodUS`.
const MIN_CPU_PERIOD_US: u64 = 1_000;
const MAX_CPU_PERIOD_US: u64 = 1_000_000;
/// Mirrors `maxCPUCores`.
const MAX_CPU_CORES: u64 = 512;

#[derive(Clone)]
pub struct JobApiState {
    pub jobs: Arc<JobStore>,
    pub auth: AuthState,
    /// Optional so tests/callers that don't care about audit trails don't
    /// need to stand up a `Store` — mirrors `registry_handlers`/
    /// `cluster_handlers`'s `audit` field.
    pub audit: Option<Arc<AuditLogger>>,
    /// Parsed `HELION_ENV_DENYLIST_EXCEPTIONS` rules (see
    /// `crate::env_denylist`). Empty means no per-node overrides — every
    /// denylisted key is rejected outright.
    pub env_denylist_exceptions: Vec<crate::env_denylist::EnvDenylistException>,
    /// Key-level secret-ACL rules (#128, `helion_secretstore::policy`).
    /// `None` mirrors Go's `s.secretPolicy == nil` — no rules configured,
    /// every `secret_keys` declaration is allowed (#144).
    pub secret_policy: Option<Arc<PolicyStore>>,
    /// Per-subject rate limiter for `POST /admin/jobs/{id}/reveal-secret`
    /// (#165). Mirrors Go's `revealSecretAllow` (1 reveal / 5s, burst 3) —
    /// a compromised admin token cannot dump bulk secrets quickly.
    pub reveal_secret_limiter: Arc<RateLimiter>,
    /// `None` mirrors `s.eventBus == nil` — `record_submission` (#171) is a
    /// no-op without it.
    pub events: Option<Arc<helion_events::EventBus>>,
    /// `None` mirrors `s.metrics == nil`. `record_submission` (#171) skips
    /// `inc_submission_rejected` without it.
    pub event_counters: Option<Arc<helion_metrics::EventCounters>>,
    /// Configured compute backends (#61); empty means every `backend` name
    /// on a submit is rejected.
    pub backends: Arc<helion_scheduler::backend::BackendRegistry>,
    /// Sends a cancelled job's node the `Cancel` RPC (#307). `None` for
    /// callers with no nodes.
    pub nodes: Option<Arc<crate::NodeCanceller>>,
    /// Told when a job is cancelled, so its workflow can end. `None` for
    /// callers with no workflows.
    pub workflows: Option<Arc<WorkflowStore>>,
}

impl FromRef<JobApiState> for AuthState {
    fn from_ref(state: &JobApiState) -> AuthState {
        state.auth.clone()
    }
}

fn job_resource(job: &JobRecord) -> Resource {
    Resource::job(
        job.id.clone(),
        job.owner_principal.clone(),
        job.workflow_id(),
    )
    .with_shares(job.shares())
}

pub fn router(state: JobApiState) -> Router {
    Router::new()
        .route("/jobs", post(submit_job).get(list_jobs))
        .route("/jobs/{id}", get(get_job).patch(patch_job))
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/admin/jobs/{id}/reveal-secret", post(reveal_secret))
        .merge(crate::backend_handlers::routes())
        .with_state(state)
}

// ── Request / response types ────────────────────────────────────────────

#[derive(Deserialize, Default)]
pub(crate) struct ArtifactBindingRequest {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) uri: String,
    #[serde(default)]
    pub(crate) from: String,
    #[serde(default)]
    pub(crate) local_path: String,
}

#[derive(Deserialize, Default)]
pub(crate) struct ServiceSpecRequest {
    pub(crate) port: u32,
    #[serde(default)]
    pub(crate) health_path: String,
    #[serde(default)]
    pub(crate) health_initial_ms: u32,
}

#[derive(Deserialize, Default)]
struct ResourceRequest {
    #[serde(default)]
    cpu_millicores: u32,
    #[serde(default)]
    memory_bytes: u64,
    #[serde(default)]
    slots: u32,
    #[serde(default)]
    gpus: u32,
}

#[derive(Deserialize, Default)]
struct ResourceLimitsRequest {
    #[serde(default)]
    memory_bytes: u64,
    #[serde(default)]
    cpu_quota_us: u64,
    #[serde(default)]
    cpu_period_us: u64,
}

#[derive(Deserialize, Default)]
struct RetryPolicyRequest {
    #[serde(default)]
    max_attempts: u32,
    #[serde(default)]
    backoff: String,
    #[serde(default)]
    initial_delay_ms: u64,
    #[serde(default)]
    max_delay_ms: u64,
    #[serde(default)]
    jitter: Option<bool>,
}

#[derive(Deserialize)]
struct SubmitRequest {
    #[serde(default)]
    id: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    secret_keys: Vec<String>,
    #[serde(default)]
    inputs: Vec<ArtifactBindingRequest>,
    #[serde(default)]
    outputs: Vec<ArtifactBindingRequest>,
    #[serde(default)]
    node_selector: HashMap<String, String>,
    #[serde(default)]
    service: Option<ServiceSpecRequest>,
    #[serde(default)]
    resources: Option<ResourceRequest>,
    #[serde(default)]
    priority: Option<u32>,
    #[serde(default)]
    retry_policy: Option<RetryPolicyRequest>,
    #[serde(default)]
    timeout_seconds: u32,
    #[serde(default)]
    working_dir: String,
    #[serde(default)]
    limits: Option<ResourceLimitsRequest>,
    #[serde(default)]
    backend: String,
}

/// Shared by job and workflow submit and by dataset and model registration.
#[derive(Deserialize, Default)]
pub(crate) struct SubmitQuery {
    #[serde(default)]
    dry_run: Option<String>,
}

/// Mirrors `ParseDryRunParam`: `1`/`true`/`yes` are truthy, `0`/`false`/`no`/empty
/// are falsy (all case-insensitive), an absent parameter is false and anything
/// else is an error. Every submit and register endpoint uses it, so they cannot
/// disagree on a value.
pub(crate) fn parse_dry_run(q: &SubmitQuery) -> Result<bool, String> {
    match q.dry_run.as_deref() {
        None => Ok(false),
        Some(v) if v.eq_ignore_ascii_case("true") || v == "1" || v.eq_ignore_ascii_case("yes") => {
            Ok(true)
        }
        Some(v)
            if v.eq_ignore_ascii_case("false")
                || v == "0"
                || v.eq_ignore_ascii_case("no")
                || v.is_empty() =>
        {
            Ok(false)
        }
        Some(v) => Err(format!(
            "dry_run: expected 1/true/yes/0/false/no, got {v:?}"
        )),
    }
}

/// Mirrors `submissionSourceFromUA`: classifies the submitter from the
/// `User-Agent` header so the analytics dashboard can break out
/// dashboard/CLI/CI submission volume.
fn submission_source_from_ua(ua: &str) -> &'static str {
    let ua = ua.trim().to_ascii_lowercase();
    if ua.is_empty() {
        helion_events::topics::submission_source::UNKNOWN
    } else if ua.contains("helion-dashboard") || ua.contains("mozilla") {
        helion_events::topics::submission_source::DASHBOARD
    } else if ua.starts_with("helion-") {
        helion_events::topics::submission_source::CLI
    } else if ua.contains("github-actions")
        || ua.contains("gitlab-runner")
        || ua.contains("jenkins")
        || ua.contains("buildkite")
    {
        helion_events::topics::submission_source::CI
    } else {
        helion_events::topics::submission_source::UNKNOWN
    }
}

/// Mirrors `truncateUA`: caps the `User-Agent` at 256 bytes before it enters
/// the analytics pipeline (defence in depth — the sink truncates too).
/// Truncates on a char boundary since Go's byte-slice truncation has no
/// UTF-8 equivalent risk in Rust's `String`.
pub(crate) fn truncate_ua(ua: &str) -> String {
    const MAX: usize = 256;
    if ua.len() <= MAX {
        return ua.to_string();
    }
    let mut end = MAX;
    while end > 0 && !ua.is_char_boundary(end) {
        end -= 1;
    }
    ua[..end].to_string()
}

/// Mirrors `recordSubmission`: publishes `submission.recorded` onto the
/// event bus and increments `helion_submission_rejected_total` on
/// rejection. Called from every terminal outcome of `POST /jobs` and
/// `POST /workflows` (accept, reject, dry-run) — a no-op when the caller
/// has no event bus wired, same as Go's `s.eventBus == nil` guard.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_submission(
    events: Option<&Arc<helion_events::EventBus>>,
    event_counters: Option<&Arc<helion_metrics::EventCounters>>,
    principal: &helion_authz::Principal,
    operator_cn: Option<&str>,
    user_agent: &str,
    kind: &str,
    resource_id: &str,
    dry_run: bool,
    accepted: bool,
    reject_reason: &str,
) {
    if !accepted {
        if let Some(counters) = event_counters {
            counters.inc_submission_rejected(kind);
        }
    }
    let Some(bus) = events else {
        return;
    };
    let source = submission_source_from_ua(user_agent);
    let ua = truncate_ua(user_agent);
    bus.publish(helion_events::Event::new(
        helion_events::topics::SUBMISSION_RECORDED,
        serde_json::json!({
            "actor": principal.id(),
            "operator_cn": operator_cn.unwrap_or(""),
            "source": source,
            "kind": kind,
            "resource_id": resource_id,
            "dry_run": dry_run,
            "accepted": accepted,
            "reject_reason": reject_reason,
            "user_agent": ua,
        }),
    ));
}

#[derive(Serialize)]
pub(crate) struct ArtifactBindingResponse {
    pub(crate) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) local_path: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct ServiceSpecResponse {
    pub(crate) port: u32,
    pub(crate) health_path: String,
    pub(crate) health_initial_ms: u32,
}

#[derive(Serialize)]
struct ResourceResponse {
    cpu_millicores: u32,
    memory_bytes: u64,
    slots: u32,
    gpus: u32,
}

#[derive(Serialize, Default)]
struct ResourceLimitsResponse {
    memory_bytes: u64,
    cpu_quota_us: u64,
    cpu_period_us: u64,
}

#[derive(Serialize)]
struct JobResponse {
    id: String,
    command: String,
    args: Vec<String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    env: HashMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    secret_keys: Vec<String>,
    status: String,
    priority: u32,
    attempt: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_id: Option<String>,
    created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    dispatched_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
    exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Absent means not reported, which is not the same as zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_time_us: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inputs: Vec<ArtifactBindingResponse>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    outputs: Vec<ArtifactBindingResponse>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    node_selector: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service: Option<ServiceSpecResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resources: Option<ResourceResponse>,
    #[serde(skip_serializing_if = "String::is_empty")]
    owner_principal: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    workflow_id: String,
    #[serde(skip_serializing_if = "is_zero_u32")]
    timeout_seconds: u32,
    #[serde(skip_serializing_if = "String::is_empty")]
    working_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    limits: Option<ResourceLimitsResponse>,
    #[serde(skip_serializing_if = "String::is_empty")]
    backend: String,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// `created_at` is always sent, and Go marshals an unset `time.Time` as year 1 rather than
/// the Unix epoch, so a stored `0` must not be formatted as 1970.
pub(crate) fn created_at_rfc3339(nanos: i64) -> String {
    if nanos == 0 {
        "0001-01-01T00:00:00Z".to_string()
    } else {
        rfc3339_from_nanos(nanos)
    }
}

#[derive(Serialize)]
struct JobListResponse {
    jobs: Vec<JobResponse>,
    total: usize,
    page: usize,
    size: usize,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

pub(crate) fn error_response(
    status: StatusCode,
    message: impl Into<String>,
) -> axum::response::Response {
    (
        status,
        Json(ErrorResponse {
            error: message.into(),
        }),
    )
        .into_response()
}

// ── JobRecord helper accessors (no equivalent on JobRecord itself) ────────

trait JobRecordExt {
    fn workflow_id(&self) -> String;
}

impl JobRecordExt for JobRecord {
    fn workflow_id(&self) -> String {
        self.spec
            .as_ref()
            .and_then(|s| s.workflow_id.clone())
            .unwrap_or_default()
    }
}

// ── Validation (mirrors handlers_jobs.go's validateSubmitRequest family) ──

/// Longest job id, workflow id or workflow job name accepted at submit, in bytes.
pub(crate) const MAX_ID_LEN: usize = 128;

/// The one check on a caller-chosen id at submit. Anything the Go coordinator
/// took is taken, except what is unsafe in an artifact key: `/` and `\`
/// (nesting under another job), `.` and `..`, control characters, and a length
/// over `MAX_ID_LEN`. Ids already stored are not checked, so they still load.
pub(crate) fn validate_submit_id(what: &str, id: &str) -> Result<(), String> {
    if id.len() > MAX_ID_LEN {
        return Err(format!("{what} must not exceed {MAX_ID_LEN} bytes"));
    }
    if id == "." || id == ".." {
        return Err(format!("{what} must not be \".\" or \"..\""));
    }
    if id.chars().any(|c| c.is_control() || c == '/' || c == '\\') {
        return Err(format!(
            "{what} must not contain '/', '\\' or control characters"
        ));
    }
    Ok(())
}

fn validate_artifact_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_ARTIFACT_NAME_LEN {
        return false;
    }
    name.chars().enumerate().all(|(i, c)| match c {
        'A'..='Z' => true,
        '_' => true,
        '0'..='9' if i > 0 => true,
        _ => false,
    })
}

fn validate_local_path(p: &str) -> Result<(), String> {
    if p.is_empty() {
        return Err("local_path is required".into());
    }
    if p.len() > MAX_ARTIFACT_LOCAL_PATH {
        return Err(format!(
            "local_path must not exceed {MAX_ARTIFACT_LOCAL_PATH} bytes"
        ));
    }
    if p.contains('\0') {
        return Err("local_path must not contain NUL".into());
    }
    if p.contains('\\') {
        return Err("local_path must use forward slashes".into());
    }
    if p.starts_with('/') {
        return Err("local_path must be relative".into());
    }
    if p.split('/')
        .any(|seg| seg.is_empty() || seg == ".." || seg == ".")
    {
        return Err("local_path must not contain empty, '.', or '..' segments".into());
    }
    Ok(())
}

fn is_allowed_artifact_scheme(uri: &str) -> bool {
    uri.starts_with("file://") || uri.starts_with("s3://")
}

/// Mirrors `validateArtifactBindings` (the plain-submit path — no `From`
/// support, since that's only meaningful inside a workflow DAG).
pub(crate) fn validate_artifact_bindings(
    kind: &str,
    bindings: &[ArtifactBindingRequest],
    require_uri: bool,
) -> Result<(), String> {
    validate_artifact_bindings_ctx(kind, bindings, require_uri, false)
}

/// Shape check for a `from` reference: `<upstream_job>.<OUTPUT_NAME>`, split
/// at the last dot. Existence and ancestry are the DAG's to check.
fn validate_artifact_from_shape(r: &str) -> Result<(), String> {
    if r.is_empty() {
        return Err("is required".into());
    }
    if r.len() > MAX_ARTIFACT_FROM_LEN {
        return Err(format!("must not exceed {MAX_ARTIFACT_FROM_LEN} bytes"));
    }
    if r.bytes().any(|c| c == 0 || c < 0x20 || c == 0x7f) {
        return Err("must not contain NUL or control bytes".into());
    }
    match helion_dag::split_dot_ref(r) {
        None => Err("must be \"<upstream_job>.<output_name>\"".into()),
        Some((_, out)) => {
            if validate_artifact_name(out) {
                Ok(())
            } else {
                Err(format!("output name \"{out}\" must match [A-Z_][A-Z0-9_]*"))
            }
        }
    }
}

/// Binding validation with workflow context: `allow_from` (valid only for
/// inputs, i.e. `require_uri`) lets an input name an upstream output via
/// `from` instead of a `uri`.
pub(crate) fn validate_artifact_bindings_ctx(
    kind: &str,
    bindings: &[ArtifactBindingRequest],
    require_uri: bool,
    allow_from: bool,
) -> Result<(), String> {
    if bindings.len() > MAX_ARTIFACT_BINDINGS {
        return Err(format!(
            "{kind} must not exceed {MAX_ARTIFACT_BINDINGS} entries"
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(bindings.len());
    for (i, b) in bindings.iter().enumerate() {
        if !validate_artifact_name(&b.name) {
            return Err(format!("{kind}[{i}].name must match [A-Z_][A-Z0-9_]*"));
        }
        if !seen.insert(b.name.clone()) {
            return Err(format!("{kind}: duplicate name \"{}\"", b.name));
        }
        if let Err(msg) = validate_local_path(&b.local_path) {
            return Err(format!("{kind}[{i}].{msg}"));
        }
        if b.uri.len() > MAX_ARTIFACT_URI_LEN {
            return Err(format!(
                "{kind}[{i}].uri must not exceed {MAX_ARTIFACT_URI_LEN} bytes"
            ));
        }
        if b.uri.bytes().any(|c| c == 0 || c < 0x20 || c == 0x7f) {
            return Err(format!(
                "{kind}[{i}].uri must not contain NUL or control bytes"
            ));
        }
        if !b.from.is_empty() {
            if !allow_from || !require_uri {
                return Err(format!(
                    "{kind}[{i}].from is only valid on workflow-job inputs"
                ));
            }
            if !b.uri.is_empty() {
                return Err(format!("{kind}[{i}]: uri and from are mutually exclusive"));
            }
            if let Err(msg) = validate_artifact_from_shape(&b.from) {
                return Err(format!("{kind}[{i}].from {msg}"));
            }
            // A `from` input is staged under its local_path, so the
            // loader-library basename guard still applies to it.
            if let Err(msg) =
                crate::env_denylist::check_dangerous_artifact_binding("", &b.local_path)
            {
                return Err(format!("{kind}[{i}].{msg}"));
            }
            continue;
        }
        if require_uri && b.uri.is_empty() {
            if allow_from {
                return Err(format!("{kind}[{i}]: one of uri or from is required"));
            }
            return Err(format!("{kind}[{i}].uri is required"));
        }
        if !require_uri && !b.uri.is_empty() {
            return Err(format!(
                "{kind}[{i}].uri must be empty on submit (assigned by runtime)"
            ));
        }
        if require_uri && !is_allowed_artifact_scheme(&b.uri) {
            return Err(format!("{kind}[{i}].uri scheme must be file:// or s3://"));
        }
        // Feature 25 layer 3 — dangerous-path / loader-library guards.
        if let Err(msg) =
            crate::env_denylist::check_dangerous_artifact_binding(&b.uri, &b.local_path)
        {
            return Err(format!("{kind}[{i}].{msg}"));
        }
    }
    Ok(())
}

pub(crate) fn validate_node_selector(sel: &HashMap<String, String>) -> Result<(), String> {
    if sel.len() > MAX_NODE_SELECTOR_ENTRIES {
        return Err(format!(
            "node_selector must not exceed {MAX_NODE_SELECTOR_ENTRIES} entries"
        ));
    }
    for (k, v) in sel {
        if k.is_empty() || k.len() > MAX_NODE_SELECTOR_KEY_LEN {
            return Err(format!(
                "node_selector keys must be 1-{MAX_NODE_SELECTOR_KEY_LEN} bytes"
            ));
        }
        if k.contains('=') || k.contains('\0') {
            return Err("node_selector keys must not contain '=' or NUL".into());
        }
        if v.len() > MAX_NODE_SELECTOR_VAL_LEN {
            return Err(format!(
                "node_selector values must not exceed {MAX_NODE_SELECTOR_VAL_LEN} bytes"
            ));
        }
        if v.contains('\0') {
            return Err("node_selector values must not contain NUL".into());
        }
    }
    Ok(())
}

pub(crate) fn validate_service_spec(s: &ServiceSpecRequest) -> Result<(), String> {
    if s.port < 1024 {
        return Err("service.port must be \u{2265} 1024 (privileged ports are not bindable by the node agent)".into());
    }
    if s.port > 65535 {
        return Err("service.port must be in [1, 65535]".into());
    }
    if s.health_path.is_empty() {
        return Err("service.health_path is required when service is set".into());
    }
    if !s.health_path.starts_with('/') {
        return Err("service.health_path must start with '/'".into());
    }
    if s.health_path.len() > MAX_HEALTH_PATH_LEN {
        return Err(format!(
            "service.health_path must not exceed {MAX_HEALTH_PATH_LEN} bytes"
        ));
    }
    if s.health_path
        .chars()
        .any(|c| c.is_whitespace() || c == '\0')
    {
        return Err("service.health_path must not contain whitespace or NUL".into());
    }
    if s.health_initial_ms > MAX_SERVICE_HEALTH_INITIAL_MS {
        return Err(format!(
            "service.health_initial_ms must not exceed {MAX_SERVICE_HEALTH_INITIAL_MS} (30 min)"
        ));
    }
    Ok(())
}

/// Mirrors `validateSecretKeys`: every declared key must be a real `env`
/// key, no duplicates, no empties, capped count.
pub(crate) fn validate_secret_keys(
    env: &HashMap<String, String>,
    secret_keys: &[String],
) -> Result<(), String> {
    if secret_keys.is_empty() {
        return Ok(());
    }
    if secret_keys.len() > MAX_SECRET_KEYS {
        return Err(format!(
            "secret_keys must not exceed {MAX_SECRET_KEYS} entries"
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(secret_keys.len());
    for k in secret_keys {
        if k.is_empty() {
            return Err("secret_keys entries must not be empty".into());
        }
        if !seen.insert(k.clone()) {
            return Err(format!("secret_keys: duplicate key \"{k}\""));
        }
        if !env.contains_key(k) {
            return Err(format!(
                "secret_keys: key \"{k}\" is not present in env \u{2014} flag is meaningless and likely a typo"
            ));
        }
    }
    Ok(())
}

/// Mirrors the `MemoryBytes`/`CPUPeriodUS`/`CPUQuotaUS` checks in
/// `validateSubmitRequest`.
fn validate_resource_limits(limits: &ResourceLimitsRequest) -> Result<(), String> {
    if limits.memory_bytes > 0 && limits.memory_bytes < MIN_MEMORY_BYTES {
        return Err(format!(
            "limits.memory_bytes must be at least {MIN_MEMORY_BYTES} when set"
        ));
    }
    if limits.cpu_period_us > 0
        && !(MIN_CPU_PERIOD_US..=MAX_CPU_PERIOD_US).contains(&limits.cpu_period_us)
    {
        return Err(format!(
            "limits.cpu_period_us must be in [{MIN_CPU_PERIOD_US}, {MAX_CPU_PERIOD_US}]"
        ));
    }
    if limits.cpu_quota_us > 0
        && limits.cpu_period_us > 0
        && limits.cpu_quota_us > limits.cpu_period_us * MAX_CPU_CORES
    {
        return Err(format!(
            "limits.cpu_quota_us must not exceed {MAX_CPU_CORES} \u{d7} cpu_period_us"
        ));
    }
    Ok(())
}

/// `""` (a node) is always valid; any other name must be well-formed and
/// registered (#61).
pub(crate) fn validate_backend(
    name: &str,
    registry: &helion_scheduler::backend::BackendRegistry,
) -> Result<(), String> {
    if name.is_empty() {
        return Ok(());
    }
    helion_scheduler::backend::validate_backend_name(name)?;
    if !registry.contains(name) {
        return Err(format!(
            "unknown backend {name:?}; configured backends: {:?}",
            registry.names()
        ));
    }
    Ok(())
}

/// A job that names a backend (#61) cannot carry the fields that only the
/// node runtime honours: it returns the first one set, in the order
/// `secret_keys`, `inputs`, `outputs`, `service`, `limits`, `node_selector`,
/// `timeout_seconds`. `""` (a node) is always valid.
#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_backend_job_fields(
    backend: &str,
    secret_keys: &[String],
    has_inputs: bool,
    has_outputs: bool,
    has_service: bool,
    has_limits: bool,
    has_node_selector: bool,
    timeout_seconds: u32,
) -> Result<(), String> {
    if backend.is_empty() {
        return Ok(());
    }
    let field = if !secret_keys.is_empty() {
        "secret_keys"
    } else if has_inputs {
        "inputs"
    } else if has_outputs {
        "outputs"
    } else if has_service {
        "service"
    } else if has_limits {
        "limits"
    } else if has_node_selector {
        "node_selector"
    } else if timeout_seconds > 0 {
        "timeout_seconds"
    } else {
        return Ok(());
    };
    Err(format!(
        "{field} is not supported for a job that names a backend"
    ))
}

/// True only when `name` is a registered backend that stages job inputs and
/// outputs through a shared directory (`stage_dirs()` is `Some`). A backend
/// that does not stage keeps the refusal of `inputs` and `outputs`.
pub(crate) fn backend_stages(
    name: &str,
    registry: &helion_scheduler::backend::BackendRegistry,
) -> bool {
    !name.is_empty() && registry.get(name).is_some_and(|b| b.stage_dirs().is_some())
}

/// A job that names a backend and carries bindings runs in the stage
/// directory, so it cannot also choose a `working_dir`.
pub(crate) fn validate_backend_working_dir(
    backend: &str,
    has_bindings: bool,
    working_dir: &str,
) -> Result<(), String> {
    if !backend.is_empty() && has_bindings && !working_dir.is_empty() {
        return Err(
            "working_dir is not supported for a job that names a backend and carries inputs or outputs"
                .to_string(),
        );
    }
    Ok(())
}

/// Asks backend `name` to cancel the run `handle` (#61), on a blocking
/// thread and under a 60 s limit. The caller has already cancelled the job in
/// the store, so a failure here is reported, not fatal.
pub(crate) async fn cancel_on_backend(
    registry: &helion_scheduler::backend::BackendRegistry,
    name: &str,
    handle: &str,
) -> Result<(), String> {
    let Some(backend) = registry.get(name) else {
        return Err(format!("backend {name:?} is not registered"));
    };
    let handle = handle.to_string();
    let call = tokio::task::spawn_blocking(move || backend.cancel(&handle));
    match tokio::time::timeout(std::time::Duration::from_secs(60), call).await {
        Ok(Ok(result)) => result,
        Ok(Err(join_err)) => Err(format!("cancel task failed: {join_err}")),
        Err(_) => Err("cancel timed out after 60s".to_string()),
    }
}

fn validate_submit_request(req: &SubmitRequest) -> Result<(), String> {
    if req.command.contains(FORBIDDEN_COMMAND_CHARS) {
        return Err("command must not contain path separators or shell metacharacters".into());
    }
    if req.args.len() > MAX_ARGS_LEN {
        return Err(format!("args must not exceed {MAX_ARGS_LEN} entries"));
    }
    if req.env.len() > MAX_ENV_LEN {
        return Err(format!("env must not exceed {MAX_ENV_LEN} entries"));
    }
    for (k, v) in &req.env {
        if k.is_empty() {
            return Err("env keys must not be empty".into());
        }
        if k.contains('=') || k.contains('\0') {
            return Err("env keys must not contain '=' or NUL".into());
        }
        if v.contains('\0') {
            return Err("env values must not contain NUL".into());
        }
    }
    if req.timeout_seconds > MAX_TIMEOUT_SECONDS {
        return Err(format!(
            "timeout_seconds must not exceed {MAX_TIMEOUT_SECONDS}"
        ));
    }
    if req.working_dir.len() > MAX_WORKING_DIR_LEN {
        return Err(format!(
            "working_dir must not exceed {MAX_WORKING_DIR_LEN} bytes"
        ));
    }
    if req.working_dir.contains('\0') {
        return Err("working_dir must not contain NUL".into());
    }
    if let Some(limits) = &req.limits {
        validate_resource_limits(limits)?;
    }
    if let Some(r) = &req.resources {
        if r.gpus > MAX_GPUS {
            return Err(format!("resources.gpus must not exceed {MAX_GPUS}"));
        }
    }
    validate_artifact_bindings("inputs", &req.inputs, true)?;
    validate_artifact_bindings("outputs", &req.outputs, false)?;
    validate_node_selector(&req.node_selector)?;
    if let Some(s) = &req.service {
        validate_service_spec(s)?;
    }
    validate_secret_keys(&req.env, &req.secret_keys)?;
    Ok(())
}

// ── Conversions ──────────────────────────────────────────────────────────

pub(crate) fn convert_bindings(
    bindings: Vec<ArtifactBindingRequest>,
) -> Vec<ArtifactBindingRecord> {
    bindings
        .into_iter()
        .map(|b| ArtifactBindingRecord {
            name: b.name,
            uri: if b.uri.is_empty() { None } else { Some(b.uri) },
            from: if b.from.is_empty() {
                None
            } else {
                Some(b.from)
            },
            local_path: if b.local_path.is_empty() {
                None
            } else {
                Some(b.local_path)
            },
            sha256: None,
        })
        .collect()
}

fn parse_backoff(s: &str) -> Result<Backoff, String> {
    match s.to_lowercase().as_str() {
        "none" => Ok(Backoff::None),
        "linear" => Ok(Backoff::Linear),
        "" | "exponential" => Ok(Backoff::Exponential),
        _ => Err("retry_policy.backoff must be none, linear, or exponential".into()),
    }
}

/// Mirrors `redactSecretEnv`: returns a copy with every `secret_keys`
/// member's value replaced by [`REDACTION_PLACEHOLDER`].
pub(crate) fn redact_secret_env(
    env: &HashMap<String, String>,
    secret_keys: &[String],
) -> HashMap<String, String> {
    if secret_keys.is_empty() {
        return env.clone();
    }
    let set: std::collections::HashSet<&str> = secret_keys.iter().map(String::as_str).collect();
    env.iter()
        .map(|(k, v)| {
            if set.contains(k.as_str()) {
                (k.clone(), REDACTION_PLACEHOLDER.to_string())
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

/// Mirrors `auditSafeSecretKeys`: the declared secret-key names, sorted
/// and de-duplicated, so the audit detail is stable across submits that
/// list the same keys in a different order. Names only, never values.
fn audit_safe_secret_keys(keys: &[String]) -> Vec<String> {
    keys.iter()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<&str>>()
        .into_iter()
        .map(str::to_string)
        .collect()
}

/// Mirrors `stampOperatorCN`: adds `operator_cn` to an audit event's
/// details when the request arrived with a verified client cert, so a
/// reviewer can tie the action to the operator's certificate as well as
/// the bearer token. Returns `details` unchanged when there is no CN.
fn stamp_operator_cn(
    mut details: serde_json::Value,
    operator_cn: Option<&str>,
) -> serde_json::Value {
    if let Some(cn) = operator_cn.filter(|cn| !cn.is_empty()) {
        details["operator_cn"] = serde_json::Value::String(cn.to_string());
    }
    details
}

/// Mirrors `checkSecretSetPolicy`: every `secret_keys` entry must be
/// permitted for the calling principal's groups by
/// [`helion_secretstore::policy::check`] (issue #48's key-level ACL, #144).
/// Stops at the first denied/erroring key, same fail-closed short-circuit
/// as the Go original. `secret_policy: None` (no rules configured) allows
/// everything, matching `check`'s own `store: None` semantics.
///
/// Takes primitives rather than `&JobApiState` so `workflow_handlers.rs`'s
/// per-child-job loop (#167) can reuse it against `WorkflowApiState`'s own
/// `secret_policy`/`audit` fields without needing a `JobApiState` to hang
/// off of.
#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
pub(crate) async fn check_secret_set_policy(
    secret_policy: Option<&PolicyStore>,
    audit: Option<&AuditLogger>,
    principal: &helion_authz::Principal,
    secret_keys: &[String],
) -> Result<(), axum::response::Response> {
    let Some(policy) = secret_policy else {
        return Ok(());
    };
    if secret_keys.is_empty() {
        return Ok(());
    }
    for key in secret_keys {
        let allowed = match check_policy(Some(policy), PolicyAction::Set, key, principal.groups()) {
            Ok(a) => a,
            Err(err) => {
                tracing::error!(error = %err, key = %key, "secret policy check failed");
                return Err(error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "secret policy check failed",
                ));
            }
        };
        if !allowed {
            if let Some(audit) = audit {
                let details = serde_json::json!({
                    "action": "set",
                    "key": key,
                    "reason": "principal not in a group permitted by a matching secret-policy rule",
                });
                if let Err(err) = audit.log(
                    EventType::SecretPolicyDeny,
                    &principal.id(),
                    details,
                    Some(principal),
                ) {
                    tracing::warn!(error = %err, "audit log secret_policy.deny failed");
                }
            }
            return Err(error_response(
                StatusCode::FORBIDDEN,
                format!("not permitted to set \"{key}\" as secret: a secret-policy rule restricts it to a different group"),
            ));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct RevealSecretRequest {
    #[serde(default)]
    key: String,
    #[serde(default)]
    reason: String,
}

#[derive(Serialize)]
struct RevealSecretResponse {
    job_id: String,
    key: String,
    value: String,
    revealed_at: String,
    revealed_by: String,
    audit_notice: String,
}

/// Mirrors `validateRevealSecretRequest`: the reason field is mandatory so
/// the audit record always carries a human-readable justification.
fn validate_reveal_secret_request(req: &RevealSecretRequest) -> Option<String> {
    if req.key.is_empty() {
        return Some("key is required".to_string());
    }
    if req.key.contains(['=', '\0']) {
        return Some("key must not contain '=' or NUL".to_string());
    }
    if req.key.len() > MAX_REVEAL_SECRET_KEY_LEN {
        return Some(format!(
            "key must not exceed {MAX_REVEAL_SECRET_KEY_LEN} bytes"
        ));
    }
    if req.reason.trim().is_empty() {
        return Some(
            "reason is required — include a short human-readable justification; it is audited"
                .to_string(),
        );
    }
    if req.reason.len() > MAX_REVEAL_SECRET_REASON_LEN {
        return Some(format!(
            "reason must not exceed {MAX_REVEAL_SECRET_REASON_LEN} bytes"
        ));
    }
    if req.reason.contains('\0') {
        return Some("reason must not contain NUL".to_string());
    }
    None
}

/// Mirrors `auditRevealReject`: records a failed reveal-secret attempt so
/// an attacker probing for which keys are flagged secret on which jobs
/// shows up in the audit stream.
fn audit_reveal_reject(
    state: &JobApiState,
    actor: &str,
    principal: Option<&helion_authz::Principal>,
    job_id: &str,
    key: &str,
    reason: &str,
) {
    let Some(audit) = &state.audit else {
        return;
    };
    let mut details = serde_json::json!({ "reason": reason });
    if !job_id.is_empty() {
        details["job_id"] = serde_json::Value::String(job_id.to_string());
    }
    if !key.is_empty() {
        details["key"] = serde_json::Value::String(key.to_string());
    }
    if let Err(err) = audit.log(EventType::SecretRevealReject, actor, details, principal) {
        tracing::warn!(error = %err, "audit log secret.reveal_reject failed");
    }
}

/// Mirrors `handleRevealSecret`'s issue-#48 key-level-ACL check: a matching
/// secret-policy rule narrows who among admins may reveal this specific
/// key. Distinct from `check_secret_set_policy` — checks `PolicyAction::
/// Reveal` for a single key and emits `SecretPolicyDeny` with the job ID in
/// its audit details, mirroring Go's `auditSecretPolicyDeny` "reveal" call
/// sites.
#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
async fn check_secret_reveal_policy(
    state: &JobApiState,
    principal: &helion_authz::Principal,
    job_id: &str,
    key: &str,
) -> Result<(), axum::response::Response> {
    let allowed = match check_policy(
        state.secret_policy.as_deref(),
        PolicyAction::Reveal,
        key,
        principal.groups(),
    ) {
        Ok(a) => a,
        Err(err) => {
            tracing::error!(error = %err, key = %key, "secret policy check failed");
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "secret policy check failed",
            ));
        }
    };
    if !allowed {
        if let Some(audit) = &state.audit {
            let details = serde_json::json!({
                "action": "reveal",
                "key": key,
                "job_id": job_id,
                "reason": "principal not in a group permitted by a matching secret-policy rule",
            });
            if let Err(err) = audit.log(
                EventType::SecretPolicyDeny,
                &principal.id(),
                details,
                Some(principal),
            ) {
                tracing::warn!(error = %err, "audit log secret_policy.deny failed");
            }
        }
        return Err(error_response(
            StatusCode::FORBIDDEN,
            "not permitted to reveal this key: a secret-policy rule restricts it to a different group",
        ));
    }
    Ok(())
}

/// Ports `handlers_admin.go::handleRevealSecret` (`POST
/// /admin/jobs/{id}/reveal-secret`, feature 26). Admin-only (enforced by
/// the caller's role via `authz_check`); every success AND every reject is
/// audited; per-subject rate-limited; the body requires a non-empty
/// `reason` field that goes into the audit record.
///
/// Safety properties mirror the Go original: the key must be on the job's
/// declared `secret_keys` (otherwise this becomes a generic env reader,
/// bypassing feature-24 redaction on `GET /jobs/{id}`), and the audit
/// event is written BEFORE the plaintext appears in the response — a
/// downed audit sink fails the reveal closed rather than leaking the
/// value with no record.
async fn reveal_secret(
    State(state): State<JobApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(id): Path<String>,
    Json(req): Json<RevealSecretRequest>,
) -> axum::response::Response {
    if let Err(resp) = authz_check(&principal, Action::Admin, &Resource::system()) {
        return resp;
    }

    let actor = principal.id();

    // Rate limit per subject. Rejections here are NOT audited individually
    // — 429 floods would fill the audit log with noise, same as Go.
    if !state.reveal_secret_limiter.allow(&actor) {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "reveal-secret rate limit exceeded",
        );
    }

    if id.is_empty() {
        audit_reveal_reject(
            &state,
            &actor,
            Some(&principal),
            "",
            "",
            "missing job id in path",
        );
        return error_response(StatusCode::BAD_REQUEST, "job id required");
    }

    if let Some(msg) = validate_reveal_secret_request(&req) {
        audit_reveal_reject(&state, &actor, Some(&principal), &id, &req.key, &msg);
        return error_response(StatusCode::BAD_REQUEST, msg);
    }

    let job = match state.jobs.get(&id) {
        Ok(job) => job,
        Err(_) => {
            audit_reveal_reject(
                &state,
                &actor,
                Some(&principal),
                &id,
                &req.key,
                "job not found",
            );
            return error_response(StatusCode::NOT_FOUND, "job not found");
        }
    };
    let spec = job.spec.clone().unwrap_or_default();

    // The key must be on this job's declared secret_keys list — otherwise
    // the endpoint becomes a generic env reader, bypassing feature-24
    // redaction. A legit operator who needs a non-secret value already
    // has GET /jobs/{id}.
    if !spec.secret_keys.iter().any(|k| k == &req.key) {
        audit_reveal_reject(
            &state,
            &actor,
            Some(&principal),
            &id,
            &req.key,
            "key not declared secret on this job",
        );
        return error_response(StatusCode::NOT_FOUND, "no such secret key on this job");
    }

    if let Err(resp) = check_secret_reveal_policy(&state, &principal, &id, &req.key).await {
        audit_reveal_reject(
            &state,
            &actor,
            Some(&principal),
            &id,
            &req.key,
            "denied by secret-policy rule",
        );
        return resp;
    }

    let Some(value) = spec.env.get(&req.key) else {
        // secret_keys named a key that isn't in env — the submit
        // validator rejects this case, so reaching here means a stored
        // record was mutated by something other than submit. Fail closed.
        audit_reveal_reject(
            &state,
            &actor,
            Some(&principal),
            &id,
            &req.key,
            "declared secret but missing from env map",
        );
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "secret declared but not present",
        );
    };

    let now = time::OffsetDateTime::now_utc();
    let revealed_at = now
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| now.unix_timestamp().to_string());

    // Audit FIRST, then respond. If the audit sink is down, fail the
    // reveal closed so no plaintext leaves the coordinator without a
    // durable record of who asked and why.
    if let Some(audit) = &state.audit {
        let details = serde_json::json!({
            "job_id": id,
            "key": req.key,
            "reason": req.reason.trim(),
            "revealed_at": revealed_at,
        });
        if let Err(err) = audit.log(EventType::SecretRevealed, &actor, details, Some(&principal)) {
            tracing::error!(error = %err, "audit log secret.revealed failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "audit log unavailable; reveal refused",
            );
        }
    }

    Json(RevealSecretResponse {
        job_id: id,
        key: req.key.clone(),
        value: value.clone(),
        revealed_at: revealed_at.clone(),
        revealed_by: actor,
        audit_notice: format!(
            "This reveal was recorded in the audit log (event type: secret_revealed). Reason recorded: {}",
            req.reason.trim()
        ),
    })
    .into_response()
}

fn job_status_str(s: JobStatus) -> &'static str {
    use JobStatus::*;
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

fn job_to_response(job: &JobRecord) -> JobResponse {
    let spec = job.spec.clone().unwrap_or_default();
    JobResponse {
        id: job.id.clone(),
        command: spec.command,
        args: spec.args,
        env: redact_secret_env(&spec.env, &spec.secret_keys),
        secret_keys: spec.secret_keys,
        status: job_status_str(job.status()).to_string(),
        priority: job.priority,
        attempt: job.attempt,
        node_id: job.node_id.clone(),
        created_at: created_at_rfc3339(job.created_at_nanos),
        dispatched_at: job
            .dispatched_at_nanos
            .filter(|n| *n != 0)
            .map(rfc3339_from_nanos),
        finished_at: job
            .finished_at_nanos
            .filter(|n| *n != 0)
            .map(rfc3339_from_nanos),
        exit_code: job.exit_code,
        error: job.error.clone(),
        peak_memory_bytes: job.peak_memory_bytes,
        cpu_time_us: job.cpu_time_us,
        inputs: spec.inputs.into_iter().map(binding_to_response).collect(),
        outputs: spec.outputs.into_iter().map(binding_to_response).collect(),
        node_selector: spec.node_selector,
        service: spec.service.map(service_to_response),
        resources: spec.resources.map(resource_to_response),
        owner_principal: job.owner_principal.clone(),
        workflow_id: job.workflow_id(),
        timeout_seconds: spec.timeout_seconds,
        working_dir: spec.working_dir,
        limits: spec.limits.map(limits_to_response),
        backend: spec.backend,
    }
}

fn limits_to_response(l: ResourceLimitsRecord) -> ResourceLimitsResponse {
    ResourceLimitsResponse {
        memory_bytes: l.memory_bytes,
        cpu_quota_us: l.cpu_quota_us,
        cpu_period_us: l.cpu_period_us,
    }
}

pub(crate) fn binding_to_response(b: ArtifactBindingRecord) -> ArtifactBindingResponse {
    ArtifactBindingResponse {
        name: b.name,
        uri: b.uri,
        local_path: b.local_path,
    }
}

pub(crate) fn service_to_response(s: ServiceSpecRecord) -> ServiceSpecResponse {
    ServiceSpecResponse {
        port: s.port,
        health_path: s.health_path,
        health_initial_ms: s.health_initial_ms,
    }
}

fn resource_to_response(r: ResourceRequestRecord) -> ResourceResponse {
    ResourceResponse {
        cpu_millicores: r.cpu_millicores,
        memory_bytes: r.memory_bytes,
        slots: r.slots,
        gpus: r.gpus,
    }
}

fn job_store_error_response(err: JobStoreError) -> axum::response::Response {
    match err {
        JobStoreError::NotFound(_) => error_response(StatusCode::NOT_FOUND, "job not found"),
        JobStoreError::AlreadyExists(_) => {
            error_response(StatusCode::CONFLICT, "job with this id already exists")
        }
        JobStoreError::IdUsedByWorkflow(_) => {
            error_response(StatusCode::CONFLICT, "id is already used by a workflow")
        }
        JobStoreError::AlreadyTerminal(..) => error_response(StatusCode::CONFLICT, err.to_string()),
        JobStoreError::ServiceRunning(_) => error_response(StatusCode::CONFLICT, err.to_string()),
        JobStoreError::NotMutable => error_response(StatusCode::CONFLICT, err.to_string()),
        JobStoreError::InvalidTransition { .. } => {
            tracing::error!(error = %err, "unexpected job transition error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
        JobStoreError::Persistence(_) => {
            tracing::error!(error = %err, "job persistence error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
        JobStoreError::SecretEnv(_) => {
            tracing::error!(error = %err, "job secret env encrypt/decrypt error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

// ── Handlers ─────────────────────────────────────────────────────────────

async fn submit_job(
    State(state): State<JobApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    crate::mtls::MaybeVerifiedPeerCert(peer_cert): crate::mtls::MaybeVerifiedPeerCert,
    headers: axum::http::HeaderMap,
    Query(q): Query<SubmitQuery>,
    Json(req): Json<SubmitRequest>,
) -> axum::response::Response {
    let operator_cn = peer_cert.as_ref().map(|c| c.cn.as_str());
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // Feature 24 — parsed before any other validation so an obvious typo
    // (?dry_run=maybe) rejects cheap.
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
    if req.command.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "command is required");
    }
    if let Err(msg) = validate_submit_request(&req) {
        record_submission(
            state.events.as_ref(),
            state.event_counters.as_ref(),
            &principal,
            operator_cn,
            user_agent,
            "job",
            &req.id,
            dry_run,
            false,
            &msg,
        );
        return error_response(StatusCode::BAD_REQUEST, msg);
    }
    let stages = backend_stages(&req.backend, &state.backends);
    if let Err(msg) = validate_backend(&req.backend, &state.backends)
        .and_then(|()| {
            validate_backend_job_fields(
                &req.backend,
                &req.secret_keys,
                !req.inputs.is_empty() && !stages,
                !req.outputs.is_empty() && !stages,
                req.service.is_some(),
                req.limits.is_some(),
                !req.node_selector.is_empty(),
                req.timeout_seconds,
            )
        })
        .and_then(|()| {
            validate_backend_working_dir(
                &req.backend,
                !req.inputs.is_empty() || !req.outputs.is_empty(),
                &req.working_dir,
            )
        })
    {
        record_submission(
            state.events.as_ref(),
            state.event_counters.as_ref(),
            &principal,
            operator_cn,
            user_agent,
            "job",
            &req.id,
            dry_run,
            false,
            &msg,
        );
        return error_response(StatusCode::BAD_REQUEST, msg);
    }
    if let Err(resp) = check_secret_set_policy(
        state.secret_policy.as_deref(),
        state.audit.as_deref(),
        &principal,
        &req.secret_keys,
    )
    .await
    {
        return resp;
    }

    let max_priority = if principal.is_admin() {
        100
    } else {
        MAX_NON_ADMIN_PRIORITY
    };
    let priority = match req.priority {
        Some(p) if p > max_priority => {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!("priority must be between 0 and {max_priority}"),
            )
        }
        Some(p) => p,
        None => 50,
    };

    let retry_policy = match &req.retry_policy {
        Some(rp) => {
            if rp.max_attempts > 100 {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "retry_policy.max_attempts must not exceed 100",
                );
            }
            let backoff = match parse_backoff(&rp.backoff) {
                Ok(b) => b,
                Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
            };
            if rp.max_attempts > 1 {
                Some(RetryPolicy {
                    max_attempts: rp.max_attempts,
                    backoff,
                    initial_delay_ms: rp.initial_delay_ms,
                    max_delay_ms: rp.max_delay_ms,
                    jitter: rp.jitter.unwrap_or(true),
                })
            } else {
                None
            }
        }
        None => None,
    };

    let spec = JobSpec {
        command: req.command,
        args: req.args,
        env: req.env,
        secret_keys: req.secret_keys,
        service: req.service.map(|s| ServiceSpecRecord {
            port: s.port,
            health_path: s.health_path,
            health_initial_ms: s.health_initial_ms,
        }),
        inputs: convert_bindings(req.inputs),
        outputs: convert_bindings(req.outputs),
        resolved_outputs: Vec::new(),
        resources: req.resources.map(|r| ResourceRequestRecord {
            cpu_millicores: r.cpu_millicores,
            memory_bytes: r.memory_bytes,
            slots: r.slots,
            gpus: r.gpus,
        }),
        node_selector: req.node_selector,
        workflow_id: None,
        timeout_seconds: req.timeout_seconds,
        working_dir: req.working_dir,
        limits: req.limits.map(|l| ResourceLimitsRecord {
            memory_bytes: l.memory_bytes,
            cpu_quota_us: l.cpu_quota_us,
            cpu_period_us: l.cpu_period_us,
        }),
        encrypted_env: std::collections::HashMap::new(),
        backend: req.backend,
    };

    let record = JobRecord::from_data(
        helion_scheduler::job::JobData::new(req.id.clone()),
        JobStatus::Pending,
        1,
        priority,
        retry_policy,
    )
    .with_spec(spec)
    .with_owner(principal.id());

    if let Err(resp) = authz_check(&principal, Action::Write, &job_resource(&record)) {
        return resp;
    }

    // Feature 25 — dynamic-loader env-var denylist. Must run after the
    // authz check (mirrors the Go handler's ordering) and before the
    // dry-run branch so a dry-run of a denylisted submit still 400s —
    // dry-run is not a validation-skip probe.
    let spec_ref = record.spec.as_ref().expect("spec set above via with_spec");
    let env_check = crate::env_denylist::denylist_check(
        &spec_ref.env,
        &spec_ref.node_selector,
        &state.env_denylist_exceptions,
    );
    let actor = principal.id();
    if let Some(err) = env_check.err {
        if let Some(audit) = &state.audit {
            let details = serde_json::json!({
                "job_id": record.id,
                "blocked_key": env_check.blocked_key,
                "dry_run": dry_run,
            });
            if let Err(e) = audit.log(
                EventType::EnvDenylistReject,
                &actor,
                details,
                Some(&principal),
            ) {
                tracing::warn!(error = %e, "audit log env_denylist_reject failed");
            }
        }
        return error_response(StatusCode::BAD_REQUEST, err);
    }
    for k in &env_check.overridden_keys {
        if let Some(audit) = &state.audit {
            let details = serde_json::json!({
                "job_id": record.id,
                "env_key": k,
                "dry_run": dry_run,
            });
            if let Err(e) = audit.log(
                EventType::EnvDenylistOverride,
                &actor,
                details,
                Some(&principal),
            ) {
                tracing::warn!(error = %e, "audit log env_denylist_override failed");
            }
        }
    }

    // Feature 24 — every validator above has already run; at this point
    // the request would be accepted on the real path. Skip persistence
    // and respond with the would-be record so the caller can diff
    // against the real response without any state change.
    if dry_run {
        if let Some(audit) = &state.audit {
            let mut details = serde_json::json!({
                "job_id": record.id,
                "command": spec_ref.command,
            });
            if !record.owner_principal.is_empty() {
                details["resource_owner"] =
                    serde_json::Value::String(record.owner_principal.clone());
            }
            let details = stamp_operator_cn(details, operator_cn);
            if let Err(e) = audit.log(EventType::JobDryRun, &actor, details, Some(&principal)) {
                tracing::warn!(error = %e, "audit log job_dry_run failed");
            }
        }
        record_submission(
            state.events.as_ref(),
            state.event_counters.as_ref(),
            &principal,
            operator_cn,
            user_agent,
            "job",
            &record.id,
            true,
            true,
            "",
        );
        let mut body =
            serde_json::to_value(job_to_response(&record)).expect("JobResponse serializes");
        body["dry_run"] = serde_json::Value::Bool(true);
        return (StatusCode::OK, Json(body)).into_response();
    }

    if let Err(err) = state.jobs.submit_record(record) {
        return job_store_error_response(err);
    }

    let job = state.jobs.get(&req.id).expect("just submitted");
    if let Some(audit) = &state.audit {
        let command = job.spec.as_ref().map(|s| s.command.as_str()).unwrap_or("");
        let mut details = serde_json::json!({
            "job_id": job.id,
            "command": command,
        });
        let secret_keys = job
            .spec
            .as_ref()
            .map(|s| audit_safe_secret_keys(&s.secret_keys))
            .unwrap_or_default();
        if !secret_keys.is_empty() {
            details["secret_keys"] = serde_json::json!(secret_keys);
        }
        if !job.owner_principal.is_empty() {
            details["resource_owner"] = serde_json::Value::String(job.owner_principal.clone());
        }
        let details = stamp_operator_cn(details, operator_cn);
        if let Err(e) = audit.log(EventType::JobSubmit, &actor, details, Some(&principal)) {
            tracing::warn!(error = %e, "audit log job_submit failed");
        }
    }
    record_submission(
        state.events.as_ref(),
        state.event_counters.as_ref(),
        &principal,
        operator_cn,
        user_agent,
        "job",
        &job.id,
        false,
        true,
        "",
    );
    (StatusCode::CREATED, Json(job_to_response(&job))).into_response()
}

async fn get_job(
    State(state): State<JobApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(id): Path<String>,
) -> axum::response::Response {
    let job = match state.jobs.get(&id) {
        Ok(job) => job,
        Err(err) => return job_store_error_response(err),
    };
    if let Err(resp) = authz_check(&principal, Action::Read, &job_resource(&job)) {
        return resp;
    }
    Json(job_to_response(&job)).into_response()
}

async fn cancel_job(
    State(state): State<JobApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(id): Path<String>,
) -> axum::response::Response {
    let job = match state.jobs.get(&id) {
        Ok(job) => job,
        Err(err) => return job_store_error_response(err),
    };
    if let Err(resp) = authz_check(&principal, Action::Cancel, &job_resource(&job)) {
        return resp;
    }

    // A ready node service is terminal in the store, so `cancel_job` would
    // answer 409 while its process runs on. Its status stays `serve_ready`.
    if job.status() == JobStatus::ServeReady && crate::NodeCanceller::holds(&job) {
        if let Some(nodes) = &state.nodes {
            let mut body = serde_json::json!({
                "id": id,
                "status": "serve_ready",
                "message": "stop requested from the node",
            });
            if let Some(e) = nodes.clone().cancel(job, "cancelled via API".into()).await {
                body["node_cancel_error"] = e.into();
            }
            return Json(body).into_response();
        }
    }

    match state.jobs.cancel_job(&id, "cancelled via API") {
        Ok(rec) => {
            // Before the backend and node calls, which can be slow. A result that
            // landed first leaves another status: its reporter tells the workflow,
            // after deciding on a retry.
            if matches!(rec.status(), JobStatus::Lost | JobStatus::Cancelled) {
                if let Some(workflows) = &state.workflows {
                    workflows.on_job_completed(&id, rec.status(), &state.jobs);
                }
            }
            let mut body = serde_json::json!({
                "id": id,
                "status": "cancelled",
                "message": "job cancelled successfully",
            });
            // The store is cancelled first so an unreachable backend cannot
            // make the job uncancellable; a backend failure is reported.
            let backend = rec.spec.as_ref().map(|s| s.backend.as_str()).unwrap_or("");
            if !backend.is_empty() && !rec.backend_handle.is_empty() {
                if let Err(e) =
                    cancel_on_backend(&state.backends, backend, &rec.backend_handle).await
                {
                    tracing::error!(job_id = %id, handle = %rec.backend_handle, %e, "backend cancel failed; the run may still be live");
                    body["backend_cancel_error"] = serde_json::Value::String(e);
                }
            }
            // Likewise for a node: its failure is reported, not fatal.
            if let Some(nodes) = &state.nodes {
                if let Some(e) = nodes
                    .clone()
                    .cancel(rec.clone(), "cancelled via API".into())
                    .await
                {
                    body["node_cancel_error"] = e.into();
                }
            }
            Json(body).into_response()
        }
        Err(err) => job_store_error_response(err),
    }
}

#[derive(Deserialize)]
struct PatchJobRequest {
    priority: Option<u32>,
}

async fn patch_job(
    State(state): State<JobApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(id): Path<String>,
    Json(req): Json<PatchJobRequest>,
) -> axum::response::Response {
    let job = match state.jobs.get(&id) {
        Ok(job) => job,
        Err(err) => return job_store_error_response(err),
    };
    // Mirrors the Go original: priority edits are gated by `ActionCancel`,
    // not a distinct edit action.
    if let Err(resp) = authz_check(&principal, Action::Cancel, &job_resource(&job)) {
        return resp;
    }

    let Some(priority) = req.priority else {
        return error_response(StatusCode::BAD_REQUEST, "priority is required");
    };
    if priority > 100 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "priority must be between 0 and 100",
        );
    }

    match state.jobs.update_priority(&id, priority) {
        Ok(()) => Json(serde_json::json!({
            "id": id,
            "priority": priority,
            "message": "priority updated successfully",
        }))
        .into_response(),
        Err(err) => job_store_error_response(err),
    }
}

#[derive(Deserialize, Default)]
struct ListQuery {
    page: Option<usize>,
    size: Option<usize>,
    status: Option<String>,
}

fn parse_status_filter(s: &str) -> Result<Option<JobStatus>, String> {
    if s.is_empty() {
        return Ok(None);
    }
    use JobStatus::*;
    let status = match s.to_uppercase().as_str() {
        "UNKNOWN" => Unknown,
        "PENDING" => Pending,
        "DISPATCHING" => Dispatching,
        "RUNNING" => Running,
        "COMPLETED" => Completed,
        "FAILED" => Failed,
        "TIMEOUT" => Timeout,
        "LOST" => Lost,
        "RETRYING" => Retrying,
        "SCHEDULED" => Scheduled,
        "CANCELLED" => Cancelled,
        "SKIPPED" => Skipped,
        _ => return Err("invalid status filter".into()),
    };
    Ok(Some(status))
}

async fn list_jobs(
    State(state): State<JobApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(q): Query<ListQuery>,
) -> axum::response::Response {
    const MAX_PAGE: usize = 10_000;

    let page = match q.page {
        Some(0) => {
            return error_response(StatusCode::BAD_REQUEST, "page must be a positive integer")
        }
        Some(p) if p > MAX_PAGE => {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!("page must not exceed {MAX_PAGE}"),
            )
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
    let status_filter = match q.status.as_deref().map(parse_status_filter) {
        Some(Ok(s)) => s,
        Some(Err(msg)) => return error_response(StatusCode::BAD_REQUEST, msg),
        None => None,
    };

    let mut all = state.jobs.list();
    if let Some(status) = status_filter {
        all.retain(|j| j.status() == status);
    }
    // The store lists in hash-map order: sort before paging so a new job is on page 1, and
    // break ties by id so that pages neither overlap nor skip rows.
    all.sort_by(|a, b| {
        b.created_at_nanos
            .cmp(&a.created_at_nanos)
            .then_with(|| a.id.cmp(&b.id))
    });

    // Per-row filter, not `authz_check` — a denial here is expected
    // behaviour, not a security event worth logging, mirroring
    // `handleListJobs`'s comment that per-row denials do NOT audit.
    let permitted: Vec<&JobRecord> = all
        .iter()
        .filter(|j| helion_authz::allow(&principal, Action::Read, &job_resource(j)).is_ok())
        .collect();

    let total = permitted.len();
    let start = ((page - 1) * size).min(total);
    let end = (start + size).min(total);

    let jobs: Vec<JobResponse> = permitted[start..end]
        .iter()
        .map(|j| job_to_response(j))
        .collect();

    Json(JobListResponse {
        jobs,
        total,
        page,
        size,
    })
    .into_response()
}

/// Ids that submit must refuse, shared with the workflow handler tests.
#[cfg(test)]
pub(crate) fn unsafe_ids() -> Vec<String> {
    let mut ids: Vec<String> = [
        "../x", "a/b", "a\\b", ".", "..", "a\0b", "a\nb", "a\u{7f}b", "a\u{85}b",
    ]
    .map(String::from)
    .to_vec();
    ids.push("x".repeat(129));
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header;
    use std::net::SocketAddr;
    use tempfile::tempdir;

    fn open_state() -> (
        tempfile::TempDir,
        JobApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let jobs = Arc::new(JobStore::open(dir.path().join("jobs")).unwrap());
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = JobApiState {
            jobs,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: None,
            env_denylist_exceptions: Vec::new(),
            secret_policy: None,
            reveal_secret_limiter: Arc::new(RateLimiter::new(1.0, 3.0)),
            events: None,
            event_counters: None,
            backends: Arc::new(Default::default()),
            nodes: None,
            workflows: None,
        };
        (dir, state, tokens)
    }

    async fn spawn(state: JobApiState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        addr
    }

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

    fn submit_body(id: &str) -> serde_json::Value {
        serde_json::json!({ "id": id, "command": "echo" })
    }

    #[test]
    fn parse_dry_run_reads_each_spelling() {
        let parse = |v: Option<&str>| {
            parse_dry_run(&SubmitQuery {
                dry_run: v.map(String::from),
            })
        };
        for v in ["1", "true", "yes", "TRUE", "Yes"] {
            assert_eq!(parse(Some(v)), Ok(true), "{v:?}");
        }
        for v in ["0", "false", "no", "No", ""] {
            assert_eq!(parse(Some(v)), Ok(false), "{v:?}");
        }
        assert_eq!(parse(None), Ok(false), "absent");
        for v in ["maybe", "2"] {
            assert!(parse(Some(v)).is_err(), "{v:?}");
        }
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
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["id"], "job-1");
        assert_eq!(body["command"], "echo");
        assert_eq!(body["status"], "pending");

        let resp = client
            .get(format!("http://{addr}/jobs/job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["id"], "job-1");
    }

    #[tokio::test]
    async fn submit_without_bearer_token_is_401() {
        let (_dir, state, _tokens) = open_state();
        let addr = spawn(state).await;
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn submit_rejects_empty_command() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({ "id": "job-1", "command": "" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_rejects_forbidden_command_chars() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({ "id": "job-1", "command": "/bin/sh" }))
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
        client
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();
        let resp = client
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
    }

    #[tokio::test]
    async fn submit_caps_non_admin_priority() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({ "id": "job-1", "command": "echo", "priority": 90 }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_rejects_secret_key_not_in_env() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(
                &serde_json::json!({ "id": "job-1", "command": "echo", "secret_keys": ["TOKEN"] }),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_denied_by_secret_set_policy_is_403() {
        let (dir, mut state, tokens) = open_state();
        let policies = Arc::new(PolicyStore::open(dir.path().join("secretpolicy")).unwrap());
        policies
            .create(PolicyAction::Set, "TOKEN", "sre", "user:admin")
            .unwrap();
        state.secret_policy = Some(policies);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1",
                "command": "echo",
                "env": { "TOKEN": "secret-value" },
                "secret_keys": ["TOKEN"],
            }))
            .send()
            .await
            .unwrap();
        // The calling principal has no group membership wired (`AuthState::groups`
        // is `None` in `open_state`), so it never satisfies the "sre"-only rule.
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn submit_allowed_when_no_secret_policy_rule_matches_key() {
        let (dir, mut state, tokens) = open_state();
        let policies = Arc::new(PolicyStore::open(dir.path().join("secretpolicy")).unwrap());
        policies
            .create(PolicyAction::Set, "OTHER_KEY", "sre", "user:admin")
            .unwrap();
        state.secret_policy = Some(policies);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1",
                "command": "echo",
                "env": { "TOKEN": "secret-value" },
                "secret_keys": ["TOKEN"],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
    }

    #[tokio::test]
    async fn get_redacts_secret_env_values() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        client
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1", "command": "echo",
                "env": {"TOKEN": "secretvalue", "PLAIN": "ok"},
                "secret_keys": ["TOKEN"],
            }))
            .send()
            .await
            .unwrap();

        let resp = client
            .get(format!("http://{addr}/jobs/job-1"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["env"]["TOKEN"], "[REDACTED]");
        assert_eq!(body["env"]["PLAIN"], "ok");
    }

    #[tokio::test]
    async fn get_unknown_job_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .get(format!("http://{addr}/jobs/missing"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn cancel_transitions_to_cancelled() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        client
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();

        let resp = client
            .post(format!("http://{addr}/jobs/job-1/cancel"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let resp = client
            .get(format!("http://{addr}/jobs/job-1"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "cancelled");
    }

    /// Gives `state` a workflow store holding a running workflow "wf" with
    /// steps "a" -> "b".
    fn add_workflow(dir: &tempfile::TempDir, state: &mut JobApiState) -> Arc<WorkflowStore> {
        use helion_scheduler::workflow::{Workflow, WorkflowJob};
        let workflows = Arc::new(WorkflowStore::open(dir.path().join("wf")).unwrap());
        let steps = vec![
            WorkflowJob::new("a"),
            WorkflowJob::new("b").depends_on(["a"]),
        ];
        workflows
            .submit(Workflow::new("wf", "x", "alice", 50, steps))
            .unwrap();
        workflows.start("wf", &state.jobs).unwrap();
        state.workflows = Some(Arc::clone(&workflows));
        workflows
    }

    #[tokio::test]
    async fn cancelling_a_workflow_step_ends_the_workflow() {
        use helion_scheduler::workflow::WorkflowStatus;
        for dispatching in [false, true] {
            let (dir, mut state, tokens) = open_state();
            let workflows = add_workflow(&dir, &mut state);
            let jobs = Arc::clone(&state.jobs);
            if dispatching {
                jobs.transition("wf/a", JobStatus::Dispatching, Default::default())
                    .unwrap();
            }
            let token = tokens
                .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
                .unwrap();
            let addr = spawn(state).await;

            // The job id holds a slash, so it is percent-encoded in the path.
            let resp = auth_client(&token)
                .post(format!("http://{addr}/jobs/wf%2Fa/cancel"))
                .send()
                .await
                .unwrap();

            assert_eq!(resp.status(), 200, "dispatching={dispatching}");
            assert_eq!(
                jobs.get("wf/b").unwrap().status(),
                JobStatus::Skipped,
                "dispatching={dispatching}"
            );
            assert_eq!(
                workflows.get("wf").unwrap().status(),
                WorkflowStatus::Failed,
                "dispatching={dispatching}"
            );
        }
    }

    #[tokio::test]
    async fn cancelling_a_job_outside_a_workflow_leaves_workflows_alone() {
        use helion_scheduler::workflow::WorkflowStatus;
        let (dir, mut state, tokens) = open_state();
        let workflows = add_workflow(&dir, &mut state);
        let jobs = Arc::clone(&state.jobs);
        jobs.submit("solo").unwrap();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs/solo/cancel"))
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), 200);
        assert_eq!(jobs.get("solo").unwrap().status(), JobStatus::Cancelled);
        assert_eq!(jobs.get("wf/b").unwrap().status(), JobStatus::Pending);
        assert_eq!(
            workflows.get("wf").unwrap().status(),
            WorkflowStatus::Running
        );
    }

    #[tokio::test]
    async fn cancel_unknown_job_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs/missing/cancel"))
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
        client
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();
        client
            .post(format!("http://{addr}/jobs/job-1/cancel"))
            .send()
            .await
            .unwrap();
        let resp = client
            .post(format!("http://{addr}/jobs/job-1/cancel"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
    }

    #[tokio::test]
    async fn patch_updates_priority() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        client
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();

        let resp = client
            .patch(format!("http://{addr}/jobs/job-1"))
            .json(&serde_json::json!({"priority": 80}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let resp = client
            .get(format!("http://{addr}/jobs/job-1"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["priority"], 80);
    }

    #[tokio::test]
    async fn patch_requires_priority_field() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        client
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();

        let resp = client
            .patch(format!("http://{addr}/jobs/job-1"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn list_paginates_and_filters_by_status() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        for i in 0..3 {
            client
                .post(format!("http://{addr}/jobs"))
                .json(&submit_body(&format!("job-{i}")))
                .send()
                .await
                .unwrap();
        }
        client
            .post(format!("http://{addr}/jobs/job-0/cancel"))
            .send()
            .await
            .unwrap();

        let resp = client
            .get(format!("http://{addr}/jobs?status=pending"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 2);

        let resp = client
            .get(format!("http://{addr}/jobs?page=1&size=1"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 3);
        assert_eq!(body["jobs"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn submit_rejects_timeout_seconds_over_max() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({ "id": "job-1", "command": "echo", "timeout_seconds": 3601 }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_rejects_memory_bytes_below_floor() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1", "command": "echo",
                "limits": {"memory_bytes": 1024},
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_round_trips_timeout_working_dir_and_limits() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        client
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1", "command": "echo",
                "timeout_seconds": 30, "working_dir": "/work",
                "limits": {"memory_bytes": 536870912, "cpu_quota_us": 50000, "cpu_period_us": 100000},
            }))
            .send()
            .await
            .unwrap();

        let resp = client
            .get(format!("http://{addr}/jobs/job-1"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["timeout_seconds"], 30);
        assert_eq!(body["working_dir"], "/work");
        assert_eq!(body["limits"]["memory_bytes"], 536870912);
        assert_eq!(body["limits"]["cpu_quota_us"], 50000);
    }

    #[tokio::test]
    async fn submit_publishes_submission_recorded_on_accept_and_reject() {
        let (_dir, mut state, tokens) = open_state();
        let bus = helion_events::EventBus::new(16);
        state.events = Some(Arc::new(bus.clone()));
        state.event_counters = Some(Arc::new(helion_metrics::EventCounters::new().unwrap()));
        let mut sub = bus.subscribe([helion_events::topics::SUBMISSION_RECORDED]);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        // Accepted, real path.
        let resp = client
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let evt = sub
            .recv()
            .await
            .expect("submission.recorded published on accept");
        assert_eq!(evt.data["kind"], "job");
        assert_eq!(evt.data["resource_id"], "job-1");
        assert_eq!(evt.data["dry_run"], false);
        assert_eq!(evt.data["accepted"], true);
        assert_eq!(evt.data["reject_reason"], "");

        // Rejected — command has a forbidden shell metacharacter.
        let resp = client
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({ "id": "job-2", "command": "echo;rm" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        let evt = sub
            .recv()
            .await
            .expect("submission.recorded published on reject");
        assert_eq!(evt.data["kind"], "job");
        assert_eq!(evt.data["resource_id"], "job-2");
        assert_eq!(evt.data["accepted"], false);
        assert!(evt.data["reject_reason"]
            .as_str()
            .unwrap()
            .contains("command"));
    }

    #[tokio::test]
    async fn submit_dry_run_does_not_persist() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/jobs?dry_run=true"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["dry_run"], true);

        let resp = client
            .get(format!("http://{addr}/jobs/job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn submit_rejects_invalid_dry_run_value() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs?dry_run=maybe"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn list_rejects_invalid_status() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .get(format!("http://{addr}/jobs?status=bogus"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn list_only_returns_jobs_the_caller_can_read() {
        let (_dir, state, tokens) = open_state();
        let admin_token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let user_token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        auth_client(&admin_token)
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();

        // Job is owned by admin "alice"; bob is neither the owner nor a
        // sharee, so the list filters it out for him.
        let resp = auth_client(&user_token)
            .get(format!("http://{addr}/jobs"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 0);
    }

    #[tokio::test]
    async fn submit_stamps_owner_principal_from_caller() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("job-owned"))
            .send()
            .await
            .unwrap();

        let resp = auth_client(&token)
            .get(format!("http://{addr}/jobs/job-owned"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["owner_principal"], "user:alice");
    }

    // ── Feature 25: env-var dynamic-loader denylist (#108) ──────────────

    fn open_state_with_audit() -> (
        tempfile::TempDir,
        JobApiState,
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
    async fn submit_rejects_ld_preload_env_key() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1", "command": "echo", "env": { "LD_PRELOAD": "/tmp/evil.so" },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::EnvDenylistReject);
        assert_eq!(events[0].details["blocked_key"], "LD_PRELOAD");
    }

    #[tokio::test]
    async fn submit_allows_denylisted_key_via_node_selector_exception() {
        let (_dir, mut state, tokens, audit) = open_state_with_audit();
        state.env_denylist_exceptions =
            crate::env_denylist::parse_env_denylist_exceptions("role=gpu:LD_LIBRARY_PATH").unwrap();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1", "command": "echo",
                "env": { "LD_LIBRARY_PATH": "/opt/cuda/lib" },
                "node_selector": { "role": "gpu" },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let events = audit
            .query_events(helion_audit::Query {
                event_type: Some(EventType::EnvDenylistOverride),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].details["env_key"], "LD_LIBRARY_PATH");
        let submits = audit
            .query_events(helion_audit::Query {
                event_type: Some(EventType::JobSubmit),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(submits.len(), 1);
    }

    // ── job_submit / job_dry_run audit events ──────────────────────────

    #[tokio::test]
    async fn submit_writes_job_submit_audit_event() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1", "command": "echo",
                "env": { "API_KEY": "s3cret" },
                "secret_keys": ["API_KEY"],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let events = audit
            .query_events(helion_audit::Query {
                event_type: Some(EventType::JobSubmit),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        let details = &events[0].details;
        assert_eq!(details["job_id"], "job-1");
        assert_eq!(details["command"], "echo");
        assert_eq!(details["secret_keys"], serde_json::json!(["API_KEY"]));
        assert_eq!(details["resource_owner"], "user:alice");
        assert!(details.get("operator_cn").is_none());
        assert_eq!(events[0].actor, "user:alice");
        assert!(
            !details.to_string().contains("s3cret"),
            "env values must never reach the audit log"
        );
    }

    #[tokio::test]
    async fn submit_dry_run_writes_job_dry_run_not_job_submit() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs?dry_run=true"))
            .json(&submit_body("job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let dry = audit
            .query_events(helion_audit::Query {
                event_type: Some(EventType::JobDryRun),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(dry.len(), 1);
        assert_eq!(dry[0].details["job_id"], "job-1");
        let submits = audit
            .query_events(helion_audit::Query {
                event_type: Some(EventType::JobSubmit),
                ..Default::default()
            })
            .unwrap();
        assert!(submits.is_empty());
    }

    #[tokio::test]
    async fn rejected_submit_writes_no_job_submit() {
        let (_dir, state, tokens, audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({ "id": "job-1", "command": "" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn audit_safe_secret_keys_sorts_and_dedups() {
        assert!(audit_safe_secret_keys(&[]).is_empty());
        let keys = vec!["B".to_string(), "A".to_string(), "B".to_string()];
        assert_eq!(
            audit_safe_secret_keys(&keys),
            vec!["A".to_string(), "B".to_string()]
        );
    }

    #[test]
    fn stamp_operator_cn_only_when_present() {
        let base = serde_json::json!({ "job_id": "j" });
        assert!(stamp_operator_cn(base.clone(), None)
            .get("operator_cn")
            .is_none());
        assert!(stamp_operator_cn(base.clone(), Some(""))
            .get("operator_cn")
            .is_none());
        assert_eq!(
            stamp_operator_cn(base, Some("ops-1"))["operator_cn"],
            "ops-1"
        );
    }

    #[tokio::test]
    async fn submit_rejects_denylisted_key_when_selector_does_not_match_exception() {
        let (_dir, mut state, tokens, _audit) = open_state_with_audit();
        state.env_denylist_exceptions =
            crate::env_denylist::parse_env_denylist_exceptions("role=gpu:LD_LIBRARY_PATH").unwrap();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1", "command": "echo",
                "env": { "LD_LIBRARY_PATH": "/opt/cuda/lib" },
                "node_selector": { "role": "build" },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_dry_run_still_rejects_denylisted_key() {
        let (_dir, state, tokens, _audit) = open_state_with_audit();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs?dry_run=true"))
            .json(&serde_json::json!({
                "id": "job-1", "command": "echo", "env": { "GCONV_PATH": "/tmp/evil" },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_without_audit_configured_still_enforces_denylist() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&serde_json::json!({
                "id": "job-1", "command": "echo", "env": { "LD_PRELOAD": "/tmp/evil.so" },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    fn accepted_ids() -> Vec<String> {
        let mut ids: Vec<String> = ["job-1", "job 1", "a:b.c_d", "job#1?x%2F", "..x", "jöb-ü"]
            .map(String::from)
            .to_vec();
        ids.push("x".repeat(128));
        ids
    }

    #[test]
    fn submit_id_rules() {
        for id in unsafe_ids() {
            assert!(validate_submit_id("id", &id).is_err(), "{id:?}");
        }
        for id in accepted_ids() {
            assert!(validate_submit_id("id", &id).is_ok(), "{id:?}");
        }
    }

    #[tokio::test]
    async fn submit_id_job_rejects_unsafe() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let jobs = Arc::clone(&state.jobs);
        let addr = spawn(state).await;
        let client = auth_client(&token);
        for id in unsafe_ids() {
            for path in ["jobs", "jobs?dry_run=true"] {
                let resp = client
                    .post(format!("http://{addr}/{path}"))
                    .json(&submit_body(&id))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 400, "{path} {id:?}");
            }
            assert!(jobs.get(&id).is_err(), "{id:?}");
        }
    }

    #[tokio::test]
    async fn submit_id_job_accepts_unusual() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        for id in accepted_ids() {
            let resp = client
                .post(format!("http://{addr}/jobs"))
                .json(&submit_body(&id))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 201, "{id:?}");
        }
    }

    #[tokio::test]
    async fn submit_id_job_refuses_a_workflow_id() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let jobs = Arc::clone(&state.jobs);
        jobs.reserve_workflow_id("w").unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&submit_body("w"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "id is already used by a workflow");
        assert!(jobs.get("w").is_err());
    }

    /// Why submit refuses these ids: what the artifact store does with them.
    #[tokio::test]
    async fn submit_id_in_artifact_key() {
        use helion_artifacts::{KeyUrier, LocalStore};

        let dir = tempdir().unwrap();
        let store = LocalStore::new(dir.path()).await.unwrap();
        let long = format!("jobs/{}/out", "x".repeat(2000));
        for key in ["jobs/../x/out", "jobs/a\nb/out", long.as_str()] {
            assert!(store.uri_for_key(key).is_err(), "{key:?}");
        }
        assert_eq!(
            store.uri_for_key("jobs/./out").unwrap(),
            store.uri_for_key("jobs/out").unwrap()
        );
        assert!(store.uri_for_key("jobs/wf/step/out").is_ok());
    }

    /// The submit check must never reach ids that are already on disk.
    #[test]
    fn submit_id_stored_still_loads() {
        let dir = tempdir().unwrap();
        let ids = ["old/id".to_string(), "x".repeat(500)];
        {
            let jobs = JobStore::open(dir.path().join("jobs")).unwrap();
            for id in &ids {
                jobs.submit(id.as_str()).unwrap();
            }
        }
        let jobs = JobStore::open(dir.path().join("jobs")).unwrap();
        jobs.restore().unwrap();
        for id in &ids {
            assert!(jobs.get(id).is_ok(), "{id:?}");
        }
    }

    // ── `from` bindings (#231) ───────────────────────────────────────

    fn from_binding(from: &str) -> ArtifactBindingRequest {
        ArtifactBindingRequest {
            name: "IN".to_string(),
            from: from.to_string(),
            local_path: "in.bin".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn bindings_refuse_uri_with_from() {
        let mut b = from_binding("a.OUT");
        b.uri = "s3://b/k".to_string();
        let err = validate_artifact_bindings_ctx("inputs", &[b], true, true).unwrap_err();
        assert!(err.contains("mutually exclusive"), "{err}");
    }

    #[test]
    fn bindings_refuse_a_malformed_from() {
        for from in ["nodot", "a.", "a.lower"] {
            let got = validate_artifact_bindings_ctx("inputs", &[from_binding(from)], true, true);
            assert!(
                matches!(&got, Err(e) if e.contains(".from ")),
                "{from}: {got:?}"
            );
        }
    }

    #[test]
    fn plain_bindings_refuse_from() {
        let err = validate_artifact_bindings("inputs", &[from_binding("a.OUT")], true).unwrap_err();
        assert!(err.contains("only valid on workflow-job inputs"), "{err}");
    }

    #[test]
    fn output_bindings_refuse_from() {
        let err = validate_artifact_bindings_ctx("outputs", &[from_binding("a.OUT")], false, true)
            .unwrap_err();
        assert!(err.contains("only valid on workflow-job inputs"), "{err}");
    }

    #[test]
    fn bindings_refuse_a_from_input_staged_as_a_loader_library() {
        let mut b = from_binding("a.OUT");
        b.local_path = "libc.so.6".to_string();
        let err = validate_artifact_bindings_ctx("inputs", &[b], true, true).unwrap_err();
        assert!(err.contains("loader-critical shared library"), "{err}");
    }

    const LIST_BASE_NANOS: i64 = 1_700_000_000_123_456_789;

    async fn get_json(client: &reqwest::Client, url: String) -> serde_json::Value {
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        resp.json().await.unwrap()
    }

    /// Submits `job-00`..`job-29` with the given creation times and returns the ids of
    /// pages 1 and 2 at size 25.
    async fn thirty_job_pages(created_at: impl Fn(i64) -> i64) -> (Vec<String>, Vec<String>) {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        for i in 0..30 {
            let mut r = JobRecord::new(format!("job-{i:02}"));
            r.created_at_nanos = created_at(i);
            state.jobs.submit_record(r).unwrap();
        }
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let mut pages = Vec::new();
        for page in 1..=2 {
            let body = get_json(&client, format!("http://{addr}/jobs?page={page}&size=25")).await;
            assert_eq!(body["total"], 30);
            let ids: Vec<String> = body["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|j| j["id"].as_str().unwrap().to_string())
                .collect();
            pages.push(ids);
        }
        let second = pages.pop().unwrap();
        (pages.pop().unwrap(), second)
    }

    fn job_ids(range: impl Iterator<Item = i64>) -> Vec<String> {
        range.map(|i| format!("job-{i:02}")).collect()
    }

    #[tokio::test]
    async fn list_contract_jobs_newest_first_across_pages() {
        let (first, second) = thirty_job_pages(|i| LIST_BASE_NANOS + i * 1_000_000_000).await;
        assert_eq!(first, job_ids((5..30).rev()));
        assert_eq!(second, job_ids((0..5).rev()));
    }

    #[tokio::test]
    async fn list_contract_jobs_equal_times_by_id() {
        let (first, _) = thirty_job_pages(|_| LIST_BASE_NANOS).await;
        assert_eq!(first, job_ids(0..25));
    }

    #[tokio::test]
    async fn list_contract_job_time_fields() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let mut set = JobRecord::new("job-set");
        set.created_at_nanos = LIST_BASE_NANOS;
        set.dispatched_at_nanos = Some(LIST_BASE_NANOS + 1_000_000_000);
        set.finished_at_nanos = Some(LIST_BASE_NANOS + 2_000_000_000);
        let mut unset = JobRecord::new("job-unset");
        unset.created_at_nanos = LIST_BASE_NANOS;
        unset.dispatched_at_nanos = None;
        unset.finished_at_nanos = None;
        let mut zero = JobRecord::new("job-zero");
        zero.created_at_nanos = 0;
        for r in [set, unset, zero] {
            state.jobs.submit_record(r).unwrap();
        }
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let set = get_json(&client, format!("http://{addr}/jobs/job-set")).await;
        assert_eq!(set["created_at"], "2023-11-14T22:13:20.123456789Z");
        assert_eq!(set["dispatched_at"], "2023-11-14T22:13:21.123456789Z");
        assert_eq!(set["finished_at"], "2023-11-14T22:13:22.123456789Z");
        let unset = get_json(&client, format!("http://{addr}/jobs/job-unset")).await;
        assert!(unset.get("dispatched_at").is_none());
        assert!(unset.get("finished_at").is_none());
        let zero = get_json(&client, format!("http://{addr}/jobs/job-zero")).await;
        assert_eq!(zero["created_at"], "0001-01-01T00:00:00Z");
        for body in [&set, &unset, &zero] {
            assert!(body.get("created_at_nanos").is_none());
            assert!(body.get("dispatched_at_nanos").is_none());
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
        JobApiState,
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

    /// Submits one job on backend "fake" with `extra` merged into its body,
    /// and returns the status and the response JSON.
    async fn submit_backend_job(
        stages: bool,
        extra: serde_json::Value,
    ) -> (reqwest::StatusCode, serde_json::Value) {
        let (_dir, state, tokens) = state_with_backend(stages);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let mut body = serde_json::json!({"id": "job-1", "command": "echo", "backend": "fake"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        (status, resp.json().await.unwrap())
    }

    #[tokio::test]
    async fn job_on_a_staging_backend_may_carry_inputs_and_outputs() {
        let (status, body) = submit_backend_job(
            true,
            serde_json::json!({"inputs": input_bindings(), "outputs": output_bindings()}),
        )
        .await;
        assert_eq!(status, 201, "{body}");
    }

    #[tokio::test]
    async fn job_on_a_backend_without_staging_refuses_inputs_and_outputs() {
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
    async fn job_on_a_staging_backend_refuses_working_dir_with_bindings() {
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

    /// Posts `body` to `/jobs` as a caller with `role`, on a fresh state.
    async fn submit_as(
        role: &str,
        body: serde_json::Value,
    ) -> (
        tempfile::TempDir,
        Arc<JobStore>,
        reqwest::StatusCode,
        serde_json::Value,
    ) {
        let (dir, state, tokens) = open_state();
        let jobs = Arc::clone(&state.jobs);
        let token = tokens
            .generate_token("alice", role, helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/jobs"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        let json = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
        (dir, jobs, status, json)
    }

    #[tokio::test]
    async fn submit_without_id_or_command_is_400() {
        for (body, want) in [
            (serde_json::json!({ "command": "echo" }), "id is required"),
            (serde_json::json!({ "id": "job-1" }), "command is required"),
            (serde_json::json!({}), "id is required"),
        ] {
            let (_dir, _jobs, status, json) = submit_as("admin", body.clone()).await;
            assert_eq!(status, 400, "{body}: {json}");
            assert_eq!(json["error"], want, "{body}");
        }
    }

    #[tokio::test]
    async fn submit_keeps_the_retry_policy() {
        let (_dir, jobs, status, json) = submit_as(
            "admin",
            serde_json::json!({
                "id": "job-1", "command": "echo",
                "retry_policy": { "max_attempts": 3 },
            }),
        )
        .await;
        assert_eq!(status, 201, "{json}");
        let policy = jobs.get("job-1").unwrap().retry_policy.clone();
        assert_eq!(policy.map(|p| p.max_attempts), Some(3));
    }

    #[tokio::test]
    async fn submit_rejects_an_unknown_backoff() {
        let (_dir, jobs, status, json) = submit_as(
            "admin",
            serde_json::json!({
                "id": "job-1", "command": "echo",
                "retry_policy": { "max_attempts": 3, "backoff": "quadratic" },
            }),
        )
        .await;
        assert_eq!(status, 400, "{json}");
        assert!(jobs.get("job-1").is_err());
    }

    #[tokio::test]
    async fn get_shows_attempt_one() {
        for body in [
            submit_body("job-1"),
            serde_json::json!({
                "id": "job-1", "command": "echo",
                "retry_policy": { "max_attempts": 3 },
            }),
        ] {
            let (_dir, state, tokens) = open_state();
            let token = tokens
                .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
                .unwrap();
            let addr = spawn(state).await;
            let client = auth_client(&token);
            let resp = client
                .post(format!("http://{addr}/jobs"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 201);

            let got = get_json(&client, format!("http://{addr}/jobs/job-1")).await;
            assert_eq!(got["attempt"], 1, "{body}");
        }
    }

    #[tokio::test]
    async fn submit_keeps_the_resource_request() {
        let (_dir, jobs, status, json) = submit_as(
            "admin",
            serde_json::json!({
                "id": "job-1", "command": "echo",
                "resources": {
                    "cpu_millicores": 500, "memory_bytes": 1048576, "slots": 2, "gpus": 1,
                },
            }),
        )
        .await;
        assert_eq!(status, 201, "{json}");
        let spec = jobs.get("job-1").unwrap().spec.clone().unwrap();
        let resources = spec.resources.expect("resources stored");
        assert_eq!(resources.cpu_millicores, 500);
        assert_eq!(resources.memory_bytes, 1048576);
        assert_eq!(resources.slots, 2);
        assert_eq!(resources.gpus, 1);
    }

    #[tokio::test]
    async fn admin_submit_keeps_priority_95() {
        let (_dir, jobs, status, json) = submit_as(
            "admin",
            serde_json::json!({ "id": "job-1", "command": "echo", "priority": 95 }),
        )
        .await;
        assert_eq!(status, 201, "{json}");
        assert_eq!(jobs.get("job-1").unwrap().priority, 95);
    }
}
