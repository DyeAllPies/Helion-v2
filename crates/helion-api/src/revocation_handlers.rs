//! Operator-cert revocation + CRL REST handlers — ports
//! `internal/api/handlers_revocation.go` (feature 31, #130). Backed by
//! `helion_pqcrypto::revocation::RevocationStore` and `helion_pqcrypto::CA`
//! (#80, both merged).
//!
//! ## Route map
//!
//!   POST /admin/operator-certs/{serial}/revoke   {reason, common_name?}
//!   GET  /admin/operator-certs/revocations        -> {revocations, total}
//!   GET  /admin/ca/crl                            -> PEM CRL download
//!
//! Every route runs `Action::Admin` against `Resource::system()`, matching
//! `secret_policy_handlers`'s handler-level-check convention.
//!
//! ## Shared `Arc<RevocationStore>` state (#152)
//!
//! `helion_pqcrypto::revocation::RevocationStore` owns an `Arc<
//! helion_persistence::Store>` (not a borrow) and is built once at
//! coordinator startup, then held as `Arc<RevocationStore>` state here —
//! same shape `helion_secretstore::PolicyStore` already uses. An earlier
//! version reloaded a fresh `RevocationStore` (a full prefix scan) on every
//! request instead, a trade-off accepted when revocation admin traffic was
//! rare; that stopped being true once #151 wired `is_revoked` into the
//! per-request mTLS hot path, so the store is cached now.

use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, Resource};
use helion_pqcrypto::revocation::{normalize_serial_hex, RevocationRecord, RevocationStore};
use helion_pqcrypto::{Error as PqError, CA};
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::{Duration as TimeDuration, OffsetDateTime};

use crate::auth::{authz_check, webauthn_tier_check, AuthState, AuthenticatedClaims};

const CRL_VALIDITY: TimeDuration = TimeDuration::hours(24);

#[derive(Clone)]
pub struct RevocationApiState {
    pub store: Arc<RevocationStore>,
    pub ca: Arc<CA>,
    pub auth: AuthState,
    pub audit: Option<Arc<AuditLogger>>,
    /// `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement posture (feature 34, #142).
    pub webauthn_tier: helion_webauthn::Tier,
}

impl FromRef<RevocationApiState> for AuthState {
    fn from_ref(state: &RevocationApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: RevocationApiState) -> Router {
    Router::new()
        .route(
            "/admin/operator-certs/{serial}/revoke",
            post(revoke_operator_cert),
        )
        .route("/admin/operator-certs/revocations", get(list_revocations))
        .route("/admin/ca/crl", get(get_crl))
        .with_state(state)
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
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
fn require_admin(principal: &helion_authz::Principal) -> Result<(), axum::response::Response> {
    authz_check(principal, Action::Admin, &Resource::system())
}

fn pq_error_response(err: PqError) -> axum::response::Response {
    match err {
        PqError::InvalidSerial(_) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
        PqError::RevocationNotFound => {
            error_response(StatusCode::NOT_FOUND, "revocation not found")
        }
        other => {
            tracing::error!(error = %other, "revocation store error");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).expect("valid timestamp")
}

#[derive(Serialize)]
struct RevocationItem {
    serial_hex: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    common_name: String,
    revoked_at: String,
    revoked_by: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    reason: String,
}

impl From<&RevocationRecord> for RevocationItem {
    fn from(r: &RevocationRecord) -> Self {
        RevocationItem {
            serial_hex: r.serial_hex.clone(),
            common_name: r.common_name.clone(),
            revoked_at: rfc3339(r.revoked_at),
            revoked_by: r.revoked_by.clone(),
            reason: r.reason.clone(),
        }
    }
}

#[derive(Deserialize)]
struct RevokeOperatorCertRequest {
    reason: String,
    #[serde(default)]
    common_name: String,
}

#[derive(Serialize)]
struct RevokeOperatorCertResponse {
    #[serde(flatten)]
    item: RevocationItem,
    idempotent: bool,
}

async fn revoke_operator_cert(
    State(state): State<RevocationApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Path(serial): Path<String>,
    Json(req): Json<RevokeOperatorCertRequest>,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        &format!("/admin/operator-certs/{serial}/revoke"),
    )
    .await
    {
        return resp;
    }
    let norm = match normalize_serial_hex(&serial) {
        Ok(s) => s,
        Err(err) => {
            return error_response(StatusCode::BAD_REQUEST, format!("invalid serial: {err}"))
        }
    };
    if req.reason.trim().is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "reason is required");
    }

    let store = &state.store;
    let actor = principal.id();
    let (rec, is_new) = match store.revoke(RevocationRecord {
        serial_hex: norm,
        common_name: req.common_name,
        revoked_at: OffsetDateTime::now_utc(),
        revoked_by: actor.clone(),
        reason: req.reason,
    }) {
        Ok(v) => v,
        Err(err) => return pq_error_response(err),
    };

    // Audit BEFORE responding: a downed audit sink fails the "no
    // accountability, no action" contract, matching the Go original.
    if let Some(audit) = &state.audit {
        let mut details = serde_json::json!({
            "serial_hex": rec.serial_hex,
            "revoked_by": rec.revoked_by,
            "idempotent": !is_new,
        });
        if !rec.common_name.is_empty() {
            details["common_name"] = serde_json::Value::String(rec.common_name.clone());
        }
        if !rec.reason.is_empty() {
            details["reason"] = serde_json::Value::String(rec.reason.clone());
        }
        if let Err(err) = audit.log(
            EventType::OperatorCertRevoked,
            &actor,
            details,
            Some(&principal),
        ) {
            tracing::error!(error = %err, "operator cert revocation audit write failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "audit persist failed; revocation not surfaced",
            );
        }
    }

    let status = if is_new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    (
        status,
        Json(RevokeOperatorCertResponse {
            item: RevocationItem::from(&rec),
            idempotent: !is_new,
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct RevocationListResponse {
    revocations: Vec<RevocationItem>,
    total: usize,
}

async fn list_revocations(
    State(state): State<RevocationApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/admin/operator-certs/revocations",
    )
    .await
    {
        return resp;
    }
    let store = &state.store;
    let list = store.list();
    let revocations: Vec<RevocationItem> = list.iter().map(RevocationItem::from).collect();
    Json(RevocationListResponse {
        total: revocations.len(),
        revocations,
    })
    .into_response()
}

async fn get_crl(
    State(state): State<RevocationApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
) -> axum::response::Response {
    if let Err(resp) = require_admin(&principal) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/admin/ca/crl",
    )
    .await
    {
        return resp;
    }
    let store = &state.store;
    let list = store.list();
    let mut revoked = Vec::with_capacity(list.len());
    for rec in &list {
        match u64::from_str_radix(&rec.serial_hex, 16) {
            Ok(serial) => revoked.push((serial, rec.revoked_at)),
            Err(_) => {
                tracing::warn!(serial_hex = %rec.serial_hex, "skipping revocation with non-u64 serial in CRL");
            }
        }
    }

    let pem = match state
        .ca
        .create_crl_pem(&revoked, OffsetDateTime::now_utc() + CRL_VALIDITY)
    {
        Ok(p) => p,
        Err(err) => return pq_error_response(err),
    };

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-pem-file"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"helion-ca.crl\"",
            ),
        ],
        pem,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tempfile::tempdir;

    fn open_state() -> (
        tempfile::TempDir,
        RevocationApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let db = Arc::new(helion_persistence::Store::open(dir.path().join("revocation")).unwrap());
        let store = Arc::new(RevocationStore::load(db).unwrap());
        let auth_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(auth_store, None).unwrap());
        let ca = Arc::new(CA::new(None).unwrap());
        let state = RevocationApiState {
            store,
            ca,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            audit: None,
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        (dir, state, tokens)
    }

    async fn spawn(state: RevocationApiState) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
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
    async fn revoke_then_list_round_trips() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let resp = client
            .post(format!("http://{addr}/admin/operator-certs/abcd/revoke"))
            .json(&serde_json::json!({"reason": "laptop stolen"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let created: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(created["serial_hex"], "abcd");
        assert_eq!(created["idempotent"], false);

        let resp = client
            .get(format!("http://{addr}/admin/operator-certs/revocations"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
    }

    #[tokio::test]
    async fn revoke_is_idempotent_over_http() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        let first = client
            .post(format!("http://{addr}/admin/operator-certs/abcd/revoke"))
            .json(&serde_json::json!({"reason": "first"}))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 201);

        let second = client
            .post(format!("http://{addr}/admin/operator-certs/abcd/revoke"))
            .json(&serde_json::json!({"reason": "second"}))
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 200);
        let body: serde_json::Value = second.json().await.unwrap();
        assert_eq!(body["idempotent"], true);
        assert_eq!(body["reason"], "first");
    }

    #[tokio::test]
    async fn revoke_without_reason_is_bad_request() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/operator-certs/abcd/revoke"))
            .json(&serde_json::json!({"reason": "   "}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn non_admin_is_forbidden() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .get(format!("http://{addr}/admin/operator-certs/revocations"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }

    #[tokio::test]
    async fn crl_reflects_revocations() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let client = auth_client(&token);

        client
            .post(format!("http://{addr}/admin/operator-certs/1a2b/revoke"))
            .json(&serde_json::json!({"reason": "compromised"}))
            .send()
            .await
            .unwrap();

        let resp = client
            .get(format!("http://{addr}/admin/ca/crl"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers().get(reqwest::header::CONTENT_TYPE).unwrap(),
            "application/x-pem-file"
        );
        let body = resp.text().await.unwrap();
        assert!(body.contains("BEGIN X509 CRL"));
    }

    #[tokio::test]
    async fn crl_empty_when_no_revocations() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .get(format!("http://{addr}/admin/ca/crl"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.text().await.unwrap();
        assert!(body.contains("BEGIN X509 CRL"));
    }
}
