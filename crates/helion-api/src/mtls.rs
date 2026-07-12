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
//! This module only extracts the verified peer identity and constructs the
//! `Principal::operator(cn, "")` shape (empty role — same as Go's
//! `principal.Operator(cn, "")`, the JWT still supplies `role`). It does
//! **not** yet:
//! - wire into [`crate::AuthenticatedPrincipal`]/`AuthenticatedClaims`'s
//!   precedence (Go's `clientCertMiddleware` runs *before* `authMiddleware`
//!   and the latter preserves the Operator kind rather than overwriting it)
//! - enforce the `warn`/`on` tier (reject cert-less at 401, audit-log
//!   `operator_cert_missing`)
//! - check `RevocationStore::is_revoked` (feature 31 — that's #151, which
//!   this module's existence is what unblocks)
//! - support the Nginx loopback-proxy header path (`X-SSL-Client-*`) — only
//!   direct TLS termination by the coordinator itself
//!
//! Tracked as a follow-up; see #154's close comment.

use std::fmt;
use std::str::FromStr;

use axum::extract::{Extension, FromRequestParts};
use axum::http::request::Parts;
use helion_authz::Principal;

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
}
