//! WebSocket handlers — ports `internal/api/handlers_ws.go`'s `/ws/events`
//! (live event-bus fan-out) and `/ws/jobs/{id}/logs` (not-yet-implemented
//! stub, same as the Go original) routes, split out of #90.
//!
//! Both routes use the same first-message auth handshake as the Go
//! original (`wsAuthenticateConn`): the connection is upgraded before
//! authentication, then the client must send `{"type":"auth","token":".."}`
//! as its first frame. The server replies `{"type":"auth_ok"}` and
//! continues, or `{"type":"auth_error",...}` followed by a close frame
//! (code 4001) on failure. This keeps bearer tokens out of the URL/query
//! string, unlike [`crate::auth::AuthenticatedPrincipal`]'s header-based
//! extractor, which can't run before the WebSocket upgrade completes.
//!
//! `/ws/events` is admin only: the bus carries every owner's events, job
//! output included, and the route filters nothing by owner. After the token
//! check and before `auth_ok` it applies the admin authz check and the
//! WebAuthn tier; a caller who is not an admin gets `auth_error`
//! (`code: admin_required`) and close code 4003.
//!
//! `/ws/metrics` (#116) ports `handleMetricsStream`: after auth, pushes a
//! `helion-metrics::ClusterMetrics` snapshot every 5 seconds, same interval
//! as the Go original's `time.NewTicker(5 * time.Second)`. Unlike the Go
//! version, which relies solely on `WriteJSON` failing to detect a
//! disconnect (it never reads after auth), this also polls `socket.recv()`
//! in the same `tokio::select!`, consistent with `handle_event_stream`'s
//! existing fan-out shape in this file.
//!
//! ## Narrower than the Go original
//!
//! No `DisableAuth`/`tokenManager == nil` bypass branch — mirrors
//! `auth.rs`'s doc comment: every connection must complete the auth
//! handshake.
//!
//! The first-frame auth also enforces the feature-33 cert-CN binding
//! (`check_cert_binding`, same as the REST extractors) against the
//! `Option<VerifiedPeerCert>` extension the mTLS layer stamps. Go's
//! `wsAuthenticateConn` never reads `RequiredCN`, so this is stricter than Go.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRef, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use helion_audit::Logger as AuditLogger;
use helion_authz::{Action, Resource};
use helion_events::EventBus;
use helion_metrics::{
    ClusterMetrics, JobCounter, JobStatusKind, NodeCounter, Provider as MetricsProvider,
};
use helion_scheduler::registry::NodeRegistry;
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::JobStore;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

use crate::auth::{
    authz_check, capture_auth_audit, check_cert_binding, principal_from_claims,
    webauthn_tier_check, with_captured_auth_audit, AuthAuditContext, AuthState,
};
use crate::cluster_handlers::MetricsResponse;
use crate::mtls::{MaybeVerifiedPeerCert, VerifiedPeerCert};

#[derive(Clone)]
pub struct WsApiState {
    pub jobs: Arc<JobStore>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.eventBus == nil` guard —
    /// `/ws/events` responds 501 until a bus is wired in.
    pub event_bus: Option<EventBus>,
    /// `None` mirrors the Go original's `s.metrics != nil` guard —
    /// `/ws/metrics` responds 501 until a node registry is wired in
    /// (`jobs` above is always present, so this is the only piece needed
    /// to build a `helion_metrics::Provider`, same split as
    /// `cluster_handlers::ClusterApiState`).
    pub registry: Option<Arc<NodeRegistry>>,
    /// Where `/ws/events` records a WebAuthn-tier miss. `None` records nothing.
    pub audit: Option<Arc<AuditLogger>>,
    /// WebAuthn enforcement tier (feature 34) for the admin-only `/ws/events`.
    pub webauthn_tier: helion_webauthn::Tier,
}

/// Adapts [`JobStore`] to [`JobCounter`]. See `cluster_handlers`'s
/// identical adapter — duplicated rather than shared because the two
/// crates' state structs hold the store differently and neither module
/// depends on the other.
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

impl FromRef<WsApiState> for AuthState {
    fn from_ref(state: &WsApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: WsApiState) -> Router {
    Router::new()
        .route("/ws/jobs/{id}/logs", get(handle_job_log_stream))
        .route("/ws/events", get(handle_event_stream))
        .route("/ws/metrics", get(handle_metrics_stream))
        .with_state(state)
}

#[derive(Deserialize)]
struct WsAuthMsg {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    token: String,
}

/// Mirrors `wsAuthenticateConn`: [`verify_first_frame`], then `auth_ok`.
async fn authenticate(
    socket: &mut WebSocket,
    auth: &AuthState,
    peer_cert: Option<&VerifiedPeerCert>,
) -> Option<helion_auth::Claims> {
    let claims = verify_first_frame(socket, auth, peer_cert).await?;
    let _ = socket.send(text_json(json!({"type": "auth_ok"}))).await;
    Some(claims)
}

/// Reads the first frame and validates it as an auth frame, without replying
/// `auth_ok`, so that a route with an authorization check can refuse first.
/// Returns the token's claims on success (caller should continue using
/// `socket`), `None` on failure (caller should stop — the close frame has
/// already been sent). Also enforces the token's cert-CN binding against the
/// connection's verified peer cert.
async fn verify_first_frame(
    socket: &mut WebSocket,
    auth: &AuthState,
    peer_cert: Option<&VerifiedPeerCert>,
) -> Option<helion_auth::Claims> {
    let Some(Ok(Message::Text(raw))) = socket.recv().await else {
        return None;
    };

    let parsed: Result<WsAuthMsg, _> = serde_json::from_str(&raw);
    let Ok(msg) = parsed else {
        return reject(socket, "invalid auth frame").await;
    };
    if msg.kind != "auth" || msg.token.is_empty() {
        return reject(socket, "invalid auth frame").await;
    }

    let claims = match auth.tokens.validate_token(&msg.token) {
        Ok(claims) => claims,
        Err(err) => {
            tracing::warn!(error = %err, "ws token validation failed");
            return reject(socket, "authentication failed").await;
        }
    };
    if check_cert_binding(&claims, peer_cert).is_err() {
        return reject(socket, "authentication failed").await;
    }

    Some(claims)
}

/// Go's `wsAdmitAdmin`: the admin authz check and the WebAuthn tier, applied to
/// a socket whose token arrived after the upgrade. On refusal the `auth_error`
/// and close frames have been sent. `captured` carries the request's audit
/// context into the upgrade task, so the `authz_deny` row is written.
async fn admit_admin(
    socket: &mut WebSocket,
    state: &WsApiState,
    claims: &helion_auth::Claims,
    peer_cert: Option<&VerifiedPeerCert>,
    captured: Option<AuthAuditContext>,
) -> bool {
    let principal = principal_from_claims(claims, peer_cert);
    let denied = with_captured_auth_audit(captured, || {
        authz_check(&principal, Action::Admin, &Resource::system()).is_err()
    });
    if denied {
        let _ = socket
            .send(text_json(json!({
                "type": "auth_error",
                "message": "forbidden",
                "code": "admin_required",
            })))
            .await;
        let _ = socket
            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                code: 4003,
                reason: "forbidden".into(),
            })))
            .await;
        return false;
    }
    let refused = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &claims.auth_method,
        "/ws/events",
    )
    .await
    .is_err();
    if refused {
        reject(socket, "WebAuthn-backed JWT required").await;
        return false;
    }
    true
}

async fn reject(socket: &mut WebSocket, message: &str) -> Option<helion_auth::Claims> {
    let _ = socket
        .send(text_json(json!({"type": "auth_error", "message": message})))
        .await;
    let _ = socket
        .send(Message::Close(Some(axum::extract::ws::CloseFrame {
            code: 4001,
            reason: message.to_string().into(),
        })))
        .await;
    None
}

fn text_json(value: serde_json::Value) -> Message {
    Message::Text(value.to_string().into())
}

/// Does not look the job up, so it tells no caller which job ids exist. An
/// implementation that streams output must authenticate first, then answer a
/// missing job and one the caller may not read ([`Action::Read`] on the job
/// resource) identically.
async fn handle_job_log_stream(
    State(state): State<WsApiState>,
    MaybeVerifiedPeerCert(peer_cert): MaybeVerifiedPeerCert,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    ws.on_upgrade(move |mut socket| async move {
        if authenticate(&mut socket, &state.auth, peer_cert.as_ref())
            .await
            .is_none()
        {
            return;
        }

        // Real-time log streaming needs a gRPC server-streaming back-channel
        // from node agents, same as the Go original — not implemented yet.
        let _ = socket
            .send(text_json(json!({
                "type": "error",
                "message": "log streaming is not yet implemented",
            })))
            .await;
        let _ = socket
            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                code: axum::extract::ws::close_code::AWAY,
                reason: "not implemented".into(),
            })))
            .await;
    })
}

#[derive(Deserialize)]
struct WsSubscribeMsg {
    #[serde(default)]
    subscribe: Vec<String>,
}

async fn handle_event_stream(
    State(state): State<WsApiState>,
    MaybeVerifiedPeerCert(peer_cert): MaybeVerifiedPeerCert,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    let Some(bus) = state.event_bus.clone() else {
        return (StatusCode::NOT_IMPLEMENTED, "event system not enabled").into_response();
    };

    // The upgrade task does not see the request's task-local.
    let captured = capture_auth_audit();

    ws.on_upgrade(move |mut socket| async move {
        let peer_cert = peer_cert.as_ref();
        let Some(claims) = verify_first_frame(&mut socket, &state.auth, peer_cert).await else {
            return;
        };
        if !admit_admin(&mut socket, &state, &claims, peer_cert, captured).await {
            return;
        }
        let _ = socket.send(text_json(json!({"type": "auth_ok"}))).await;

        let Some(Ok(Message::Text(raw))) = socket.recv().await else {
            return;
        };
        let topics: Vec<String> = match serde_json::from_str::<WsSubscribeMsg>(&raw) {
            Ok(msg) if !msg.subscribe.is_empty() => msg.subscribe,
            _ => {
                let _ = socket
                    .send(text_json(json!({
                        "type": "error",
                        "message": "send {\"subscribe\":[\"topic.*\"]}",
                    })))
                    .await;
                return;
            }
        };

        let mut sub = bus.subscribe(topics);
        if socket
            .send(text_json(json!({"type": "subscribed"})))
            .await
            .is_err()
        {
            return;
        }

        loop {
            tokio::select! {
                event = sub.recv() => {
                    let Some(event) = event else { return };
                    let Ok(payload) = serde_json::to_string(&event) else { continue };
                    if socket.send(Message::Text(payload.into())).await.is_err() {
                        return;
                    }
                }
                msg = socket.recv() => {
                    if msg.is_none() {
                        return;
                    }
                }
            }
        }
    })
}

/// Mirrors `handleMetricsStream`: after auth, pushes a `ClusterMetrics`
/// snapshot every 5 seconds until the client disconnects. 501s when no
/// registry is wired, matching the REST `/metrics` handler's guard.
async fn handle_metrics_stream(
    State(state): State<WsApiState>,
    MaybeVerifiedPeerCert(peer_cert): MaybeVerifiedPeerCert,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    let Some(registry) = state.registry.clone() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "metrics provider not configured",
        )
            .into_response();
    };

    ws.on_upgrade(move |mut socket| async move {
        if authenticate(&mut socket, &state.auth, peer_cert.as_ref())
            .await
            .is_none()
        {
            return;
        }

        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let jobs_counter = JobStoreCounter(&state.jobs);
                    let nodes_counter = NodeRegistryCounter(&registry);
                    let provider = MetricsProvider::new(&jobs_counter, &nodes_counter);
                    let now_nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos() as i64)
                        .unwrap_or(0);
                    let metrics: ClusterMetrics = provider.cluster_metrics(now_nanos);
                    let Ok(payload) = serde_json::to_string(&MetricsResponse::from(metrics))
                    else {
                        continue;
                    };
                    if socket.send(Message::Text(payload.into())).await.is_err() {
                        return;
                    }
                }
                msg = socket.recv() => {
                    if msg.is_none() {
                        return;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthState;
    use futures_util::{SinkExt, StreamExt};
    use helion_auth::TokenManager;
    use helion_scheduler::registry::RegisterAuth;
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message as TMessage;

    fn open_store() -> (tempfile::TempDir, Arc<JobStore>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = JobStore::open(dir.path().join("db")).expect("open");
        (dir, Arc::new(store))
    }

    fn token_manager(dir: &std::path::Path) -> Arc<TokenManager> {
        let store = Arc::new(helion_persistence::Store::open(dir.join("auth-db")).expect("open"));
        Arc::new(TokenManager::new(store, None).expect("token manager"))
    }

    async fn spawn(state: WsApiState) -> std::net::SocketAddr {
        let app = router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    async fn spawn_with_peer(
        state: WsApiState,
        peer: Option<VerifiedPeerCert>,
    ) -> std::net::SocketAddr {
        let app = router(state).layer(axum::Extension(peer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    /// Connects to the job-log route, sends a cert-bound (`alice@ops`) token
    /// as the first frame, and returns the socket.
    async fn connect_bound(
        peer: Option<VerifiedPeerCert>,
    ) -> (
        tempfile::TempDir,
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        jobs.submit("job-1").unwrap();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token_with_cn("alice", "admin", "alice@ops", Duration::from_secs(60))
            .unwrap();
        let state = WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: None,
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        let addr = spawn_with_peer(state, peer).await;

        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/job-1/logs"))
                .await
                .unwrap();
        ws.send(TMessage::Text(
            json!({"type": "auth", "token": token}).to_string(),
        ))
        .await
        .unwrap();
        // Keep the job store's tempdir alive for the connection's lifetime.
        std::mem::forget(_jdir);
        (dir, ws)
    }

    async fn assert_auth_refused(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) {
        let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let body: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(body["type"], "auth_error");
        assert_eq!(body["message"], "authentication failed");
        let TMessage::Close(Some(frame)) = ws.next().await.unwrap().unwrap() else {
            panic!("expected a close frame with a code");
        };
        assert_eq!(u16::from(frame.code), 4001);
    }

    #[tokio::test]
    async fn ws_rejects_cert_bound_token_without_cert() {
        let (_dir, mut ws) = connect_bound(None).await;
        assert_auth_refused(&mut ws).await;
    }

    #[tokio::test]
    async fn ws_rejects_cert_bound_token_with_other_cn() {
        let peer = VerifiedPeerCert {
            cn: "mallory@ops".into(),
            serial_hex: "deadbeef".into(),
        };
        let (_dir, mut ws) = connect_bound(Some(peer)).await;
        assert_auth_refused(&mut ws).await;
    }

    #[tokio::test]
    async fn ws_accepts_cert_bound_token_with_matching_cert() {
        let peer = VerifiedPeerCert {
            cn: "alice@ops".into(),
            serial_hex: "deadbeef".into(),
        };
        let (_dir, mut ws) = connect_bound(Some(peer)).await;
        assert!(ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .contains("auth_ok"));
        assert!(ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .contains("not yet implemented"));
    }

    #[tokio::test]
    async fn ws_accepts_unbound_token_without_cert() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        jobs.submit("job-1").unwrap();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token("user-1", "user", Duration::from_secs(60))
            .unwrap();
        let state = WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: None,
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        let addr = spawn_with_peer(state, None).await;

        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/job-1/logs"))
                .await
                .unwrap();
        ws.send(TMessage::Text(
            json!({"type": "auth", "token": token}).to_string(),
        ))
        .await
        .unwrap();
        assert!(ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .contains("auth_ok"));
    }

    #[tokio::test]
    async fn job_log_stream_sends_not_implemented_after_auth() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        jobs.submit("job-1").unwrap();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token("user-1", "user", Duration::from_secs(60))
            .unwrap();
        let state = WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: None,
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        let addr = spawn(state).await;

        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/job-1/logs"))
                .await
                .unwrap();
        ws.send(TMessage::Text(
            json!({"type": "auth", "token": token}).to_string(),
        ))
        .await
        .unwrap();
        let auth_ok = ws.next().await.unwrap().unwrap();
        assert!(auth_ok.into_text().unwrap().contains("auth_ok"));

        let err_msg = ws.next().await.unwrap().unwrap();
        assert!(err_msg.into_text().unwrap().contains("not yet implemented"));
    }

    #[tokio::test]
    async fn job_log_stream_rejects_bad_token() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        jobs.submit("job-1").unwrap();
        let tokens = token_manager(dir.path());
        let state = WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: None,
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        let addr = spawn(state).await;

        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/job-1/logs"))
                .await
                .unwrap();
        ws.send(TMessage::Text(
            json!({"type": "auth", "token": "garbage"}).to_string(),
        ))
        .await
        .unwrap();
        let err = ws.next().await.unwrap().unwrap();
        assert!(err.into_text().unwrap().contains("auth_error"));
        let close = ws.next().await.unwrap().unwrap();
        assert!(matches!(close, TMessage::Close(_)));
    }

    /// What a caller of the job-log route sees for `id`: the upgrade status,
    /// then every frame up to and including the close frame.
    async fn job_log_transcript(addr: std::net::SocketAddr, id: &str, token: &str) -> Vec<String> {
        let url = format!("ws://{addr}/ws/jobs/{id}/logs");
        let (mut ws, response) = match tokio_tungstenite::connect_async(url).await {
            Ok(connected) => connected,
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                return vec![format!("status {}", response.status())];
            }
            Err(err) => panic!("{id}: {err:?}"),
        };
        let mut seen = vec![format!("status {}", response.status())];
        ws.send(TMessage::Text(
            json!({"type": "auth", "token": token}).to_string(),
        ))
        .await
        .unwrap();
        loop {
            let frame = next_frame(&mut ws).await;
            seen.push(format!("{frame:?}"));
            if frame.is_close() {
                return seen;
            }
        }
    }

    #[tokio::test]
    async fn job_log_stream_answers_existing_and_missing_jobs_alike() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        jobs.submit("job-1").unwrap();
        assert!(jobs.get("no-such-job").is_err());
        let tokens = token_manager(dir.path());
        let valid = tokens
            .generate_token("user-1", "user", Duration::from_secs(60))
            .unwrap();
        let addr = spawn(WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: None,
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        })
        .await;

        for (token, frames) in [(valid.as_str(), 3), ("garbage", 2)] {
            let existing = job_log_transcript(addr, "job-1", token).await;
            let missing = job_log_transcript(addr, "no-such-job", token).await;
            // The upgrade status plus the frames, so the two cannot match by
            // both being refused before the handshake.
            assert_eq!(existing.len(), 1 + frames, "{existing:?}");
            assert_eq!(existing, missing);
        }
    }

    #[tokio::test]
    async fn event_stream_501_without_bus() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let state = WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: None,
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        let addr = spawn(state).await;

        let err = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/events"))
            .await
            .unwrap_err();
        let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
            panic!("expected an HTTP handshake rejection, got {err:?}");
        };
        assert_eq!(resp.status(), 501);
    }

    #[tokio::test]
    async fn event_stream_delivers_matching_events() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token("root", "admin", Duration::from_secs(60))
            .unwrap();
        let bus = EventBus::new(0);
        let state = WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: Some(bus.clone()),
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        let addr = spawn(state).await;

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/events"))
            .await
            .unwrap();
        ws.send(TMessage::Text(
            json!({"type": "auth", "token": token}).to_string(),
        ))
        .await
        .unwrap();
        assert!(ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .contains("auth_ok"));

        ws.send(TMessage::Text(json!({"subscribe": ["job.*"]}).to_string()))
            .await
            .unwrap();
        assert!(ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .contains("subscribed"));

        // Give the subscription a beat to register before publishing.
        tokio::time::sleep(Duration::from_millis(20)).await;
        bus.publish(helion_events::Event::new(
            "job.completed",
            json!({"job_id": "1"}),
        ));

        let received = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(received.contains("job.completed"));
    }

    #[tokio::test]
    async fn event_stream_delivers_job_log_to_admins() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token("root", "admin", Duration::from_secs(60))
            .unwrap();
        let bus = EventBus::new(0);
        let addr = spawn(events_state(jobs, tokens, bus.clone())).await;

        let mut ws = dial_events(addr, &token).await;
        assert!(next_text(&mut ws).await.contains("auth_ok"));
        ws.send(TMessage::Text(json!({"subscribe": ["*"]}).to_string()))
            .await
            .unwrap();
        assert!(next_text(&mut ws).await.contains("subscribed"));

        bus.publish(helion_events::Event::new(
            helion_events::topics::JOB_LOG,
            json!({"job_id": "1"}),
        ));
        assert!(next_text(&mut ws).await.contains("job.log"));
    }

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    fn events_state(jobs: Arc<JobStore>, tokens: Arc<TokenManager>, bus: EventBus) -> WsApiState {
        WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: Some(bus),
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        }
    }

    /// Connects to `/ws/events` and sends the auth frame.
    async fn dial_events(addr: std::net::SocketAddr, token: &str) -> Client {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/events"))
            .await
            .unwrap();
        ws.send(TMessage::Text(
            json!({"type": "auth", "token": token}).to_string(),
        ))
        .await
        .unwrap();
        ws
    }

    async fn next_frame(ws: &mut Client) -> TMessage {
        tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("no frame")
            .unwrap()
            .unwrap()
    }

    async fn next_text(ws: &mut Client) -> String {
        next_frame(ws).await.into_text().unwrap()
    }

    async fn send_subscribe(ws: &mut Client) {
        ws.send(TMessage::Text(json!({"subscribe": ["*"]}).to_string()))
            .await
            .unwrap();
    }

    /// Fails as soon as anything has subscribed to `bus`, watching for about
    /// 200 ms. A subscription dropped at once still counts.
    async fn assert_stays_unsubscribed(bus: &EventBus, context: &str) {
        for _ in 0..20 {
            assert_eq!(bus.subscriptions_made(), 0, "{context}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn event_stream_refuses_non_admin_roles() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let bus = EventBus::new(0);
        let addr = spawn(events_state(jobs, tokens.clone(), bus.clone())).await;

        for role in ["user", "job", "node", "viewer"] {
            let token = tokens
                .generate_token("caller", role, Duration::from_secs(60))
                .unwrap();
            let mut ws = dial_events(addr, &token).await;
            // Sent before any read, so it is waiting if the handler goes on.
            send_subscribe(&mut ws).await;

            let body: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
            assert_eq!(body["type"], "auth_error", "{role}");
            assert_eq!(body["message"], "forbidden", "{role}");
            assert_eq!(body["code"], "admin_required", "{role}");
            let TMessage::Close(Some(frame)) = next_frame(&mut ws).await else {
                panic!("{role}: expected a close frame with a code");
            };
            assert_eq!(u16::from(frame.code), 4003, "{role}");

            assert_stays_unsubscribed(&bus, role).await;
            bus.publish(helion_events::Event::new(
                "job.completed",
                json!({"job_id": "1"}),
            ));
            let after = tokio::time::timeout(Duration::from_secs(2), ws.next()).await;
            assert!(
                !matches!(after, Ok(Some(Ok(TMessage::Text(_))))),
                "{role}: {after:?}"
            );
            assert_eq!(bus.subscriber_count(), 0, "{role}");
        }
    }

    #[tokio::test]
    async fn event_stream_refusal_is_audited() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token("user-1", "user", Duration::from_secs(60))
            .unwrap();
        let audit_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("audit")).expect("open"));
        let audit = Arc::new(AuditLogger::new(audit_store, None));
        let layer_audit = audit.clone();
        // The layer the coordinator puts around every router.
        let app = router(events_state(jobs, tokens, EventBus::new(0))).layer(
            axum::middleware::from_fn(move |req, next| {
                let audit = layer_audit.clone();
                async move { crate::auth::auth_audit_scope(audit, req, next).await }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut ws = dial_events(addr, &token).await;
        // The check has run once the server answers.
        next_frame(&mut ws).await;

        let rows = audit
            .query_events(helion_audit::Query {
                event_type: Some(helion_audit::EventType::AuthzDeny),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn event_stream_requires_webauthn_when_tier_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token("root", "admin", Duration::from_secs(60))
            .unwrap();
        let bus = EventBus::new(0);
        let mut state = events_state(jobs, tokens, bus.clone());
        state.webauthn_tier = helion_webauthn::Tier::On;
        let addr = spawn(state).await;

        let mut ws = dial_events(addr, &token).await;
        // Sent before any read, so it is waiting if the handler goes on.
        send_subscribe(&mut ws).await;
        let body: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(body["type"], "auth_error");
        assert_eq!(body["message"], "WebAuthn-backed JWT required");
        let TMessage::Close(Some(frame)) = next_frame(&mut ws).await else {
            panic!("expected a close frame with a code");
        };
        assert_eq!(u16::from(frame.code), 4001);

        assert_stays_unsubscribed(&bus, "webauthn").await;
        bus.publish(helion_events::Event::new(
            "job.completed",
            json!({"job_id": "1"}),
        ));
        let after = tokio::time::timeout(Duration::from_secs(2), ws.next()).await;
        assert!(
            !matches!(after, Ok(Some(Ok(TMessage::Text(_))))),
            "{after:?}"
        );
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn event_stream_requires_subscribe_message() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token("root", "admin", Duration::from_secs(60))
            .unwrap();
        let bus = EventBus::new(0);
        let state = WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: Some(bus),
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        let addr = spawn(state).await;

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/events"))
            .await
            .unwrap();
        ws.send(TMessage::Text(
            json!({"type": "auth", "token": token}).to_string(),
        ))
        .await
        .unwrap();
        assert!(ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .contains("auth_ok"));

        ws.send(TMessage::Text(json!({"subscribe": []}).to_string()))
            .await
            .unwrap();
        let err = ws.next().await.unwrap().unwrap();
        assert!(err.into_text().unwrap().contains("send {"));
    }

    fn open_registry() -> (tempfile::TempDir, Arc<NodeRegistry>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry =
            NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).expect("open");
        (dir, Arc::new(registry))
    }

    #[tokio::test]
    async fn metrics_stream_501_without_registry() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let state = WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: None,
            registry: None,
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        let addr = spawn(state).await;

        let err = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/metrics"))
            .await
            .unwrap_err();
        let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
            panic!("expected an HTTP handshake rejection, got {err:?}");
        };
        assert_eq!(resp.status(), 501);
    }

    #[tokio::test(start_paused = true)]
    async fn metrics_stream_pushes_snapshot_after_auth() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        jobs.submit("job-1").unwrap();
        let (_rdir, registry) = open_registry();
        registry
            .register(
                "node-1",
                "127.0.0.1:9000",
                std::collections::HashMap::new(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token("user-1", "user", Duration::from_secs(60))
            .unwrap();
        let state = WsApiState {
            jobs,
            auth: AuthState {
                tokens,
                groups: None,
            },
            event_bus: None,
            registry: Some(registry),
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        let addr = spawn(state).await;

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/metrics"))
            .await
            .unwrap();
        ws.send(TMessage::Text(
            json!({"type": "auth", "token": token}).to_string(),
        ))
        .await
        .unwrap();
        assert!(ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .contains("auth_ok"));

        // Paused virtual time auto-advances to the next timer once every
        // task is idle, so this resolves as soon as the 5s ticker fires
        // instead of the test wall-clock actually waiting 5 seconds.
        let received = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let body: serde_json::Value = serde_json::from_str(&received).unwrap();
        assert_eq!(body["jobs"]["total"], 1);
        assert_eq!(body["nodes"]["total"], 1);
        assert!(time::OffsetDateTime::parse(
            body["timestamp"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .is_ok());
    }
}
