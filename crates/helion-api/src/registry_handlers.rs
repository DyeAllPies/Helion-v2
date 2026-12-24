//! Dataset/model registry REST handlers — ports `internal/api/handlers_registry.go`'s
//! 9 routes, the registry REST surface called out as still-unfiled scope in
//! #69's close comment. Backed by `helion_registry::RegistryStore` (#96) —
//! store-side validation, pagination, and owner backfill already live there;
//! this module is the axum/authz/audit/event-bus layer on top.
//!
//! ## Narrower than the Go original
//!
//! No share-mutation endpoints
//! (`UpdateDatasetShares`/`UpdateModelShares` — feature 38's grant API isn't
//! ported, only its *read* gating via `Resource::with_shares`). No
//! `ListBySourceJob` REST route (Go doesn't expose one either — it's an
//! internal lineage-graph helper).
//!
//! Pagination mirrors Go's `parsePageSize`: invalid `page`/`size` values
//! fall back to defaults rather than 400ing — the registry doc comment
//! calls this out explicitly as a deliberate low-traffic-admin-surface
//! tradeoff, unlike `workflow_handlers::list_workflows`'s 400-on-invalid.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{FromRef, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, Resource};
use helion_events::{topics, Event as BusEvent, EventBus};
use helion_registry::{Dataset, DatasetRef, Model, RegistryError, RegistryStore};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::{authz_check, AuthState, AuthenticatedPrincipal};
use crate::job_handlers::created_at_rfc3339;
use crate::rate_limit::RateLimiter;

/// Mirrors Go's `registryQueryRate`/`registryQueryBurst` (2 rps, burst 30).
/// `pub` + `#[allow(dead_code)]`: only the test constructor below wires
/// these today — the binary that assembles `RegistryApiState` for real is
/// Phase 6 wiring, not yet in this crate.
#[allow(dead_code)]
pub const REGISTRY_QUERY_RATE: f64 = 2.0;
#[allow(dead_code)]
pub const REGISTRY_QUERY_BURST: f64 = 30.0;

#[derive(Clone)]
pub struct RegistryApiState {
    pub registry: Arc<RegistryStore>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.audit != nil` guard.
    pub audit: Option<Arc<AuditLogger>>,
    /// `None` mirrors `s.eventBus != nil`.
    pub events: Option<Arc<EventBus>>,
    /// Per-subject token bucket, mirrors `registryQueryAllow` (#118).
    pub rate_limiter: Arc<RateLimiter>,
}

impl RegistryApiState {
    /// Runs the `registryQueryAllow` preflight for `principal`. Returns a
    /// 429 response if the caller's bucket is empty — same "reject before
    /// any further work" ordering as Go's `registryPreflight`.
    #[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
    fn rate_check(
        &self,
        principal: &helion_authz::Principal,
    ) -> Result<(), axum::response::Response> {
        if self.rate_limiter.allow(&principal.id()) {
            Ok(())
        } else {
            Err(error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "registry rate limit exceeded",
            ))
        }
    }
}

impl FromRef<RegistryApiState> for AuthState {
    fn from_ref(state: &RegistryApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: RegistryApiState) -> Router {
    Router::new()
        .route("/api/datasets", post(register_dataset).get(list_datasets))
        .route(
            "/api/datasets/{name}/{version}",
            get(get_dataset).delete(delete_dataset),
        )
        .route("/api/models", post(register_model).get(list_models))
        .route("/api/models/{name}/latest", get(latest_model))
        .route(
            "/api/models/{name}/{version}",
            get(get_model).delete(delete_model),
        )
        .with_state(state)
}

// ── Request / response types ────────────────────────────────────────────

#[derive(Deserialize)]
struct DatasetRegisterRequest {
    name: String,
    version: String,
    uri: String,
    #[serde(default)]
    size_bytes: i64,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Serialize)]
struct DatasetResponse {
    name: String,
    version: String,
    uri: String,
    size_bytes: i64,
    sha256: String,
    tags: HashMap<String, String>,
    created_at: String,
    created_by: String,
    owner_principal: String,
}

#[derive(Serialize)]
struct DatasetListResponse {
    datasets: Vec<DatasetResponse>,
    total: usize,
    page: usize,
    size: usize,
}

#[derive(Deserialize, Default, Clone)]
struct DatasetRefRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
}

#[derive(Serialize)]
struct DatasetRefResponse {
    #[serde(skip_serializing_if = "String::is_empty")]
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    version: String,
}

#[derive(Deserialize)]
struct ModelRegisterRequest {
    name: String,
    version: String,
    uri: String,
    #[serde(default)]
    framework: String,
    #[serde(default)]
    source_job_id: String,
    #[serde(default)]
    source_dataset: Option<DatasetRefRequest>,
    #[serde(default)]
    metrics: HashMap<String, f64>,
    #[serde(default)]
    size_bytes: i64,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Serialize)]
struct ModelResponse {
    name: String,
    version: String,
    uri: String,
    framework: String,
    source_job_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_dataset: Option<DatasetRefResponse>,
    metrics: HashMap<String, f64>,
    size_bytes: i64,
    sha256: String,
    tags: HashMap<String, String>,
    created_at: String,
    created_by: String,
    owner_principal: String,
}

#[derive(Serialize)]
struct ModelListResponse {
    models: Vec<ModelResponse>,
    total: usize,
    page: usize,
    size: usize,
}

#[derive(Deserialize, Default)]
struct PageQuery {
    page: Option<usize>,
    size: Option<usize>,
}

/// Mirrors `parsePageSize`: invalid/out-of-range values fall back to
/// defaults rather than erroring — see this module's doc comment.
fn parse_page_size(q: &PageQuery) -> (usize, usize) {
    let page = match q.page {
        Some(p) if p > 0 && p <= 10_000 => p,
        _ => 1,
    };
    let size = match q.size {
        Some(s) if s > 0 && s <= 100 => s,
        _ => 20,
    };
    (page, size)
}

#[derive(Deserialize, Default)]
struct SubmitQuery {
    #[serde(default)]
    dry_run: Option<String>,
}

/// Mirrors `ParseDryRunParam`.
fn parse_dry_run(q: &SubmitQuery) -> Result<bool, String> {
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

fn dataset_to_response(d: &Dataset) -> DatasetResponse {
    DatasetResponse {
        name: d.name.clone(),
        version: d.version.clone(),
        uri: d.uri.clone(),
        size_bytes: d.size_bytes,
        sha256: d.sha256.clone(),
        tags: d.tags.clone(),
        created_at: created_at_rfc3339(d.created_at_nanos),
        created_by: d.created_by.clone(),
        owner_principal: d.owner_principal.clone(),
    }
}

fn model_to_response(m: &Model) -> ModelResponse {
    ModelResponse {
        name: m.name.clone(),
        version: m.version.clone(),
        uri: m.uri.clone(),
        framework: m.framework.clone(),
        source_job_id: m.source_job_id.clone(),
        source_dataset: m
            .source_dataset
            .as_ref()
            .filter(|sd| !sd.name.is_empty() || !sd.version.is_empty())
            .map(|sd| DatasetRefResponse {
                name: sd.name.clone(),
                version: sd.version.clone(),
            }),
        metrics: m.metrics.clone(),
        size_bytes: m.size_bytes,
        sha256: m.sha256.clone(),
        tags: m.tags.clone(),
        created_at: created_at_rfc3339(m.created_at_nanos),
        created_by: m.created_by.clone(),
        owner_principal: m.owner_principal.clone(),
    }
}

fn registry_error_response(err: RegistryError, not_found_msg: &str) -> axum::response::Response {
    match err {
        RegistryError::NotFound => error_response(StatusCode::NOT_FOUND, not_found_msg),
        RegistryError::AlreadyExists => {
            error_response(StatusCode::CONFLICT, "already registered at this version")
        }
        RegistryError::Validation(e) => error_response(StatusCode::BAD_REQUEST, e.to_string()),
        RegistryError::Persistence(e) => {
            tracing::error!(error = %e, "registry persistence error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn dry_run_body<T: Serialize>(body: &T) -> serde_json::Value {
    let mut v = serde_json::to_value(body).expect("response serializes");
    if let Some(obj) = v.as_object_mut() {
        obj.insert("dry_run".to_string(), serde_json::Value::Bool(true));
    }
    v
}

fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

// ── Datasets ─────────────────────────────────────────────────────────────

async fn register_dataset(
    State(state): State<RegistryApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(q): Query<SubmitQuery>,
    Json(req): Json<DatasetRegisterRequest>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let dry_run = match parse_dry_run(&q) {
        Ok(d) => d,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };

    let owner_principal = principal.id();
    let d = Dataset {
        name: req.name,
        version: req.version,
        uri: req.uri,
        size_bytes: req.size_bytes,
        sha256: req.sha256,
        tags: req.tags,
        owner_principal: owner_principal.clone(),
        created_by: owner_principal.clone(),
        // Stamped here so a dry run reports a real time, as Go does; the store overwrites it.
        created_at_nanos: now_nanos(),
        ..Default::default()
    };

    if let Err(e) = helion_registry::validate_dataset(&d) {
        return error_response(StatusCode::BAD_REQUEST, e.to_string());
    }

    let write_res = Resource::dataset(format!("{}/{}", d.name, d.version), owner_principal.clone());
    if let Err(resp) = authz_check(&principal, Action::Write, &write_res) {
        return resp;
    }

    if dry_run {
        if let Some(audit) = &state.audit {
            let details = json!({
                "name": d.name, "version": d.version, "uri": d.uri,
                "size_bytes": d.size_bytes, "resource_owner": owner_principal,
            });
            if let Err(err) = audit.log(
                EventType::DatasetDryRun,
                &owner_principal,
                details,
                Some(&principal),
            ) {
                tracing::warn!(error = %err, "audit log dataset.dry_run failed");
            }
        }
        return (StatusCode::OK, Json(dry_run_body(&dataset_to_response(&d)))).into_response();
    }

    let registered = match state.registry.register_dataset(d) {
        Ok(d) => d,
        Err(err) => return registry_error_response(err, "dataset not found"),
    };

    if let Some(audit) = &state.audit {
        let details = json!({
            "name": registered.name, "version": registered.version, "uri": registered.uri,
            "size_bytes": registered.size_bytes, "resource_owner": owner_principal,
        });
        if let Err(err) = audit.log(
            EventType::DatasetRegister,
            &owner_principal,
            details,
            Some(&principal),
        ) {
            tracing::warn!(error = %err, "audit log dataset.registered failed");
        }
    }
    if let Some(bus) = &state.events {
        bus.publish(BusEvent::new(
            topics::DATASET_REGISTERED,
            json!({
                "name": registered.name, "version": registered.version, "uri": registered.uri,
                "actor": owner_principal, "size_bytes": registered.size_bytes,
            }),
        ));
    }

    (StatusCode::CREATED, Json(dataset_to_response(&registered))).into_response()
}

async fn get_dataset(
    State(state): State<RegistryApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path((name, version)): Path<(String, String)>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let d = match state.registry.get_dataset(&name, &version) {
        Ok(d) => d,
        Err(err) => return registry_error_response(err, "dataset not found"),
    };
    let res = Resource::dataset(format!("{name}/{version}"), d.owner_principal.clone())
        .with_shares(d.shares());
    if let Err(resp) = authz_check(&principal, Action::Read, &res) {
        return resp;
    }
    Json(dataset_to_response(&d)).into_response()
}

async fn list_datasets(
    State(state): State<RegistryApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(q): Query<PageQuery>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let (page, size) = parse_page_size(&q);
    const FETCH_SIZE: usize = 10_000;
    let (all, mut total) = match state.registry.list_datasets(1, FETCH_SIZE) {
        Ok(v) => v,
        Err(err) => return registry_error_response(err, "dataset not found"),
    };

    let permitted: Vec<&Dataset> = all
        .iter()
        .filter(|d| {
            let res = Resource::dataset(
                format!("{}/{}", d.name, d.version),
                d.owner_principal.clone(),
            )
            .with_shares(d.shares());
            helion_authz::allow(&principal, Action::Read, &res).is_ok()
        })
        .collect();
    if permitted.len() != all.len() {
        total = permitted.len();
    }

    let start = ((page - 1) * size).min(permitted.len());
    let end = (start + size).min(permitted.len());
    let datasets = permitted[start..end]
        .iter()
        .map(|d| dataset_to_response(d))
        .collect();

    Json(DatasetListResponse {
        datasets,
        total,
        page,
        size,
    })
    .into_response()
}

async fn delete_dataset(
    State(state): State<RegistryApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path((name, version)): Path<(String, String)>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let existing = match state.registry.get_dataset(&name, &version) {
        Ok(d) => d,
        Err(err) => return registry_error_response(err, "dataset not found"),
    };
    let res = Resource::dataset(
        format!("{name}/{version}"),
        existing.owner_principal.clone(),
    )
    .with_shares(existing.shares());
    if let Err(resp) = authz_check(&principal, Action::Delete, &res) {
        return resp;
    }
    if let Err(err) = state.registry.delete_dataset(&name, &version) {
        return registry_error_response(err, "dataset not found");
    }

    let actor = principal.id();
    if let Some(audit) = &state.audit {
        let details = json!({ "name": name, "version": version });
        if let Err(err) = audit.log(EventType::DatasetDeleted, &actor, details, Some(&principal)) {
            tracing::warn!(error = %err, "audit log dataset.deleted failed");
        }
    }
    if let Some(bus) = &state.events {
        bus.publish(BusEvent::new(
            topics::DATASET_DELETED,
            json!({ "name": name, "version": version, "actor": actor }),
        ));
    }
    StatusCode::NO_CONTENT.into_response()
}

// ── Models ───────────────────────────────────────────────────────────────

async fn register_model(
    State(state): State<RegistryApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(q): Query<SubmitQuery>,
    Json(req): Json<ModelRegisterRequest>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let dry_run = match parse_dry_run(&q) {
        Ok(d) => d,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };

    let owner_principal = principal.id();
    let m = Model {
        name: req.name,
        version: req.version,
        uri: req.uri,
        framework: req.framework,
        source_job_id: req.source_job_id,
        source_dataset: req.source_dataset.map(|sd| DatasetRef {
            name: sd.name,
            version: sd.version,
        }),
        metrics: req.metrics,
        size_bytes: req.size_bytes,
        sha256: req.sha256,
        tags: req.tags,
        owner_principal: owner_principal.clone(),
        created_by: owner_principal.clone(),
        // Stamped here so a dry run reports a real time, as Go does; the store overwrites it.
        created_at_nanos: now_nanos(),
        ..Default::default()
    };

    if let Err(e) = helion_registry::validate_model(&m) {
        return error_response(StatusCode::BAD_REQUEST, e.to_string());
    }

    let write_res = Resource::model(format!("{}/{}", m.name, m.version), owner_principal.clone());
    if let Err(resp) = authz_check(&principal, Action::Write, &write_res) {
        return resp;
    }

    if dry_run {
        if let Some(audit) = &state.audit {
            let details = json!({
                "name": m.name, "version": m.version, "uri": m.uri,
                "source_job_id": m.source_job_id, "resource_owner": owner_principal,
            });
            if let Err(err) = audit.log(
                EventType::ModelDryRun,
                &owner_principal,
                details,
                Some(&principal),
            ) {
                tracing::warn!(error = %err, "audit log model.dry_run failed");
            }
        }
        return (StatusCode::OK, Json(dry_run_body(&model_to_response(&m)))).into_response();
    }

    let registered = match state.registry.register_model(m) {
        Ok(m) => m,
        Err(err) => return registry_error_response(err, "model not found"),
    };

    if let Some(audit) = &state.audit {
        let details = json!({
            "name": registered.name, "version": registered.version, "uri": registered.uri,
            "source_job_id": registered.source_job_id, "resource_owner": owner_principal,
        });
        if let Err(err) = audit.log(
            EventType::ModelRegister,
            &owner_principal,
            details,
            Some(&principal),
        ) {
            tracing::warn!(error = %err, "audit log model.registered failed");
        }
    }
    if let Some(bus) = &state.events {
        let mut data = json!({
            "name": registered.name, "version": registered.version, "uri": registered.uri, "actor": owner_principal,
        });
        if !registered.source_job_id.is_empty() {
            data["source_job_id"] = json!(registered.source_job_id);
        }
        if let Some(sd) = &registered.source_dataset {
            if !sd.name.is_empty() {
                data["source_dataset"] = json!({ "name": sd.name, "version": sd.version });
            }
        }
        bus.publish(BusEvent::new(topics::MODEL_REGISTERED, data));
    }

    (StatusCode::CREATED, Json(model_to_response(&registered))).into_response()
}

async fn get_model(
    State(state): State<RegistryApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path((name, version)): Path<(String, String)>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let m = match state.registry.get_model(&name, &version) {
        Ok(m) => m,
        Err(err) => return registry_error_response(err, "model not found"),
    };
    let res = Resource::model(format!("{name}/{version}"), m.owner_principal.clone())
        .with_shares(m.shares());
    if let Err(resp) = authz_check(&principal, Action::Read, &res) {
        return resp;
    }
    Json(model_to_response(&m)).into_response()
}

async fn latest_model(
    State(state): State<RegistryApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(name): Path<String>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let m = match state.registry.latest_model(&name) {
        Ok(m) => m,
        Err(err) => return registry_error_response(err, "model not found"),
    };
    let res = Resource::model(
        format!("{}/{}", m.name, m.version),
        m.owner_principal.clone(),
    )
    .with_shares(m.shares());
    if let Err(resp) = authz_check(&principal, Action::Read, &res) {
        return resp;
    }
    Json(model_to_response(&m)).into_response()
}

async fn list_models(
    State(state): State<RegistryApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(q): Query<PageQuery>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let (page, size) = parse_page_size(&q);
    const FETCH_SIZE: usize = 10_000;
    let (all, mut total) = match state.registry.list_models(1, FETCH_SIZE) {
        Ok(v) => v,
        Err(err) => return registry_error_response(err, "model not found"),
    };

    let permitted: Vec<&Model> = all
        .iter()
        .filter(|m| {
            let res = Resource::model(
                format!("{}/{}", m.name, m.version),
                m.owner_principal.clone(),
            )
            .with_shares(m.shares());
            helion_authz::allow(&principal, Action::Read, &res).is_ok()
        })
        .collect();
    if permitted.len() != all.len() {
        total = permitted.len();
    }

    let start = ((page - 1) * size).min(permitted.len());
    let end = (start + size).min(permitted.len());
    let models = permitted[start..end]
        .iter()
        .map(|m| model_to_response(m))
        .collect();

    Json(ModelListResponse {
        models,
        total,
        page,
        size,
    })
    .into_response()
}

async fn delete_model(
    State(state): State<RegistryApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path((name, version)): Path<(String, String)>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let existing = match state.registry.get_model(&name, &version) {
        Ok(m) => m,
        Err(err) => return registry_error_response(err, "model not found"),
    };
    let res = Resource::model(
        format!("{name}/{version}"),
        existing.owner_principal.clone(),
    )
    .with_shares(existing.shares());
    if let Err(resp) = authz_check(&principal, Action::Delete, &res) {
        return resp;
    }
    if let Err(err) = state.registry.delete_model(&name, &version) {
        return registry_error_response(err, "model not found");
    }

    let actor = principal.id();
    if let Some(audit) = &state.audit {
        let details = json!({ "name": name, "version": version });
        if let Err(err) = audit.log(EventType::ModelDeleted, &actor, details, Some(&principal)) {
            tracing::warn!(error = %err, "audit log model.deleted failed");
        }
    }
    if let Some(bus) = &state.events {
        bus.publish(BusEvent::new(
            topics::MODEL_DELETED,
            json!({ "name": name, "version": version, "actor": actor }),
        ));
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
        RegistryApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let registry = Arc::new(RegistryStore::open(dir.path().join("registry")).unwrap());
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = RegistryApiState {
            registry,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: None,
            events: None,
            rate_limiter: Arc::new(RateLimiter::new(REGISTRY_QUERY_RATE, REGISTRY_QUERY_BURST)),
        };
        (dir, state, tokens)
    }

    async fn spawn(state: RegistryApiState) -> SocketAddr {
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
    async fn register_then_get_dataset_round_trips() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets"))
            .json(&json!({"name":"imagenet","version":"v1","uri":"s3://bucket/imagenet"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let resp = client
            .get(format!("http://{addr}/api/datasets/imagenet/v1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["name"], "imagenet");
        assert_eq!(body["owner_principal"], "user:alice");
    }

    #[tokio::test]
    async fn register_duplicate_dataset_conflicts() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);
        let body = json!({"name":"imagenet","version":"v1","uri":"s3://bucket/imagenet"});

        let resp = client
            .post(format!("http://{addr}/api/datasets"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let resp = client
            .post(format!("http://{addr}/api/datasets"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
    }

    #[tokio::test]
    async fn register_dataset_dry_run_does_not_persist() {
        let (_dir, state, tokens) = open_state();
        let registry = Arc::clone(&state.registry);
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets?dry_run=true"))
            .json(&json!({"name":"imagenet","version":"v1","uri":"s3://bucket/imagenet"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["dry_run"], true);
        assert!(registry.get_dataset("imagenet", "v1").is_err());
    }

    #[tokio::test]
    async fn get_missing_dataset_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .get(format!("http://{addr}/api/datasets/nope/v1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn non_owner_cannot_read_others_dataset() {
        let (_dir, state, tokens) = open_state();
        let owner_token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let other_token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        auth_client(&owner_token)
            .post(format!("http://{addr}/api/datasets"))
            .json(&json!({"name":"imagenet","version":"v1","uri":"s3://bucket/imagenet"}))
            .send()
            .await
            .unwrap();

        let resp = auth_client(&other_token)
            .get(format!("http://{addr}/api/datasets/imagenet/v1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn list_datasets_only_returns_caller_readable() {
        let (_dir, state, tokens) = open_state();
        let alice = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let bob = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        for (name, token) in [("a-ds", &alice), ("b-ds", &bob)] {
            auth_client(token)
                .post(format!("http://{addr}/api/datasets"))
                .json(&json!({"name": name, "version": "v1", "uri": "s3://bucket/x"}))
                .send()
                .await
                .unwrap();
        }

        let resp = auth_client(&alice)
            .get(format!("http://{addr}/api/datasets"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
        assert_eq!(body["datasets"][0]["name"], "a-ds");
    }

    #[tokio::test]
    async fn delete_dataset_then_get_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        client
            .post(format!("http://{addr}/api/datasets"))
            .json(&json!({"name":"imagenet","version":"v1","uri":"s3://bucket/imagenet"}))
            .send()
            .await
            .unwrap();

        let resp = client
            .delete(format!("http://{addr}/api/datasets/imagenet/v1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);

        let resp = client
            .get(format!("http://{addr}/api/datasets/imagenet/v1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn register_model_with_lineage_round_trips() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/models"))
            .json(&json!({
                "name": "resnet", "version": "v1", "uri": "s3://bucket/resnet",
                "source_dataset": {"name": "imagenet", "version": "v1"},
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["source_dataset"]["name"], "imagenet");
    }

    #[tokio::test]
    async fn latest_model_picks_chronologically_newest() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        for v in ["v2", "v1"] {
            client
                .post(format!("http://{addr}/api/models"))
                .json(&json!({"name": "resnet", "version": v, "uri": "s3://bucket/x"}))
                .send()
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }

        let resp = client
            .get(format!("http://{addr}/api/models/resnet/latest"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["version"], "v1");
    }

    #[tokio::test]
    async fn register_dataset_invalid_uri_is_400() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets"))
            .json(&json!({"name":"imagenet","version":"v1","uri":"http://bad"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn register_dataset_rejects_invalid_dry_run_value() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/api/datasets?dry_run=maybe"))
            .json(&json!({"name":"imagenet","version":"v1","uri":"s3://bucket/imagenet"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn submit_without_bearer_token_is_401() {
        let (_dir, state, _tokens) = open_state();
        let addr = spawn(state).await;
        let resp = reqwest::Client::new()
            .post(format!("http://{addr}/api/datasets"))
            .json(&json!({"name":"imagenet","version":"v1","uri":"s3://bucket/imagenet"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    /// Pins the per-subject `registryQueryAllow` limiter (#118), mirroring
    /// the Go `TestRegistry_RateLimit_ExcessReturns429` shape: burst is 30,
    /// so 100 GETs against the list endpoint must trip at least one 429.
    /// Without this test, a refactor that dropped the preflight check (or
    /// reordered it after handler logic) would leave every other registry
    /// test green since none of them exhaust the burst.
    #[tokio::test]
    async fn rate_limit_excess_returns_429() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let mut seen_429 = false;
        for _ in 0..100 {
            let resp = client
                .get(format!("http://{addr}/api/datasets"))
                .send()
                .await
                .unwrap();
            if resp.status() == 429 {
                seen_429 = true;
                break;
            }
        }
        assert!(
            seen_429,
            "expected at least one 429 after exhausting registryQueryAllow burst"
        );
    }

    const REST_TIME_BASE: i64 = 1_700_000_000_123_456_789;
    const REST_TIME_BASE_RFC3339: &str = "2023-11-14T22:13:20.123456789Z";

    #[test]
    fn rest_time_dataset_created_at() {
        let body = serde_json::to_value(dataset_to_response(&Dataset {
            created_at_nanos: REST_TIME_BASE,
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(body["created_at"], REST_TIME_BASE_RFC3339);
        assert!(body.get("created_at_nanos").is_none());

        let unset = serde_json::to_value(dataset_to_response(&Dataset {
            created_at_nanos: 0,
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(unset["created_at"], "0001-01-01T00:00:00Z");
    }

    #[test]
    fn rest_time_model_created_at() {
        let body = serde_json::to_value(model_to_response(&Model {
            created_at_nanos: REST_TIME_BASE,
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(body["created_at"], REST_TIME_BASE_RFC3339);
        assert!(body.get("created_at_nanos").is_none());

        let unset = serde_json::to_value(model_to_response(&Model {
            created_at_nanos: 0,
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(unset["created_at"], "0001-01-01T00:00:00Z");
    }

    #[tokio::test]
    async fn rest_time_dry_run_is_stamped() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        for path in ["datasets", "models"] {
            let before = time::OffsetDateTime::now_utc();
            let resp = client
                .post(format!("http://{addr}/api/{path}?dry_run=true"))
                .json(&json!({"name":"imagenet","version":"v1","uri":"s3://bucket/imagenet"}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            let body: serde_json::Value = resp.json().await.unwrap();
            let after = time::OffsetDateTime::now_utc();
            let created_at = time::OffsetDateTime::parse(
                body["created_at"].as_str().unwrap(),
                &time::format_description::well_known::Rfc3339,
            )
            .unwrap();
            assert!(before <= created_at && created_at <= after, "{path}");
        }
    }
}
