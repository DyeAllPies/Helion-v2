//! Registered compute-backend names (#61): `GET /backends`.
//!
//! Names only. The dashboard cannot learn which backends a coordinator
//! has configured otherwise, and a submit form needs the list to offer a
//! choice. Any authenticated principal may read it, the same class as
//! `GET /nodes`: the names are non-secret registry data. The response
//! never carries an endpoint, a credential or a job handle, and
//! `ComputeBackend` gains no method for it, so
//! `BackendRegistry::names()` is the only data source.

use axum::{extract::State, response::Json, routing::get, Router};
use serde::Serialize;

use crate::auth::AuthenticatedPrincipal;
use crate::job_handlers::JobApiState;

#[derive(Serialize)]
struct BackendListResponse {
    backends: Vec<String>,
    total: usize,
}

pub(crate) fn routes() -> Router<JobApiState> {
    Router::new().route("/backends", get(list_backends))
}

async fn list_backends(
    State(state): State<JobApiState>,
    AuthenticatedPrincipal(_principal): AuthenticatedPrincipal,
) -> Json<BackendListResponse> {
    let backends = state.backends.names();
    let total = backends.len();
    Json(BackendListResponse { backends, total })
}
