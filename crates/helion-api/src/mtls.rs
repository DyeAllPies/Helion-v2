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
//! #156 adds the last piece: the Nginx loopback-proxy header path
//! ([`extract_loopback_proxy_cert`]) — `enforce_client_cert_tier` falls back
//! to it when the TLS acceptor extension is absent, mirroring Go's
//! `extractVerifiedPeer`'s two-way (direct-TLS OR loopback-proxy-header)
//! resolution. Trusted only when [`ConnectInfo`]'s peer address is loopback
//! (127.0.0.1/::1) — a direct-from-internet request carrying forged
//! `X-SSL-Client-*` headers would otherwise be a header-smuggling bypass
//! (same threat model Go's `isLoopbackRemote` guards against). Serial-less
//! by default (`X-SSL-Client-Serial` is optional defence in depth over the
//! proxy's own `ssl_crl`) — matches `enforce_client_cert_tier`'s existing
//! "serial-less certs skip the revocation check" comment, written for this
//! path before it existed.
//!
//! Tracked history: see #154's/#155's/#151's close comments.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Extension, FromRequestParts, Request};
use axum::http::{request::Parts, HeaderMap, StatusCode};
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
/// don't care about. `store` is the same `Arc<RevocationStore>`
/// `RevocationApiState::store` holds (#152) — built once at coordinator
/// startup and shared, not reloaded per request: this runs on every
/// request once `tier != Off`, so a per-request prefix-scan reload would
/// have made revocation enforcement the single most expensive part of the
/// request path it gates.
#[derive(Clone)]
pub struct RevocationCheck {
    pub store: Arc<RevocationStore>,
    pub audit: Option<Arc<AuditLogger>>,
}

fn is_serial_revoked(revocation: &RevocationCheck, serial_hex: &str) -> bool {
    revocation.store.is_revoked(serial_hex)
}

fn audit_revoked_used(
    revocation: &RevocationCheck,
    tier: ClientCertTier,
    path: &str,
    cert: &VerifiedPeerCert,
) {
    let Some(audit) = revocation.audit.as_ref() else {
        return;
    };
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
    let Some(audit) = revocation.audit.as_ref() else {
        return;
    };
    let details = serde_json::json!({ "path": path, "reason": reason });
    if let Err(err) = audit.log(EventType::OperatorCertMissing, actor, details, None) {
        tracing::error!(error = %err, "operator_cert_missing audit write failed");
    }
}

/// Mirrors `isLoopbackRemote`: true iff `addr`'s IP is loopback
/// (127.0.0.0/8 or ::1). Any non-loopback peer sending `X-SSL-Client-*`
/// headers is treated as if those headers weren't present — Nginx is
/// expected to run on the same host as the coordinator.
fn is_loopback_remote(addr: &std::net::SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// Mirrors `cnFromDN`: extracts the `CN` attribute from an RFC 2253 /
/// OpenSSL-style Distinguished Name string like `"CN=alice@ops,O=Helion"`.
/// Returns `None` if no `CN` attribute is present. Defensive, not a full DN
/// parser — same scope as the Go original (Nginx doesn't emit unescaped
/// commas inside a CN it forwards).
fn cn_from_dn(dn: &str) -> Option<&str> {
    for part in dn.split(',') {
        let part = part.trim();
        if let Some(eq) = part.find('=') {
            if part[..eq].trim().eq_ignore_ascii_case("cn") {
                let cn = part[eq + 1..].trim();
                if !cn.is_empty() {
                    return Some(cn);
                }
            }
        }
    }
    None
}

/// Mirrors `extractVerifiedPeer`'s Nginx-proxy branch — the loopback-only
/// half `extractVerifiedPeer`'s direct-TLS branch doesn't need (that's
/// [`VerifiedPeerCert`], already stamped into the request extension by
/// `helion-coordinator`'s TLS acceptor before this ever runs). Returns
/// `None` unless every one of these holds: the immediate peer (per
/// [`ConnectInfo`]) is loopback, `X-SSL-Client-Verify: SUCCESS` is present,
/// and `X-SSL-Client-S-DN` yields a non-empty CN. `X-SSL-Client-Serial` is
/// optional — when present and it fails to normalise
/// ([`helion_pqcrypto::revocation::normalize_serial_hex`]), the whole
/// header set is trusted anyway with an empty serial, matching Go's
/// `extractVerifiedPeer` (a malformed serial header degrades to
/// serial-less trust, not a hard reject — the CN/Verify pair is Nginx's
/// actual verification result).
fn extract_loopback_proxy_cert(
    headers: &HeaderMap,
    peer: Option<&std::net::SocketAddr>,
) -> Option<VerifiedPeerCert> {
    let peer = peer?;
    if !is_loopback_remote(peer) {
        return None;
    }
    let verified = headers
        .get("X-SSL-Client-Verify")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("SUCCESS"));
    if !verified {
        return None;
    }
    let dn = headers
        .get("X-SSL-Client-S-DN")
        .and_then(|v| v.to_str().ok())?;
    let cn = cn_from_dn(dn)?;
    let serial_hex = headers
        .get("X-SSL-Client-Serial")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|raw| helion_pqcrypto::revocation::normalize_serial_hex(raw).ok())
        .unwrap_or_default();
    Some(VerifiedPeerCert {
        cn: cn.to_string(),
        serial_hex,
    })
}

fn revoked_response() -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse {
            error: "client certificate is revoked".into(),
        }),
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

    let mut cert = req
        .extensions()
        .get::<Option<VerifiedPeerCert>>()
        .cloned()
        .flatten();
    // #156 — Nginx loopback-proxy header path. Only consulted when the TLS
    // acceptor didn't already resolve a direct cert; mirrors Go's
    // `extractVerifiedPeer` trying the direct-TLS branch first.
    if cert.is_none() {
        let peer = req
            .extensions()
            .get::<ConnectInfo<std::net::SocketAddr>>()
            .map(|ConnectInfo(addr)| addr);
        cert = extract_loopback_proxy_cert(req.headers(), peer);
    }

    if let Some(cert) = cert {
        // Stamp the resolved cert into the extension so downstream
        // extractors (`MaybeVerifiedPeerCert`, `AuthenticatedPrincipal`)
        // see it too — load-bearing for #156's loopback-proxy path, which
        // has no extension until this middleware resolves one from
        // headers. A no-op when the TLS acceptor already set it.
        req.extensions_mut()
            .insert::<Option<VerifiedPeerCert>>(Some(cert.clone()));
        // Serial-less certs (the Nginx loopback-proxy path, #156, or a
        // proxy header set with no `X-SSL-Client-Serial`) skip the
        // revocation check entirely, matching Go: that deployment shape
        // relies on the proxy's own `ssl_crl`.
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
            req.extensions_mut()
                .insert::<Option<VerifiedPeerCert>>(None);
            audit_missing(
                revocation,
                &path,
                &cert.cn,
                "revoked_cert_treated_as_certless",
            );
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
                    error: "client certificate required (HELION_REST_CLIENT_CERT_REQUIRED=on)"
                        .into(),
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
        assert_eq!(
            "off".parse::<ClientCertTier>().unwrap(),
            ClientCertTier::Off
        );
        assert_eq!(
            "warn".parse::<ClientCertTier>().unwrap(),
            ClientCertTier::Warn
        );
        assert_eq!("on".parse::<ClientCertTier>().unwrap(), ClientCertTier::On);
        assert_eq!(
            "  ON  ".parse::<ClientCertTier>().unwrap(),
            ClientCertTier::On
        );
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
        let cert = VerifiedPeerCert {
            cn: "alice@ops".into(),
            serial_hex: "abcd".into(),
        };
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

    fn router(
        tier: ClientCertTier,
        cert: Option<VerifiedPeerCert>,
        revocation: Option<RevocationCheck>,
    ) -> Router {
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
        let db =
            Arc::new(helion_persistence::Store::open(dir.path().join("revocation.redb")).unwrap());
        let store = Arc::new(RevocationStore::load(db).unwrap());
        store
            .revoke(helion_pqcrypto::revocation::RevocationRecord {
                serial_hex: revoked_serial_hex.to_string(),
                common_name: "alice@ops".into(),
                revoked_at: time::OffsetDateTime::now_utc(),
                revoked_by: "admin".into(),
                reason: "laptop stolen".into(),
            })
            .unwrap();
        (dir, RevocationCheck { store, audit: None })
    }

    async fn spawn(app: Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    /// Like [`spawn`], but serves with real `ConnectInfo` — #156's
    /// loopback-proxy path reads the peer address from it, same reasoning
    /// as `webauthn_handlers::tests::spawn_with_connect_info`.
    async fn spawn_with_connect_info(app: Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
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
        let cert = VerifiedPeerCert {
            cn: "alice@ops".into(),
            serial_hex: "abcd".into(),
        };
        let addr = spawn(router(ClientCertTier::On, Some(cert), None)).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn on_tier_exempts_healthz_and_readyz() {
        let addr = spawn(router(ClientCertTier::On, None, None)).await;
        let healthz = reqwest::get(format!("http://{addr}/healthz"))
            .await
            .unwrap();
        let readyz = reqwest::get(format!("http://{addr}/readyz")).await.unwrap();
        assert_eq!(healthz.status(), 200);
        assert_eq!(readyz.status(), 200);
    }

    // ── #151 revocation gate ─────────────────────────────────────────────

    #[tokio::test]
    async fn on_tier_rejects_revoked_cert() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert {
            cn: "alice@ops".into(),
            serial_hex: "abcd".into(),
        };
        let addr = spawn(router(ClientCertTier::On, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn on_tier_serves_non_revoked_cert() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert {
            cn: "alice@ops".into(),
            serial_hex: "ffff".into(),
        };
        let addr = spawn(router(ClientCertTier::On, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn warn_tier_serves_revoked_cert_as_cert_less() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert {
            cn: "alice@ops".into(),
            serial_hex: "abcd".into(),
        };
        let addr = spawn(router(ClientCertTier::Warn, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn warn_tier_strips_revoked_cert_extension_from_downstream_extractors() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert {
            cn: "alice@ops".into(),
            serial_hex: "abcd".into(),
        };
        let addr = spawn(router(ClientCertTier::Warn, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/whoami")).await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "");
    }

    #[tokio::test]
    async fn on_tier_skips_revocation_check_for_serial_less_cert() {
        let (_dir, revocation) = revocation_check("abcd");
        let cert = VerifiedPeerCert {
            cn: "alice@ops".into(),
            serial_hex: String::new(),
        };
        let addr = spawn(router(ClientCertTier::On, Some(cert), Some(revocation))).await;
        let resp = reqwest::get(format!("http://{addr}/foo")).await.unwrap();
        assert_eq!(resp.status(), 200);
    }

    // ── #156 loopback-proxy header path ──────────────────────────────────

    #[test]
    fn cn_from_dn_extracts_common_name() {
        assert_eq!(cn_from_dn("CN=alice@ops,O=Helion"), Some("alice@ops"));
        assert_eq!(cn_from_dn("O=Helion,CN=alice@ops"), Some("alice@ops"));
        assert_eq!(cn_from_dn("cn=bob@ops"), Some("bob@ops"));
        assert_eq!(cn_from_dn("O=Helion"), None);
        assert_eq!(cn_from_dn(""), None);
        assert_eq!(cn_from_dn("CN="), None);
    }

    #[test]
    fn is_loopback_remote_true_for_v4_and_v6() {
        assert!(is_loopback_remote(&"127.0.0.1:1234".parse().unwrap()));
        assert!(is_loopback_remote(&"[::1]:1234".parse().unwrap()));
        assert!(!is_loopback_remote(&"10.0.0.5:1234".parse().unwrap()));
    }

    #[tokio::test]
    async fn on_tier_serves_loopback_proxy_header_request_as_verified() {
        let addr = spawn_with_connect_info(router(ClientCertTier::On, None, None)).await;
        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/whoami"))
            .header("X-SSL-Client-Verify", "SUCCESS")
            .header("X-SSL-Client-S-DN", "CN=alice@ops,O=Helion")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "alice@ops");
    }

    #[tokio::test]
    async fn on_tier_rejects_loopback_proxy_header_request_missing_verify() {
        let addr = spawn_with_connect_info(router(ClientCertTier::On, None, None)).await;
        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/foo"))
            .header("X-SSL-Client-S-DN", "CN=alice@ops,O=Helion")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            401,
            "no X-SSL-Client-Verify header must not be trusted"
        );
    }

    #[tokio::test]
    async fn on_tier_rejects_loopback_proxy_headers_with_failed_verify() {
        let addr = spawn_with_connect_info(router(ClientCertTier::On, None, None)).await;
        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/foo"))
            .header("X-SSL-Client-Verify", "FAILED")
            .header("X-SSL-Client-S-DN", "CN=alice@ops,O=Helion")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn direct_tls_extension_takes_precedence_over_loopback_proxy_headers() {
        let cert = VerifiedPeerCert {
            cn: "direct-tls-cn".into(),
            serial_hex: String::new(),
        };
        let addr = spawn_with_connect_info(router(ClientCertTier::On, Some(cert), None)).await;
        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/whoami"))
            .header("X-SSL-Client-Verify", "SUCCESS")
            .header("X-SSL-Client-S-DN", "CN=header-cn,O=Helion")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "direct-tls-cn");
    }

    #[tokio::test]
    async fn loopback_proxy_serial_header_feeds_the_revocation_check() {
        let (_dir, revocation) = revocation_check("beef");
        let addr =
            spawn_with_connect_info(router(ClientCertTier::On, None, Some(revocation))).await;
        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/foo"))
            .header("X-SSL-Client-Verify", "SUCCESS")
            .header("X-SSL-Client-S-DN", "CN=alice@ops,O=Helion")
            .header("X-SSL-Client-Serial", "BEEF")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            401,
            "a revoked serial forwarded via X-SSL-Client-Serial must be rejected too"
        );
    }

    #[tokio::test]
    async fn loopback_proxy_malformed_serial_header_degrades_to_serial_less_trust() {
        let addr = spawn_with_connect_info(router(ClientCertTier::On, None, None)).await;
        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/whoami"))
            .header("X-SSL-Client-Verify", "SUCCESS")
            .header("X-SSL-Client-S-DN", "CN=alice@ops,O=Helion")
            .header("X-SSL-Client-Serial", "not-hex!!")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "a malformed serial header must not hard-reject the CN/Verify pair"
        );
        assert_eq!(resp.text().await.unwrap(), "alice@ops");
    }
}
