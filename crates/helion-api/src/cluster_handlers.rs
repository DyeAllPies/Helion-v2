//! Cluster observation REST handlers — first slice of #86 (the
//! `internal/api` REST surface). Ports `internal/api/handlers_cluster.go`'s
//! `/healthz`, `/readyz`, and `/nodes` routes; `/metrics` and `/audit` are
//! left to a follow-up since they depend on subsystems (metrics provider,
//! audit log) this rewrite hasn't ported yet.
//!
//! Job/workflow CRUD (`handlers_jobs.go`, `handlers_workflows.go`) and the
//! WebSocket surface are separate, larger follow-ups — see #86's own
//! "split further" note.
//!
//! ## Authn (#92)
//!
//! `/healthz` and `/readyz` stay unauthenticated, matching the Go original
//! (probes need to work before a caller has a token). `/nodes` requires a
//! valid bearer token — `ResourceKind` has no `Node` variant in
//! `helion-authz`, so unlike `workflow_handlers` there's no per-resource
//! `authz_check` to add here, only the authentication gate `handleListNodes`
//! sits behind via `authMiddleware`.

use std::sync::Arc;

use axum::extract::{FromRef, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::get;
use axum::Router;
use helion_scheduler::registry::NodeRegistry;
use serde::Serialize;

use crate::auth::{AuthState, AuthenticatedPrincipal};

#[derive(Clone)]
pub struct ClusterApiState {
    pub registry: Arc<NodeRegistry>,
    pub auth: AuthState,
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

    let status_code = if ready { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    let body = ReadyzResponse {
        status: if ready { "ready" } else { "not_ready" },
        checks: ReadyzChecks { persistence, nodes },
    };
    (status_code, Json(body))
}

/// Mirrors `types.go`'s `NodeInfo`. `last_seen_nanos` is reported as raw
/// Unix nanoseconds (`null` if the node has never heartbeat) rather than an
/// RFC3339 string — this crate has no `chrono` dependency yet and adding
/// one for a single timestamp field isn't worth it for this slice.
#[derive(Serialize)]
struct NodeInfo {
    id: String,
    health: &'static str,
    last_seen_nanos: Option<i64>,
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
            health: if n.healthy(stale_after) { "healthy" } else { "unhealthy" },
            last_seen_nanos: n.last_seen_nanos,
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

#[cfg(test)]
mod tests {
    use super::*;
    use helion_scheduler::registry::HeartbeatCapacity;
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
        let store = Arc::new(helion_persistence::Store::open(auth_dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let token = tokens.generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY).unwrap();
        (auth_dir, ClusterApiState { registry, auth: AuthState { tokens } }, token)
    }

    fn auth_client(token: &str) -> reqwest::Client {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().expect("valid header value"),
        );
        reqwest::Client::builder().default_headers(headers).build().unwrap()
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
        let registry = Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/healthz")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn readyz_unready_with_no_nodes() {
        let dir = tempdir().unwrap();
        let registry = Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(resp.status(), 503);
    }

    #[tokio::test]
    async fn readyz_ready_once_a_node_is_registered() {
        let dir = tempdir().unwrap();
        let registry = Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        registry.register("node-1", "127.0.0.1:9000", HashMap::new(), None).unwrap();
        let (_auth_dir, state, _token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn list_nodes_requires_a_bearer_token() {
        let dir = tempdir().unwrap();
        let registry = Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, _token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = reqwest::get(format!("http://{addr}/nodes")).await.unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn list_nodes_reports_health_and_capacity() {
        let dir = tempdir().unwrap();
        let registry = Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        registry.register("node-1", "127.0.0.1:9000", HashMap::new(), None).unwrap();
        registry
            .handle_heartbeat(
                "node-1",
                2,
                HeartbeatCapacity { cpu_millicores: 4000, total_mem_bytes: 8_000_000_000, max_slots: 4, total_gpus: 0 },
            )
            .unwrap();
        let (_auth_dir, state, token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = auth_client(&token).get(format!("http://{addr}/nodes")).send().await.unwrap();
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
        let registry = Arc::new(NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).unwrap());
        let (_auth_dir, state, token) = auth_state(registry);
        let addr = spawn(state).await;

        let resp = auth_client(&token).get(format!("http://{addr}/nodes")).send().await.unwrap();
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 0);
        assert!(body["nodes"].as_array().unwrap().is_empty());
    }
}
