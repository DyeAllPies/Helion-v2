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
use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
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

use crate::auth::{check_cert_binding, AuthState};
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

/// Mirrors `wsAuthenticateConn`: reads the first frame, validates it as an
/// auth frame, and replies accordingly. Returns the token's claims on success
/// (caller should continue using `socket`), `None` on failure (caller should
/// stop — the close frame has already been sent). Also enforces the token's
/// cert-CN binding against the connection's verified peer cert.
async fn authenticate(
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

    let _ = socket.send(text_json(json!({"type": "auth_ok"}))).await;
    Some(claims)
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

async fn handle_job_log_stream(
    State(state): State<WsApiState>,
    Path(job_id): Path<String>,
    MaybeVerifiedPeerCert(peer_cert): MaybeVerifiedPeerCert,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    if state.jobs.get(&job_id).is_err() {
        return (StatusCode::NOT_FOUND, "job not found").into_response();
    }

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

    ws.on_upgrade(move |mut socket| async move {
        let Some(claims) = authenticate(&mut socket, &state.auth, peer_cert.as_ref()).await else {
            return;
        };
        // Job output is shown to admins only: the bus carries every job's, and
        // this route checks no owner.
        let is_admin = claims.role == "admin";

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
                    if event.topic == helion_events::topics::JOB_LOG && !is_admin {
                        continue;
                    }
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
    async fn job_log_stream_404_for_missing_job() {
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
        };
        let addr = spawn(state).await;

        let err = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/missing/logs"))
            .await
            .unwrap_err();
        let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
            panic!("expected an HTTP handshake rejection, got {err:?}");
        };
        assert_eq!(resp.status(), 404);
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
            .generate_token("user-1", "user", Duration::from_secs(60))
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
    async fn stream_logs_event_output_is_admin_only() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let user = tokens
            .generate_token("user-1", "user", Duration::from_secs(60))
            .unwrap();
        let admin = tokens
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
        };
        let addr = spawn(state).await;

        let mut sockets = Vec::new();
        for token in [user, admin] {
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
            ws.send(TMessage::Text(json!({"subscribe": ["*"]}).to_string()))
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
            sockets.push(ws);
        }

        // Give the subscriptions a beat to register before publishing.
        tokio::time::sleep(Duration::from_millis(20)).await;
        for topic in [helion_events::topics::JOB_LOG, "job.completed"] {
            bus.publish(helion_events::Event::new(topic, json!({"job_id": "1"})));
        }

        for (ws, first) in sockets.iter_mut().zip(["job.completed", "job.log"]) {
            let received = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("no event")
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap();
            assert!(received.contains(first), "{received}");
        }
    }

    #[tokio::test]
    async fn event_stream_requires_subscribe_message() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let token = tokens
            .generate_token("user-1", "user", Duration::from_secs(60))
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
