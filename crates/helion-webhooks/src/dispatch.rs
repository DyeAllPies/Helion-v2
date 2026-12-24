//! `Dispatcher` — subscribes to the coordinator's event bus and delivers
//! matching events to every enabled [`Webhook`] as a signed HTTP POST.
//! Ports `internal/webhooks/delivery.go`.
//!
//! Delivery guarantees (issue #9):
//!   - At-least-once: each event is retried up to `MAX_DELIVERY_ATTEMPTS`
//!     times with exponential backoff before being given up on.
//!   - HMAC-SHA256 signature over the raw JSON body, sent as
//!     `X-Helion-Signature: sha256=<hex>`, so the receiver can verify the
//!     payload came from this coordinator and wasn't tampered with in
//!     transit.
//!   - Auto-disable after `MAX_CONSECUTIVE_FAILURES` consecutive failed
//!     deliveries (see `WebhookStore::record_delivery`) — an admin
//!     re-enables by recreating the webhook.
//!
//! Each delivery runs in its own `tokio::spawn`ed task so one slow or
//! unreachable endpoint can't delay delivery to the others — mirrors the
//! Go original's per-webhook goroutine.

use std::sync::Arc;
use std::time::Duration;

use hmac::{Hmac, Mac};
use sha2::Sha256;

use helion_events::{topics::matches, Event, EventBus};

use crate::store::{DeliveryOutcome, WebhookStore, MAX_DELIVERY_ATTEMPTS};

/// Bounds a single HTTP attempt so an unresponsive receiver can't hold a
/// task open indefinitely.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Delay before the first retry; each subsequent retry doubles it (1s,
/// 2s, 4s, 8s — four retries after the initial attempt, for
/// `MAX_DELIVERY_ATTEMPTS = 5` total).
const DELIVERY_BASE_BACKOFF: Duration = Duration::from_secs(1);

/// Twin of `federation_http_client` in `helion-api`: redirects are never
/// followed and the dialled address is filtered by the shared resolver.
fn delivery_client(pqc_required: bool) -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(
            crate::egress::BlockedTargetFilterResolver,
        ))
        .timeout(DELIVERY_TIMEOUT)
        .use_preconfigured_tls(
            helion_pqcrypto::outbound::client_config(pqc_required).expect("outbound TLS config"),
        )
        .build()
        .expect("build reqwest client")
}

pub struct Dispatcher {
    store: Arc<WebhookStore>,
    client: reqwest::Client,
    check_literal_hosts: bool,
}

impl Dispatcher {
    /// Creates a Dispatcher. Panics if the underlying HTTP client fails to
    /// build (only possible from a misconfigured TLS backend at compile
    /// time, never at runtime).
    pub fn new(store: Arc<WebhookStore>) -> Self {
        Self::with_pqc_required(store, false)
    }

    /// Creates a Dispatcher whose TLS client uses the explicit outbound
    /// config. With `pqc_required` the client offers only X25519MLKEM768, so
    /// a classical-only receiver fails closed. Panics like [`Self::new`].
    pub fn with_pqc_required(store: Arc<WebhookStore>, pqc_required: bool) -> Self {
        Self {
            store,
            client: delivery_client(pqc_required),
            check_literal_hosts: true,
        }
    }

    /// Lets this crate's tests deliver to loopback receivers. Compiled only
    /// into the test build, so nothing else can turn the check off.
    #[cfg(test)]
    fn allowing_literal_targets(mut self) -> Self {
        self.check_literal_hosts = false;
        self
    }

    /// Subscribes to every topic and delivers matching events to enabled
    /// webhooks until the bus is dropped. Takes an owned, cheaply-`Clone`d
    /// `EventBus` (not a reference) so the returned future is `'static` and
    /// can be handed straight to `tokio::spawn`.
    pub async fn run(self: Arc<Self>, bus: EventBus) {
        let mut sub = bus.subscribe(["*"]);
        while let Some(event) = sub.recv().await {
            self.clone().fan_out(event).await;
        }
    }

    /// Finds every enabled webhook subscribed to `event`'s topic and
    /// delivers it in its own task.
    async fn fan_out(self: Arc<Self>, event: Event) {
        let hooks = match self.store.list() {
            Ok(hooks) => hooks,
            Err(err) => {
                tracing::warn!(error = %err, "webhooks: list failed during fan-out");
                return;
            }
        };
        for webhook in hooks {
            if !webhook.enabled || !webhook.topics.iter().any(|p| matches(p, &event.topic)) {
                continue;
            }
            let dispatcher = self.clone();
            let event = event.clone();
            tokio::spawn(async move { dispatcher.deliver_with_retry(webhook, event).await });
        }
    }

    /// Attempts delivery up to `MAX_DELIVERY_ATTEMPTS` times with
    /// exponential backoff, then records the final outcome.
    async fn deliver_with_retry(&self, webhook: crate::store::Webhook, event: Event) {
        let body = match serde_json::to_vec(&event) {
            Ok(b) => b,
            Err(err) => {
                tracing::error!(error = %err, "webhooks: marshal event failed");
                return;
            }
        };
        let signature = sign(&webhook.secret, &body);

        let mut backoff = DELIVERY_BASE_BACKOFF;
        let mut last_err = None;
        for attempt in 1..=MAX_DELIVERY_ATTEMPTS {
            match self
                .deliver_once(&webhook.url, &signature, body.clone())
                .await
            {
                Ok(()) => {
                    let _ = self.store.record_delivery(
                        &webhook.id,
                        DeliveryOutcome {
                            success: true,
                            error: None,
                            at: std::time::SystemTime::now(),
                        },
                    );
                    return;
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt < MAX_DELIVERY_ATTEMPTS {
                        tokio::time::sleep(backoff).await;
                        backoff *= 2;
                    }
                }
            }
        }
        let err = last_err.unwrap_or_else(|| "unknown delivery error".to_string());
        tracing::warn!(webhook_id = %webhook.id, url = %webhook.url, event_type = %event.topic, error = %err, "webhooks: delivery exhausted retries");
        let _ = self.store.record_delivery(
            &webhook.id,
            DeliveryOutcome {
                success: false,
                error: Some(err),
                at: std::time::SystemTime::now(),
            },
        );
    }

    /// Performs a single HTTP POST attempt. A non-2xx response is treated
    /// as a delivery failure so retry/backoff kicks in the same way a
    /// transport error would. Redirects are not followed: a 3xx comes back as
    /// `receiver returned status 3xx` through the non-success branch, so it is
    /// a failed attempt, retried with the same backoff up to
    /// `MAX_DELIVERY_ATTEMPTS` and counted by `record_delivery` toward
    /// `MAX_CONSECUTIVE_FAILURES` like any other failure.
    async fn deliver_once(&self, url: &str, signature: &str, body: Vec<u8>) -> Result<(), String> {
        // An IP-literal host never reaches the resolver, so a webhook stored
        // before registration checked IP literals is re-checked here. Only
        // this crate's loopback tests turn it off.
        if self.check_literal_hosts && crate::egress::literal_host_blocked(url) {
            return Err(format!("do request: {}", crate::egress::BLOCKED_TARGET_MSG));
        }
        let resp = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .header("X-Helion-Signature", format!("sha256={signature}"))
            .body(body)
            .send()
            .await
            .map_err(|e| format!("do request: {}", crate::egress::send_error_text(e)))?;
        if !resp.status().is_success() {
            return Err(format!("receiver returned status {}", resp.status()));
        }
        Ok(())
    }
}

/// Computes the hex-encoded HMAC-SHA256 of `body` using `secret`.
fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::routing::post;
    use helion_pqcrypto::ca::CA;
    use rustls::crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup};
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use rustls::{NamedGroup, PeerIncompatible, ServerConfig, ServerConnection};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn sign_still_accepts_short_secret() {
        let sig = sign("shh", b"body");
        assert_eq!(sig.len(), 64);
        assert_eq!(sig, sign("shh", b"body"));
        assert_ne!(sig, sign(TEST_SECRET, b"body"));
    }

    fn store() -> (tempfile::TempDir, Arc<WebhookStore>) {
        let dir = tempdir().unwrap();
        let s = Arc::new(WebhookStore::open(dir.path().join("webhooks")).unwrap());
        (dir, s)
    }

    #[derive(Clone)]
    struct ReceiverState {
        count: Arc<AtomicUsize>,
        status: axum::http::StatusCode,
    }

    #[derive(Clone, Default)]
    struct Received(Arc<AtomicUsize>);

    async fn handler(
        State(state): State<ReceiverState>,
        headers: HeaderMap,
    ) -> axum::http::StatusCode {
        assert!(headers.get("X-Helion-Signature").is_some());
        state.count.fetch_add(1, Ordering::SeqCst);
        state.status
    }

    async fn spawn_receiver(status: axum::http::StatusCode) -> (std::net::SocketAddr, Received) {
        let received = Received::default();
        let state = ReceiverState {
            count: received.0.clone(),
            status,
        };
        let app = axum::Router::new()
            .route("/hook", post(handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, received)
    }

    /// Registers a public URL, then repoints the record at `url`, which
    /// `create` would refuse for a loopback receiver.
    fn stored_at(store: &WebhookStore, url: &str, topic: &str) -> crate::store::Webhook {
        let webhook = store
            .create(
                "https://example.com/hook",
                &[topic.to_string()],
                TEST_SECRET,
                "user:admin",
            )
            .unwrap();
        store.set_url_unvalidated(&webhook.id, url).unwrap()
    }

    #[tokio::test]
    async fn delivers_matching_event_and_records_success() {
        let (_dir, store) = store();
        let (addr, received) = spawn_receiver(axum::http::StatusCode::OK).await;
        let webhook = stored_at(&store, &format!("http://{addr}/hook"), "job.*");

        let dispatcher = Arc::new(Dispatcher::new(store.clone()).allowing_literal_targets());
        dispatcher
            .deliver_with_retry(
                webhook.clone(),
                Event::new("job.completed", json!({"job_id": "1"})),
            )
            .await;

        assert_eq!(received.0.load(Ordering::SeqCst), 1);
        let got = store.get(&webhook.id).unwrap();
        assert_eq!(got.consecutive_failures, 0);
        assert!(got.last_delivery_at.is_some());
    }

    #[tokio::test]
    async fn non_2xx_is_recorded_as_failure() {
        let (_dir, store) = store();
        let (addr, _received) = spawn_receiver(axum::http::StatusCode::INTERNAL_SERVER_ERROR).await;
        let webhook = stored_at(&store, &format!("http://{addr}/hook"), "*");

        let dispatcher = Arc::new(Dispatcher::new(store.clone()).allowing_literal_targets());
        dispatcher
            .deliver_with_retry(webhook.clone(), Event::new("anything", json!({})))
            .await;

        let got = store.get(&webhook.id).unwrap();
        assert_eq!(got.consecutive_failures, 1);
        assert!(!got.last_error.is_empty());
    }

    #[tokio::test]
    async fn fan_out_skips_disabled_and_non_matching() {
        let (_dir, store) = store();
        let (addr, received) = spawn_receiver(axum::http::StatusCode::OK).await;
        stored_at(&store, &format!("http://{addr}/hook"), "node.*");

        let dispatcher = Arc::new(Dispatcher::new(store.clone()).allowing_literal_targets());
        dispatcher
            .fan_out(Event::new("job.completed", json!({})))
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(received.0.load(Ordering::SeqCst), 0);
    }

    fn hybrid_only() -> Vec<&'static dyn SupportedKxGroup> {
        vec![aws_lc_rs::kx_group::X25519MLKEM768]
    }

    fn classical_only() -> Vec<&'static dyn SupportedKxGroup> {
        use aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519};
        vec![X25519, SECP256R1, SECP384R1]
    }

    /// What the receiver saw of one TLS connection.
    struct Seen {
        group: Option<NamedGroup>,
        error: Option<rustls::Error>,
    }

    /// A TLS receiver on loopback limited to `kx_groups`. It only handshakes,
    /// and reports each connection.
    fn spawn_tls_receiver(
        kx_groups: Vec<&'static dyn SupportedKxGroup>,
    ) -> (std::net::SocketAddr, std::sync::mpsc::Receiver<Seen>) {
        let ca = CA::new(None).unwrap();
        let cert = ca.issue_node_cert("localhost-server", &[]).unwrap();
        let config = ServerConfig::builder_with_provider(Arc::new(CryptoProvider {
            kx_groups,
            ..aws_lc_rs::default_provider()
        }))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_slice(cert.cert_pem.as_bytes()).unwrap()],
            PrivateKeyDer::from_pem_slice(cert.key_pem.as_bytes()).unwrap(),
        )
        .unwrap();
        let config = Arc::new(config);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let mut sock = sock.unwrap();
                sock.set_read_timeout(Some(DELIVERY_TIMEOUT)).unwrap();
                let mut conn = ServerConnection::new(config.clone()).unwrap();
                let mut error = None;
                while conn.is_handshaking() {
                    if let Err(e) = conn.complete_io(&mut sock) {
                        error = e
                            .get_ref()
                            .and_then(|e| e.downcast_ref::<rustls::Error>())
                            .cloned();
                        break;
                    }
                }
                let group = conn.negotiated_key_exchange_group().map(|g| g.name());
                let _ = tx.send(Seen { group, error });
            }
        });
        (addr, rx)
    }

    /// One delivery to a receiver limited to `kx_groups`. The client trusts
    /// only the webpki roots, so the delivery always fails; the returned text
    /// is its error.
    async fn deliver_to_tls_receiver(
        strict: bool,
        kx_groups: Vec<&'static dyn SupportedKxGroup>,
    ) -> (String, Seen) {
        let (_dir, store) = store();
        let (addr, seen) = spawn_tls_receiver(kx_groups);
        let err = Dispatcher::with_pqc_required(store, strict)
            .allowing_literal_targets()
            .deliver_once(&format!("https://{addr}/hook"), "x", vec![])
            .await
            .unwrap_err();
        (err, seen.recv_timeout(DELIVERY_TIMEOUT).unwrap())
    }

    #[tokio::test]
    async fn both_modes_negotiate_hybrid_with_hybrid_only_receiver() {
        for strict in [false, true] {
            let (err, seen) = deliver_to_tls_receiver(strict, hybrid_only()).await;
            assert_eq!(
                seen.group,
                Some(NamedGroup::X25519MLKEM768),
                "strict={strict}: {err}"
            );
            assert!(err.contains("UnknownIssuer"), "strict={strict}: {err}");
        }
    }

    #[tokio::test]
    async fn default_mode_falls_back_to_x25519_with_classical_only_receiver() {
        let (err, seen) = deliver_to_tls_receiver(false, classical_only()).await;
        assert_eq!(seen.group, Some(NamedGroup::X25519), "{err}");
    }

    #[tokio::test]
    async fn strict_mode_refuses_classical_only_receiver() {
        let (err, seen) = deliver_to_tls_receiver(true, classical_only()).await;
        assert_eq!(seen.group, None, "{err}");
        assert_eq!(
            seen.error,
            Some(rustls::Error::PeerIncompatible(
                PeerIncompatible::NoKxGroupsInCommon
            )),
            "{err}"
        );
    }

    #[tokio::test]
    async fn redirect_is_not_followed() {
        // Counts any method: a followed 302 turns the POST into a GET.
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = axum::Router::new().route(
            "/hook",
            axum::routing::any(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                std::future::ready(axum::http::StatusCode::OK)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let app = axum::Router::new().route(
            "/hook",
            post(move || {
                std::future::ready((
                    axum::http::StatusCode::FOUND,
                    [(
                        axum::http::header::LOCATION,
                        format!("http://{target}/hook"),
                    )],
                ))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (_dir, store) = store();
        let err = Dispatcher::new(store)
            .allowing_literal_targets()
            .deliver_once(&format!("http://{first}/hook"), "x", vec![])
            .await
            .unwrap_err();

        assert_eq!(err, "receiver returned status 302 Found");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn blocked_literal_address_is_refused_at_delivery() {
        let (addr, received) = spawn_receiver(axum::http::StatusCode::OK).await;
        let (_dir, store) = store();
        let webhook = stored_at(&store, &format!("http://{addr}/hook"), "*");
        let err = Dispatcher::new(store)
            .deliver_once(&webhook.url, "x", vec![])
            .await
            .unwrap_err();

        assert_eq!(err, "do request: host resolves to a blocked network target");
        assert_eq!(received.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn localhost_is_refused_at_delivery() {
        let (addr, received) = spawn_receiver(axum::http::StatusCode::OK).await;
        let (_dir, store) = store();
        let err = Dispatcher::new(store)
            .deliver_once(
                &format!("http://localhost:{}/hook", addr.port()),
                "x",
                vec![],
            )
            .await
            .unwrap_err();

        assert_eq!(err, "do request: host resolves to a blocked network target");
        assert_eq!(received.0.load(Ordering::SeqCst), 0);
    }
}
