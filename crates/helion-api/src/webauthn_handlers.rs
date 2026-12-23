//! WebAuthn/FIDO2 admin-endpoint REST handlers — ports
//! `internal/api/handlers_webauthn.go` (feature 34) onto `helion_webauthn`'s
//! storage/session primitives (#81) plus the `webauthn-rs` ceremony crate,
//! which is the "whichever Rust ceremony crate Phase 4 picks" choice that
//! crate's own doc comment deferred.
//!
//! Routes (all admin-only — mirrors Go's `adminMiddleware` wrapping every
//! handler in this file):
//!
//!   POST   /admin/webauthn/register-begin
//!   POST   /admin/webauthn/register-finish
//!   POST   /admin/webauthn/login-begin
//!   POST   /admin/webauthn/login-finish
//!   GET    /admin/webauthn/credentials
//!   DELETE /admin/webauthn/credentials/{id}
//!
//! ## Storage shape
//!
//! `helion_webauthn::CredentialRecord.credential.public_key` holds the
//! entire serialized `webauthn_rs::prelude::Passkey` blob rather than a
//! raw COSE key — `Passkey` carries attestation/counter/backup-state that
//! `helion_webauthn::Credential` deliberately doesn't model (its own doc
//! comment: "whichever ceremony crate Phase 4 picks"). `credential.id` and
//! `credential.sign_count` stay in sync with the blob for the store's own
//! invariants (`update_sign_count`'s replay check, listing) but the blob is
//! the ceremony-verification source of truth.
//!
//! ## Narrower than the Go original
//!
//! No `aaguid_hex` on the credential-list response — `Passkey`'s public API
//! doesn't expose the attested AAGUID.
//!
//! ## WebAuthn-tier enforcement (feature 34, #139)
//!
//! Mirrors Go's `adminMiddleware`: when `HELION_AUTH_WEBAUTHN_REQUIRED` is
//! `warn`/`on`, every admin route in this module *except* the four
//! ceremony routes (register-begin/finish, login-begin/finish — a fresh
//! operator has no WebAuthn credential yet, so those must stay reachable
//! with a legacy bearer token) requires `claims.auth_method == "webauthn"`.
//! `list_credentials` and `revoke_credential` are the two routes this
//! applies to today; `warn` logs+audits and falls through, `on` also
//! rejects with 401. [`webauthn_tier_check`] is the shared gate — any
//! future admin route ported into this crate that should be covered by
//! the same policy can call it the same way.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRef, Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::Principal;
use helion_webauthn::{
    decode_credential_id, encode_credential_id, user_handle_for, Credential as WaCredential,
    CredentialRecord, CredentialStore, Error as StoreError, SessionPurpose, SessionStore,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::OffsetDateTime;
use webauthn_rs::prelude::{
    CreationChallengeResponse, Passkey, PasskeyAuthentication, PasskeyRegistration,
    PublicKeyCredential, RegisterPublicKeyCredential, RequestChallengeResponse, Url, Uuid,
    Webauthn, WebauthnBuilder,
};

use crate::auth::{AuthState, AuthenticatedClaims, AuthenticatedPrincipal};

/// Lifetime of a WebAuthn-minted JWT. Short (15 minutes) because the
/// hardware touch is the load-bearing security property — mirrors Go's
/// `webauthnTTL`.
const WEBAUTHN_TTL: Duration = Duration::from_secs(15 * 60);

/// Builds the `Webauthn` ceremony instance. `rp_origin` must be a full
/// origin URL (`https://dashboard.example.com`); `rp_id` is normally its
/// hostname.
pub fn build_webauthn(rp_id: &str, rp_origin: &str, rp_name: &str) -> anyhow::Result<Webauthn> {
    let origin = Url::parse(rp_origin)?;
    let builder = WebauthnBuilder::new(rp_id, &origin)?.rp_name(rp_name);
    Ok(builder.build()?)
}

#[derive(Clone)]
pub struct WebAuthnApiState {
    pub webauthn: Arc<Webauthn>,
    pub store: Arc<dyn CredentialStore + Send + Sync>,
    pub reg_sessions: Arc<SessionStore<PasskeyRegistration>>,
    pub auth_sessions: Arc<SessionStore<PasskeyAuthentication>>,
    pub tokens: Arc<helion_auth::TokenManager>,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.audit != nil` guard.
    pub audit: Option<Arc<AuditLogger>>,
    /// `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement posture (feature 34).
    /// Defaults to `Tier::Off` via [`WebAuthnApiState::new`]'s caller if
    /// unset — mirrors Go's zero-value `wauthn.TierOff`.
    pub webauthn_tier: helion_webauthn::Tier,
    /// register-begin -> register-finish metadata handoff, mirrors Go's
    /// `s.webauthnRegMeta`.
    reg_meta: Arc<Mutex<HashMap<String, RegisterMetadata>>>,
    /// Strict per-client-IP limiter scoped to the login ceremony (#163,
    /// mirrors Go's `webauthnLoginRateLimitMiddleware`/`webauthnLoginAllow`)
    /// — distinct from `crate::global_rate_limit`'s whole-router limiter,
    /// which still covers this route as a lenient backstop.
    login_rate_limiter: Arc<crate::rate_limit::RateLimiter>,
}

/// Mirrors Go's `webauthnLoginRate`/`webauthnLoginBurst`: 10 attempts per
/// 60s per client IP.
const LOGIN_RATE_PER_SEC: f64 = 10.0 / 60.0;
const LOGIN_BURST: f64 = 10.0;

impl WebAuthnApiState {
    pub fn new(
        webauthn: Webauthn,
        store: Arc<dyn CredentialStore + Send + Sync>,
        tokens: Arc<helion_auth::TokenManager>,
        auth: AuthState,
        audit: Option<Arc<AuditLogger>>,
        webauthn_tier: helion_webauthn::Tier,
    ) -> Self {
        Self {
            webauthn: Arc::new(webauthn),
            store,
            reg_sessions: Arc::new(SessionStore::new(Duration::from_secs(5 * 60))),
            auth_sessions: Arc::new(SessionStore::new(Duration::from_secs(5 * 60))),
            tokens,
            auth,
            audit,
            webauthn_tier,
            reg_meta: Arc::new(Mutex::new(HashMap::new())),
            login_rate_limiter: Arc::new(crate::rate_limit::RateLimiter::new(
                LOGIN_RATE_PER_SEC,
                LOGIN_BURST,
            )),
        }
    }
}

impl FromRef<WebAuthnApiState> for AuthState {
    fn from_ref(state: &WebAuthnApiState) -> AuthState {
        state.auth.clone()
    }
}

struct RegisterMetadata {
    label: String,
    bound_cert_cn: String,
    expires: Instant,
}

/// `axum::middleware::from_fn_with_state`-compatible check for the login
/// ceremony's stricter per-IP limiter (#163). Applied via `route_layer` so
/// it runs before the route's own extractors (auth/body), same "innermost,
/// before auth" positioning as Go's `webauthnLoginRateLimitMiddleware`.
/// Missing `ConnectInfo` fails open, same rationale as
/// `crate::global_rate_limit::global_rate_limit`.
async fn webauthn_login_rate_limit(
    State(state): State<WebAuthnApiState>,
    req: Request,
    next: Next,
) -> axum::response::Response {
    match req.extensions().get::<ConnectInfo<SocketAddr>>() {
        Some(ConnectInfo(addr)) if !state.login_rate_limiter.allow(&addr.ip().to_string()) => {
            error_response(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded")
        }
        Some(_) => next.run(req).await,
        None => {
            // #164 — same loud-on-purpose posture as
            // `crate::global_rate_limit::global_rate_limit`.
            tracing::error!(
                "webauthn_login_rate_limit: no ConnectInfo on request — limiter not applied"
            );
            next.run(req).await
        }
    }
}

pub fn router(state: WebAuthnApiState) -> Router {
    Router::new()
        .route("/admin/webauthn/register-begin", post(register_begin))
        .route("/admin/webauthn/register-finish", post(register_finish))
        .route(
            "/admin/webauthn/login-begin",
            post(login_begin).route_layer(axum::middleware::from_fn_with_state(
                state.clone(),
                webauthn_login_rate_limit,
            )),
        )
        .route(
            "/admin/webauthn/login-finish",
            post(login_finish).route_layer(axum::middleware::from_fn_with_state(
                state.clone(),
                webauthn_login_rate_limit,
            )),
        )
        .route("/admin/webauthn/credentials", get(list_credentials))
        .route(
            "/admin/webauthn/credentials/{id}",
            axum::routing::delete(revoke_credential),
        )
        .with_state(state)
}

// ── Request / response types ────────────────────────────────────────────

#[derive(Deserialize, Default)]
struct RegisterBeginRequest {
    #[serde(default)]
    label: String,
    #[serde(default)]
    bound_cert_cn: String,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

#[derive(Serialize)]
struct CredentialItem {
    credential_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    label: String,
    operator_cn: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    bound_cert_cn: String,
    #[serde(with = "time::serde::rfc3339")]
    registered_at: OffsetDateTime,
    registered_by: String,
    #[serde(with = "time::serde::rfc3339::option")]
    last_used_at: Option<OffsetDateTime>,
}

#[derive(Serialize)]
struct CredentialsListResponse {
    credentials: Vec<CredentialItem>,
    total: usize,
}

#[derive(Deserialize, Default)]
struct RevokeRequest {
    #[serde(default)]
    reason: String,
}

#[derive(Serialize)]
struct LoginFinishResponse {
    token: String,
    subject: String,
    role: String,
    ttl_seconds: u64,
    auth_method: &'static str,
    credential_id: String,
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

#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
fn admin_gate(principal: &Principal) -> Result<(), axum::response::Response> {
    if principal.is_admin() {
        Ok(())
    } else {
        Err(error_response(StatusCode::FORBIDDEN, "admin role required"))
    }
}

/// Mirrors Go's `adminMiddleware`'s feature-34 block: when `tier` isn't
/// `Off`, a caller whose token wasn't minted via a WebAuthn ceremony
/// (`auth_method != "webauthn"`) is audited (`EventType::WebauthnRequired`)
/// and, in `Tier::On`, rejected with 401. `Tier::Warn` audits and falls
/// through. Callers on the four ceremony routes (register/login-begin/
/// finish) must never call this — those are the bootstrap paths a
/// bearer-only operator needs to reach in order to ever get a WebAuthn
/// credential in the first place (mirrors `isWebAuthnBootstrapPath`).
#[allow(clippy::result_large_err)]
async fn webauthn_tier_check(
    state: &WebAuthnApiState,
    principal: &Principal,
    auth_method: &str,
    path: &str,
) -> Result<(), axum::response::Response> {
    crate::auth::webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        principal,
        auth_method,
        path,
    )
    .await
}

fn store_error_response(err: StoreError) -> axum::response::Response {
    match err {
        StoreError::CredentialNotFound => {
            error_response(StatusCode::NOT_FOUND, "credential not found")
        }
        StoreError::AlreadyExists(_) => {
            error_response(StatusCode::CONFLICT, "credential already registered")
        }
        other => {
            tracing::error!(error = %other, "webauthn store error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn credential_to_item(rec: &CredentialRecord) -> CredentialItem {
    CredentialItem {
        credential_id: rec.id_b64(),
        label: rec.label.clone(),
        operator_cn: rec.operator_cn.clone(),
        bound_cert_cn: rec.bound_cert_cn.clone(),
        registered_at: rec.registered_at,
        registered_by: rec.registered_by.clone(),
        last_used_at: rec.last_used_at,
    }
}

async fn audit_webauthn(
    state: &WebAuthnApiState,
    principal: &Principal,
    event: EventType,
    actor: &str,
    details: serde_json::Value,
) {
    if let Some(audit) = &state.audit {
        if let Err(err) = audit.log(event, actor, details, Some(principal)) {
            tracing::warn!(error = %err, "audit log webauthn event failed");
        }
    }
}

fn existing_passkeys(
    store: &(dyn CredentialStore + Send + Sync),
    user_handle: &[u8],
) -> Vec<(CredentialRecord, Passkey)> {
    let recs = store.list_by_operator(user_handle).unwrap_or_default();
    recs.into_iter()
        .filter_map(|rec| {
            let pk: Passkey = serde_json::from_slice(&rec.credential.public_key).ok()?;
            Some((rec, pk))
        })
        .collect()
}

// ── register-begin ──────────────────────────────────────

async fn register_begin(
    State(state): State<WebAuthnApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    body: Bytes,
) -> axum::response::Response {
    if let Err(resp) = admin_gate(&principal) {
        return resp;
    }
    let subject = principal.display_name().to_string();

    let req: RegisterBeginRequest = if body.is_empty() {
        RegisterBeginRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid request body"),
        }
    };

    let existing = existing_passkeys(state.store.as_ref(), &user_handle_for(&subject));
    let exclude: Vec<_> = existing
        .iter()
        .map(|(_, pk)| pk.cred_id().clone())
        .collect();
    let user_unique_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, subject.as_bytes());

    let (ccr, reg_state): (CreationChallengeResponse, PasskeyRegistration) = match state
        .webauthn
        .start_passkey_registration(user_unique_id, &subject, &subject, Some(exclude))
    {
        Ok(v) => v,
        Err(err) => {
            audit_webauthn(
                &state,
                &principal,
                EventType::WebauthnRegisterReject,
                &subject,
                json!({ "subject": subject, "reason": format!("begin_registration: {err}") }),
            )
            .await;
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "begin registration failed",
            );
        }
    };

    state
        .reg_sessions
        .put(subject.clone(), SessionPurpose::Register, reg_state);
    state
        .reg_meta
        .lock()
        .expect("reg_meta lock poisoned")
        .insert(
            subject.clone(),
            RegisterMetadata {
                label: req.label.trim().to_string(),
                bound_cert_cn: req.bound_cert_cn.trim().to_string(),
                expires: Instant::now() + Duration::from_secs(5 * 60),
            },
        );

    Json(ccr).into_response()
}

// ── register-finish ─────────────────────────────────────

async fn register_finish(
    State(state): State<WebAuthnApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(reg): Json<RegisterPublicKeyCredential>,
) -> axum::response::Response {
    if let Err(resp) = admin_gate(&principal) {
        return resp;
    }
    let subject = principal.display_name().to_string();

    let session = match state.reg_sessions.pop(&subject, SessionPurpose::Register) {
        Ok(s) => s,
        Err(_) => {
            audit_webauthn(
                &state,
                &principal,
                EventType::WebauthnRegisterReject,
                &subject,
                json!({ "subject": subject, "reason": "session_expired" }),
            )
            .await;
            return error_response(
                StatusCode::BAD_REQUEST,
                "session expired; please start registration over",
            );
        }
    };

    let passkey = match state.webauthn.finish_passkey_registration(&reg, &session) {
        Ok(pk) => pk,
        Err(err) => {
            audit_webauthn(
                &state,
                &principal,
                EventType::WebauthnRegisterReject,
                &subject,
                json!({ "subject": subject, "reason": format!("finish_registration: {err}") }),
            )
            .await;
            return error_response(StatusCode::BAD_REQUEST, "registration verification failed");
        }
    };

    let meta = {
        let mut guard = state.reg_meta.lock().expect("reg_meta lock poisoned");
        guard.remove(&subject)
    };
    let (label, bound_cert_cn) = match meta {
        Some(m) if m.expires > Instant::now() => (m.label, m.bound_cert_cn),
        _ => (String::new(), String::new()),
    };

    let actor = principal.id();
    let cred_id_bytes = passkey.cred_id().as_ref().to_vec();
    let public_key = match serde_json::to_vec(&passkey) {
        Ok(v) => v,
        Err(err) => {
            tracing::error!(error = %err, "serialize passkey failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    let rec = CredentialRecord {
        credential: WaCredential {
            id: cred_id_bytes.clone(),
            public_key,
            sign_count: 0,
        },
        user_handle: user_handle_for(&subject),
        operator_cn: subject.clone(),
        label: label.clone(),
        bound_cert_cn,
        registered_at: OffsetDateTime::now_utc(),
        registered_by: actor.clone(),
        last_used_at: None,
    };

    if let Err(err) = state.store.create(rec) {
        audit_webauthn(
            &state,
            &principal,
            EventType::WebauthnRegisterReject,
            &subject,
            json!({ "subject": subject, "credential_id": encode_credential_id(&cred_id_bytes), "reason": format!("store_create: {err}") }),
        )
        .await;
        return store_error_response(err);
    }

    audit_webauthn(
        &state,
        &principal,
        EventType::WebauthnRegistered,
        &subject,
        json!({
            "subject": subject, "credential_id": encode_credential_id(&cred_id_bytes),
            "label": label, "registered_by": actor,
        }),
    )
    .await;

    (
        StatusCode::CREATED,
        Json(json!({ "credential_id": encode_credential_id(&cred_id_bytes), "label": label })),
    )
        .into_response()
}

// ── login-begin ─────────────────────────────────────────

async fn login_begin(
    State(state): State<WebAuthnApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
) -> axum::response::Response {
    if let Err(resp) = admin_gate(&principal) {
        return resp;
    }
    let subject = principal.display_name().to_string();

    let existing = existing_passkeys(state.store.as_ref(), &user_handle_for(&subject));
    if existing.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "no WebAuthn credentials registered for this operator",
        );
    }
    let passkeys: Vec<Passkey> = existing.into_iter().map(|(_, pk)| pk).collect();

    let (rcr, auth_state): (RequestChallengeResponse, PasskeyAuthentication) =
        match state.webauthn.start_passkey_authentication(&passkeys) {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(error = %err, "begin_login failed");
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "begin login failed");
            }
        };

    state
        .auth_sessions
        .put(subject, SessionPurpose::Login, auth_state);
    Json(rcr).into_response()
}

// ── login-finish ────────────────────────────────────────

async fn login_finish(
    State(state): State<WebAuthnApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(reg): Json<PublicKeyCredential>,
) -> axum::response::Response {
    if let Err(resp) = admin_gate(&principal) {
        return resp;
    }
    let subject = principal.display_name().to_string();

    let session = match state.auth_sessions.pop(&subject, SessionPurpose::Login) {
        Ok(s) => s,
        Err(_) => {
            audit_webauthn(
                &state,
                &principal,
                EventType::WebauthnLoginReject,
                &subject,
                json!({ "subject": subject, "reason": "session_expired" }),
            )
            .await;
            return error_response(
                StatusCode::BAD_REQUEST,
                "session expired; please start login over",
            );
        }
    };

    let auth_result = match state.webauthn.finish_passkey_authentication(&reg, &session) {
        Ok(r) => r,
        Err(err) => {
            audit_webauthn(
                &state,
                &principal,
                EventType::WebauthnLoginReject,
                &subject,
                json!({ "subject": subject, "reason": format!("finish_login: {err}") }),
            )
            .await;
            return error_response(StatusCode::UNAUTHORIZED, "assertion verification failed");
        }
    };

    let cred_id_bytes = auth_result.cred_id().as_ref().to_vec();
    let rec = match state.store.get(&cred_id_bytes) {
        Ok(r) => r,
        Err(err) => return store_error_response(err),
    };

    if auth_result.needs_update() {
        if let Ok(mut pk) = serde_json::from_slice::<Passkey>(&rec.credential.public_key) {
            if let Some(true) = pk.update_credential(&auth_result) {
                if let Ok(blob) = serde_json::to_vec(&pk) {
                    if let Err(err) = state.store.update_credential_data(
                        &cred_id_bytes,
                        blob,
                        auth_result.counter(),
                    ) {
                        tracing::warn!(error = %err, "persist updated passkey failed");
                    }
                }
            }
        }
    }
    if let Err(err) = state.store.touch_last_used(&cred_id_bytes) {
        tracing::warn!(error = %err, "touch_last_used failed");
    }

    let role = principal.role().unwrap_or("user").to_string();
    let mut claims = helion_auth::TokenClaims::new(subject.clone(), role.clone(), WEBAUTHN_TTL)
        .with_auth_method("webauthn");
    if !rec.bound_cert_cn.is_empty() {
        claims = claims.with_required_cn(rec.bound_cert_cn.clone());
    }
    let token = match state.tokens.generate_token_with_claims(claims) {
        Ok(t) => t,
        Err(err) => {
            tracing::error!(error = %err, "mint webauthn token failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "mint token failed");
        }
    };

    let credential_id = encode_credential_id(&cred_id_bytes);
    audit_webauthn(
        &state,
        &principal,
        EventType::WebauthnAuthenticated,
        &subject,
        json!({ "subject": subject, "credential_id": credential_id }),
    )
    .await;

    Json(LoginFinishResponse {
        token,
        subject,
        role,
        ttl_seconds: WEBAUTHN_TTL.as_secs(),
        auth_method: "webauthn",
        credential_id,
    })
    .into_response()
}

// ── list credentials ────────────────────────────────────

async fn list_credentials(
    State(state): State<WebAuthnApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
) -> axum::response::Response {
    if let Err(resp) = admin_gate(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        &state,
        &principal,
        &auth_method,
        "/admin/webauthn/credentials",
    )
    .await
    {
        return resp;
    }
    let all = match state.store.list() {
        Ok(v) => v,
        Err(err) => return store_error_response(err),
    };
    let credentials: Vec<CredentialItem> = all.iter().map(credential_to_item).collect();
    let total = credentials.len();
    Json(CredentialsListResponse { credentials, total }).into_response()
}

// ── revoke credential ──────────────────────────────────

async fn revoke_credential(
    State(state): State<WebAuthnApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Path(id): Path<String>,
    body: Bytes,
) -> axum::response::Response {
    if let Err(resp) = admin_gate(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        &state,
        &principal,
        &auth_method,
        &format!("/admin/webauthn/credentials/{id}"),
    )
    .await
    {
        return resp;
    }
    let cred_id = match decode_credential_id(&id) {
        Ok(v) => v,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid credential id"),
    };
    let req: RevokeRequest = if body.is_empty() {
        RevokeRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };

    let existing = match state.store.get(&cred_id) {
        Ok(r) => r,
        Err(err) => return store_error_response(err),
    };
    if let Err(err) = state.store.delete(&cred_id) {
        return store_error_response(err);
    }

    audit_webauthn(
        &state,
        &principal,
        EventType::WebauthnRevoked,
        &principal.id(),
        json!({
            "credential_id": existing.id_b64(), "operator_cn": existing.operator_cn,
            "revoked_by": principal.id(), "reason": req.reason.trim(),
        }),
    )
    .await;

    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_webauthn::MemStore;
    use std::net::SocketAddr;

    fn open_state() -> (
        tempfile::TempDir,
        WebAuthnApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        open_state_with_tier(helion_webauthn::Tier::Off)
    }

    fn open_state_with_tier(
        tier: helion_webauthn::Tier,
    ) -> (
        tempfile::TempDir,
        WebAuthnApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let webauthn = build_webauthn("localhost", "http://localhost:8080", "Helion Test").unwrap();
        let state = WebAuthnApiState::new(
            webauthn,
            Arc::new(MemStore::new()),
            Arc::clone(&tokens),
            AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            None,
            tier,
        );
        (dir, state, tokens)
    }

    async fn spawn(state: WebAuthnApiState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        addr
    }

    /// Like [`spawn`], but serves with real `ConnectInfo` — needed to
    /// exercise `webauthn_login_rate_limit` (#163), which is a no-op
    /// without it (same as `main.rs`'s real listeners).
    async fn spawn_with_connect_info(state: WebAuthnApiState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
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
    async fn non_admin_gets_403_on_every_route() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/admin/webauthn/register-begin"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        let resp = client
            .post(format!("http://{addr}/admin/webauthn/login-begin"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        let resp = client
            .get(format!("http://{addr}/admin/webauthn/credentials"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
        let resp = client
            .delete(format!("http://{addr}/admin/webauthn/credentials/AA"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn admin_register_begin_returns_creation_options() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/admin/webauthn/register-begin"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert!(body.get("publicKey").is_some());
    }

    #[tokio::test]
    async fn login_begin_rate_limits_after_burst_exhausted() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn_with_connect_info(state).await;
        let client = auth_client(&token);

        // LOGIN_BURST is 10; the calling principal is a bootstrap-exempt
        // admin so every request reaches the rate-limit layer before
        // failing later validation (empty body -> 400 once admitted).
        for _ in 0..10 {
            let resp = client
                .post(format!("http://{addr}/admin/webauthn/login-begin"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 400);
        }
        let resp = client
            .post(format!("http://{addr}/admin/webauthn/login-begin"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 429);
    }

    #[tokio::test]
    async fn login_begin_with_no_credentials_is_400() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/admin/webauthn/login-begin"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn list_credentials_empty_store_is_empty_list() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .get(format!("http://{addr}/admin/webauthn/credentials"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 0);
    }

    #[tokio::test]
    async fn revoke_missing_credential_is_404() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .delete(format!("http://{addr}/admin/webauthn/credentials/AAAA"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    /// `{}` doesn't parse as a `RegisterPublicKeyCredential` — axum's `Json`
    /// extractor rejects it (422) before the handler body's own
    /// session-expired (400) check ever runs. A real "session expired"
    /// round trip needs a structurally valid credential response, which
    /// requires a simulated authenticator this test suite doesn't have.
    #[tokio::test]
    async fn register_finish_with_malformed_body_is_422() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/admin/webauthn/register-finish"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 422);
    }

    #[tokio::test]
    async fn tier_on_rejects_bearer_only_admin_on_list_credentials() {
        let (_dir, state, tokens) = open_state_with_tier(helion_webauthn::Tier::On);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .get(format!("http://{addr}/admin/webauthn/credentials"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn tier_on_rejects_bearer_only_admin_on_revoke() {
        let (_dir, state, tokens) = open_state_with_tier(helion_webauthn::Tier::On);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .delete(format!("http://{addr}/admin/webauthn/credentials/AA"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn tier_on_allows_webauthn_backed_token_on_list_credentials() {
        let (_dir, state, tokens) = open_state_with_tier(helion_webauthn::Tier::On);
        let claims = helion_auth::TokenClaims::new("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .with_auth_method("webauthn");
        let token = tokens.generate_token_with_claims(claims).unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .get(format!("http://{addr}/admin/webauthn/credentials"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn tier_on_still_allows_bearer_only_admin_on_bootstrap_routes() {
        let (_dir, state, tokens) = open_state_with_tier(helion_webauthn::Tier::On);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/admin/webauthn/register-begin"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let resp = client
            .post(format!("http://{addr}/admin/webauthn/login-begin"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400); // no credentials registered, but not 401 — bootstrap path is exempt
    }

    #[tokio::test]
    async fn tier_warn_falls_through_for_bearer_only_admin() {
        let (_dir, state, tokens) = open_state_with_tier(helion_webauthn::Tier::Warn);
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .get(format!("http://{addr}/admin/webauthn/credentials"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn no_bearer_token_is_401() {
        let (_dir, state, _tokens) = open_state();
        let addr = spawn(state).await;
        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/admin/webauthn/credentials"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }
}
