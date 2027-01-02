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
//! token. The feature-33 cert-CN binding is enforced in both extractors via
//! `check_cert_binding`. WebAuthn-tier enforcement (feature 34) is
//! wired in `webauthn_handlers::webauthn_tier_check`, applied to that
//! module's non-bootstrap routes only — see #139. Group membership
//! (feature 38's `populateGroups`) is wired via `AuthState::groups` (#143):
//! when set, both extractors call `GroupStore::groups_for` and attach the
//! result via `Principal::with_groups`, mirroring Go's
//! `resolvePrincipalFromClaims` and `populateGroups` together. `None` (the
//! default for states that don't need it) leaves `Principal` group-less,
//! same as before #143.
//!
//! ## Audit rows
//!
//! `authz_deny`, `auth_failure` and `token_cert_cn_mismatch` rows are written
//! through [`auth_audit_scope`]'s per-request task-local, and only where that
//! layer is composed (the coordinator binary; not unit-test routers, where
//! nothing is written). It is a task-local rather than a field on
//! [`AuthState`] because `AuthState` is built as a literal in about 60 places
//! and [`authz_check`] has no state and about 35 call sites. An audit write
//! failure is logged and never changes the HTTP response.
//!
//! ## Auth events
//!
//! Where [`auth_events_scope`] is composed, the REST auth path publishes
//! `auth.ok` and `auth.fail` on the event bus, and token issuance publishes
//! `auth.token_mint` and `auth.rate_limit`, for analytics and webhooks.
//! Without the scope (unit-test routers, the WebSocket upgrade task) the
//! publishers are no-ops. No event carries a token, `Authorization` header or
//! error text.

use crate::mtls::{MaybeVerifiedPeerCert, VerifiedPeerCert};
use axum::extract::{FromRef, FromRequestParts};
use axum::http::{header, request::Parts, StatusCode};
use axum::response::{IntoResponse, Json};
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, DenyError, Principal, Resource, ResourceKind};
use helion_events::topics::{self, auth_fail_reason};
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

/// Per-request audit context for the auth path: what Go reads off `s.audit`
/// and the `*http.Request` in `authMiddleware`/`emitAuthzDeny`.
#[derive(Clone)]
pub(crate) struct AuthAuditContext {
    audit: Arc<AuditLogger>,
    path: String,
    method: String,
    remote_addr: String,
}

tokio::task_local! {
    static AUTH_AUDIT: AuthAuditContext;
}

/// Runs `f` with the current request's audit context. Outside an
/// [`auth_audit_scope`] (unit-test routers) this is a no-op, like `audit: None`
/// on the `*ApiState`s.
fn with_auth_audit(f: impl FnOnce(&AuthAuditContext)) {
    let _ = AUTH_AUDIT.try_with(f);
}

/// The current request's audit context, for code that will run outside its
/// task (a WebSocket upgrade). `None` outside an [`auth_audit_scope`].
pub(crate) fn capture_auth_audit() -> Option<AuthAuditContext> {
    AUTH_AUDIT.try_with(Clone::clone).ok()
}

/// Runs `f` under a context taken by [`capture_auth_audit`], so that what it
/// denies is persisted as it would be in the request's own task.
pub(crate) fn with_captured_auth_audit<R>(
    captured: Option<AuthAuditContext>,
    f: impl FnOnce() -> R,
) -> R {
    match captured {
        Some(ctx) => AUTH_AUDIT.sync_scope(ctx, f),
        None => f(),
    }
}

/// Router-wide layer that makes the coordinator's audit logger, plus the
/// request's path, method and peer address, visible to the auth path for the
/// duration of the request. It backs the persisted `authz_deny`,
/// `auth_failure` and `token_cert_cn_mismatch` rows.
///
/// A task-local rather than a field on [`AuthState`] or a parameter of
/// [`authz_check`]: `AuthState` is built as a struct literal in about 60
/// places and `authz_check` is a free function called from about 35 handler
/// sites, so either would touch all of them. Axum polls the extractors and the
/// handler inside `next.run`, in the same task, so they all see the scope.
/// Code that runs in a spawned task (a WebSocket upgrade) does not, unless it
/// carries the context over with [`capture_auth_audit`].
pub async fn auth_audit_scope(
    audit: Arc<AuditLogger>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let remote_addr = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.to_string())
        .unwrap_or_default();
    let ctx = AuthAuditContext {
        audit,
        path: req.uri().path().to_string(),
        method: req.method().as_str().to_string(),
        remote_addr,
    };
    AUTH_AUDIT.scope(ctx, next.run(req)).await
}

/// Per-request context for the `auth.*` events: what Go reads off the
/// `*http.Request` in its `recordAuth*` helpers.
struct AuthEventContext {
    bus: helion_events::EventBus,
    remote_addr: String,
    user_agent: String,
    path: String,
    /// Set once the caller authenticates, so that events published later by
    /// the handler can name who acted.
    subject: std::sync::OnceLock<String>,
}

tokio::task_local! {
    static AUTH_EVENTS: AuthEventContext;
}

/// Router-wide layer that makes the event bus, plus the request's peer
/// address, user agent and path, visible to the auth path for the duration of
/// the request. A task-local for the same reason as [`auth_audit_scope`], and
/// separate from it so that either can be composed alone.
pub async fn auth_events_scope(
    bus: helion_events::EventBus,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let remote_addr = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.to_string())
        .unwrap_or_default();
    let user_agent = crate::job_handlers::truncate_ua(
        req.headers()
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
    );
    let ctx = AuthEventContext {
        bus,
        remote_addr,
        user_agent,
        // Never the query string, which can carry secrets.
        path: req.uri().path().to_string(),
        subject: std::sync::OnceLock::new(),
    };
    AUTH_EVENTS.scope(ctx, next.run(req)).await
}

/// Runs `f` with the current request's event context; a no-op outside an
/// [`auth_events_scope`].
fn with_auth_events(f: impl FnOnce(&AuthEventContext)) {
    let _ = AUTH_EVENTS.try_with(f);
}

fn publish_auth_ok(subject: &str) {
    with_auth_events(|ctx| {
        // A second set would only repeat the same caller.
        let _ = ctx.subject.set(subject.to_string());
        ctx.bus.publish(helion_events::Event::new(
            topics::AUTH_OK,
            json!({
                "actor": subject,
                "remote_ip": ctx.remote_addr,
                "user_agent": ctx.user_agent,
            }),
        ));
    });
}

/// `reason` is one of the [`auth_fail_reason`] constants, never error text,
/// which could echo parts of the credential.
fn publish_auth_fail(reason: &str, actor: &str) {
    with_auth_events(|ctx| {
        ctx.bus.publish(helion_events::Event::new(
            topics::AUTH_FAIL,
            json!({
                "reason": reason,
                "actor": actor,
                "remote_ip": ctx.remote_addr,
                "user_agent": ctx.user_agent,
            }),
        ));
    });
}

/// Publishes `auth.token_mint` for an issued token; the token itself is not a
/// parameter, so it cannot reach the event.
pub(crate) fn publish_token_mint(subject: &str, role: &str, ttl_hours: u64) {
    with_auth_events(|ctx| {
        ctx.bus.publish(helion_events::Event::new(
            topics::AUTH_TOKEN_MINT,
            json!({
                "actor": ctx.subject.get().map(String::as_str).unwrap_or(""),
                "subject": subject,
                "role": role,
                "ttl_hours": ttl_hours,
            }),
        ));
    });
}

pub(crate) fn publish_auth_rate_limit() {
    with_auth_events(|ctx| {
        ctx.bus.publish(helion_events::Event::new(
            topics::AUTH_RATE_LIMIT,
            json!({
                "actor": ctx.subject.get().map(String::as_str).unwrap_or(""),
                "path": ctx.path,
                "remote_ip": ctx.remote_addr,
            }),
        ));
    });
}

/// Maps a token validation error onto an [`auth_fail_reason`], as Go's
/// `classifyAuthFailure` does by substring. The extra words are how
/// `jsonwebtoken` spells a malformed token. The decode errors are tested first
/// because their text can quote the caller's own token, which must not pick
/// the reason by saying "expired" or "revoked". `revoked` is tested before the
/// signature words because the revoked message also says "invalid".
fn classify_auth_failure(message: &str) -> &'static str {
    const UNDECODABLE: [&str; 3] = ["base64", "json error", "utf-8"];
    const MALFORMED: [&str; 3] = ["invalidtoken", "malformed", "format"];
    let msg = message.to_lowercase();
    if UNDECODABLE.iter().any(|word| msg.contains(word)) {
        auth_fail_reason::INVALID_FORMAT
    } else if msg.contains("expired") {
        auth_fail_reason::EXPIRED
    } else if msg.contains("revoked") {
        auth_fail_reason::REVOKED
    } else if msg.contains("invalidsignature")
        || (msg.contains("invalid") && msg.contains("signature"))
    {
        auth_fail_reason::INVALID_SIGNATURE
    } else if MALFORMED.iter().any(|word| msg.contains(word)) {
        auth_fail_reason::INVALID_FORMAT
    } else {
        auth_fail_reason::INVALID_SIGNATURE
    }
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn unauthorized(message: &str) -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse {
            error: message.into(),
        }),
    )
        .into_response()
}

/// Validates the bearer token in `parts` against `auth_state`, returning
/// the raw [`helion_auth::Claims`] on success. Shared by
/// [`AuthenticatedPrincipal`] (which only needs the resolved [`Principal`])
/// and [`AuthenticatedClaims`] (which also needs `claims.auth_method`, e.g.
/// for WebAuthn-tier enforcement).
#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
async fn authenticate(
    parts: &mut Parts,
    auth_state: &AuthState,
) -> Result<helion_auth::Claims, axum::response::Response> {
    let missing_header = || {
        audit_auth_failure("missing authorization header");
        publish_auth_fail(auth_fail_reason::MISSING_TOKEN, "");
        unauthorized("missing or invalid authorization header")
    };
    let header_value = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(missing_header)?;
    let token = header_value
        .strip_prefix("Bearer ")
        .ok_or_else(missing_header)?;

    auth_state.tokens.validate_token(token).map_err(|err| {
        tracing::warn!(error = %err, "token validation failed");
        audit_auth_failure(&err.to_string());
        publish_auth_fail(classify_auth_failure(&err.to_string()), "");
        unauthorized("authentication failed")
    })
}

/// Writes Go's `auth_failure` row (`LogAuthFailure`) for the current request,
/// when an [`auth_audit_scope`] is active; otherwise a no-op.
fn audit_auth_failure(reason: &str) {
    with_auth_audit(|ctx| {
        if let Err(err) = ctx.audit.log_auth_failure(reason, &ctx.remote_addr) {
            tracing::error!(error = %err, "auth_failure audit write failed");
        }
    });
}

/// Go's lower-case action string (`internal/authz/authz.go`). Exhaustive on
/// purpose: a new variant must fail to compile here rather than audit wrongly.
fn action_str(a: Action) -> &'static str {
    match a {
        Action::Read => "read",
        Action::List => "list",
        Action::Write => "write",
        Action::Cancel => "cancel",
        Action::Delete => "delete",
        Action::Reveal => "reveal",
        Action::Admin => "admin",
    }
}

/// Go's lower-case resource-kind string; exhaustive for the same reason as
/// [`action_str`].
fn resource_kind_str(k: ResourceKind) -> &'static str {
    match k {
        ResourceKind::Job => "job",
        ResourceKind::Workflow => "workflow",
        ResourceKind::Dataset => "dataset",
        ResourceKind::Model => "model",
        ResourceKind::Service => "service",
        ResourceKind::System => "system",
    }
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
            MaybeVerifiedPeerCert::from_request_parts(parts, state)
                .await
                .unwrap();
        check_cert_binding(&claims, peer_cert.as_ref())?;
        publish_auth_ok(&claims.sub);
        let principal = principal_from_claims(&claims, peer_cert.as_ref());
        Ok(AuthenticatedPrincipal(populate_groups(
            principal,
            &auth_state,
        )))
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
            MaybeVerifiedPeerCert::from_request_parts(parts, state)
                .await
                .unwrap();
        check_cert_binding(&claims, peer_cert.as_ref())?;
        publish_auth_ok(&claims.sub);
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
        if let Err(err) = audit.log(
            EventType::WebauthnRequired,
            &subject,
            details,
            Some(principal),
        ) {
            tracing::warn!(error = %err, "audit log webauthn event failed");
        }
    }

    if tier == helion_webauthn::Tier::On {
        return Err(unauthorized(
            "WebAuthn-backed JWT required (HELION_AUTH_WEBAUTHN_REQUIRED=on)",
        ));
    }
    Ok(())
}

/// Mirrors the feature-33 block in Go's `authMiddleware`: a token minted with
/// a non-empty `required_cn` is only honoured when the request carries a
/// verified client cert whose CN equals it exactly (no trimming or case
/// folding; minting already trims). No cert counts as an empty CN, so a bound
/// token never authenticates on a cert-less request. Unbound tokens pass
/// untouched. The refusal body is the same `"authentication failed"` a bad
/// signature gets, so a caller cannot tell a wrong binding from a bad token.
/// A mismatch is `tracing::warn!`ed and, where an [`auth_audit_scope`] is
/// active (the coordinator binary, not unit-test routers or the WebSocket
/// upgrade task), persisted as `EventType::TokenCertCnMismatch`.
#[allow(clippy::result_large_err)]
pub(crate) fn check_cert_binding(
    claims: &helion_auth::Claims,
    peer_cert: Option<&VerifiedPeerCert>,
) -> Result<(), axum::response::Response> {
    if claims.required_cn.is_empty() {
        return Ok(());
    }
    let observed = peer_cert.map(|c| c.cn.as_str()).unwrap_or("");
    if observed == claims.required_cn {
        return Ok(());
    }
    tracing::warn!(
        subject = %claims.sub,
        required_cn = %claims.required_cn,
        observed_cn = %observed,
        jti = %claims.jti,
        "token_cert_cn_mismatch: rejecting"
    );
    with_auth_audit(|ctx| {
        let details = json!({
            "subject": claims.sub,
            "required_cn": claims.required_cn,
            "observed_cn": observed,
            "remote": ctx.remote_addr,
            "path": ctx.path,
            "jti": claims.jti,
        });
        if let Err(err) = ctx
            .audit
            .log(EventType::TokenCertCnMismatch, &claims.sub, details, None)
        {
            tracing::error!(error = %err, "token_cert_cn_mismatch audit write failed");
        }
    });
    publish_auth_fail(auth_fail_reason::INVALID_SIGNATURE, &claims.sub);
    Err(unauthorized("authentication failed"))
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
pub(crate) fn principal_from_claims(
    claims: &helion_auth::Claims,
    peer_cert: Option<&VerifiedPeerCert>,
) -> Principal {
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
pub fn authz_check(
    p: &Principal,
    action: Action,
    res: &Resource,
) -> Result<(), axum::response::Response> {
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
        with_auth_audit(|ctx| {
            let mut details = json!({
                "code": de.code.to_string(),
                "action": action_str(de.action),
                "resource_kind": resource_kind_str(de.resource_kind),
                "reason": de.reason,
                "path": ctx.path,
                "method": ctx.method,
                "principal_kind": p.kind_name(),
            });
            if let Some(map) = details.as_object_mut() {
                if !res.id.is_empty() {
                    map.insert("resource_id".into(), json!(res.id));
                }
                if !res.owner_principal.is_empty() {
                    map.insert("resource_owner".into(), json!(res.owner_principal));
                }
            }
            if let Err(err) = ctx
                .audit
                .log(EventType::AuthzDeny, &p.id(), details, Some(p))
            {
                tracing::error!(error = %err, "authz_deny audit write failed");
            }
        });
        (
            StatusCode::FORBIDDEN,
            Json(ForbiddenResponse {
                error: "forbidden",
                code: de.code.to_string(),
            }),
        )
            .into_response()
    })
}

#[cfg(test)]
pub(crate) mod tests {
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
        let cert = VerifiedPeerCert {
            cn: "bob@ops".into(),
            serial_hex: "deadbeef".into(),
        };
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
        let cert = VerifiedPeerCert {
            cn: "bob@ops".into(),
            serial_hex: "deadbeef".into(),
        };
        // A cert-bearing connection always resolves to Operator, even if the
        // accompanying JWT carries a role that would otherwise map to Node/Job.
        let p = principal_from_claims(&claims("node"), Some(&cert));
        assert!(matches!(
            p.kind(),
            helion_authz::PrincipalKind::Operator { .. }
        ));
    }

    fn bound_claims() -> helion_auth::Claims {
        helion_auth::Claims {
            required_cn: "alice@ops".into(),
            ..claims("admin")
        }
    }

    fn cert(cn: &str) -> VerifiedPeerCert {
        VerifiedPeerCert {
            cn: cn.into(),
            serial_hex: "deadbeef".into(),
        }
    }

    #[test]
    fn unbound_token_passes_with_or_without_cert() {
        assert!(check_cert_binding(&claims("admin"), None).is_ok());
        assert!(check_cert_binding(&claims("admin"), Some(&cert("bob@ops"))).is_ok());
    }

    #[test]
    fn bound_token_without_cert_is_rejected() {
        let err = check_cert_binding(&bound_claims(), None).unwrap_err();
        assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn bound_token_with_other_cn_is_rejected() {
        let err = check_cert_binding(&bound_claims(), Some(&cert("mallory@ops"))).unwrap_err();
        assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn bound_token_with_matching_cn_passes() {
        assert!(check_cert_binding(&bound_claims(), Some(&cert("alice@ops"))).is_ok());
    }

    #[test]
    fn bound_token_cn_compare_is_case_sensitive() {
        let err = check_cert_binding(&bound_claims(), Some(&cert("Alice@ops"))).unwrap_err();
        assert_eq!(err.status(), StatusCode::UNAUTHORIZED);
    }

    fn token_state() -> (tempfile::TempDir, AuthState) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        (
            dir,
            AuthState {
                tokens,
                groups: None,
            },
        )
    }

    fn request_parts(token: &str, peer: Option<VerifiedPeerCert>) -> Parts {
        let mut parts = axum::http::Request::builder()
            .uri("/x")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(())
            .unwrap()
            .into_parts()
            .0;
        parts.extensions.insert::<Option<VerifiedPeerCert>>(peer);
        parts
    }

    fn bound_token(state: &AuthState) -> String {
        state
            .tokens
            .generate_token_with_cn("alice", "admin", "alice@ops", helion_auth::TOKEN_EXPIRY)
            .unwrap()
    }

    #[tokio::test]
    async fn principal_extractor_rejects_bound_token_without_cert_with_signature_failure_body() {
        let (_dir, state) = token_state();
        let mut parts = request_parts(&bound_token(&state), None);
        match <AuthenticatedPrincipal as FromRequestParts<AuthState>>::from_request_parts(
            &mut parts, &state,
        )
        .await
        {
            Ok(_) => panic!("bound token without a cert must be rejected"),
            Err(resp) => {
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
                let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                assert_eq!(&body[..], br#"{"error":"authentication failed"}"#);
            }
        }
    }

    #[tokio::test]
    async fn principal_extractor_rejects_bound_token_with_other_cn() {
        let (_dir, state) = token_state();
        let mut parts = request_parts(&bound_token(&state), Some(cert("bob@ops")));
        match <AuthenticatedPrincipal as FromRequestParts<AuthState>>::from_request_parts(
            &mut parts, &state,
        )
        .await
        {
            Ok(_) => panic!("bound token with another CN must be rejected"),
            Err(resp) => assert_eq!(resp.status(), StatusCode::UNAUTHORIZED),
        }
    }

    #[tokio::test]
    async fn principal_extractor_accepts_bound_token_with_matching_cert() {
        let (_dir, state) = token_state();
        let mut parts = request_parts(&bound_token(&state), Some(cert("alice@ops")));
        match <AuthenticatedPrincipal as FromRequestParts<AuthState>>::from_request_parts(
            &mut parts, &state,
        )
        .await
        {
            Ok(AuthenticatedPrincipal(p)) => assert!(matches!(
                p.kind(),
                helion_authz::PrincipalKind::Operator { cn, role } if cn == "alice@ops" && role == "admin"
            )),
            Err(_) => panic!("bound token with the matching cert must be accepted"),
        }
    }

    #[tokio::test]
    async fn claims_extractor_rejects_bound_token_without_cert() {
        let (_dir, state) = token_state();
        let mut parts = request_parts(&bound_token(&state), None);
        match <AuthenticatedClaims as FromRequestParts<AuthState>>::from_request_parts(
            &mut parts, &state,
        )
        .await
        {
            Ok(_) => panic!("bound token without a cert must be rejected"),
            Err(resp) => assert_eq!(resp.status(), StatusCode::UNAUTHORIZED),
        }
    }

    #[tokio::test]
    async fn principal_extractor_accepts_unbound_token_without_cert() {
        let (_dir, state) = token_state();
        let token = state
            .tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let mut parts = request_parts(&token, None);
        match <AuthenticatedPrincipal as FromRequestParts<AuthState>>::from_request_parts(
            &mut parts, &state,
        )
        .await
        {
            Ok(AuthenticatedPrincipal(p)) => {
                assert!(matches!(p.kind(), helion_authz::PrincipalKind::User { .. }))
            }
            Err(_) => panic!("unbound token without a cert must be accepted"),
        }
    }

    // ── auth events (#313) ───────────────────────────────────────────

    /// `router` inside [`auth_events_scope`], publishing on `bus`.
    pub(crate) fn with_events(router: axum::Router, bus: &helion_events::EventBus) -> axum::Router {
        let bus = bus.clone();
        router.layer(axum::middleware::from_fn(move |req, next| {
            auth_events_scope(bus.clone(), req, next)
        }))
    }

    /// Every event published so far. Fails if one of them holds
    /// `request_token` or a `Bearer` header value.
    pub(crate) async fn published(
        sub: &mut helion_events::Subscription,
        request_token: &str,
    ) -> Vec<helion_events::Event> {
        let mut events = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv()).await
        {
            let data = event.data.to_string();
            assert!(!data.contains("Bearer "), "header in {}", event.topic);
            assert!(
                request_token.is_empty() || !data.contains(request_token),
                "request token in {}",
                event.topic
            );
            events.push(event);
        }
        events
    }

    /// Sends one request to `path`, authenticated by `token` when it is not
    /// empty, and returns the status and what was published.
    async fn send(
        state: &AuthState,
        path: &str,
        token: &str,
    ) -> (StatusCode, Vec<helion_events::Event>) {
        use tower::ServiceExt;

        let router = axum::Router::new()
            .route(
                "/principal",
                axum::routing::get(|_: AuthenticatedPrincipal| async {}),
            )
            .route(
                "/claims",
                axum::routing::get(|_: AuthenticatedClaims| async {}),
            )
            .with_state(state.clone());
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe(["*"]);
        let mut request = axum::http::Request::builder().uri(path);
        if !token.is_empty() {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = with_events(router, &bus)
            .oneshot(request.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        (response.status(), published(&mut sub, token).await)
    }

    async fn assert_one_auth_ok(path: &str) {
        let (_dir, state) = token_state();
        let token = state
            .tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();

        let (status, events) = send(&state, path, &token).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].topic, topics::AUTH_OK);
        assert_eq!(events[0].data["actor"], "alice");
    }

    #[tokio::test]
    async fn auth_ok_is_published_once_by_the_principal_extractor() {
        assert_one_auth_ok("/principal").await;
    }

    #[tokio::test]
    async fn auth_ok_is_published_once_by_the_claims_extractor() {
        assert_one_auth_ok("/claims").await;
    }

    async fn assert_one_auth_fail(state: &AuthState, token: &str, reason: &str, actor: &str) {
        let (status, events) = send(state, "/principal", token).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].topic, topics::AUTH_FAIL);
        assert_eq!(events[0].data["reason"], reason);
        assert_eq!(events[0].data["actor"], actor);
    }

    #[tokio::test]
    async fn auth_fail_for_a_missing_token() {
        let (_dir, state) = token_state();
        assert_one_auth_fail(&state, "", "missing_token", "").await;
    }

    #[tokio::test]
    async fn auth_fail_for_an_expired_token() {
        let (_dir, state) = token_state();
        let token = state
            .tokens
            .generate_token("alice", "admin", std::time::Duration::ZERO)
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

        assert_one_auth_fail(&state, &token, "expired", "").await;
    }

    #[tokio::test]
    async fn auth_fail_for_a_revoked_token() {
        let (_dir, state) = token_state();
        let token = state
            .tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let jti = state.tokens.validate_token(&token).unwrap().jti;
        state.tokens.revoke_token(&jti).unwrap();

        assert_one_auth_fail(&state, &token, "revoked", "").await;
    }

    #[tokio::test]
    async fn auth_fail_for_a_malformed_token() {
        let (_dir, state) = token_state();
        assert_one_auth_fail(&state, "abc", "invalid_format", "").await;
    }

    #[tokio::test]
    async fn auth_fail_for_a_certificate_mismatch() {
        let (_dir, state) = token_state();
        let token = bound_token(&state);
        assert_one_auth_fail(&state, &token, "invalid_signature", "alice").await;
    }

    /// The decode error quotes the header's `alg`, which the caller wrote.
    #[tokio::test]
    async fn auth_fail_reason_is_not_picked_by_the_token_header() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let (_dir, state) = token_state();
        let token = format!(
            "{}.{}.c2ln",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"expired","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode("{}"),
        );

        assert_one_auth_fail(&state, &token, "invalid_format", "").await;
    }
}
