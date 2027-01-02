//! Secretstore admin REST surface — ports `internal/api/handlers_secretstore.go`
//! (feature 30, #149; the sweep itself lives in
//! `helion_scheduler::store::JobStore::rewrap_all`/
//! `helion_scheduler::workflow_store::WorkflowStore::rewrap_all`, ported
//! from `internal/cluster/persistence_rotate.go` in the same issue, plus
//! `crate::federation_enrollment::FederationClusterStore::rewrap_all` for
//! enrolled federation cluster tokens and
//! `helion_webhooks::WebhookStore::rewrap_all` for webhook signing secrets).
//!
//! ## Route map
//!
//!   POST /admin/secretstore/rotate  -> runs a rewrap sweep over every
//!                                      persisted job + workflow, every
//!                                      enrolled federation cluster token,
//!                                      every webhook signing secret and the
//!                                      coordinator's sealed auth records,
//!                                      blocking until it completes.
//!   GET  /admin/secretstore/status  -> read-only keyring diagnostics.
//!
//! Both routes run `Action::Admin` against `Resource::system()`, matching
//! `secret_policy_handlers`' handler-level-check convention.
//!
//! ## Only mounted when a keyring is configured
//!
//! Unlike most of this crate's routers, [`router`] takes the keyring
//! directly (not `Option<Arc<KeyRing>>`) — the caller only merges this
//! router into the app when `HELION_SECRETSTORE_KEK` is set, mirroring Go's
//! `SetSecretStoreAdmin` only registering these handlers when the persister
//! has a live keyring. A deployment without envelope encryption never sees
//! these routes at all, rather than reaching a defensive 503.

use std::sync::Arc;

use axum::extract::{FromRef, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use helion_audit::Logger as AuditLogger;
use helion_authz::{Action, Resource};
use helion_scheduler::store::JobStore;
use helion_scheduler::workflow_store::WorkflowStore;
use helion_secretstore::KeyRing;
use serde::Serialize;

use crate::auth::{authz_check, webauthn_tier_check, AuthState, AuthenticatedClaims};

#[derive(Clone)]
pub struct SecretStoreAdminApiState {
    pub jobs: Arc<JobStore>,
    pub workflows: Arc<WorkflowStore>,
    /// Enrolled federation clusters, rewrapped by the sweep too. `None`
    /// when the store is not opened.
    pub federation: Option<Arc<crate::federation_enrollment::FederationClusterStore>>,
    /// Registered webhooks, whose sealed signing secrets the sweep rewraps.
    pub webhooks: Arc<helion_webhooks::WebhookStore>,
    pub keyring: Arc<KeyRing>,
    /// The auth store: the coordinator's own sealed records (CA key, CA
    /// ML-DSA seed, JWT secret, root token, audit signing key) are rewrapped
    /// by the sweep too.
    pub auth_store: Arc<helion_persistence::Store>,
    /// `None` mirrors the Go original's `s.audit != nil` guard.
    pub audit: Option<Arc<AuditLogger>>,
    pub auth: AuthState,
    /// `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement posture (feature 34, #142).
    pub webauthn_tier: helion_webauthn::Tier,
}

impl FromRef<SecretStoreAdminApiState> for AuthState {
    fn from_ref(state: &SecretStoreAdminApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: SecretStoreAdminApiState) -> Router {
    Router::new()
        .route("/admin/secretstore/rotate", post(rotate))
        .route("/admin/secretstore/status", get(status))
        .with_state(state)
}

#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
fn require_admin(principal: &helion_authz::Principal) -> Result<(), axum::response::Response> {
    authz_check(principal, Action::Admin, &Resource::system())
}

/// Response body for both `rotate` and `status` — a rotate sweep that hits
/// zero work still reports the keyring's current state, same shape Go
/// returns from `handleSecretStoreRotate` on success.
#[derive(Serialize)]
struct RotateResponse {
    active_version: u32,
    loaded_versions: Vec<u32>,
    rewrapped_envelopes: usize,
    scanned_records: usize,
}

#[derive(Serialize)]
struct StatusResponse {
    enabled: bool,
    active_version: u32,
    loaded_versions: Vec<u32>,
}

/// Runs a rewrap sweep across jobs, workflows, federation cluster tokens,
/// webhook signing secrets and the coordinator's own sealed auth records (CA
/// key, CA ML-DSA seed, JWT secret, root token, audit signing key), then
/// audits the outcome. Any failure returns 500, so a 200 means no record is
/// left under an older KEK and that KEK may be dropped. Mirrors
/// `handleSecretStoreRotate` auditing *before* returning so a
/// mid-sweep coordinator restart still leaves evidence rotation was
/// triggered.
async fn rotate(
    State(state): State<SecretStoreAdminApiState>,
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
        "/admin/secretstore/rotate",
    )
    .await
    {
        return resp;
    }

    let result = (|| -> Result<(usize, usize), String> {
        let (jobs_rewrapped, jobs_scanned) = state.jobs.rewrap_all().map_err(|e| e.to_string())?;
        let (wf_rewrapped, wf_scanned) = state.workflows.rewrap_all().map_err(|e| e.to_string())?;
        let (fed_rewrapped, fed_scanned) = match &state.federation {
            Some(store) => store.rewrap_all().map_err(|e| e.to_string())?,
            None => (0, 0),
        };
        let (hook_rewrapped, hook_scanned) =
            state.webhooks.rewrap_all().map_err(|e| e.to_string())?;
        let (auth_rewrapped, auth_scanned) =
            helion_auth::rewrap_auth_secrets(&state.auth_store, &state.keyring)
                .map_err(|e| e.to_string())?;
        Ok((
            jobs_rewrapped + wf_rewrapped + fed_rewrapped + hook_rewrapped + auth_rewrapped,
            jobs_scanned + wf_scanned + fed_scanned + hook_scanned + auth_scanned,
        ))
    })();

    let active_version = state.keyring.active_version().get();
    let loaded_versions: Vec<u32> = state.keyring.versions().iter().map(|v| v.get()).collect();
    let (rewrapped, scanned) = *result.as_ref().unwrap_or(&(0, 0));

    if let Some(audit) = &state.audit {
        let err_ref = result.as_ref().err().map(String::as_str);
        if let Err(err) = audit.log_secretstore_rotate(
            &principal.id(),
            active_version,
            &loaded_versions,
            rewrapped,
            scanned,
            err_ref,
        ) {
            tracing::error!(error = %err, "audit log secretstore.rotate failed — critical security event");
        }
    }

    match result {
        Ok(_) => Json(RotateResponse {
            active_version,
            loaded_versions,
            rewrapped_envelopes: rewrapped,
            scanned_records: scanned,
        })
        .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "secretstore rotate sweep failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(RotateResponse {
                    active_version,
                    loaded_versions,
                    rewrapped_envelopes: rewrapped,
                    scanned_records: scanned,
                }),
            )
                .into_response()
        }
    }
}

/// Read-only keyring diagnostics — never mutates anything, so no audit
/// entry (mirrors Go's `handleSecretStoreStatus`).
async fn status(
    State(state): State<SecretStoreAdminApiState>,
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
        "/admin/secretstore/status",
    )
    .await
    {
        return resp;
    }
    Json(StatusResponse {
        enabled: true,
        active_version: state.keyring.active_version().get(),
        loaded_versions: state.keyring.versions().iter().map(|v| v.get()).collect(),
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::num::NonZeroU32;
    use tempfile::tempdir;

    fn open_state() -> (
        tempfile::TempDir,
        SecretStoreAdminApiState,
        Arc<helion_auth::TokenManager>,
    ) {
        let dir = tempdir().unwrap();
        let keyring = Arc::new(
            KeyRing::new(
                NonZeroU32::new(1).unwrap(),
                &[7u8; helion_secretstore::KEK_SIZE],
            )
            .unwrap(),
        );
        let jobs = Arc::new(
            JobStore::open(dir.path().join("jobs"))
                .unwrap()
                .with_keyring(Some(keyring.clone())),
        );
        let workflows = Arc::new(
            WorkflowStore::open(dir.path().join("workflows"))
                .unwrap()
                .with_keyring(Some(keyring.clone())),
        );
        let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
        let auth_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("auth-sealed")).unwrap());
        let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
        let state = SecretStoreAdminApiState {
            jobs,
            workflows,
            federation: None,
            webhooks: Arc::new(
                helion_webhooks::WebhookStore::open(dir.path().join("webhooks")).unwrap(),
            ),
            keyring,
            auth_store,
            audit: None,
            auth: AuthState {
                tokens: Arc::clone(&tokens),
                groups: None,
            },
            webauthn_tier: helion_webauthn::Tier::Off,
        };
        (dir, state, tokens)
    }

    async fn spawn(state: SecretStoreAdminApiState) -> SocketAddr {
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
    async fn status_reports_active_and_loaded_versions() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .get(format!("http://{addr}/admin/secretstore/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["enabled"], true);
        assert_eq!(body["active_version"], 1);
        assert_eq!(body["loaded_versions"], serde_json::json!([1]));
    }

    #[tokio::test]
    async fn rotate_with_nothing_to_rewrap_reports_zero_counts() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/secretstore/rotate"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["rewrapped_envelopes"], 0);
        assert_eq!(body["scanned_records"], 0);
    }

    #[tokio::test]
    async fn rotate_rewraps_a_job_under_a_newly_active_kek() {
        let (_dir, state, tokens) = open_state();
        let mut env = std::collections::HashMap::new();
        env.insert("TOKEN".to_string(), "s3cr3t".to_string());
        let spec = helion_scheduler::record::JobSpec {
            env,
            secret_keys: vec!["TOKEN".to_string()],
            ..Default::default()
        };
        let mut record = helion_scheduler::record::JobRecord::new("job-1");
        record = record.with_spec(spec);
        state.jobs.submit_record(record).unwrap();

        state
            .keyring
            .add_kek(
                NonZeroU32::new(2).unwrap(),
                &[9u8; helion_secretstore::KEK_SIZE],
            )
            .unwrap();
        state
            .keyring
            .set_active(NonZeroU32::new(2).unwrap())
            .unwrap();

        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/secretstore/rotate"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["rewrapped_envelopes"], 1);
        assert_eq!(body["scanned_records"], 1);
    }

    fn add_federation(
        dir: &tempfile::TempDir,
        state: &mut SecretStoreAdminApiState,
    ) -> (
        Arc<crate::federation_enrollment::EnrolledClusters>,
        Arc<crate::federation_enrollment::FederationClusterStore>,
    ) {
        let live = Arc::new(crate::federation_enrollment::EnrolledClusters::empty());
        let fed = Arc::new(
            crate::federation_enrollment::FederationClusterStore::open(
                dir.path().join("federation"),
                state.keyring.clone(),
                live.clone(),
            )
            .unwrap(),
        );
        state.federation = Some(fed.clone());
        (live, fed)
    }

    #[tokio::test]
    async fn rotate_rewraps_a_federation_cluster_token_under_the_new_kek() {
        let (dir, mut state, tokens) = open_state();
        let (live, fed) = add_federation(&dir, &mut state);
        fed.enroll(
            "edge-1",
            "https://edge-1.example.com",
            "tok-abc123",
            "alice",
        )
        .unwrap();

        state
            .keyring
            .add_kek(
                NonZeroU32::new(2).unwrap(),
                &[9u8; helion_secretstore::KEK_SIZE],
            )
            .unwrap();
        state
            .keyring
            .set_active(NonZeroU32::new(2).unwrap())
            .unwrap();
        let keyring = state.keyring.clone();

        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/secretstore/rotate"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["rewrapped_envelopes"], 1);
        assert_eq!(body["scanned_records"], 1);

        // With v1 gone, a record still sealed under v1 would make this fail.
        keyring.remove_kek(NonZeroU32::new(1).unwrap()).unwrap();
        assert_eq!(fed.rewrap_all().unwrap(), (0, 0));
        assert_eq!(live.snapshot().len(), 1);
        assert_eq!(live.snapshot()[0].bearer_token, "tok-abc123");
    }

    #[tokio::test]
    async fn rotate_fails_when_a_federation_token_kek_is_not_loaded() {
        let (dir, mut state, tokens) = open_state();
        let (_live, fed) = add_federation(&dir, &mut state);
        fed.enroll(
            "edge-1",
            "https://edge-1.example.com",
            "tok-abc123",
            "alice",
        )
        .unwrap();

        state
            .keyring
            .add_kek(
                NonZeroU32::new(2).unwrap(),
                &[9u8; helion_secretstore::KEK_SIZE],
            )
            .unwrap();
        state
            .keyring
            .set_active(NonZeroU32::new(2).unwrap())
            .unwrap();
        state
            .keyring
            .remove_kek(NonZeroU32::new(1).unwrap())
            .unwrap();

        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/secretstore/rotate"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 500);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["rewrapped_envelopes"], 0);
        assert_eq!(body["scanned_records"], 0);
    }

    #[tokio::test]
    async fn rotate_rewraps_the_auth_store_secrets() {
        let (_dir, state, tokens) = open_state();
        let auth_store = state.auth_store.clone();
        let keyring = state.keyring.clone();
        // Seals the JWT signing secret under v1.
        let manager =
            helion_auth::TokenManager::new(auth_store.clone(), Some(keyring.clone())).unwrap();
        let old = manager
            .generate_token("carol", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();

        keyring
            .add_kek(
                NonZeroU32::new(2).unwrap(),
                &[9u8; helion_secretstore::KEK_SIZE],
            )
            .unwrap();
        keyring.set_active(NonZeroU32::new(2).unwrap()).unwrap();

        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/secretstore/rotate"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["rewrapped_envelopes"], 1);
        assert_eq!(body["scanned_records"], 1);

        // With v1 gone, a manager built afresh still verifies the old token,
        // so it loaded the same secret rather than minting a new one.
        keyring.remove_kek(NonZeroU32::new(1).unwrap()).unwrap();
        let reloaded = helion_auth::TokenManager::new(auth_store, Some(keyring)).unwrap();
        reloaded.validate_token(&old).unwrap();
    }

    #[tokio::test]
    async fn rotate_fails_when_an_auth_record_is_corrupt() {
        let (_dir, state, tokens) = open_state();
        state
            .auth_store
            .put_raw(&helion_persistence::ca_key_enc_key(), &[0xff, 0xff, 0xff])
            .unwrap();
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .post(format!("http://{addr}/admin/secretstore/rotate"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 500);
    }

    #[tokio::test]
    async fn non_admin_is_forbidden() {
        let (_dir, state, tokens) = open_state();
        let token = tokens
            .generate_token("bob", "user", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let addr = spawn(state).await;
        let resp = auth_client(&token)
            .get(format!("http://{addr}/admin/secretstore/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);
    }
}
