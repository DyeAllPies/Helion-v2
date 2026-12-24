//! Job log REST handler — ports `internal/api/handlers_logs.go`'s
//! `GET /jobs/{id}/logs` (`handleGetJobLogs`).
//!
//! A module of its own rather than a route on `job_handlers`' router
//! because its state carries the log store, which `JobApiState` does not.
//!
//! Like the Go original, the job is loaded before the log store is read so
//! the authz decision sees the authoritative owner and share list, and the
//! entries get a second, response-path secret scrub (feature 29) on top of
//! the write-time one, for chunks persisted before the job carried its
//! `secret_keys` list.
//!
//! One response holds one run's output, so that a retried or re-run job does
//! not read as one stream: `?run_id=` picks another run, `runs` lists those
//! stored.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{FromRef, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::get;
use axum::Router;
use helion_authz::{Action, Resource};
use helion_logstore::LogStore;
use helion_scheduler::store::JobStore;
use serde::Serialize;
use serde_json::json;

use crate::auth::{authz_check, AuthState, AuthenticatedPrincipal};
use crate::cluster_handlers::rfc3339_from_nanos;
use crate::job_handlers::error_response;

#[derive(Clone)]
pub struct LogApiState {
    pub jobs: Arc<JobStore>,
    pub auth: AuthState,
    pub log_store: Arc<dyn LogStore>,
}

impl FromRef<LogApiState> for AuthState {
    fn from_ref(state: &LogApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: LogApiState) -> Router {
    Router::new()
        .route("/jobs/{id}/logs", get(get_job_logs))
        .with_state(state)
}

/// Wire form of a log chunk. `timestamp` is RFC3339 because Go's
/// `LogEntry.Timestamp` is a `time.Time`; `helion_logstore::LogEntry`'s own
/// serde stays nanoseconds, since that is its on-disk format.
#[derive(Serialize)]
struct LogEntryResponse {
    job_id: String,
    seq: u64,
    data: String,
    timestamp: String,
}

async fn get_job_logs(
    State(state): State<LogApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(id): Path<String>,
    // A map rather than a typed struct so an unparsable or repeated `tail`
    // is ignored, as Go's `Atoi` fallback does, instead of answering 400.
    Query(params): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let tail = params
        .get("tail")
        .and_then(|t| t.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(0);

    let requested = params.get("run_id").and_then(|r| r.parse::<i64>().ok());

    // Go answers 404 for any `Get` error, so this does too.
    let job = match state.jobs.get(&id) {
        Ok(job) => job,
        Err(_) => return error_response(StatusCode::NOT_FOUND, "job not found"),
    };
    let resource = Resource::job(
        job.id.clone(),
        job.owner_principal.clone(),
        job.spec
            .as_ref()
            .and_then(|s| s.workflow_id.clone())
            .unwrap_or_default(),
    )
    .with_shares(job.shares());
    if let Err(resp) = authz_check(&principal, Action::Read, &resource) {
        return resp;
    }

    let entries = match state.log_store.get(&id) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::error!(job_id = %id, error = %err, "failed to retrieve logs");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to retrieve logs");
        }
    };

    // The same mark `stream_logs` files under, so a job in flight at the
    // upgrade, with no `run_id`, matches its own chunks. Those it stored
    // before the upgrade have run 0 and show under `?run_id=0`.
    let current = Some(crate::run_id(&job)).filter(|&r| r != 0);
    let shown =
        helion_logstore::select_run(entries, current, job.status().is_terminal(), requested);
    let mut entries = shown.entries;

    if tail > 0 && entries.len() > tail {
        entries.drain(..entries.len() - tail);
    }

    let spec = job.spec.clone().unwrap_or_default();
    if !spec.secret_keys.is_empty() {
        let values = collect_secret_values(&spec.env, &spec.secret_keys);
        for entry in &mut entries {
            entry.data = helion_logstore::scrub_chunk(&entry.data, &values);
        }
    }

    let entries: Vec<LogEntryResponse> = entries
        .into_iter()
        .map(|e| LogEntryResponse {
            job_id: e.job_id,
            seq: e.seq,
            data: e.data,
            timestamp: rfc3339_from_nanos(e.timestamp),
        })
        .collect();
    let total = entries.len();
    // Run ids are nanoseconds, more than a JavaScript number holds exactly.
    Json(json!({
        "job_id": id,
        "entries": entries,
        "total": total,
        "run_id": shown.run_id.to_string(),
        "runs": shown.runs.iter().map(i64::to_string).collect::<Vec<_>>(),
    }))
    .into_response()
}

/// Mirrors Go's `collectSecretValues`: `env[k]` for each declared secret
/// key, in declaration order, skipping keys that are unset or empty — an
/// unset secret has no value to scrub.
pub(crate) fn collect_secret_values(
    env: &HashMap<String, String>,
    secret_keys: &[String],
) -> Vec<String> {
    secret_keys
        .iter()
        .filter_map(|k| env.get(k).filter(|v| !v.is_empty()).cloned())
        .collect()
}
