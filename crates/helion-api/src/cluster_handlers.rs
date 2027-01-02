//! Cluster observation REST handlers — first slice of #86 (the
//! `internal/api` REST surface). Ports `internal/api/handlers_cluster.go`'s
//! `/healthz`, `/readyz`, `/nodes`, (#91) `/audit`, and (#94) `/metrics`
//! routes.
//!
//! Job/workflow CRUD (`handlers_jobs.go`, `handlers_workflows.go`) and the
//! WebSocket surface are separate, larger follow-ups — see #86's own
//! "split further" note.
//!
//! ## Authn (#92)
//!
//! `/healthz` and `/readyz` stay unauthenticated, matching the Go original
//! (probes need to work before a caller has a token). `/nodes` requires a
//! valid bearer token and no more. `/audit` and `/audit/verify` are admin only:
//! they check `Action::Admin` on the system resource and then the WebAuthn
//! tier, as the other admin routes do.

use std::sync::Arc;

use axum::extract::{FromRef, Query as QueryParams, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::get;
use axum::Router;
use helion_audit::{Event as AuditEvent, EventType, Logger as AuditLogger, Query as AuditQuery};
use helion_authz::{Action, Resource};
use helion_metrics::{
    build_registry, ClusterCollector, ClusterMetrics, DurationSource, ExtraJobStatusCounts,
    GpuUsageSource, JobCounter, JobMetrics, JobStatusKind, JobUsageSample, NodeCounter,
    NodeMetrics, Provider as MetricsProvider, UsageSource,
};
use helion_scheduler::registry::NodeRegistry;
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::JobStore;
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::auth::{
    authz_check, webauthn_tier_check, AuthState, AuthenticatedClaims, AuthenticatedPrincipal,
};

#[derive(Clone)]
pub struct ClusterApiState {
    pub registry: Arc<NodeRegistry>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.audit != nil` guard — `/audit`
    /// 501s rather than panicking when no logger is wired.
    pub audit: Option<Arc<AuditLogger>>,
    /// WebAuthn enforcement tier (feature 34) for the admin-only `/audit`.
    pub webauthn_tier: helion_webauthn::Tier,
    /// `None` mirrors the Go original's `s.metrics != nil` guard — `/metrics`
    /// 501s rather than panicking when no job store is wired.
    pub jobs: Option<Arc<JobStore>>,
    /// Optional shared-secret gate for `/metrics/prometheus` (#147). `None`
    /// (the default) keeps the route open with no auth at all, same as the
    /// Go original's `promHandler` — see `docs/security/prometheus-scrape-auth.md`
    /// for the reviewed decision and the network-topology assumption that
    /// makes leaving it unset acceptable. When set, a scrape request must
    /// send `X-Prometheus-Scrape-Token: <token>` or the route 401s; this is
    /// deliberately lighter than the bearer-token `authMiddleware` gate on
    /// `/metrics` so a scrape config only needs one static header, not a
    /// full principal/token lifecycle.
    pub prometheus_scrape_token: Option<String>,
}

/// Adapts [`JobStore`] to [`JobCounter`] so `helion-metrics::Provider` (which
/// knows nothing about the scheduler crate) can read job counts.
struct JobStoreCounter<'a>(&'a JobStore);

impl JobCounter for JobStoreCounter<'_> {
    fn count_by_status(&self, status: JobStatusKind) -> usize {
        let status = match status {
            JobStatusKind::Running => JobStatus::Running,
            JobStatusKind::Pending => JobStatus::Pending,
            JobStatusKind::Completed => JobStatus::Completed,
            JobStatusKind::Failed => JobStatus::Failed,
        };
        self.0.jobs_by_status(status).len()
    }

    fn count_total(&self) -> usize {
        self.0.count_total()
    }
}

/// Adapts [`NodeRegistry`] to [`NodeCounter`]. See [`JobStoreCounter`].
struct NodeRegistryCounter<'a>(&'a NodeRegistry);

impl NodeCounter for NodeRegistryCounter<'_> {
    fn count_total(&self) -> usize {
        self.0.len()
    }

    fn count_healthy(&self) -> usize {
        self.0.count_healthy()
    }
}

/// Owning counterpart of [`JobStoreCounter`] — [`ClusterCollector::new`]
/// needs `Arc<dyn JobCounter>` (`'static`, for `Collector: Sync + Send`
/// registry registration), not a borrow.
struct JobStoreCounterOwned(Arc<JobStore>);

impl JobCounter for JobStoreCounterOwned {
    fn count_by_status(&self, status: JobStatusKind) -> usize {
        JobStoreCounter(&self.0).count_by_status(status)
    }

    fn count_total(&self) -> usize {
        self.0.count_total()
    }
}

/// Adapts [`JobStore`] to [`UsageSource`], owning variant (see
/// [`JobStoreCounterOwned`]). Only terminal jobs (Completed, Failed,
/// Timeout) with at least one reported value feed the histograms; a record
/// with neither field set (not reported) is skipped.
struct JobStoreUsage(Arc<JobStore>);

impl UsageSource for JobStoreUsage {
    fn terminal_job_usage(&self) -> Vec<JobUsageSample> {
        self.0
            .list()
            .into_iter()
            .filter(|j| {
                matches!(
                    j.status(),
                    JobStatus::Completed | JobStatus::Failed | JobStatus::Timeout
                )
            })
            .filter(|j| j.peak_memory_bytes.is_some() || j.cpu_time_us.is_some())
            .map(|j| JobUsageSample {
                priority: j.priority,
                peak_memory_bytes: j.peak_memory_bytes,
                cpu_time_seconds: j.cpu_time_us.map(|us| us as f64 / 1_000_000.0),
            })
            .collect()
    }
}

/// Adapts [`JobStore`] to [`DurationSource`], owning variant (see
/// [`JobStoreCounterOwned`]). Terminal jobs (Completed, Failed, Timeout,
/// Lost) with both timestamps set and a non-negative elapsed time feed the
/// histogram; mirrors Go `TerminalJobDurations`.
struct JobStoreDurations(Arc<JobStore>);

impl DurationSource for JobStoreDurations {
    fn terminal_job_durations(&self) -> Vec<f64> {
        self.0
            .list()
            .into_iter()
            .filter(|j| {
                matches!(
                    j.status(),
                    JobStatus::Completed | JobStatus::Failed | JobStatus::Timeout | JobStatus::Lost
                )
            })
            .filter_map(|j| {
                let finished = j.finished_at_nanos?;
                if j.created_at_nanos == 0 {
                    return None;
                }
                let d = (finished - j.created_at_nanos) as f64 / 1_000_000_000.0;
                (d >= 0.0).then_some(d)
            })
            .collect()
    }
}

/// Owning counterpart of [`NodeRegistryCounter`]. See [`JobStoreCounterOwned`].
struct NodeRegistryCounterOwned(Arc<NodeRegistry>);

impl NodeCounter for NodeRegistryCounterOwned {
    fn count_total(&self) -> usize {
        self.0.len()
    }

    fn count_healthy(&self) -> usize {
        self.0.count_healthy()
    }
}

/// Adapts [`NodeRegistry`] to [`GpuUsageSource`], owning variant (see
/// [`JobStoreCounterOwned`]) — reads each node's last-reported GPU capacity
/// straight off its heartbeat snapshot.
struct NodeRegistryGpuUsage(Arc<NodeRegistry>);

impl GpuUsageSource for NodeRegistryGpuUsage {
    fn gpu_usage_by_node(&self) -> Vec<(String, u32, u32)> {
        self.0
            .snapshot()
            .into_iter()
            .map(|n| (n.node_id, n.gpus_in_use, n.total_gpus))
            .collect()
    }
}

/// No extra job-status counts tracked yet on the Rust side (TIMEOUT, LOST,
/// CANCELLED, SKIPPED, RETRYING, SCHEDULED) — mirrors the nil-counter
/// convention noted on [`ExtraJobStatusCounts`] itself.
struct NoExtraJobStatusCounts;

impl ExtraJobStatusCounts for NoExtraJobStatusCounts {
    fn count(&self, _status: &str) -> usize {
        0
    }
}

impl FromRef<ClusterApiState> for AuthState {
    fn from_ref(state: &ClusterApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: ClusterApiState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/nodes", get(list_nodes))
        .route("/audit", get(get_audit))
        .route("/audit/verify", get(verify_audit))
        .route("/metrics", get(get_metrics))
        .route("/metrics/prometheus", get(get_metrics_prometheus))
        .with_state(state)
}

#[derive(Serialize)]
struct HealthzResponse {
    ok: bool,
}

async fn healthz() -> Json<HealthzResponse> {
    Json(HealthzResponse { ok: true })
}

#[derive(Serialize)]
struct ReadyzResponse {
    status: &'static str,
    checks: ReadyzChecks,
}

#[derive(Serialize)]
struct ReadyzChecks {
    persistence: String,
    nodes: String,
}

async fn readyz(State(state): State<ClusterApiState>) -> impl IntoResponse {
    let mut ready = true;

    let persistence = match state.registry.ping() {
        Ok(()) => "ok".to_string(),
        Err(err) => {
            ready = false;
            format!("error: {err}")
        }
    };

    let node_count = state.registry.len();
    let nodes = if node_count == 0 {
        ready = false;
        "none registered".to_string()
    } else {
        format!("{node_count} registered")
    };

    let status_code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = ReadyzResponse {
        status: if ready { "ready" } else { "not_ready" },
        checks: ReadyzChecks { persistence, nodes },
    };
    (status_code, Json(body))
}

/// Go's `time.Time{}` JSON form, emitted where Go would marshal a zero time (a node restored
/// from persistence that has not heartbeat since).
const GO_ZERO_TIME: &str = "0001-01-01T00:00:00Z";

/// Formats Unix nanoseconds as RFC3339, the form Go's `time.Time` marshals to. Falls back to
/// [`GO_ZERO_TIME`] for a value outside `OffsetDateTime`'s range.
pub(crate) fn rfc3339_from_nanos(nanos: i64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos))
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_else(|| GO_ZERO_TIME.to_string())
}

/// Mirrors `types.go`'s `NodeInfo`. `last_seen` is RFC3339, and is Go's
/// zero time when the node has not heartbeat since it was registered or
/// restored from persistence. `registered_at` is not in Go's struct: it
/// comes from the registry's first-registration time and is emitted
/// because the dashboard's node list reads it.
#[derive(Serialize)]
struct NodeInfo {
    id: String,
    health: &'static str,
    last_seen: String,
    registered_at: String,
    running_jobs: i32,
    address: String,
    #[serde(skip_serializing_if = "is_zero")]
    cpu_millicores: u32,
    #[serde(skip_serializing_if = "is_zero_u64")]
    total_mem_bytes: u64,
    #[serde(skip_serializing_if = "is_zero")]
    max_slots: u32,
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

#[derive(Serialize)]
struct NodeListResponse {
    nodes: Vec<NodeInfo>,
    total: usize,
}

async fn list_nodes(
    State(state): State<ClusterApiState>,
    AuthenticatedPrincipal(_principal): AuthenticatedPrincipal,
) -> Json<NodeListResponse> {
    let stale_after = state.registry.stale_after();
    let nodes: Vec<NodeInfo> = state
        .registry
        .snapshot()
        .into_iter()
        .map(|n| NodeInfo {
            id: n.node_id.clone(),
            health: if n.healthy(stale_after) {
                "healthy"
            } else {
                "unhealthy"
            },
            last_seen: n
                .last_seen_nanos
                .map(rfc3339_from_nanos)
                .unwrap_or_else(|| GO_ZERO_TIME.to_string()),
            registered_at: rfc3339_from_nanos(n.registered_at_nanos),
            running_jobs: n.running_jobs,
            address: n.address.clone(),
            cpu_millicores: n.cpu_millicores,
            total_mem_bytes: n.total_mem_bytes,
            max_slots: n.max_slots,
        })
        .collect();
    let total = nodes.len();
    Json(NodeListResponse { nodes, total })
}

#[derive(Debug, Deserialize)]
struct AuditQueryParams {
    page: Option<String>,
    size: Option<String>,
    #[serde(rename = "type")]
    event_type: Option<String>,
}

#[derive(Serialize)]
struct AuditErrorResponse {
    error: String,
}

fn audit_error(status: StatusCode, message: &str) -> (StatusCode, Json<AuditErrorResponse>) {
    (
        status,
        Json(AuditErrorResponse {
            error: message.to_string(),
        }),
    )
}

/// An audit event as `GET /audit` sends it: [`AuditEvent`] with `timestamp` as RFC3339, the
/// form the Go original sends. The stored record keeps integer unix nanoseconds.
#[derive(Serialize)]
struct AuditEventInfo {
    id: String,
    timestamp: String,
    #[serde(rename = "type")]
    event_type: EventType,
    actor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    principal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    principal_kind: Option<String>,
    details: serde_json::Value,
}

impl From<AuditEvent> for AuditEventInfo {
    fn from(e: AuditEvent) -> Self {
        Self {
            id: e.id,
            timestamp: rfc3339_from_nanos(e.timestamp),
            event_type: e.event_type,
            actor: e.actor,
            principal: e.principal,
            principal_kind: e.principal_kind,
            details: e.details,
        }
    }
}

#[derive(Serialize)]
struct AuditListResponse {
    events: Vec<AuditEventInfo>,
    total: usize,
    page: usize,
    size: usize,
}

/// Lists audit events newest first, to admins only: the log covers every user's activity. The `type` filter is applied to the whole log, and the
/// matches are then paged; `total` is the number of matches.
async fn get_audit(
    State(state): State<ClusterApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    QueryParams(params): QueryParams<AuditQueryParams>,
) -> axum::response::Response {
    if let Err(resp) = authz_check(&principal, Action::Admin, &Resource::system()) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/audit",
    )
    .await
    {
        return resp;
    }
    let Some(audit) = &state.audit else {
        return audit_error(StatusCode::NOT_IMPLEMENTED, "audit logging not configured")
            .into_response();
    };

    let page: usize = match params.page.as_deref() {
        None | Some("") => 1,
        Some(s) => match s.parse::<usize>() {
            Ok(p) if p >= 1 => p,
            _ => {
                return audit_error(StatusCode::BAD_REQUEST, "page must be a positive integer")
                    .into_response()
            }
        },
    };

    let size: usize = match params.size.as_deref() {
        None | Some("") => 50,
        Some(s) => match s.parse::<usize>() {
            Ok(sz) if (1..=100).contains(&sz) => sz,
            _ => {
                return audit_error(
                    StatusCode::BAD_REQUEST,
                    "size must be an integer between 1 and 100",
                )
                .into_response()
            }
        },
    };

    let event_type = match params.event_type.as_deref() {
        None | Some("") => None,
        Some(s) => {
            match serde_json::from_value::<EventType>(serde_json::Value::String(s.to_string())) {
                Ok(t) => Some(t),
                Err(_) => {
                    return audit_error(StatusCode::BAD_REQUEST, "unknown audit event type")
                        .into_response()
                }
            }
        }
    };

    let query = AuditQuery {
        event_type,
        limit: size,
        ..Default::default()
    };
    let skip = (page - 1).saturating_mul(size);
    let (events, total) = match audit.query_page(query, skip) {
        Ok(found) => found,
        Err(err) => {
            tracing::error!(error = %err, "query audit log failed");
            return audit_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
                .into_response();
        }
    };

    Json(AuditListResponse {
        events: events.into_iter().map(AuditEventInfo::from).collect(),
        total,
        page,
        size,
    })
    .into_response()
}

#[derive(Debug, Deserialize)]
struct AuditVerifyParams {
    allow_unsigned: Option<String>,
}

/// Verifies the daily audit roots on request, to admins only. It runs here because the
/// coordinator holds the store's exclusive lock and the signer's keys. A broken log is still a
/// 200: the check ran, and the report says what it found.
async fn verify_audit(
    State(state): State<ClusterApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    QueryParams(params): QueryParams<AuditVerifyParams>,
) -> axum::response::Response {
    if let Err(resp) = authz_check(&principal, Action::Admin, &Resource::system()) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/audit/verify",
    )
    .await
    {
        return resp;
    }
    let Some(audit) = state.audit.clone() else {
        return audit_error(StatusCode::NOT_IMPLEMENTED, "audit logging not configured")
            .into_response();
    };

    let allow_unsigned = match params.allow_unsigned.as_deref() {
        None | Some("") | Some("false") => false,
        Some("true") => true,
        Some(_) => {
            return audit_error(
                StatusCode::BAD_REQUEST,
                "allow_unsigned must be true or false",
            )
            .into_response()
        }
    };

    // The check reads the whole log, so it runs off the async workers.
    let checked =
        tokio::task::spawn_blocking(move || audit.verify_audit_log(allow_unsigned)).await;
    let report = match checked {
        Ok(Ok(report)) => report,
        Ok(Err(err)) => {
            tracing::error!(error = %err, "verify audit log failed");
            return audit_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
                .into_response();
        }
        Err(err) => {
            tracing::error!(error = %err, "verify audit log task failed");
            return audit_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
                .into_response();
        }
    };
    if !report.valid {
        tracing::warn!(
            date = report.broken_at.as_deref().unwrap_or_default(),
            reason = report.reason.as_deref().unwrap_or_default(),
            "audit log verification failed"
        );
    }
    Json(report).into_response()
}

/// The wire form of [`ClusterMetrics`] for `/metrics` and `/ws/metrics`: Go and the dashboard
/// read an RFC 3339 `timestamp`, while the library struct keeps unix nanos.
#[derive(Serialize)]
pub(crate) struct MetricsResponse {
    nodes: NodeMetrics,
    jobs: JobMetrics,
    timestamp: String,
}

impl From<ClusterMetrics> for MetricsResponse {
    fn from(m: ClusterMetrics) -> Self {
        MetricsResponse {
            nodes: m.nodes,
            jobs: m.jobs,
            timestamp: rfc3339_from_nanos(m.timestamp_unix_nanos),
        }
    }
}

/// Mirrors `handleGetMetrics`: 501 when no job store is wired (the Go
/// original's `s.metrics != nil` guard), otherwise computes cluster metrics
/// on the fly via `helion-metrics::Provider`. The Go original also has a
/// Prometheus-scrape fallback (`server.go`'s `s.promHandler` branch) — this
/// port only covers the JSON path, matching this crate's scope elsewhere
/// (no Prometheus exporter wired yet).
async fn get_metrics(
    State(state): State<ClusterApiState>,
    AuthenticatedPrincipal(_principal): AuthenticatedPrincipal,
) -> axum::response::Response {
    let Some(jobs) = &state.jobs else {
        return audit_error(
            StatusCode::NOT_IMPLEMENTED,
            "metrics provider not configured",
        )
        .into_response();
    };

    let jobs_counter = JobStoreCounter(jobs);
    let nodes_counter = NodeRegistryCounter(&state.registry);
    let provider = MetricsProvider::new(&jobs_counter, &nodes_counter);
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let metrics: ClusterMetrics = provider.cluster_metrics(now_nanos);

    Json(MetricsResponse::from(metrics)).into_response()
}

/// Standalone Prometheus text-exposition scrape endpoint, separate from
/// [`get_metrics`]'s JSON snapshot — mirrors Go's `s.promHandler` branch,
/// except kept as its own route rather than replacing `/metrics`, since
/// the JSON route already has consumers (dashboard) and this crate has no
/// equivalent of the Go side's build-time choice between the two. No auth
/// by default, same as the Go original ("scrapers work without tokens") —
/// see [`ClusterApiState::prometheus_scrape_token`] for the opt-in guard
/// and #147 for the reviewed decision behind the default.
///
/// 501s when no job store is wired, same guard as [`get_metrics`].
async fn get_metrics_prometheus(
    State(state): State<ClusterApiState>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    if let Some(expected) = &state.prometheus_scrape_token {
        let supplied = headers
            .get("X-Prometheus-Scrape-Token")
            .and_then(|v| v.to_str().ok());
        if supplied != Some(expected.as_str()) {
            return audit_error(StatusCode::UNAUTHORIZED, "missing or invalid scrape token")
                .into_response();
        }
    }
    let Some(jobs) = &state.jobs else {
        return audit_error(
            StatusCode::NOT_IMPLEMENTED,
            "metrics provider not configured",
        )
        .into_response();
    };

    let jobs_counter: Arc<dyn JobCounter> = Arc::new(JobStoreCounterOwned(jobs.clone()));
    let nodes_counter: Arc<dyn NodeCounter> =
        Arc::new(NodeRegistryCounterOwned(state.registry.clone()));
    let extra: Arc<dyn ExtraJobStatusCounts> = Arc::new(NoExtraJobStatusCounts);
    let gpu_usage: Arc<dyn GpuUsageSource> = Arc::new(NodeRegistryGpuUsage(state.registry.clone()));
    let usage: Arc<dyn UsageSource> = Arc::new(JobStoreUsage(jobs.clone()));
    let durations: Arc<dyn DurationSource> = Arc::new(JobStoreDurations(jobs.clone()));
    let collector = ClusterCollector::new(jobs_counter, extra, nodes_counter)
        .with_gpu_usage_source(gpu_usage)
        .with_usage_source(usage)
        .with_duration_source(durations);

    let registry = match build_registry(collector) {
        Ok(built) => built,
        Err(err) => {
            tracing::error!(error = %err, "build prometheus registry failed");
            return audit_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
                .into_response();
        }
    };

    let encoder = prometheus::TextEncoder::new();
    use prometheus::Encoder as _;
    let families = registry.gather();
    let mut buf = String::new();
    if let Err(err) = encoder.encode_utf8(&families, &mut buf) {
        tracing::error!(error = %err, "encode prometheus metrics failed");
        return audit_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }

    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, encoder.format_type())],
        buf,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_scheduler::registry::{HeartbeatCapacity, RegisterAuth};
    use reqwest::header;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::time::Duration;
    use tempfile::tempdir;

    /// Builds a state + a bearer token good enough to pass `/nodes`'
    /// authentication gate. The registry's tempdir is separate from the
    /// auth store's so each test only needs to track the one it cares about.
    fn auth_state(registry: Arc<NodeRegistry>) -> (tempfile::TempDir, ClusterApiState, String) {
        let auth_dir = tempdir().unwrap();
        let store =
            Arc::new(helion_persistence::Store::open(auth_dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        (
            auth_dir,
            ClusterApiState {
                registry,
                auth: AuthState {
                    tokens,
                    groups: None,
                },
                audit: None,
                webauthn_tier: helion_webauthn::Tier::Off,
                jobs: None,
                prometheus_scrape_token: None,
            },
            token,
        )
    }

    /// Like [`auth_state`] but with an audit logger wired, for `/audit` tests.
    fn auth_state_with_audit(
        registry: Arc<NodeRegistry>,
    ) -> (tempfile::TempDir, ClusterApiState, String, Arc<AuditLogger>) {
        let auth_dir = tempdir().unwrap();
        let store =
            Arc::new(helion_persistence::Store::open(auth_dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let audit_store =
            Arc::new(helion_persistence::Store::open(auth_dir.path().join("audit")).unwrap());
        let audit = Arc::new(AuditLogger::new(audit_store, None));
        (
            auth_dir,
            ClusterApiState {
                registry,
                auth: AuthState {
                    tokens,
                    groups: None,
                },
                audit: Some(audit.clone()),
                webauthn_tier: helion_webauthn::Tier::Off,
                jobs: None,
                prometheus_scrape_token: None,
            },
            token,
            audit,
        )
    }

    /// Like [`auth_state`] but with a job store wired, for `/metrics` tests.
    fn auth_state_with_jobs(
        registry: Arc<NodeRegistry>,
    ) -> (tempfile::TempDir, ClusterApiState, String, Arc<JobStore>) {
        let auth_dir = tempdir().unwrap();
        let store =
            Arc::new(helion_persistence::Store::open(auth_dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let jobs = Arc::new(JobStore::open(auth_dir.path().join("jobs")).unwrap());
        (
            auth_dir,
            ClusterApiState {
                registry,
                auth: AuthState {
                    tokens,
                    groups: None,
                },
                audit: None,
                webauthn_tier: helion_webauthn::Tier::Off,
                jobs: Some(jobs.clone()),
                prometheus_scrape_token: None,
            },
            token,
            jobs,
        )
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

    async fn spawn(state: ClusterApiState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn healthz_always_ok() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/healthz"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn readyz_unready_with_no_nodes() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(resp.status(), 503);
    }

    #[tokio::test]
    async fn readyz_ready_once_a_node_is_registered() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        registry
            .register(
                "node-1",
                "127.0.0.1:9000",
                HashMap::new(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        let (_auth_dir, state, _token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn list_nodes_requires_a_bearer_token() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/nodes")).await.unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn list_nodes_reports_health_and_capacity() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        registry
            .register(
                "node-1",
                "127.0.0.1:9000",
                HashMap::new(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        registry
            .handle_heartbeat(
                "node-1",
                2,
                HeartbeatCapacity {
                    cpu_millicores: 4000,
                    total_mem_bytes: 8_000_000_000,
                    max_slots: 4,
                    ..Default::default()
                },
            )
            .unwrap();
        let (_auth_dir, state, token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/nodes"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
        assert_eq!(body["nodes"][0]["id"], "node-1");
        assert_eq!(body["nodes"][0]["health"], "healthy");
        assert_eq!(body["nodes"][0]["running_jobs"], 2);
        assert_eq!(body["nodes"][0]["cpu_millicores"], 4000);
    }

    #[tokio::test]
    async fn list_nodes_empty_when_no_nodes_registered() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/nodes"))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 0);
        assert!(body["nodes"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn audit_returns_501_when_not_configured() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 501);
    }

    #[tokio::test]
    async fn audit_requires_a_bearer_token() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token, _audit) = auth_state_with_audit(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/audit")).await.unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn audit_refuses_non_admin_roles() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token, _audit) = auth_state_with_audit(registry);
        let tokens = state.auth.tokens.clone();
        let addr = spawn(state).await;

        for role in ["user", "job", "node", "viewer"] {
            let token = tokens
                .generate_token("caller", role, helion_auth::TOKEN_EXPIRY)
                .unwrap();
            let resp = auth_client(&token)
                .get(format!("http://{addr}/audit"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 403, "{role}");
            let body: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(body["code"], "admin_required", "{role}");
        }
    }

    #[tokio::test]
    async fn audit_requires_webauthn_when_tier_is_on() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, mut state, token, _audit) = auth_state_with_audit(registry);
        state.webauthn_tier = helion_webauthn::Tier::On;
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn audit_returns_recent_events_newest_first() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token, audit) = auth_state_with_audit(registry);
        audit.log_job_submit("alice", "job-1", "echo hi").unwrap();
        audit.log_job_submit("alice", "job-2", "echo hi").unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 2);
        assert_eq!(body["page"], 1);
        assert_eq!(body["size"], 50);
        assert_eq!(body["events"][0]["details"]["job_id"], "job-2");
        assert_eq!(body["events"][1]["details"]["job_id"], "job-1");
    }

    #[tokio::test]
    async fn audit_filters_by_type() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token, audit) = auth_state_with_audit(registry);
        audit.log_job_submit("alice", "job-1", "echo hi").unwrap();
        audit.log_auth_failure("bad token", "1.2.3.4").unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit?type=auth_failure"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
        assert_eq!(body["events"][0]["type"], "auth_failure");
    }

    #[tokio::test]
    async fn audit_rejects_unknown_type() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token, _audit) = auth_state_with_audit(registry);
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit?type=not_a_real_type"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn audit_rejects_invalid_page_and_size() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token, _audit) = auth_state_with_audit(registry);
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit?page=0"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit?size=101"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn audit_newest_event_is_on_page_one_and_found_by_type() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token, audit) = auth_state_with_audit(registry);
        for i in 0..5 {
            audit
                .log_job_submit("alice", &format!("job-{i}"), "cmd")
                .unwrap();
        }
        audit
            .log(EventType::AuthzDeny, "alice", serde_json::json!({}), None)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit?size=2"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 6);
        assert_eq!(body["events"][0]["type"], "authz_deny");

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit?type=authz_deny&size=2"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
        assert_eq!(body["events"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn audit_page_two_holds_the_next_rows() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token, audit) = auth_state_with_audit(registry);
        for i in 0..5 {
            audit
                .log_job_submit("alice", &format!("job-{i}"), "cmd")
                .unwrap();
        }
        audit
            .log(EventType::AuthzDeny, "alice", serde_json::json!({}), None)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit?page=2&size=2"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 6);
        assert_eq!(body["events"][0]["details"]["job_id"], "job-3");
        assert_eq!(body["events"][1]["details"]["job_id"], "job-2");
    }

    #[tokio::test]
    async fn audit_timestamp_is_rfc3339() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token, audit) = auth_state_with_audit(registry);
        let event = audit.log_job_submit("alice", "job-1", "echo hi").unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/audit"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        let sent = body["events"][0]["timestamp"].as_str().unwrap();
        assert_eq!(
            OffsetDateTime::parse(sent, &Rfc3339)
                .unwrap()
                .unix_timestamp_nanos(),
            i128::from(event.timestamp)
        );
    }

    #[tokio::test]
    async fn metrics_returns_501_when_not_configured() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 501);
    }

    #[tokio::test]
    async fn metrics_requires_a_bearer_token() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token, _jobs) = auth_state_with_jobs(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/metrics"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn metrics_reports_job_and_node_counts() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        registry
            .register(
                "node-1",
                "127.0.0.1:9000",
                HashMap::new(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        registry
            .handle_heartbeat(
                "node-1",
                0,
                HeartbeatCapacity {
                    cpu_millicores: 4000,
                    total_mem_bytes: 8_000_000_000,
                    max_slots: 4,
                    ..Default::default()
                },
            )
            .unwrap();
        let (_auth_dir, state, token, jobs) = auth_state_with_jobs(registry);
        jobs.submit("job-1").unwrap();
        jobs.submit("job-2").unwrap();
        jobs.transition(
            "job-2",
            helion_scheduler::status::JobStatus::Dispatching,
            Default::default(),
        )
        .unwrap();
        jobs.transition(
            "job-2",
            helion_scheduler::status::JobStatus::Running,
            Default::default(),
        )
        .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["nodes"]["total"], 1);
        assert_eq!(body["nodes"]["healthy"], 1);
        assert_eq!(body["jobs"]["total"], 2);
        assert_eq!(body["jobs"]["running"], 1);
        assert_eq!(body["jobs"]["pending"], 1);
        let timestamp = body["timestamp"].as_str().unwrap();
        assert!(OffsetDateTime::parse(timestamp, &Rfc3339).is_ok());
    }

    #[tokio::test]
    async fn prometheus_metrics_returns_501_when_not_configured() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/metrics/prometheus"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 501);
    }

    #[tokio::test]
    async fn prometheus_metrics_requires_no_auth_and_exposes_text_format() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        registry
            .register(
                "node-1",
                "127.0.0.1:9000",
                HashMap::new(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        registry
            .handle_heartbeat(
                "node-1",
                0,
                HeartbeatCapacity {
                    cpu_millicores: 4000,
                    total_mem_bytes: 8_000_000_000,
                    max_slots: 4,
                    ..Default::default()
                },
            )
            .unwrap();
        let (_auth_dir, state, _token, jobs) = auth_state_with_jobs(registry);
        jobs.submit("job-1").unwrap();
        let addr = spawn(state).await;

        // No Authorization header — scrapers must work without a bearer token.
        let resp = reqwest::get(format!("http://{addr}/metrics/prometheus"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            content_type.contains("text/plain"),
            "unexpected content-type: {content_type}"
        );

        let body = resp.text().await.unwrap();
        assert!(body.contains("helion_total_nodes"));
        assert!(body.contains("helion_pending_jobs"));
    }

    #[tokio::test]
    async fn prometheus_metrics_with_scrape_token_configured_requires_matching_header() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, mut state, _token, _jobs) = auth_state_with_jobs(registry);
        state.prometheus_scrape_token = Some("shh-scrape-secret".to_string());
        let addr = spawn(state).await;

        let no_header = reqwest::get(format!("http://{addr}/metrics/prometheus"))
            .await
            .unwrap();
        assert_eq!(no_header.status(), 401);

        let wrong_header = reqwest::Client::new()
            .get(format!("http://{addr}/metrics/prometheus"))
            .header("X-Prometheus-Scrape-Token", "nope")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_header.status(), 401);

        let correct_header = reqwest::Client::new()
            .get(format!("http://{addr}/metrics/prometheus"))
            .header("X-Prometheus-Scrape-Token", "shh-scrape-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(correct_header.status(), 200);
    }

    #[tokio::test]
    async fn prometheus_metrics_exports_the_duration_histogram_for_a_finished_job() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token, jobs) = auth_state_with_jobs(registry);
        jobs.submit("job-1").unwrap();
        for status in [
            JobStatus::Dispatching,
            JobStatus::Running,
            JobStatus::Completed,
        ] {
            jobs.transition("job-1", status, Default::default())
                .unwrap();
        }
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/metrics/prometheus"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.text().await.unwrap();
        assert!(
            body.lines()
                .any(|l| l == "helion_job_duration_seconds_count 1"),
            "duration histogram missing: {body}"
        );
    }

    #[tokio::test]
    async fn prometheus_metrics_omits_the_duration_histogram_with_only_a_pending_job() {
        let dir = tempdir().unwrap();
        let registry =
            Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token, jobs) = auth_state_with_jobs(registry);
        jobs.submit("job-1").unwrap();
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/metrics/prometheus"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.text().await.unwrap();
        assert!(
            body.lines().any(|l| l == "helion_pending_jobs 1"),
            "scrape did not see the job: {body}"
        );
        assert!(
            !body.contains("helion_job_duration_seconds"),
            "unexpected duration histogram: {body}"
        );
    }

    #[test]
    fn rest_time_metrics_timestamp() {
        let body = serde_json::to_value(MetricsResponse::from(ClusterMetrics {
            nodes: Default::default(),
            jobs: Default::default(),
            timestamp_unix_nanos: 1_700_000_000_123_456_789,
        }))
        .unwrap();
        assert_eq!(body["timestamp"], "2023-11-14T22:13:20.123456789Z");
        assert!(body.get("timestamp_unix_nanos").is_none());
    }
}
