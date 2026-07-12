//! Feature-27 REST client-cert mTLS — the CN/serial-extraction half of Go's
//! `internal/api/operator_cert.go`'s `clientCertMiddleware` (#154).
//!
//! [`ClientCertTier`] mirrors Go's `clientCertTier`/`parseClientCertTier`:
//! `off` (default, current behaviour) / `warn` (audit cert-less requests,
//! still serve) / `on` (reject cert-less requests). [`VerifiedPeerCert`] is
//! the CN + hex serial the TLS layer resolved for a connection whose client
//! presented a certificate that chained to the coordinator's CA — populated
//! per-connection by `helion-coordinator`'s `axum-server` `Accept` wrapper
//! (this crate has no direct TLS/rustls dependency, so the extraction code
//! itself lives in the binary crate; this module only defines the shared
//! shape and the request-side read of it).
//!
//! ## Narrower than the Go original
//!
//! #155 wired two more slices on top of #154's CN/serial extraction:
//! [`crate::AuthenticatedPrincipal`]/`AuthenticatedClaims`'s precedence
//! (`principal_from_claims` in `auth.rs` now produces
//! `Principal::operator(cn, claims.role)` instead of `Principal::user(..)`
//! when [`MaybeVerifiedPeerCert`] resolves — mirrors Go's `authMiddleware`
//! preserving the Operator principal `clientCertMiddleware` already
//! stamped into the context) and [`enforce_client_cert_tier`], a standalone
//! `axum::middleware::from_fn` layer composed once around the whole router
//! in `helion-coordinator`'s `main.rs` (not baked into `AuthState` — that
//! would mean touching every one of the ~50 `AuthState { .. }` struct
//! literals across this crate's test suites for a field only one binary
//! needs) that rejects a cert-less request at 401 in `on`, audit-logs
//! (`tracing::warn!`, no persisted audit trail yet — same caveat as
//! `auth.rs`) `operator_cert_missing` in `warn`/`on`, and exempts
//! `/healthz`/`/readyz`.
//!
//! #151 wires the last piece: [`RevocationCheck`] +
//! [`enforce_client_cert_tier`]'s revocation gate, mirroring Go's
//! `clientCertMiddleware`'s `s.revocationStore.IsRevoked(serialHex)` call —
//! `on` tier 401s a revoked cert, `warn` strips the cert extension and
//! serves the request as cert-less (so downstream `AuthenticatedPrincipal`
//! never stamps an Operator principal for it).
//!
//! It does **not** yet:
//! - support the Nginx loopback-proxy header path (`X-SSL-Client-*`) — only
//!   direct TLS termination by the coordinator itself (tracked as #156)
//!
//! Tracked as a follow-up; see #154's/#155's/#151's close comments.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{Extension, FromRequestParts, Request};
use axum::http::{request::Parts, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Json};
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::Principal;
use helion_pqcrypto::revocation::RevocationStore;
use serde::Serialize;

/// `HELION_REST_CLIENT_CERT_REQUIRED` enforcement tier. Mirrors
/// `helion_webauthn::Tier`'s shape (same three-state off/warn/on parsing
/// convention used across this codebase's enforcement gates).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientCertTier {
    /// No REST TLS client-cert verification. Default; current behaviour.
    #[default]
    Off,
    /// The TLS layer verifies any client cert presented (`ClientAuth`
    /// optional), but a cert-less request is still served — logged, not
    /// rejected.
    Warn,
    /// Same TLS posture as `Warn`; a cert-less request is rejected once the
    /// app-layer enforcement (not yet wired — see module doc) lands.
    On,
}

impl fmt::Display for ClientCertTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ClientCertTier::Off => "off",
            ClientCertTier::Warn => "warn",
            ClientCertTier::On => "on",
        })
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("unrecognised HELION_REST_CLIENT_CERT_REQUIRED value {0:?} (want off/warn/on)")]
pub struct InvalidClientCertTier(String);

impl FromStr for ClientCertTier {
    type Err = InvalidClientCertTier;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "off" => Ok(ClientCertTier::Off),
            "warn" => Ok(ClientCertTier::Warn),
            "on" => Ok(ClientCertTier::On),
            other => Err(InvalidClientCertTier(other.to_string())),
        }
    }
}

/// The verified peer's CN + lowercase-hex serial, present only when the TLS
/// layer validated a client certificate chain against the coordinator's CA.
/// Constructed per-connection by `helion-coordinator`'s TLS acceptor and
/// stamped into every request on that connection via `axum::Extension`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPeerCert {
    pub cn: String,
    pub serial_hex: String,
}

impl VerifiedPeerCert {
    /// The `Principal::operator(cn, "")` shape Go's `clientCertMiddleware`
    /// stamps into the request context (feature 35) — empty role, since the
    /// TLS layer has no JWT to read one from. Callers that also resolve a
    /// bearer token should prefer a role sourced from the token's claims;
    /// this is the identity-only half.
    pub fn principal(&self) -> Principal {
        Principal::operator(self.cn.clone(), "")
    }
}

/// Extracts the connection's [`VerifiedPeerCert`], if any. `None` on a
/// plaintext connection, a cert-less TLS handshake, or when the REST
/// listener isn't running the mTLS-aware acceptor at all (`ClientCertTier::Off`,
/// or any pre-#154 test harness that spins up a plain `axum::serve`).
pub struct MaybeVerifiedPeerCert(pub Option<VerifiedPeerCert>);

impl<S> FromRequestParts<S> for MaybeVerifiedPeerCert
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let cert = Extension::<Option<VerifiedPeerCert>>::from_request_parts(parts, state)
            .await
            .ok()
            .and_then(|Extension(c)| c);
        Ok(MaybeVerifiedPeerCert(cert))
    }
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

/// #151 — the dependencies [`enforce_client_cert_tier`] needs to check
/// `RevocationStore::is_revoked`. A small bundle passed directly into the
/// middleware closure (`helion-coordinator`'s `main.rs`), not folded into
/// `AuthState`/`RevocationApiState` — same reasoning as
/// [`enforce_client_cert_tier`] itself already documents: this layer wraps
/// the whole router, so widening a shared state struct for it would touch
/// every one of that struct's construction sites for a feature most of them
/// don't care about. `db` is the same `Arc<helion_persistence::Store>`
/// `RevocationApiState::db` holds; a fresh `RevocationStore` is loaded from
/// it per request (cheap in-memory scan, same cost model already accepted
/// for the admin revocation routes) rather than held across requests, since
/// `RevocationStore<'a>` borrows its `Store` and can't live in `Clone`
/// axum state without self-referential machinery.
#[derive(Clone)]
pub struct RevocationCheck {
    pub db: Arc<helion_persistence::Store>,
    pub audit: Option<Arc<AuditLogger>>,
}

fn is_serial_revoked(revocation: &RevocationCheck, serial_hex: &str) -> bool {
    match RevocationStore::load(&revocation.db) {
        Ok(store) => store.is_revoked(serial_hex),
        Err(err) => {
            // Fail-open: unlike the admin revocation routes (rare, explicit
            // calls that can afford to 500 on a store error), this runs on
            // every request once tier != Off — a transient load error here
            // must degrade to "not enforced this request", not "coordinator
            // serves nothing".
            tracing::error!(error = %err, "revocation store load failed; treating cert as not revoked");
            false
        }
    }
}

fn audit_revoked_used(revocation: &RevocationCheck, tier: ClientCertTier, path: &str, cert: &VerifiedPeerCert) {
    let Some(audit) = revocation.audit.as_ref() else { return };
    let mut details = serde_json::json!({
        "serial_hex": cert.serial_hex,
        "common_name": cert.cn,
        "path": path,
    });
    if tier == ClientCertTier::On {
        details["enforced"] = serde_json::Value::Bool(true);
    }
    if let Err(err) = audit.log(EventType::OperatorCertRevokedUsed, &cert.cn, details, None) {
        tracing::error!(error = %err, "operator_cert_revoked_used audit write failed");
    }
}

fn audit_missing(revocation: &RevocationCheck, path: &str, actor: &str, reason: &str) {
    let Some(audit) = revocation.audit.as_ref() else { return };
    let details = serde_json::json!({ "path": path, "reason": reason });
    if let Err(err) = audit.log(EventType::OperatorCertMissing, actor, details, None) {
        tracing::error!(error = %err, "operator_cert_missing audit write failed");
    }
}

fn revoked_response() -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse { error: "client certificate is revoked".into() }),
    )
        .into_response()
}

/// #155 item 2 — the app-layer half of `ClientCertTier` enforcement Go's
/// `clientCertMiddleware` performs (the TLS-handshake half, `ClientAuth`
/// optional-vs-required, is #154's). An `axum::middleware::from_fn` layer
/// rather than an `AuthState`-carried check: composed once around the whole
/// router in `helion-coordinator`'s `main.rs`, so it needs no threading
/// through the ~50 `AuthState { .. }` construction sites elsewhere in this
/// crate.
///
/// `off` is a no-op (the common case — checked first so it costs nothing).
/// `/healthz`/`/readyz` are exempt in every tier, matching Go's early
/// return for k8s-probe ergonomics; those two routes don't use
/// `AuthenticatedPrincipal` at all on the Rust side, but this layer wraps
/// the *entire* router (all of `/healthz`, `/readyz`, and every
/// authenticated route), unlike Go's per-route middleware composition, so
/// the exemption has to be re-checked here too.
///
/// A request carrying a verified peer cert (extracted by the TLS acceptor
/// into the `Option<VerifiedPeerCert>` extension #154 wired) whose serial is
/// revoked (#151, `RevocationCheck::is_revoked` via `revocation`) is
/// rejected 401 in `on`, or — in `warn` — has its cert extension stripped
/// and is served as if cert-less, mirroring Go's `clientCertMiddleware`:
/// the request proceeds, but without the Operator principal the revoked
/// cert would otherwise have unlocked. A non-revoked verified cert (or no
/// `revocation` configured at all, e.g. in tests) always proceeds
/// unchanged. A cert-less request is served-but-logged in `warn`, rejected
/// 401 in `on`.
pub async fn enforce_client_cert_tier(
    tier: ClientCertTier,
    revocation: Option<&RevocationCheck>,
    mut req: Request,
    next: Next,
) -> axum::response::Response {
    if tier == ClientCertTier::Off {
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    if path == "/healthz" || path == "/readyz" {
        return next.run(req).await;
    }

    let cert = req.extensions().get::<Option<VerifiedPeerCert>>().cloned().flatten();

    if let Some(cert) = cert {
        // Serial-less certs (the not-yet-ported Nginx loopback-proxy path,
        // #156) skip the revocation check entirely, matching Go: that
        // deployment shape relies on the proxy's own `ssl_crl`.
        let revoked = !cert.serial_hex.is_empty()
            && revocation.is_some_and(|r| is_serial_revoked(r, &cert.serial_hex));
        if revoked {
            let revocation = revocation.expect("revoked implies revocation is Some");
            audit_revoked_used(revocation, tier, &path, &cert);
            if tier == ClientCertTier::On {
                return revoked_response();
            }
            // `warn`: fall through WITHOUT the cert extension, so
            // downstream `AuthenticatedPrincipal` (#155) treats this
            // request as cert-less rather than stamping an Operator
            // principal for a cert we just decided not to trust.
            req.extensions_mut().insert::<Option<VerifiedPeerCert>>(None);
            audit_missing(revocation, &path, &cert.cn, "revoked_cert_treated_as_certless");
            tracing::warn!(path = %path, tier = %tier, "operator_cert_revoked_used (treated as certless)");
            return next.run(req).await;
        }
        return next.run(req).await;
    }

    match tier {
        ClientCertTier::On => {
            tracing::warn!(path = %path, tier = %tier, "operator_cert_missing (enforced)");
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorResponse {
                    error: "client certificate required (HELION_REST_CLIENT_CERT_REQUIRED=on)".into(),
                }),
            )
                .into_response()
        }
        ClientCertTier::Warn => {
            tracing::warn!(path = %path, tier = %tier, "operator_cert_missing");
            next.run(req).await
        }
        ClientCertTier::Off => unreachable!("handled by the early return above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_from_str_all_cases() {
        assert_eq!("off".parse::<ClientCertTier>().unwrap(), ClientCertTier::Off);
        assert_eq!("warn".parse::<ClientCertTier>().unwrap(), ClientCertTier::Warn);
        assert_eq!("on".parse::<ClientCertTier>().unwrap(), ClientCertTier::On);
        assert_eq!("  ON  ".parse::<ClientCertTier>().unwrap(), ClientCertTier::On);
    }

    #[test]
    fn tier_from_str_rejects_garbage() {
        assert!("required".parse::<ClientCertTier>().is_err());
    }

    #[test]
    fn tier_default_is_off() {
        assert_eq!(ClientCertTier::default(), ClientCertTier::Off);
    }

    #[test]
    fn verified_peer_cert_builds_operator_principal_with_empty_role() {
        let cert = VerifiedPeerCert { cn: "alice@ops".into(), serial_hex: "abcd".into() };
        let p = cert.principal();
        assert_eq!(p.id(), "operator:alice@ops");
        assert_eq!(p.role(), Some(""));
    }

    // ── enforce_client_cert_tier ────────────────────────────────────────

    use axum::extract::Extension;
    use axum::routing::get;
    use axum::Router;

    async fn ok() -> &'static str {
        "ok"
    }

    async fn whoami(MaybeVerifiedPeerCert(cert): MaybeVerifiedPeerCert) -> String {
        cert.map(|c| c.cn).unwrap_or_default()
    }

    fn router(tier: ClientCertTier, cert: Option<VerifiedPeerCert>, revocation: Option<RevocationCheck>) -> Router {
        Router::new()
            .route("/foo", get(ok))
            .route("/whoami", get(whoami))
            .route("/healthz", get(ok))
            .route("/readyz", get(ok))
            .layer(axum::middleware::from_fn(move |req, next| {
                let revocation = revocation.clone();
                async move { enforce_client_cert_tier(tier, revocation.as_ref(), req, next).await }
            }))
            .layer(Extension(cert))
    }

    fn revocation_check(revoked_serial_hex: &str) -> (tempfile::TempDir, RevocationCheck) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(helion_persistence::Store::open(dir.path().join("revocation.redb")).unwrap());
        {
            let store = RevocationStore::load(&db).unwrap();
            store
                .revoke(helion_pqcrypto::revocation::RevocationRecord {
                    serial_hex: revoked_serial_hex.to_string(),
                    common_name: "alice@ops".into(),
                    revoked_at: time::OffsetDateTime::now_utc(),
                    revoked_by: "admin".into(),
                    reason: "laptop stolen".into(),
                })
                .unwrap();
        }
        (dir, RevocationCheck { db, audit: None })
    }

    async fn spawn(app: Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn off_tier_serves_cert_less_requests() {
        let addr = spawn(router(ClientCertTier::Off, None, None)).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn warn_tier_serves_cert_less_requests() {
        let addr = spawn(router(ClientCertTier::Warn, None, None)).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn on_tier_rejects_cert_less_requests() {
        let addr = spawn(router(ClientCertTier::On, None, None)).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn on_tier_serves_requests_with_a_verified_cert() {
        let cert = VerifiedPeerCert { cn: "alice@ops".into(), serial_hex: "abcd".into() };
        let addr = spawn(router(ClientCertTier::On, Some(cert), None)).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn on_tier_exempts_healthz_and_readyz() {
        let addr = spawn(router(ClientCertTier::On, None, None)).await;
        let healthz = reqwest::get(format!("http://{addr}/healthz")).await.unwrap();
        let readyz = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(healthz.status(), 200);
        assert_eq!(readyz.status(), 200);
    }

    // ── #151 revocation gate ─────────────────────────────────────────────

    #[tokio::test]
    async fn on_tier_rejects_revoked_cert() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert { cn: "alice@ops".into(), serial_hex: "abcd".into() };
        let addr = spawn(router(ClientCertTier::On, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn on_tier_serves_non_revoked_cert() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert { cn: "alice@ops".into(), serial_hex: "ffff".into() };
        let addr = spawn(router(ClientCertTier::On, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn warn_tier_serves_revoked_cert_as_cert_less() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert { cn: "alice@ops".into(), serial_hex: "abcd".into() };
        let addr = spawn(router(ClientCertTier::Warn, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn warn_tier_strips_revoked_cert_extension_from_downstream_extractors() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert { cn: "alice@ops".into(), serial_hex: "abcd".into() };
        let addr = spawn(router(ClientCertTier::Warn, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/whoami")).await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "");
    }

    #[tokio::test]
    async fn on_tier_skips_revocation_check_for_serial_less_cert() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert { cn: "alice@ops".into(), serial_hex: String::new() };
        let addr = spawn(router(ClientCertTier::On, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }
}
