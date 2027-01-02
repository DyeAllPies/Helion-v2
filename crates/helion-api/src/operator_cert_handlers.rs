//! Operator-cert issuance — ports `handleIssueOperatorCert` from
//! `internal/api/operator_cert.go`.
//!
//!   POST /admin/operator-certs  {common_name, ttl_days?, p12_password}
//!
//! The reply carries the new private key and a password-protected PKCS#12
//! file, so the coordinator mounts this route only when the REST listener is
//! TLS. Neither the key nor the password goes into a log line, an audit event
//! or a store. A rate-limited, invalid or failed request is audited as
//! `operator_cert_reject`; authentication, admin and WebAuthn refusals get the
//! auth path's own rows. The `operator_cert_issued` row is written before the
//! certificate leaves.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{FromRef, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use axum::Router;
use base64::Engine as _;
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, Principal, Resource};
use helion_pqcrypto::{p12, CA};
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::{Duration as TimeDuration, OffsetDateTime};

use crate::auth::{authz_check, webauthn_tier_check, AuthState, AuthenticatedClaims};
use crate::mtls::MaybeVerifiedPeerCert;
use crate::rate_limit::RateLimiter;

const MAX_BODY_BYTES: usize = 4 * 1024;
const MAX_COMMON_NAME_BYTES: usize = 256;
const MIN_P12_PASSWORD_BYTES: usize = 8;
const MAX_TTL_DAYS: i64 = 3650;

#[derive(Clone)]
pub struct OperatorCertApiState {
    pub ca: Arc<CA>,
    pub auth: AuthState,
    pub audit: Option<Arc<AuditLogger>>,
    /// `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement posture (feature 34, #142).
    pub webauthn_tier: helion_webauthn::Tier,
    /// Keyed on the token's subject.
    pub limiter: Arc<RateLimiter>,
    /// Lifetime in days of a certificate whose request names none
    /// (`HELION_OPERATOR_CERT_TTL_DAYS`).
    pub default_ttl_days: i64,
}

impl FromRef<OperatorCertApiState> for AuthState {
    fn from_ref(state: &OperatorCertApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: OperatorCertApiState) -> Router {
    Router::new()
        .route("/admin/operator-certs", post(issue_operator_cert))
        .with_state(state)
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorResponse {
            error: message.into(),
        }),
    )
        .into_response()
}

/// No `Debug`: it holds the password.
#[derive(Deserialize)]
struct IssueOperatorCertRequest {
    #[serde(default)]
    common_name: String,
    #[serde(default)]
    ttl_days: i64,
    #[serde(default)]
    p12_password: String,
}

#[derive(Serialize)]
struct IssueOperatorCertResponse {
    common_name: String,
    serial_hex: String,
    fingerprint_hex: String,
    not_before: String,
    not_after: String,
    cert_pem: String,
    key_pem: String,
    p12_base64: String,
    audit_notice: String,
}

fn validate(req: &IssueOperatorCertRequest) -> Option<&'static str> {
    if req.common_name.is_empty() {
        return Some("common_name is required");
    }
    if req.common_name.len() > MAX_COMMON_NAME_BYTES {
        return Some("common_name must not exceed 256 bytes");
    }
    if req.common_name.contains(['\0', '=']) {
        return Some("common_name must not contain NUL or '='");
    }
    if req.ttl_days < 0 {
        return Some("ttl_days must not be negative");
    }
    if req.ttl_days > MAX_TTL_DAYS {
        return Some("ttl_days must not exceed 3650 (10 years; CA cap will also apply)");
    }
    if req.p12_password.len() < MIN_P12_PASSWORD_BYTES {
        return Some("p12_password must be at least 8 bytes");
    }
    if req.p12_password.contains('\0') {
        return Some("p12_password must not contain NUL");
    }
    None
}

fn audit_reject(
    state: &OperatorCertApiState,
    actor: &str,
    principal: &Principal,
    common_name: &str,
    reason: &str,
) {
    let Some(audit) = &state.audit else {
        return;
    };
    let mut details = serde_json::json!({ "reason": reason });
    if !common_name.is_empty() {
        details["common_name"] = serde_json::Value::String(common_name.to_string());
    }
    if let Err(err) = audit.log(
        EventType::OperatorCertReject,
        actor,
        details,
        Some(principal),
    ) {
        tracing::error!(error = %err, "operator_cert_reject audit write failed");
    }
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).expect("valid timestamp")
}

async fn issue_operator_cert(
    State(state): State<OperatorCertApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    MaybeVerifiedPeerCert(peer_cert): MaybeVerifiedPeerCert,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(resp) = authz_check(&principal, Action::Admin, &Resource::system()) {
        return resp;
    }
    if let Err(resp) = webauthn_tier_check(
        state.webauthn_tier,
        state.audit.as_ref(),
        &principal,
        &auth_method,
        "/admin/operator-certs",
    )
    .await
    {
        return resp;
    }

    // The token's subject, not `principal.id()`: a cert-bearing caller's
    // principal is named by the cert's CN, so an admin could mint a new CN
    // here and get a fresh rate-limit bucket with it.
    let claims = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|token| state.auth.tokens.validate_token(token).ok());
    let Some(claims) = claims else {
        return error_response(StatusCode::UNAUTHORIZED, "authentication failed");
    };
    let actor = claims.sub;

    if !state.limiter.allow(&actor) {
        audit_reject(&state, &actor, &principal, "", "rate limit exceeded");
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "operator-cert issuance rate limit exceeded",
        );
    }

    // Read here, not by an extractor, so an oversize body is audited too.
    let parsed = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<IssueOperatorCertRequest>(&bytes).ok());
    let Some(req) = parsed else {
        audit_reject(&state, &actor, &principal, "", "invalid request body");
        return error_response(StatusCode::BAD_REQUEST, "invalid request format");
    };
    if let Some(message) = validate(&req) {
        audit_reject(&state, &actor, &principal, &req.common_name, message);
        return error_response(StatusCode::BAD_REQUEST, message);
    }

    let ttl_days = if req.ttl_days > 0 {
        req.ttl_days
    } else {
        state.default_ttl_days
    };
    let built = state
        .ca
        .issue_operator_cert(&req.common_name, Some(TimeDuration::days(ttl_days)))
        .and_then(|issued| {
            let facts = p12::cert_facts(&issued.cert_pem)?;
            let bundle = p12::encode(&issued.cert_pem, &issued.key_pem, &req.p12_password)?;
            Ok((issued, facts, bundle))
        });
    let (issued, facts, bundle) = match built {
        Ok(v) => v,
        Err(err) => {
            tracing::error!(cn = %req.common_name, error = %err, "operator-cert issuance failed");
            audit_reject(
                &state,
                &actor,
                &principal,
                &req.common_name,
                "issuance failed",
            );
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "operator-cert issuance failed",
            );
        }
    };
    // Lowercase hex, the form the TLS layer reads from a leaf and revocation
    // compares.
    let serial_hex = format!("{:x}", issued.serial);
    let not_before = rfc3339(facts.not_before);
    let not_after = rfc3339(facts.not_after);

    // Audit BEFORE responding: no certificate leaves without a record of it.
    if let Some(audit) = &state.audit {
        let mut details = serde_json::json!({
            "common_name": req.common_name,
            "serial_hex": serial_hex,
            "fingerprint_hex": facts.fingerprint_hex,
            "not_before": not_before,
            "not_after": not_after,
        });
        if let Some(cert) = &peer_cert {
            details["operator_cn"] = serde_json::Value::String(cert.cn.clone());
        }
        if let Err(err) = audit.log(
            EventType::OperatorCertIssued,
            &actor,
            details,
            Some(&principal),
        ) {
            tracing::error!(error = %err, "operator_cert_issued audit write failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "audit log unavailable; issuance refused",
            );
        }
    }

    let audit_notice = format!(
        "This issuance was recorded in the audit log (event type: operator_cert_issued). \
         Serial {serial_hex} can be revoked with POST /admin/operator-certs/{serial_hex}/revoke."
    );
    Json(IssueOperatorCertResponse {
        common_name: req.common_name,
        serial_hex,
        fingerprint_hex: facts.fingerprint_hex,
        not_before,
        not_after,
        cert_pem: issued.cert_pem,
        key_pem: issued.key_pem,
        p12_base64: base64::engine::general_purpose::STANDARD.encode(bundle),
        audit_notice,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mtls::VerifiedPeerCert;
    use helion_audit::{Event, Query};
    use std::net::SocketAddr;
    use tempfile::tempdir;
    use tower::ServiceExt as _;

    const PASSWORD: &str = "s3cret-p12-password";

    struct Harness {
        _dir: tempfile::TempDir,
        state: OperatorCertApiState,
        addr: SocketAddr,
        tokens: Arc<helion_auth::TokenManager>,
        audit: Arc<AuditLogger>,
    }

    impl Harness {
        async fn new(limiter: RateLimiter) -> Self {
            Self::with_default_ttl(limiter, 90).await
        }

        async fn with_default_ttl(limiter: RateLimiter, default_ttl_days: i64) -> Self {
            let dir = tempdir().unwrap();
            let auth_store =
                Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
            let tokens = Arc::new(helion_auth::TokenManager::new(auth_store, None).unwrap());
            let audit_store =
                Arc::new(helion_persistence::Store::open(dir.path().join("audit")).unwrap());
            let audit = Arc::new(AuditLogger::new(audit_store, None));
            let state = OperatorCertApiState {
                ca: Arc::new(CA::new(None).unwrap()),
                auth: AuthState {
                    tokens: Arc::clone(&tokens),
                    groups: None,
                },
                audit: Some(Arc::clone(&audit)),
                webauthn_tier: helion_webauthn::Tier::Off,
                limiter: Arc::new(limiter),
                default_ttl_days,
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let served = router(state.clone());
            tokio::spawn(async move {
                axum::serve(listener, served).await.unwrap();
            });
            Harness {
                _dir: dir,
                state,
                addr,
                tokens,
                audit,
            }
        }

        async fn open() -> Self {
            Self::new(RateLimiter::new(1000.0, 1000.0)).await
        }

        async fn post(&self, role: &str, body: impl Into<reqwest::Body>) -> (u16, String) {
            let token = self
                .tokens
                .generate_token("alice", role, helion_auth::TOKEN_EXPIRY)
                .unwrap();
            let resp = reqwest::Client::new()
                .post(format!("http://{}/admin/operator-certs", self.addr))
                .header("authorization", format!("Bearer {token}"))
                .body(body)
                .send()
                .await
                .unwrap();
            let status = resp.status().as_u16();
            (status, resp.text().await.unwrap())
        }

        /// One request on a connection that verified a client cert named `cn`.
        async fn post_with_cert(&self, token: &str, cn: &str, body: String) -> StatusCode {
            let cert = VerifiedPeerCert {
                cn: cn.to_string(),
                serial_hex: "1".to_string(),
            };
            let request = axum::http::Request::post("/admin/operator-certs")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::from(body))
                .unwrap();
            router(self.state.clone())
                .layer(axum::Extension(Some(cert)))
                .oneshot(request)
                .await
                .unwrap()
                .status()
        }

        fn rows(&self, event_type: EventType) -> Vec<Event> {
            self.audit
                .query_events(Query {
                    event_type: Some(event_type),
                    ..Default::default()
                })
                .unwrap()
        }
    }

    fn request(common_name: &str, ttl_days: i64, password: &str) -> String {
        serde_json::json!({
            "common_name": common_name,
            "ttl_days": ttl_days,
            "p12_password": password,
        })
        .to_string()
    }

    /// The password goes in on stdin, never in argv.
    fn openssl_reads(path: &std::path::Path, password: &str) -> std::process::Output {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = std::process::Command::new("openssl")
            .args(["pkcs12", "-nodes", "-passin", "stdin", "-in"])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run openssl");
        writeln!(child.stdin.take().expect("piped stdin"), "{password}").unwrap();
        child.wait_with_output().expect("openssl output")
    }

    #[tokio::test]
    async fn issue_returns_the_bundle_and_audits_without_secrets() {
        let h = Harness::open().await;
        let (status, body) = h.post("admin", request("ops-laptop", 30, PASSWORD)).await;
        assert_eq!(status, 200);
        let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
        for field in [
            "common_name",
            "serial_hex",
            "fingerprint_hex",
            "not_before",
            "not_after",
            "cert_pem",
            "key_pem",
            "p12_base64",
            "audit_notice",
        ] {
            assert!(
                reply[field].as_str().is_some_and(|v| !v.is_empty()),
                "missing {field}"
            );
        }
        let p12_base64 = reply["p12_base64"].as_str().unwrap();
        let bundle = base64::engine::general_purpose::STANDARD
            .decode(p12_base64)
            .unwrap();
        let dir = tempdir().unwrap();
        let path = dir.path().join("operator.p12");
        std::fs::write(&path, &bundle).unwrap();
        let opened = openssl_reads(&path, PASSWORD);
        assert!(
            opened.status.success(),
            "openssl: {}",
            String::from_utf8_lossy(&opened.stderr)
        );
        assert!(String::from_utf8_lossy(&opened.stdout).contains("PRIVATE KEY"));

        let serial_hex = reply["serial_hex"].as_str().unwrap();
        let revoke_route = format!("POST /admin/operator-certs/{serial_hex}/revoke");
        assert!(reply["audit_notice"]
            .as_str()
            .unwrap()
            .contains(&revoke_route));

        let rows = h.rows(EventType::OperatorCertIssued);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].actor, "alice");
        assert_eq!(rows[0].details["serial_hex"], reply["serial_hex"]);
        assert_eq!(rows[0].details["common_name"], "ops-laptop");
        let details = rows[0].details.to_string();
        for secret in [PASSWORD, "PRIVATE KEY", p12_base64] {
            assert!(!details.contains(secret), "secret in audit details");
        }
    }

    #[tokio::test]
    async fn lifetime_is_capped_to_the_ca() {
        let h = Harness::open().await;
        let (status, body) = h.post("admin", request("ops", 3650, PASSWORD)).await;
        assert_eq!(status, 200);
        let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
        let time =
            |field: &str| OffsetDateTime::parse(reply[field].as_str().unwrap(), &Rfc3339).unwrap();
        let lifetime = time("not_after") - time("not_before");
        assert!(lifetime <= TimeDuration::days(730), "{lifetime:?}");
        assert!(lifetime > TimeDuration::days(729), "{lifetime:?}");
    }

    #[tokio::test]
    async fn default_ttl_days_applies_when_ttl_is_absent() {
        let h = Harness::with_default_ttl(RateLimiter::new(1000.0, 1000.0), 7).await;
        let absent = serde_json::json!({ "common_name": "ops", "p12_password": PASSWORD });
        for (body, days) in [(absent.to_string(), 7), (request("ops", 30, PASSWORD), 30)] {
            let (status, reply) = h.post("admin", body).await;
            assert_eq!(status, 200);
            let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
            let time = |field: &str| {
                OffsetDateTime::parse(reply[field].as_str().unwrap(), &Rfc3339).unwrap()
            };
            let lifetime = time("not_after") - time("not_before");
            assert!(
                (lifetime - TimeDuration::days(days)).abs() < TimeDuration::minutes(5),
                "want {days} days, got {lifetime:?}"
            );
        }
    }

    #[tokio::test]
    async fn non_admin_is_forbidden() {
        let h = Harness::open().await;
        let (status, _) = h.post("node", request("ops", 30, PASSWORD)).await;
        assert_eq!(status, 403);
        assert!(h.rows(EventType::OperatorCertIssued).is_empty());
    }

    #[tokio::test]
    async fn invalid_requests_are_refused_and_audited() {
        let h = Harness::open().await;
        let oversize = request(&"a".repeat(MAX_BODY_BYTES), 30, PASSWORD);
        let cases = [
            ("{not json".to_string(), "invalid request body"),
            (oversize, "invalid request body"),
            (request("", 30, PASSWORD), "common_name is required"),
            (
                request(&"a".repeat(257), 30, PASSWORD),
                "common_name must not exceed 256 bytes",
            ),
            (
                request("a=b", 30, PASSWORD),
                "common_name must not contain NUL or '='",
            ),
            (
                request("a\0b", 30, PASSWORD),
                "common_name must not contain NUL or '='",
            ),
            (
                request("ops", -1, PASSWORD),
                "ttl_days must not be negative",
            ),
            (
                request("ops", 3651, PASSWORD),
                "ttl_days must not exceed 3650 (10 years; CA cap will also apply)",
            ),
            (
                request("ops", 30, "seven77"),
                "p12_password must be at least 8 bytes",
            ),
            (
                request("ops", 30, "password\0"),
                "p12_password must not contain NUL",
            ),
        ];
        for (seen, (body, reason)) in cases.into_iter().enumerate() {
            let (status, reply) = h.post("admin", body).await;
            assert_eq!(status, 400, "{reason}");
            let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
            let expected = if reason == "invalid request body" {
                "invalid request format"
            } else {
                reason
            };
            assert_eq!(reply["error"], expected);
            let rows = h.rows(EventType::OperatorCertReject);
            assert_eq!(rows.len(), seen + 1, "{reason}");
            assert!(rows.iter().any(|r| r.details["reason"] == reason));
        }
        assert!(h.rows(EventType::OperatorCertIssued).is_empty());
    }

    #[tokio::test]
    async fn fourth_request_is_429_and_audited() {
        let h = Harness::new(RateLimiter::new(0.1, 3.0)).await;
        for _ in 0..3 {
            let (status, _) = h.post("admin", request("ops", 30, PASSWORD)).await;
            assert_eq!(status, 200);
        }
        let (status, _) = h.post("admin", request("ops", 30, PASSWORD)).await;
        assert_eq!(status, 429);
        let rows = h.rows(EventType::OperatorCertReject);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].details["reason"], "rate limit exceeded");
    }

    #[tokio::test]
    async fn limit_is_shared_by_two_certs_of_one_subject() {
        let h = Harness::new(RateLimiter::new(0.1, 1.0)).await;
        let token = h
            .tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let first = h
            .post_with_cert(&token, "first-cn", request("ops", 30, PASSWORD))
            .await;
        assert_eq!(first, StatusCode::OK);
        let second = h
            .post_with_cert(&token, "second-cn", request("ops", 30, PASSWORD))
            .await;
        assert_eq!(second, StatusCode::TOO_MANY_REQUESTS);
    }
}
