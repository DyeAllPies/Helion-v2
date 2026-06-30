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
//! ## Narrower than the Go original
//!
//! No `DisableAuth`/`tokenManager == nil` bypass branch — mirrors
//! `auth.rs`'s doc comment: every connection must complete the auth
//! handshake. `GET /ws/metrics` (server-push cluster metrics) is not
//! ported here; it depends on a Rust metrics-provider equivalent the same
//! way the REST `/metrics` handler does (issue #94) — port both together
//! when #94 lands.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use helion_events::EventBus;
use helion_scheduler::store::JobStore;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

use crate::auth::AuthState;

#[derive(Clone)]
pub struct WsApiState {
    pub jobs: Arc<JobStore>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.eventBus == nil` guard —
    /// `/ws/events` responds 501 until a bus is wired in.
    pub event_bus: Option<EventBus>,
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
/// auth frame, and replies accordingly. Returns `true` on success (caller
/// should continue using `socket`), `false` on failure (caller should stop
/// — the close frame has already been sent).
async fn authenticate(socket: &mut WebSocket, auth: &AuthState) -> bool {
    let Some(Ok(Message::Text(raw))) = socket.recv().await else {
        return false;
    };

    let parsed: Result<WsAuthMsg, _> = serde_json::from_str(&raw);
    let Ok(msg) = parsed else {
        return reject(socket, "invalid auth frame").await;
    };
    if msg.kind != "auth" || msg.token.is_empty() {
        return reject(socket, "invalid auth frame").await;
    }

    if let Err(err) = auth.tokens.validate_token(&msg.token) {
        tracing::warn!(error = %err, "ws token validation failed");
        return reject(socket, "authentication failed").await;
    }

    let _ = socket.send(text_json(json!({"type": "auth_ok"}))).await;
    true
}

async fn reject(socket: &mut WebSocket, message: &str) -> bool {
    let _ = socket.send(text_json(json!({"type": "auth_error", "message": message}))).await;
    let _ = socket
        .send(Message::Close(Some(axum::extract::ws::CloseFrame {
            code: 4001,
            reason: message.to_string().into(),
        })))
        .await;
    false
}

fn text_json(value: serde_json::Value) -> Message {
    Message::Text(value.to_string().into())
}

async fn handle_job_log_stream(
    State(state): State<WsApiState>,
    Path(job_id): Path<String>,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    if state.jobs.get(&job_id).is_err() {
        return (StatusCode::NOT_FOUND, "job not found").into_response();
    }

    ws.on_upgrade(move |mut socket| async move {
        if !authenticate(&mut socket, &state.auth).await {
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
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    let Some(bus) = state.event_bus.clone() else {
        return (StatusCode::NOT_IMPLEMENTED, "event system not enabled").into_response();
    };

    ws.on_upgrade(move |mut socket| async move {
        if !authenticate(&mut socket, &state.auth).await {
            return;
        }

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
        if socket.send(text_json(json!({"type": "subscribed"}))).await.is_err() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthState;
    use futures_util::{SinkExt, StreamExt};
    use helion_auth::TokenManager;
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

    #[tokio::test]
    async fn job_log_stream_404_for_missing_job() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let state = WsApiState { jobs, auth: AuthState { tokens }, event_bus: None };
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
        let token = tokens.generate_token("user-1", "user", Duration::from_secs(60)).unwrap();
        let state = WsApiState { jobs, auth: AuthState { tokens }, event_bus: None };
        let addr = spawn(state).await;

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/job-1/logs"))
            .await
            .unwrap();
        ws.send(TMessage::Text(json!({"type": "auth", "token": token}).to_string()))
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
        let state = WsApiState { jobs, auth: AuthState { tokens }, event_bus: None };
        let addr = spawn(state).await;

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/job-1/logs"))
            .await
            .unwrap();
        ws.send(TMessage::Text(json!({"type": "auth", "token": "garbage"}).to_string()))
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
        let state = WsApiState { jobs, auth: AuthState { tokens }, event_bus: None };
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
        let token = tokens.generate_token("user-1", "user", Duration::from_secs(60)).unwrap();
        let bus = EventBus::new(0);
        let state = WsApiState { jobs, auth: AuthState { tokens }, event_bus: Some(bus.clone()) };
        let addr = spawn(state).await;

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/events"))
            .await
            .unwrap();
        ws.send(TMessage::Text(json!({"type": "auth", "token": token}).to_string()))
            .await
            .unwrap();
        assert!(ws.next().await.unwrap().unwrap().into_text().unwrap().contains("auth_ok"));

        ws.send(TMessage::Text(json!({"subscribe": ["job.*"]}).to_string()))
            .await
            .unwrap();
        assert!(ws.next().await.unwrap().unwrap().into_text().unwrap().contains("subscribed"));

        // Give the subscription a beat to register before publishing.
        tokio::time::sleep(Duration::from_millis(20)).await;
        bus.publish(helion_events::Event::new("job.completed", json!({"job_id": "1"})));

        let received = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(received.contains("job.completed"));
    }

    #[tokio::test]
    async fn event_stream_requires_subscribe_message() {
        let dir = tempfile::tempdir().unwrap();
        let (_jdir, jobs) = open_store();
        let tokens = token_manager(dir.path());
        let token = tokens.generate_token("user-1", "user", Duration::from_secs(60)).unwrap();
        let bus = EventBus::new(0);
        let state = WsApiState { jobs, auth: AuthState { tokens }, event_bus: Some(bus) };
        let addr = spawn(state).await;

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/events"))
            .await
            .unwrap();
        ws.send(TMessage::Text(json!({"type": "auth", "token": token}).to_string()))
            .await
            .unwrap();
        assert!(ws.next().await.unwrap().unwrap().into_text().unwrap().contains("auth_ok"));

        ws.send(TMessage::Text(json!({"subscribe": []}).to_string()))
            .await
            .unwrap();
        let err = ws.next().await.unwrap().unwrap();
        assert!(err.into_text().unwrap().contains("send {"));
    }
}
