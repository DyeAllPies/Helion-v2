//! Authn/authz wiring for `helion-api`'s REST surface — replaces
//! `internal/api/middleware.go`'s `authMiddleware` and `internal/api/authz.go`'s
//! `authzCheck` for the routes this crate has ported so far
//! (`cluster_handlers`, `workflow_handlers`).
//!
//! [`AuthenticatedPrincipal`] is an axum extractor: it validates the
//! `Authorization: Bearer <jwt>` header against a [`helion_auth::TokenManager`]
//! and resolves a [`helion_authz::Principal`], the same role→kind mapping
//! `resolvePrincipalFromClaims` uses on the Go side. [`authz_check`] is the
//! handler-side adapter mirroring `authzCheck`: it turns a
//! [`helion_authz::DenyError`] into a 403 with the same `{error, code}` body
//! shape.
//!
//! ## Narrower than the Go original
//!
//! No equivalent of `DisableAuth` (Go's dev-mode bypass that stamps a
//! synthetic `dev-admin` principal) — every request needs a valid bearer
//! token. No cert-CN binding check (feature 33, needs the mTLS surface this
//! crate doesn't have yet). WebAuthn-tier enforcement (feature 34) is
//! wired in `webauthn_handlers::webauthn_tier_check`, applied to that
//! module's non-bootstrap routes only — see #139. Group membership
//! (feature 38's `populateGroups`) is wired via `AuthState::groups` (#143):
//! when set, both extractors call `GroupStore::groups_for` and attach the
//! result via `Principal::with_groups`, mirroring Go's
//! `resolvePrincipalFromClaims` and `populateGroups` together. `None` (the
//! default for states that don't need it) leaves `Principal` group-less,
//! same as before #143. No persisted audit
//! trail: `EventAuthzDeny`/`LogAuthFailure` have no Rust port (`internal/audit`
//! isn't ported), so denies and auth failures are only `tracing::warn!`'d,
//! not durably recorded. A Rust audit crate is a separate follow-up; until
//! it lands, this is "wired but not yet auditable."

use crate::mtls::{MaybeVerifiedPeerCert, VerifiedPeerCert};
use axum::extract::{FromRef, FromRequestParts};
use axum::http::{header, request::Parts, StatusCode};
use axum::response::{IntoResponse, Json};
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, DenyError, Principal, Resource};
use helion_groups::GroupStore;
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;

#[derive(Clone)]
pub struct AuthState {
    pub tokens: Arc<helion_auth::TokenManager>,
    /// Group-membership lookup for `Principal::with_groups` (feature 38,
    /// #143). `None` where a route surface has no need for group-share
    /// matching — same optional-wiring pattern as `audit`/`events` on the
    /// individual `*ApiState`s.
    pub groups: Option<Arc<GroupStore>>,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn unauthorized(message: &str) -> axum::response::Response {
    (StatusCode::UNAUTHORIZED, Json(ErrorResponse { error: message.into() })).into_response()
}

/// Validates the bearer token in `parts` against `auth_state`, returning
/// the raw [`helion_auth::Claims`] on success. Shared by
/// [`AuthenticatedPrincipal`] (which only needs the resolved [`Principal`])
/// and [`AuthenticatedClaims`] (which also needs `claims.auth_method`, e.g.
/// for WebAuthn-tier enforcement).
async fn authenticate(
    parts: &mut Parts,
    auth_state: &AuthState,
) -> Result<helion_auth::Claims, axum::response::Response> {
    let header_value = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| unauthorized("missing or invalid authorization header"))?;
    let token = header_value
        .strip_prefix("Bearer ")
        .ok_or_else(|| unauthorized("missing or invalid authorization header"))?;

    auth_state.tokens.validate_token(token).map_err(|err| {
        tracing::warn!(error = %err, "token validation failed");
        unauthorized("authentication failed")
    })
}

/// An authenticated caller, resolved from a validated bearer token.
/// Extracting this is the only way a handler observes a [`Principal`] —
/// there is no "trust the request body" path, unlike the pre-#92 handlers
/// that read `owner_principal` straight off the JSON body.
pub struct AuthenticatedPrincipal(pub Principal);

impl<S> FromRequestParts<S> for AuthenticatedPrincipal
where
    AuthState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = axum::response::Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let auth_state = AuthState::from_ref(state);
        let claims = authenticate(parts, &auth_state).await?;
        let MaybeVerifiedPeerCert(peer_cert) =
            MaybeVerifiedPeerCert::from_request_parts(parts, state).await.unwrap();
        let principal = principal_from_claims(&claims, peer_cert.as_ref());
        Ok(AuthenticatedPrincipal(populate_groups(principal, &auth_state)))
    }
}

/// Like [`AuthenticatedPrincipal`], but also carries `claims.auth_method`
/// (`"webauthn"` after a hardware-key ceremony, empty/"bearer" otherwise) —
/// needed by routes that must enforce `HELION_AUTH_WEBAUTHN_REQUIRED`
/// (feature 34; see `webauthn_handlers::webauthn_tier_check`).
pub struct AuthenticatedClaims {
    pub principal: Principal,
    pub auth_method: String,
}

impl<S> FromRequestParts<S> for AuthenticatedClaims
where
    AuthState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = axum::response::Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let auth_state = AuthState::from_ref(state);
        let claims = authenticate(parts, &auth_state).await?;
        let MaybeVerifiedPeerCert(peer_cert) =
            MaybeVerifiedPeerCert::from_request_parts(parts, state).await.unwrap();
        let principal = principal_from_claims(&claims, peer_cert.as_ref());
        Ok(AuthenticatedClaims {
            principal: populate_groups(principal, &auth_state),
            auth_method: claims.auth_method.clone(),
        })
    }
}

/// Mirrors Go's `adminMiddleware`'s feature-34 block: when `tier` isn't
/// `Off`, a caller whose token wasn't minted via a WebAuthn ceremony
/// (`auth_method != "webauthn"`) is audited (`EventType::WebauthnRequired`)
/// and, in `Tier::On`, rejected with 401. `Tier::Warn` audits and falls
/// through. Shared by every admin-gated route across the crate (#142) —
/// `webauthn_handlers`' own routes call it via [`AuthenticatedClaims`] the
/// same way. Bootstrap ceremony routes (register/login-begin/finish) must
/// never call this — those are the paths a bearer-only operator needs to
/// reach in order to ever get a WebAuthn credential in the first place
/// (mirrors `isWebAuthnBootstrapPath`).
#[allow(clippy::result_large_err)]
pub async fn webauthn_tier_check(
    tier: helion_webauthn::Tier,
    audit: Option<&Arc<AuditLogger>>,
    principal: &Principal,
    auth_method: &str,
    path: &str,
) -> Result<(), axum::response::Response> {
    if tier == helion_webauthn::Tier::Off || auth_method == "webauthn" {
        return Ok(());
    }

    let subject = principal.display_name().to_string();
    if let Some(audit) = audit {
        let details = json!({
            "subject": subject,
            "path": path,
            "enforced": tier == helion_webauthn::Tier::On,
        });
        if let Err(err) = audit.log(EventType::WebauthnRequired, &subject, details, Some(principal)) {
            tracing::warn!(error = %err, "audit log webauthn event failed");
        }
    }

    if tier == helion_webauthn::Tier::On {
        return Err(unauthorized("WebAuthn-backed JWT required (HELION_AUTH_WEBAUTHN_REQUIRED=on)"));
    }
    Ok(())
}

/// Mirrors `resolvePrincipalFromClaims`'s role→kind table, extended for
/// feature-27/35 cert-CN precedence: `"node"` → `Node`, `"job"` → `Job`,
/// anything else (`"admin"`, `"user"`, empty, future roles) → `User`.
///
/// When `peer_cert` is `Some` (the TLS layer verified a client cert on this
/// connection — only possible once `ClientCertTier` is `warn`/`on`), the
/// resolved principal is an `Operator` carrying the cert's CN instead of the
/// JWT subject, with the JWT's role still attached for authz/audit context.
/// Mirrors Go's `authMiddleware` preserving the `Operator` principal
/// `clientCertMiddleware` stamped into the context rather than overwriting
/// it with a JWT-derived one — the cert CN is strictly stronger identity
/// than the bearer token's subject claim alone.
fn principal_from_claims(claims: &helion_auth::Claims, peer_cert: Option<&VerifiedPeerCert>) -> Principal {
    if let Some(cert) = peer_cert {
        return Principal::operator(cert.cn.clone(), claims.role.clone());
    }
    match claims.role.as_str() {
        "node" => Principal::node(claims.sub.clone()),
        "job" => Principal::job(claims.sub.clone()),
        _ => Principal::user(claims.sub.clone(), claims.role.clone()),
    }
}

/// Mirrors Go's `populateGroups`: looks `p`'s [`Principal::id`] up in
/// `auth_state.groups` (when wired) and attaches the result. A lookup
/// failure is logged and treated as "no groups" — a transient store error
/// should degrade to "no group-share access" rather than failing auth
/// outright, same tradeoff `authz_check` makes for deny-reason logging.
fn populate_groups(p: Principal, auth_state: &AuthState) -> Principal {
    let Some(groups) = &auth_state.groups else {
        return p;
    };
    match groups.groups_for(&p.id()) {
        Ok(names) => p.with_groups(names),
        Err(err) => {
            tracing::warn!(error = %err, principal = %p.id(), "group lookup failed");
            p
        }
    }
}

#[derive(Serialize)]
struct ForbiddenResponse {
    error: &'static str,
    code: String,
}

/// Mirrors `Server.authzCheck`: evaluates `p` against `action`/`res` and, on
/// deny, returns the 403 response a handler should return immediately.
/// Allow returns `Ok(())` with no side effects.
#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
pub fn authz_check(p: &Principal, action: Action, res: &Resource) -> Result<(), axum::response::Response> {
    helion_authz::allow(p, action, res).map_err(|de: DenyError| {
        tracing::warn!(
            code = %de.code,
            action = ?de.action,
            resource_kind = ?de.resource_kind,
            resource_id = %res.id,
            principal_kind = de.principal_kind,
            reason = %de.reason,
            "authz deny"
        );
        (
            StatusCode::FORBIDDEN,
            Json(ForbiddenResponse { error: "forbidden", code: de.code.to_string() }),
        )
            .into_response()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(role: &str) -> helion_auth::Claims {
        helion_auth::Claims {
            sub: "alice".into(),
            exp: 0,
            iat: 0,
            jti: "jti-1".into(),
            role: role.into(),
            required_cn: String::new(),
            auth_method: String::new(),
        }
    }

    #[test]
    fn no_peer_cert_falls_back_to_role_table() {
        assert!(matches!(
            principal_from_claims(&claims("admin"), None).kind(),
            helion_authz::PrincipalKind::User { subject, role } if subject == "alice" && role == "admin"
        ));
        assert!(matches!(
            principal_from_claims(&claims("node"), None).kind(),
            helion_authz::PrincipalKind::Node { id } if id == "alice"
        ));
        assert!(matches!(
            principal_from_claims(&claims("job"), None).kind(),
            helion_authz::PrincipalKind::Job { workflow_id } if workflow_id == "alice"
        ));
    }

    #[test]
    fn verified_peer_cert_takes_precedence_with_jwt_role_attached() {
        let cert = VerifiedPeerCert { cn: "bob@ops".into(), serial_hex: "deadbeef".into() };
        let p = principal_from_claims(&claims("admin"), Some(&cert));
        assert!(matches!(
            p.kind(),
            helion_authz::PrincipalKind::Operator { cn, role } if cn == "bob@ops" && role == "admin"
        ));
        assert_eq!(p.id(), "operator:bob@ops");
        assert!(p.is_admin());
    }

    #[test]
    fn verified_peer_cert_overrides_node_and_job_roles_too() {
        let cert = VerifiedPeerCert { cn: "bob@ops".into(), serial_hex: "deadbeef".into() };
        // A cert-bearing connection always resolves to Operator, even if the
        // accompanying JWT carries a role that would otherwise map to Node/Job.
        let p = principal_from_claims(&claims("node"), Some(&cert));
        assert!(matches!(p.kind(), helion_authz::PrincipalKind::Operator { .. }));
    }
}
