//! Live inference-service lookup and list — ports
//! `internal/api/handlers_services.go`'s `GET /api/services` and
//! `GET /api/services/{job_id}` to `helion-api`. Issue #109, unblocked once
//! `ServiceRegistry` (#104) and `ServiceEndpoint::owner_principal` (#107)
//! landed.
//!
//! Read-only by design, same rationale as the Go original: writes only
//! happen via the gRPC `ReportServiceEvent` path
//! ([`crate::coordinator_server`]), so a compromised HTTP surface cannot
//! forge upstream URLs.
//!
//! The lookup route uses a trailing wildcard (`/api/services/{*job_id}`,
//! mirroring Go's `{job_id...}`) rather than a single path segment: a
//! workflow-leaf service job's ID is `"<workflowID>/<jobName>"` (issue #39),
//! which a single-segment match would never match.

use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::get;
use axum::Router;
use helion_authz::{Action, Resource};
use helion_scheduler::service_registry::{ServiceEndpoint, ServiceRegistry};
use serde::Serialize;

use crate::auth::{authz_check, AuthState, AuthenticatedPrincipal};
use crate::cluster_handlers::rfc3339_from_nanos;

#[derive(Clone)]
pub struct ServiceApiState {
    /// `None` mirrors `s.services == nil` on the Go side — this deployment
    /// didn't opt into inference services, so the route 404s rather than
    /// panicking.
    pub services: Option<Arc<ServiceRegistry>>,
    pub auth: AuthState,
}

impl FromRef<ServiceApiState> for AuthState {
    fn from_ref(state: &ServiceApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: ServiceApiState) -> Router {
    Router::new()
        .route("/api/services", get(list_services))
        .route("/api/services/{*job_id}", get(get_service))
        .with_state(state)
}

#[derive(Serialize)]
struct ServiceEndpointResponse {
    job_id: String,
    node_id: String,
    node_address: String,
    port: u32,
    health_path: String,
    ready: bool,
    upstream_url: String,
    updated_at: String,
}

#[derive(Serialize)]
struct ServiceListResponse {
    services: Vec<ServiceEndpointResponse>,
    total: usize,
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

fn not_configured() -> axum::response::Response {
    error_response(
        StatusCode::NOT_FOUND,
        "service registry is not configured on this coordinator",
    )
}

/// Every live endpoint the caller may read. Filtering uses
/// `helion_authz::allow` rather than `authz_check`: a row left out is not a
/// denied request, so it must write no `authz_deny` audit event.
async fn list_services(
    State(state): State<ServiceApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
) -> axum::response::Response {
    let Some(services) = &state.services else {
        return not_configured();
    };
    let rows: Vec<ServiceEndpointResponse> = services
        .snapshot()
        .iter()
        .filter(|ep| {
            let res = Resource::service(ep.job_id.clone(), ep.owner_principal.clone());
            helion_authz::allow(&principal, Action::Read, &res).is_ok()
        })
        .map(to_response)
        .collect();
    Json(ServiceListResponse {
        total: rows.len(),
        services: rows,
    })
    .into_response()
}

async fn get_service(
    State(state): State<ServiceApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(job_id): Path<String>,
) -> axum::response::Response {
    let Some(services) = &state.services else {
        return not_configured();
    };
    if job_id.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "job_id is required");
    }
    let Some(ep) = services.get(&job_id) else {
        return error_response(StatusCode::NOT_FOUND, "no live service for this job");
    };

    // Feature 37 — per-service RBAC, same check the Go handler runs.
    if let Err(resp) = authz_check(
        &principal,
        Action::Read,
        &Resource::service(ep.job_id.clone(), ep.owner_principal.clone()),
    ) {
        return resp;
    }

    Json(to_response(&ep)).into_response()
}

fn to_response(ep: &ServiceEndpoint) -> ServiceEndpointResponse {
    let nanos = ep
        .updated_at
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    ServiceEndpointResponse {
        job_id: ep.job_id.clone(),
        node_id: ep.node_id.clone(),
        node_address: ep.address.clone(),
        port: ep.port,
        health_path: ep.health_path.clone(),
        ready: ep.ready,
        upstream_url: build_upstream_url(ep),
        updated_at: rfc3339_from_nanos(nanos - nanos.rem_euclid(1_000_000)),
    }
}

/// Mirrors `buildUpstreamURL`: stitches `address` (the "host:port" a node
/// registered at) + `port` into the canonical `http://` URL, keeping the
/// host component and substituting the service port. IPv6 literals are
/// re-wrapped in brackets when composing the final URL. On parse failure
/// (e.g. an unbracketed IPv6 literal, which is ambiguous without a port
/// delimiter) falls back to the raw address as host — the lookup will
/// likely 404 at the caller, but that beats emitting an unparseable URL.
fn build_upstream_url(ep: &ServiceEndpoint) -> String {
    let host = split_host(&ep.address).unwrap_or_else(|| ep.address.clone());
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("http://[{}]:{}{}", host, ep.port, ep.health_path)
    } else {
        format!("http://{}:{}{}", host, ep.port, ep.health_path)
    }
}

/// Splits a `"host:port"` (or bracketed `"[host]:port"`) string down to
/// just the host. Returns `None` when the split is ambiguous, e.g. an
/// unbracketed address with more than one colon.
fn split_host(address: &str) -> Option<String> {
    if let Some(rest) = address.strip_prefix('[') {
        let end = rest.find(']')?;
        return Some(rest[..end].to_string());
    }
    let mut parts = address.split(':');
    let host = parts.next()?;
    let _port = parts.next()?;
    if parts.next().is_some() || host.is_empty() {
        return None;
    }
    Some(host.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::time::SystemTime;

    fn endpoint(job_id: &str, address: &str, owner: &str) -> ServiceEndpoint {
        ServiceEndpoint {
            job_id: job_id.to_string(),
            node_id: "node-1".to_string(),
            address: address.to_string(),
            port: 8080,
            health_path: "/healthz".to_string(),
            ready: true,
            updated_at: SystemTime::now(),
            owner_principal: owner.to_string(),
        }
    }

    #[test]
    fn build_upstream_url_ipv4() {
        let ep = endpoint("job-1", "10.0.0.5:9090", "");
        assert_eq!(build_upstream_url(&ep), "http://10.0.0.5:8080/healthz");
    }

    #[test]
    fn build_upstream_url_bracketed_ipv6() {
        let ep = endpoint("job-1", "[::1]:9090", "");
        assert_eq!(build_upstream_url(&ep), "http://[::1]:8080/healthz");
    }

    #[test]
    fn build_upstream_url_falls_back_on_ambiguous_address() {
        let ep = endpoint("job-1", "not a host port pair", "");
        assert_eq!(
            build_upstream_url(&ep),
            "http://not a host port pair:8080/healthz"
        );
    }

    #[test]
    fn split_host_handles_hostname() {
        assert_eq!(
            split_host("example.internal:443"),
            Some("example.internal".to_string())
        );
    }

    #[test]
    fn split_host_rejects_unbracketed_ipv6() {
        // ambiguous without brackets: more than one colon, no way to find the port boundary
        assert_eq!(split_host("::1:9090"), None);
    }

    // ── Handler-level tests ──────────────────────────────────────────────

    fn open_state(
        services: Option<Arc<ServiceRegistry>>,
    ) -> (
        tempfile::TempDir,
        ServiceApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = ServiceApiState {
            services,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
        };
        (dir, state, tokens)
    }

    async fn spawn(state: ServiceApiState) -> SocketAddr {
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
    async fn get_service_returns_404_when_registry_not_configured() {
        let (_dir, state, tokens) = open_state(None);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/api/services/job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        // A wrong path also answers 404, so the message is what shows the
        // handler ran.
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(
            body["error"],
            "service registry is not configured on this coordinator"
        );
    }

    #[tokio::test]
    async fn get_service_returns_404_for_unknown_job() {
        let registry = Arc::new(ServiceRegistry::new());
        let (_dir, state, tokens) = open_state(Some(registry));
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/api/services/job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "no live service for this job");
    }

    #[tokio::test]
    async fn get_service_denies_non_owner_non_admin_caller() {
        let registry = Arc::new(ServiceRegistry::new());
        registry.upsert(endpoint("job-1", "10.0.0.5:9090", "user:alice"));
        let (_dir, state, tokens) = open_state(Some(registry));
        let token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/api/services/job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn get_service_returns_endpoint_for_owner() {
        let registry = Arc::new(ServiceRegistry::new());
        registry.upsert(endpoint("job-1", "10.0.0.5:9090", "user:alice"));
        let (_dir, state, tokens) = open_state(Some(registry));
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/api/services/job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["job_id"], "job-1");
        assert_eq!(body["upstream_url"], "http://10.0.0.5:8080/healthz");
    }

    #[tokio::test]
    async fn get_service_supports_workflow_leaf_job_id_with_slash() {
        let registry = Arc::new(ServiceRegistry::new());
        registry.upsert(endpoint("wf-1/leaf", "10.0.0.5:9090", "user:alice"));
        let (_dir, state, tokens) = open_state(Some(registry));
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/api/services/wf-1/leaf"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["job_id"], "wf-1/leaf");
    }

    #[tokio::test]
    async fn get_service_without_bearer_token_is_401() {
        let registry = Arc::new(ServiceRegistry::new());
        registry.upsert(endpoint("job-1", "10.0.0.5:9090", "user:alice"));
        let (_dir, state, _tokens) = open_state(Some(registry));
        let addr = spawn(state).await;

        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/api/services/job-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    /// Lists as `subject` with `role` against a registry holding `job-a`
    /// (owned by alice) and `job-b` (owned by bob).
    async fn list_two_owners(subject: &str, role: &str) -> serde_json::Value {
        let registry = Arc::new(ServiceRegistry::new());
        registry.upsert(endpoint("job-a", "10.0.0.5:9090", "user:alice"));
        registry.upsert(endpoint("job-b", "10.0.0.6:9090", "user:bob"));
        let (_dir, state, tokens) = open_state(Some(registry));
        let token = tokens
            .generate_token(subject, role, helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;

        let resp = auth_client(&token)
            .get(format!("http://{addr}/api/services"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        resp.json().await.unwrap()
    }

    #[tokio::test]
    async fn list_services_returns_only_readable_rows() {
        let body = list_two_owners("alice", "user").await;
        assert_eq!(body["total"], 1);
        let rows = body["services"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["job_id"], "job-a");
    }

    #[tokio::test]
    async fn list_services_shows_admin_every_row() {
        let body = list_two_owners("root", "admin").await;
        assert_eq!(body["total"], 2);
        assert_eq!(body["services"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn list_services_is_empty_or_404() {
        for (services, status, want) in [
            (
                Some(Arc::new(ServiceRegistry::new())),
                200_u16,
                serde_json::json!({"services": [], "total": 0}),
            ),
            (
                None,
                404,
                serde_json::json!({
                    "error": "service registry is not configured on this coordinator"
                }),
            ),
        ] {
            let (_dir, state, tokens) = open_state(services);
            let token = tokens
                .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
                .unwrap();
            let addr = spawn(state).await;

            let resp = auth_client(&token)
                .get(format!("http://{addr}/api/services"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), status);
            let body: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(body, want);
        }
    }

    #[test]
    fn updated_at_is_rfc3339_with_millis() {
        let mut ep = endpoint("job-1", "10.0.0.5:9090", "");
        ep.updated_at =
            SystemTime::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 123_456_789);
        assert_eq!(to_response(&ep).updated_at, "2023-11-14T22:13:20.123Z");
    }
}
