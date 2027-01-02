//! helion-coordinator — coordinator process entry point. Replaces
//! `cmd/helion-coordinator/main.go` (frozen on the `v2` Go reference).
//!
//! Wires together:
//!   helion-persistence (`redb`, one file per subsystem — see below) ->
//!     helion-scheduler's `JobStore`/`WorkflowStore`/`NodeRegistry`
//!   mTLS gRPC server (tonic + helion-auth's `Bundle`/helion-pqcrypto CA)
//!     serving `CoordinatorService` (node -> coordinator callbacks) and
//!     dispatching to nodes via `helion-api::GrpcNodeDispatcher`
//!   HTTP API server (axum, mounting helion-api's already-ported REST
//!     routers)
//!   Background tasks: node-prune loop, job dispatch loop, optional
//!     log-store reconciler loop (gated on `HELION_LOGSTORE_RECONCILE`),
//!     expiry sweep of the stores holding TTL entries (at start, then hourly)
//!   Root token rotation on startup
//!   Optional analytics pipeline, gated on `HELION_ANALYTICS_DSN`
//!   Graceful shutdown on SIGINT/SIGTERM
//!
//!   `helion-coordinator analytics backfill` also dispatches to a
//!   standalone one-shot maintenance path (`maintenance::run`), exiting
//!   before any of the above is brought up — see that module's doc
//!   comment.
//!
//! ## One `redb` file per subsystem, not Go's single-BadgerDB-plus-prefix
//!
//! The Go coordinator keeps one BadgerDB and partitions it by key prefix
//! (jobs, nodes, workflows, audit, registry, ...). `helion_persistence::Store`
//! wraps one `redb::Database` per instance and is not `Clone` — every Rust
//! crate that owns a `Store` (`JobStore`, `NodeRegistry`, `WorkflowStore`,
//! `RegistryStore`, `AuditLogger`'s `Store`, `TokenManager`'s `Store`)
//! already defaults to `::open(its_own_path)` in its own tests, so this
//! binary follows the same shape: one subdirectory per subsystem under
//! `HELION_DB_PATH`. This is a deliberate deviation from the Go layout, not
//! an oversight — see `docs/architecture/rust-rewrite.md`'s "no 1:1 mapping"
//! commitment.
//!
//! ## Scope: what's wired vs. deferred
//!
//! Wired: persistence/registry/job/workflow bring-up + restore, mTLS gRPC
//! (`CoordinatorServer`'s `Register`/`Heartbeat`/`ReportResult`/
//! `StreamLogs`/`ReportServiceEvent`),
//! node dispatch (`GrpcNodeDispatcher` + `DispatchLoop`), crash recovery on
//! startup, cert-pin preconfiguration (`HELION_NODE_PINS`), the HTTP API
//! surface that's actually been ported so far (cluster/job/workflow/
//! service/registry/artifact/websocket/webauthn routers), root-token
//! rotation + file export, the node-prune loop, and the optional analytics
//! pipeline (migrations + `Sink` + REST routes), all gated exactly as the
//! Go original gates them. WebAuthn/FIDO2 admin routes (#125) are gated on
//! `HELION_WEBAUTHN_RP_ORIGIN` and use a `RedbStore`-backed credential
//! store, persisted under `db_root.join("webauthn")` (#138). The dataset
//! upload REST surface (#126) is always mounted — mirrors Go's
//! `SetArtifactStore` always being called, not opt-in — backed by
//! whichever `helion_artifacts` backend `HELION_ARTIFACTS_BACKEND`
//! resolves to (`local` by default, `s3` for presigned-URL/multipart
//! flows), with proxy-upload session tokens persisted under
//! `db_root.join("upload-tokens")`. Operator groups + resource-sharing
//! admin CRUD (#127) are wired via `helion_groups::GroupStore` (persisted
//! under `db_root.join("groups")`) and `helion-api`'s `groups_router`/
//! `shares_router`. Per-key secret-ACL policy rule CRUD (#128) is wired via
//! `helion_secretstore::PolicyStore` (persisted under
//! `db_root.join("secret-policy")`) and `helion-api`'s
//! `secret_policy_router` — enforcement (the "set"/"reveal" hooks) is not
//! wired yet, see that router's module doc comment for why. The
//! envelope-encryption keyring (#131, `HELION_SECRETSTORE_KEK`) is
//! constructed here and wraps the JWT signing secret and root token via
//! `helion_auth::sealed`; wrapping job/workflow `Env` secret values at rest
//! is not wired yet — no Rust `JobStore`/`WorkflowStore` support exists for
//! it (tracked separately). Webhook registration/delivery (issue #9, #129)
//! is wired via `helion_webhooks::WebhookStore` (persisted under
//! `db_root.join("webhooks")`), `helion-api`'s `webhook_router`, and a
//! `helion_webhooks::Dispatcher` background task subscribed to `event_bus`.
//! Operator-cert revocation + CRL export (feature 31, #130) is wired via
//! a dedicated `helion_persistence::Store` (persisted under
//! `db_root.join("revocation")`), the coordinator's own `bundle.ca` as CRL
//! signer, and `helion-api`'s `revocation_router` — always mounted, since
//! the CA is always present (unlike the opt-in secretstore-admin/webauthn
//! surfaces).
//!
//! Deferred — no Rust port exists yet for any of these, so wiring them here
//! would mean inventing new library code inside a binary crate, which this
//! issue's scope is "assemble what exists," not "port more libraries":
//! - The standalone Prometheus scrape endpoint (`helion-metrics::
//!   build_registry`/`ClusterCollector`) — `cluster_handlers::get_metrics`'s
//!   JSON `/metrics` route (already mounted below) covers the same data via
//!   a different exposition format; a `/metrics/prometheus`-style route is
//!   a follow-up, not required for parity with what's already ported.
mod config;
mod maintenance;
mod mtls;
#[cfg(test)]
mod renewal_tests;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use config::Config;
use helion_api::{
    admin_router, analytics_router, artifact_router, build_webauthn, cluster_router,
    federation_enrollment_router, groups_router, job_router, log_router, operator_cert_router,
    registry_router, revocation_router, secret_policy_router, secretstore_admin_router,
    service_router, shares_router, webauthn_router, webhook_router, workflow_router, ws_router,
    AdminApiState, AnalyticsApiState, ArtifactApiState, ArtifactBackend, ClusterApiState,
    CoordinatorServer, DispatchLoop, EnrolledClusters, FederationClusterStore,
    FederationEnrollmentApiState, GroupsApiState, GrpcNodeDispatcher, JobApiState, LogApiState,
    NodeCanceller, NodeDialConfig, OperatorCertApiState, RateLimiter, RegistryApiState,
    RevocationApiState, SecretPolicyApiState, SecretStoreAdminApiState, ServiceApiState,
    SharesApiState, WebAuthnApiState, WebhooksApiState, WorkflowApiState, WsApiState, GLOBAL_BURST,
    GLOBAL_RATE,
};
use helion_audit::Logger as AuditLogger;
use helion_auth::{Bundle, TokenManager};
use helion_events::EventBus;
use helion_metrics::EventCounters;
use helion_persistence::Store;
use helion_scheduler::certpin::CertPinner;
use helion_scheduler::join_policy::JoinPolicy;
use helion_scheduler::recovery;
use helion_scheduler::registry::NodeRegistry;
use helion_scheduler::scheduler::{policy_from_env_value, Scheduler};
use helion_scheduler::service_registry::ServiceRegistry;
use helion_scheduler::store::JobStore;
use helion_scheduler::workflow_store::WorkflowStore;
use tonic::transport::Server as GrpcServer;

/// The gRPC listener's TLS config (TLS 1.3, ALPN h2, verify-if-given client
/// auth) for a certificate/key pair issued by `ca`. Used at startup and on renewal.
/// A client certificate is also checked for its ML-DSA co-signature, under
/// `ca`'s key and policy. The listener still allows a client with no certificate
/// (a joining node has none); the handlers refuse it (#218).
fn grpc_server_config(
    ca: &helion_pqcrypto::CA,
    cert_pem: &str,
    key_pem: &str,
    pqc_required: bool,
) -> Result<Arc<rustls::ServerConfig>> {
    helion_pqcrypto::ca::ensure_crypto_provider();
    let mut cfg = ca
        .server_tls_config_with_client_auth(cert_pem, key_pem, false)
        .context("configure gRPC TLS")?;
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    helion_pqcrypto::strict::enforce_server_config("gRPC listener", pqc_required, &cfg)?;
    Ok(Arc::new(cfg))
}

/// The REST listener's TLS config (verify-if-given client auth) and its
/// key-exchange posture. Used at startup and on renewal. A client certificate
/// is also checked for its ML-DSA co-signature, under `ca`'s key and policy.
fn rest_server_config(
    ca: &helion_pqcrypto::CA,
    cert_pem: &str,
    key_pem: &str,
    pqc_required: bool,
) -> Result<(
    Arc<rustls::ServerConfig>,
    helion_pqcrypto::strict::KxPosture,
)> {
    helion_pqcrypto::ca::ensure_crypto_provider();
    let cfg = ca
        .server_tls_config_with_client_auth(cert_pem, key_pem, false)
        .context("configure REST TLS")?;
    let posture =
        helion_pqcrypto::strict::enforce_server_config("REST listener", pqc_required, &cfg)?;
    Ok((Arc::new(cfg), posture))
}

/// Issues a fresh coordinator certificate and moves the node dialler, the gRPC
/// listener and (when TLS) the REST listener onto it. Everything that can fail
/// runs before the first swap, except `replace_identity`, which is all-or-nothing
/// itself. Returns the new certificate PEM.
fn renew_coordinator_identity(
    ca: &helion_pqcrypto::CA,
    identity: &str,
    pqc_required: bool,
    node_dial: &NodeDialConfig,
    grpc_tx: &tokio::sync::watch::Sender<Arc<rustls::ServerConfig>>,
    rest_tls: Option<&axum_server::tls_rustls::RustlsConfig>,
) -> Result<String> {
    let issued = ca
        .issue_node_cert(identity, &[])
        .context("issue coordinator certificate")?;
    ca.check_issued_pem(&issued.cert_pem)
        .context("renewed coordinator certificate fails its ML-DSA co-signature check")?;
    let grpc_cfg = grpc_server_config(ca, &issued.cert_pem, &issued.key_pem, pqc_required)?;
    let rest_cfg = match rest_tls {
        Some(_) => Some(rest_server_config(ca, &issued.cert_pem, &issued.key_pem, pqc_required)?.0),
        None => None,
    };
    node_dial.replace_identity(ca.cert_pem(), &issued.cert_pem, &issued.key_pem)?;
    grpc_tx.send_replace(grpc_cfg);
    if let (Some(rest), Some(cfg)) = (rest_tls, rest_cfg) {
        rest.reload_from_config(cfg);
    }
    Ok(issued.cert_pem)
}

/// Renews the coordinator certificate for the life of the process: at half of
/// the current certificate's remaining life it calls
/// [`renew_coordinator_identity`]. A function of its own so a test can run it
/// against real listeners. Never returns.
async fn coordinator_renewal_loop(
    ca: Arc<helion_pqcrypto::CA>,
    identity: String,
    pqc_required: bool,
    node_dial: NodeDialConfig,
    grpc_tx: tokio::sync::watch::Sender<Arc<rustls::ServerConfig>>,
    rest_tls: Option<axum_server::tls_rustls::RustlsConfig>,
    mut current_cert: String,
) {
    use helion_pqcrypto::renewal;
    let mut due: Option<std::time::SystemTime> = None;
    loop {
        let at = match due {
            Some(at) => at,
            None => match renewal::renew_at(&current_cert) {
                Ok(at) => {
                    due = Some(at);
                    at
                }
                Err(err) => {
                    tracing::warn!(error = %err, "coordinator certificate expiry unreadable — retrying");
                    tokio::time::sleep(renewal::RENEWAL_RETRY).await;
                    continue;
                }
            },
        };
        // Short steps on the wall clock: a tokio sleep does not advance
        // while the host is suspended, so a long sleep could overshoot.
        let now = std::time::SystemTime::now();
        if now < at {
            let wait = at.duration_since(now).unwrap_or_default();
            tokio::time::sleep(wait.min(Duration::from_secs(300))).await;
            continue;
        }
        match renew_coordinator_identity(
            &ca,
            &identity,
            pqc_required,
            &node_dial,
            &grpc_tx,
            rest_tls.as_ref(),
        ) {
            Ok(cert_pem) => {
                let expires = renewal::not_after(&cert_pem)
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs());
                tracing::info!(expires_unix = ?expires, "coordinator certificate renewed");
                current_cert = cert_pem;
                due = None;
            }
            Err(err) => {
                tracing::warn!(error = %err, "coordinator certificate renewal failed — keeping the current one");
                tokio::time::sleep(renewal::RENEWAL_RETRY).await;
            }
        }
    }
}

const EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// A failed sweep only delays reclaiming space, so it is logged and the next
/// one retries.
fn report_sweep(store: &str, swept: helion_persistence::Result<usize>) {
    match swept {
        Ok(0) => {}
        Ok(removed) => tracing::info!(store, removed, "removed expired entries"),
        Err(err) => tracing::warn!(store, error = %err, "expiry sweep failed"),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let argv: Vec<String> = std::env::args().collect();
    if maintenance::is_backfill_subcommand(&argv) {
        maintenance::run(&argv).await?;
        return Ok(());
    }

    let cfg = Config::from_env()?;
    tracing::info!(
        grpc_addr = %cfg.grpc_addr,
        http_addr = %cfg.http_addr,
        db_path = %cfg.db_path,
        heartbeat_interval = ?cfg.heartbeat_interval,
        "helion-coordinator starting"
    );

    let pqc_params = helion_pqcrypto::paramset::PqcParams::from_env()?;
    pqc_params.require_tls_supported()?;
    pqc_params.install_default()?;
    tracing::info!(
        kem = pqc_params.kem.level(),
        dsa = pqc_params.dsa.level(),
        "PQC parameter set"
    );

    // HELION_PQC_REQUIRED (#199): refuse before any store opens.
    let pqc_required = helion_pqcrypto::strict::pqc_required_from_env()?;
    config::require_rest_tls(pqc_required, cfg.client_cert_tier)?;
    let grpc_posture =
        helion_pqcrypto::strict::enforce_process_default("gRPC listener", pqc_required)?;
    tracing::info!(
        listener = "grpc",
        first_kx_group = %grpc_posture.first_group,
        hybrid = grpc_posture.offers_hybrid,
        pqc_required,
        "TLS key-exchange posture"
    );

    let db_root = std::path::Path::new(&cfg.db_path);
    std::fs::create_dir_all(db_root)
        .with_context(|| format!("create db root {}", db_root.display()))?;

    // ── Secretstore keyring (feature 30 envelope encryption, #131/#148) ──
    // Built before JobStore/WorkflowStore below so it can be threaded into
    // both via `with_keyring` — also wraps the JWT signing secret and root
    // token further down — see `helion_auth::sealed`'s module doc comment.
    let secret_ring =
        config::secretstore_keyring_from_env().context("configure secretstore keyring")?;
    match &secret_ring {
        Some(ring) => tracing::info!(
            active_version = ring.active_version().get(),
            loaded_versions = ring.versions().len(),
            "secretstore keyring configured"
        ),
        None => tracing::warn!(
            "HELION_SECRETSTORE_KEK not set — secret env values, the JWT signing secret, the root token, and webhook signing secrets will be persisted in plaintext; set the env var to enable envelope encryption at rest"
        ),
    }

    // ── Event bus ─────────────────────────────────────────────────────
    // Created before the stores so JobStore/WorkflowStore can publish their
    // lifecycle topics on it, as Go's `jobs.SetEventBus` /
    // `workflows.SetEventBus` did (#190).
    let event_bus = EventBus::new(256);

    // ── Persistence -> Registry + JobStore + WorkflowStore ─────────────
    let jobs = Arc::new(
        JobStore::open(db_root.join("jobs"))
            .context("open job store")?
            .with_keyring(secret_ring.clone())
            .with_event_bus(event_bus.clone()),
    );
    let registry = Arc::new(
        NodeRegistry::open(db_root.join("nodes"), cfg.heartbeat_interval)
            .context("open node registry")?,
    );
    let workflows = Arc::new(
        WorkflowStore::open(db_root.join("workflows"))
            .context("open workflow store")?
            .with_keyring(secret_ring.clone())
            .with_event_bus(event_bus.clone()),
    );
    let services = Arc::new(ServiceRegistry::new());

    if !cfg.node_pins.is_empty() {
        tracing::info!(
            count = cfg.node_pins.len(),
            "cert pinner: using pre-configured pins"
        );
    }
    registry.set_cert_pinner(CertPinner::with_pins(
        cfg.node_pins.iter().cloned().collect(),
    ));

    // Registration and restore refuse the coordinator's own configured identity.
    registry.set_coordinator_identity(&cfg.coordinator_identity);

    // Restore persisted state before serving any traffic.
    jobs.restore().context("restore job store")?;
    registry.restore().context("restore node registry")?;
    workflows.restore().context("restore workflow store")?;

    // ── mTLS bundle (CA + coordinator cert) ─────────────────────────────
    // Logged at info so a node/coordinator identity mismatch (#172) shows up
    // as an obvious comparison point in both processes' logs instead of only
    // surfacing as an opaque TLS handshake failure on the node's first RPC.
    tracing::info!(identity = %cfg.coordinator_identity, "mTLS coordinator identity");
    let auth_store = Arc::new(Store::open(db_root.join("auth")).context("open auth store")?);
    if let Some(ring) = secret_ring.as_deref() {
        // A start with a new KEK active moves the coordinator's own sealed
        // records onto it, so the old KEK can be dropped after a rotation.
        let (rewrapped, scanned) = helion_auth::rewrap_auth_secrets(&auth_store, ring)
            .context("re-wrap auth secrets under the active KEK")?;
        if rewrapped > 0 {
            tracing::info!(
                rewrapped,
                scanned,
                "re-wrapped auth secrets under the active KEK"
            );
        }
    }
    let bundle = Bundle::load_or_create_coordinator_bundle(
        &auth_store,
        secret_ring.as_deref(),
        &cfg.coordinator_identity,
        pqc_params.dsa,
    )
    .context("load or create mTLS bundle")?;
    match bundle.ca_migration {
        helion_auth::CaMigration::None => {}
        helion_auth::CaMigration::MlDsaAdded => tracing::warn!("CA certificate re-issued with the ML-DSA public key (same ECDSA key, subject and validity): nodes must reload HELION_CA_CERT / HELION_CA_FILE; node and operator certs issued before this carry no ML-DSA co-signature and are accepted only while HELION_PQC_REQUIRED is off"),
        helion_auth::CaMigration::MlDsaAddedUnpersisted => tracing::warn!("CA certificate re-issued with the ML-DSA public key (same ECDSA key, subject and validity): nodes must reload HELION_CA_CERT / HELION_CA_FILE; node and operator certs issued before this carry no ML-DSA co-signature and are accepted only while HELION_PQC_REQUIRED is off; not persisted (no keyring): every restart mints a new ML-DSA key"),
    }
    if secret_ring.is_none() {
        tracing::warn!("HELION_SECRETSTORE_KEK not set — the mTLS CA is not persisted; a coordinator restart mints a new CA and every node must be restarted with the new CA cert");
        // No earlier certificate can authenticate against the new CA, so every
        // node enrols again; keeping the ids "known" would lock them all out.
        registry.clear_enrolled_after_new_ca();
    }
    // Set before the CA is shared, so Register and the renewal loop issue with
    // the configured lifetime. The coordinator's first certificate was already
    // issued with 24 h by the bundle load; later renewals use this.
    bundle.ca.set_node_cert_ttl(cfg.node_cert_ttl);
    // Wires ML-DSA out-of-band verification + coordinator-signed cert
    // issuance into Register — see `NodeRegistry::set_ca`'s doc comment.
    registry.set_ca(bundle.ca.clone());
    // One co-signature policy for the whole process, set on the CA before the
    // first TLS config is built so the gRPC and REST listeners, the node
    // dialler and Register all read the same one (#221).
    let cosign = helion_pqcrypto::cosign_tls::CosignPolicy::deduplicating(pqc_required, |event| {
        tracing::warn!("{event}")
    });
    bundle.ca.set_cosign_policy(cosign.clone());
    if pqc_required {
        tracing::info!("ML-DSA co-signature checked in every TLS handshake and at Register (HELION_PQC_REQUIRED=1)");
    } else {
        tracing::warn!("HELION_PQC_REQUIRED off: certificates without an ML-DSA co-signature are still accepted (logged once per serial); a forger of the ECDSA signature can omit it");
    }
    // Export the CA cert so out-of-cluster node agents (HELION_CA_CERT on
    // the node side) can trust it. With a keyring configured the CA is
    // persisted in the auth store, so the exported file stays the same across
    // restarts; without one it changes on every boot. No-op when
    // HELION_CA_FILE is unset.
    helion_auth::write_ca_file(bundle.ca.cert_pem().as_bytes(), &cfg.ca_file)
        .context("write CA file")?;

    // `TokenManager::new` below takes the auth store, so the audit signing key loads here.
    let audit_signer = helion_audit::AuditSigner::load_or_create(
        &auth_store,
        secret_ring.as_deref(),
        pqc_params.dsa,
    )
    .context("load audit signing key")?
    .map(Arc::new);

    // ── Auth: token manager + root-token rotation ───────────────────────
    let auth_store_for_admin = auth_store.clone();
    let token_manager = Arc::new(
        TokenManager::new(auth_store.clone(), secret_ring.clone())
            .context("create token manager")?,
    );

    let root_token = if cfg.rotate_token {
        token_manager
            .rotate_root_token()
            .context("rotate root token")?
    } else {
        match token_manager.get_root_token() {
            Ok(tok) => tok,
            Err(_) => token_manager
                .rotate_root_token()
                .context("issue initial root token")?,
        }
    };
    helion_auth::write_root_token(&root_token, &cfg.token_file).context("write root token")?;

    // ── Audit log ─────────────────────────────────────────────────────
    let audit_store = Arc::new(Store::open(db_root.join("audit")).context("open audit store")?);
    let audit = Arc::new(
        AuditLogger::new(audit_store.clone(), cfg.audit_ttl).with_signer(audit_signer.clone()),
    );
    if cfg.audit_ttl.is_none() {
        tracing::info!("HELION_AUDIT_TTL=0: audit events never expire");
    }
    match &audit_signer {
        Some(signer) => {
            let pk = signer.public_keys();
            tracing::info!(
                key_id = %pk.key_id,
                ed25519 = %pk.ed25519,
                mldsa_level = pk.mldsa_level,
                mldsa = %pk.mldsa,
                "audit root signing keys"
            );
        }
        None => {
            tracing::warn!("HELION_SECRETSTORE_KEK not set, so audit daily roots are not signed")
        }
    }
    if let Err(err) = audit.log_coordinator_start(env!("CARGO_PKG_VERSION"), None) {
        tracing::warn!(error = %err, "failed to log coordinator start");
    }

    // ── Registry store (dataset/model metadata) ─────────────────────────
    let registry_store = Arc::new(
        helion_registry::RegistryStore::open(db_root.join("registry"))
            .context("open registry store")?,
    );

    // ── Group store (feature-38 operator groups, #127) ──────────────────
    let group_store = Arc::new(
        helion_groups::GroupStore::open(db_root.join("groups")).context("open group store")?,
    );

    // ── Secret-policy store (per-key secret-ACL rules, #128) ────────────
    let secret_policy_store = Arc::new(
        helion_secretstore::PolicyStore::open(db_root.join("secret-policy"))
            .context("open secret policy store")?,
    );

    // ── Webhook store (issue #9 registration/delivery, #129) ────────────
    let webhook_store = Arc::new(
        helion_webhooks::WebhookStore::open_with_keyring(
            db_root.join("webhooks"),
            secret_ring.clone(),
        )
        .context("open webhook store")?,
    );

    // ── Federation cluster enrollment (#196) ────────────────────────────
    // Cluster bearer tokens are only ever stored sealed under the
    // secretstore keyring (docs/security/federation.md), so without
    // HELION_SECRETSTORE_KEK the store is not opened and the federation
    // cluster list stays empty. `enrolled_clusters` is shared with the
    // analytics routes, which read a fresh snapshot per request.
    let enrolled_clusters = Arc::new(EnrolledClusters::empty());
    let federation_store = match &secret_ring {
        Some(ring) => {
            let store = Arc::new(
                FederationClusterStore::open(
                    db_root.join("federation"),
                    ring.clone(),
                    enrolled_clusters.clone(),
                )
                .context("open federation cluster store")?,
            );
            tracing::info!(
                clusters = enrolled_clusters.snapshot().len(),
                "federation cluster enrollment store loaded"
            );
            Some(store)
        }
        None => {
            tracing::info!(
                "federation cluster enrollment disabled: HELION_SECRETSTORE_KEK is not set, so cluster bearer tokens cannot be sealed"
            );
            None
        }
    };

    // ── Operator-cert revocation store (feature 31 CRL, #130) ───────────
    // #152 — RevocationStore owns an Arc<Store> and is built once here,
    // then shared as Arc<RevocationStore> (not reloaded per request): a
    // per-request prefix-scan reload stopped being cheap once #151 wired
    // is_revoked into the per-request mTLS hot path.
    let revocation_db =
        Arc::new(Store::open(db_root.join("revocation")).context("open revocation store")?);
    let revocation_store = Arc::new(
        helion_pqcrypto::revocation::RevocationStore::load(revocation_db)
            .context("load revocation store")?,
    );

    // ── Artifact store (dataset upload REST surface, #126) ──────────────
    // Mirrors Go's `SetArtifactStore`: always wired, backend chosen by
    // `HELION_ARTIFACTS_BACKEND` (defaults to `local`). Built directly from
    // the concrete `LocalStore`/`S3Store` type (rather than
    // `helion_artifacts::config::open`'s `Box<dyn Store>`) so
    // `ArtifactBackend` can call backend-specific capability methods
    // (`S3Store::presign_upload_part`, `LocalStore`'s `Multiparter`/
    // `PartPutter` impls) without downcasting — see `artifact_handlers`'s
    // module doc comment.
    let artifact_backend = match cfg.artifacts.backend.as_str() {
        "" | "local" => {
            let store = helion_artifacts::LocalStore::new(&cfg.artifacts.local_path)
                .await
                .context("open local artifact store")?;
            ArtifactBackend::Local(Arc::new(store))
        }
        "s3" => {
            let store = helion_artifacts::S3Store::new(helion_artifacts::S3Config {
                endpoint: cfg.artifacts.s3_endpoint.clone(),
                bucket: cfg.artifacts.s3_bucket.clone(),
                region: cfg.artifacts.s3_region.clone(),
                access_key: cfg.artifacts.s3_access_key.clone(),
                secret_key: cfg.artifacts.s3_secret_key.clone(),
                use_ssl: cfg.artifacts.s3_use_ssl,
            })
            .await
            .context("open s3 artifact store")?;
            ArtifactBackend::S3(Arc::new(store))
        }
        other => anyhow::bail!("unknown HELION_ARTIFACTS_BACKEND {other:?}"),
    };
    let upload_tokens_store =
        Arc::new(Store::open(db_root.join("upload-tokens")).context("open upload token store")?);

    // Node dispatch TLS (#213): the coordinator dials with its own certificate.
    let allow_plaintext_dispatch = helion_pqcrypto::node_tls::allow_plaintext_dispatch_from_env()?;
    if allow_plaintext_dispatch {
        tracing::warn!("HELION_ALLOW_PLAINTEXT_DISPATCH is set: http:// node addresses are dialled in plaintext (development only)");
    }
    let node_dial = NodeDialConfig::from_bundle(
        bundle.ca.cert_pem(),
        &bundle.cert_pem,
        &bundle.key_pem,
        pqc_required,
        allow_plaintext_dispatch,
        cosign.clone(),
    )
    .context("configure node dispatch TLS")?;

    // ── Crash recovery: settle what needs no node ───────────────────────
    // Nothing is sent here: no restored node is healthy before it heartbeats.
    // The dispatch loop asks each in-flight job's own node, once that node is
    // registered.
    let outcome = recovery::recover_non_terminal_jobs(&jobs, "coordinator restart");
    tracing::info!(
        requeued = outcome.requeued,
        adopted = outcome.adopted,
        lost = outcome.lost,
        "crash recovery complete"
    );

    // ── gRPC server (mTLS): CoordinatorService (node -> coordinator) ────
    // `false` = verify-if-given: a joining node's bootstrap channel presents no
    // client cert, so the listener cannot demand one; every handler instead
    // requires a certificate whose CN is the node id in the message, except a
    // first Register, which needs the join token (or open registration, #218).
    // Once registered, the node reconnects using its coordinator-issued cert.
    // Hand-built (TLS 1.3 only, #204): tonic's `ServerTlsConfig` cannot
    // restrict protocol versions.
    let grpc_tls_cfg =
        grpc_server_config(&bundle.ca, &bundle.cert_pem, &bundle.key_pem, pqc_required)?;
    // Renewal replaces the config through this sender; the listener reads the
    // receiver for each accepted connection.
    let (grpc_cfg_tx, grpc_cfg_rx) = tokio::sync::watch::channel(grpc_tls_cfg);

    // The gRPC server, the REST log route and the reconciler share one handle: redb opens a file once per process.
    let log_store_db = Arc::new(Store::open(db_root.join("logs")).context("open log store")?);

    // Expired entries are only hidden at read time; this frees their space.
    let expiry_sweeper = {
        let stores = [
            ("auth", auth_store.clone()),
            ("audit", audit_store.clone()),
            ("upload-tokens", upload_tokens_store.clone()),
            ("logs", log_store_db.clone()),
        ];
        let registry = registry.clone();
        helion_persistence::Sweeper::spawn(EXPIRY_SWEEP_INTERVAL, move || {
            for (name, store) in &stores {
                report_sweep(name, store.run_gc());
            }
            report_sweep("nodes", registry.sweep_expired());
        })
    };

    let coordinator_server = CoordinatorServer::new(jobs.clone())
        .with_audit(audit.clone())
        .with_workflows(workflows.clone())
        .with_event_bus(event_bus.clone())
        .with_services(services.clone())
        .with_registry(registry.clone(), cfg.heartbeat_interval.as_secs() as i64)
        // Mirrors Go's ratelimit.NewNodeLimiter() default (DefaultRateLimit
        // = 10 rps, burst == rate).
        .with_heartbeat_rate_limiter(Arc::new(helion_api::RateLimiter::new(10.0, 10.0)))
        .with_join_policy(cfg.join_policy.clone())
        .with_log_store(Arc::new(helion_logstore::PersistentLogStore::new(
            log_store_db.clone(),
        )));

    // Once, before the listener binds. No line carries the token.
    match &cfg.join_policy {
        JoinPolicy::Token(_) => tracing::info!(
            "join token configured: a new node must present it (TLS only, constant-time compare); a known node id re-registers only with its own certificate"
        ),
        JoinPolicy::Closed => tracing::warn!(
            "neither HELION_NODE_JOIN_TOKEN nor HELION_ALLOW_OPEN_REGISTRATION is set: no NEW node can register; nodes already enrolled keep working; set HELION_NODE_JOIN_TOKEN here and on each node"
        ),
        JoinPolicy::Open => tracing::warn!(
            "HELION_ALLOW_OPEN_REGISTRATION is set: any client that reaches the gRPC port can enrol a NEW node id (development only)"
        ),
    }

    // Cloned out before `coordinator_server` moves into the gRPC service
    // wrapper below — the REST admin revoke route (#168) needs to trigger
    // the same stream teardown `CoordinatorServer::cancel_stream` does,
    // but never holds `&CoordinatorServer` itself.
    let stream_registry = coordinator_server.stream_registry();

    let grpc_addr: std::net::SocketAddr =
        cfg.grpc_addr.parse().context("parse HELION_GRPC_ADDR")?;
    let grpc_task = tokio::spawn(async move {
        let listener = tokio::net::TcpListener::bind(grpc_addr)
            .await
            .context("bind gRPC listener")?;
        tracing::info!(addr = %grpc_addr, "gRPC server listening (mTLS)");
        // The hand-built config reads the process-default CryptoProvider
        // (see helion_pqcrypto::ca::ensure_crypto_provider, #146).
        helion_pqcrypto::ca::ensure_crypto_provider();
        let incoming = helion_api::tls_incoming(listener, grpc_cfg_rx);
        use helion_proto::coordinator_service_server::CoordinatorServiceServer;
        let service = CoordinatorServiceServer::with_interceptor(
            coordinator_server,
            helion_api::peer_interceptor(),
        );
        let result = GrpcServer::builder()
            .add_service(service)
            .serve_with_incoming(incoming)
            .await;
        if let Err(err) = &result {
            tracing::error!(error = %err, "gRPC server stopped");
        }
        result.context("gRPC server")
    });

    // ── HTTP API server: mount all ported REST routers ───────────────────
    let auth_state = helion_api::AuthState {
        tokens: token_manager.clone(),
        groups: Some(group_store.clone()),
    };

    let cluster_state = ClusterApiState {
        registry: registry.clone(),
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
        webauthn_tier: cfg.webauthn_tier,
        jobs: Some(jobs.clone()),
        // #147: unset by default — see docs/security/prometheus-scrape-auth.md
        // for the reviewed decision. Set HELION_PROMETHEUS_SCRAPE_TOKEN to
        // require scrapers to send X-Prometheus-Scrape-Token.
        prometheus_scrape_token: std::env::var("HELION_PROMETHEUS_SCRAPE_TOKEN").ok(),
    };
    // Feature 28 (#171) — shared push counters for `record_submission`'s
    // `helion_submission_rejected_total`. Not yet threaded into the
    // `/metrics/prometheus` scrape (that endpoint builds a fresh
    // `ClusterCollector`-backed `Registry` per request today; wiring a
    // persistent `CounterVec` into it is a separate, pre-existing gap
    // this issue doesn't widen into).
    let event_counters =
        Arc::new(EventCounters::new().expect("static counter definitions are well-formed"));
    // #61 — one registry shared by the submit handlers and the dispatch
    // loop. It holds the Slurm backend only when HELION_SLURM_URL is set; a
    // bad Slurm setting stops startup here.
    let mut backends = helion_scheduler::backend::BackendRegistry::new();
    if let Some(slurm_cfg) = helion_slurm::SlurmConfig::from_env()? {
        let name = slurm_cfg.backend_name.clone();
        let max_in_flight = slurm_cfg.max_in_flight;
        let b = helion_slurm::SlurmBackend::new(
            slurm_cfg,
            tokio::runtime::Handle::current(),
            pqc_required,
        )?;
        backends.register_with_cap(name.clone(), std::sync::Arc::new(b), max_in_flight);
        tracing::info!(backend = %name, "slurm compute backend registered");
    }
    let backend_registry = Arc::new(backends);
    // #307 — shared by both cancel routes. It dials as dispatch does.
    let node_canceller = Arc::new(
        NodeCanceller::new(jobs.clone(), registry.clone(), node_dial.clone())
            .with_audit(audit.clone()),
    );
    let job_state = JobApiState {
        jobs: jobs.clone(),
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
        env_denylist_exceptions: cfg.env_denylist_exceptions.clone(),
        secret_policy: Some(secret_policy_store.clone()),
        // Mirrors Go's `revealSecretAllow` (1 reveal / 5s, burst 3).
        reveal_secret_limiter: Arc::new(helion_api::RateLimiter::new(0.2, 3.0)),
        events: Some(Arc::new(event_bus.clone())),
        event_counters: Some(event_counters.clone()),
        backends: backend_registry.clone(),
        nodes: Some(node_canceller.clone()),
        workflows: Some(workflows.clone()),
    };
    let workflow_state = WorkflowApiState {
        models: Some(registry_store.clone()),
        workflows: workflows.clone(),
        jobs: jobs.clone(),
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
        secret_policy: Some(secret_policy_store.clone()),
        env_denylist_exceptions: cfg.env_denylist_exceptions.clone(),
        events: Some(Arc::new(event_bus.clone())),
        event_counters: Some(event_counters.clone()),
        backends: backend_registry.clone(),
        nodes: Some(node_canceller.clone()),
    };
    let service_state = ServiceApiState {
        services: Some(services.clone()),
        auth: auth_state.clone(),
    };
    let registry_rate_limiter = Arc::new(helion_api::RateLimiter::new(2.0, 30.0));
    let registry_api_state = RegistryApiState {
        registry: registry_store.clone(),
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
        events: Some(Arc::new(event_bus.clone())),
        rate_limiter: registry_rate_limiter,
    };
    let ws_state = WsApiState {
        jobs: jobs.clone(),
        auth: auth_state.clone(),
        event_bus: Some(event_bus.clone()),
        registry: Some(registry.clone()),
        audit: Some(audit.clone()),
        webauthn_tier: cfg.webauthn_tier,
    };
    let stage_store: Arc<dyn helion_artifacts::Store> = match &artifact_backend {
        ArtifactBackend::Local(s) => s.clone(),
        ArtifactBackend::S3(s) => s.clone(),
    };
    let artifact_state = ArtifactApiState {
        backend: artifact_backend,
        upload_tokens: Some(upload_tokens_store),
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
    };
    let groups_state = GroupsApiState {
        groups: group_store,
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
        webauthn_tier: cfg.webauthn_tier,
    };
    let webhooks_state = WebhooksApiState {
        webhooks: webhook_store.clone(),
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
        webauthn_tier: cfg.webauthn_tier,
    };
    let secret_policy_state = SecretPolicyApiState {
        policies: secret_policy_store,
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
        webauthn_tier: cfg.webauthn_tier,
    };
    // #151 — the mTLS/auth-layer revocation gate needs the same store the
    // admin revocation routes use; cloned here (cheap — Arc) since
    // `RevocationApiState` takes its own clone below.
    let revocation_check = helion_api::RevocationCheck {
        store: revocation_store.clone(),
        audit: Some(audit.clone()),
    };
    let revocation_state = RevocationApiState {
        store: revocation_store,
        ca: bundle.ca.clone(),
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
        webauthn_tier: cfg.webauthn_tier,
    };
    let shares_state = SharesApiState {
        jobs: jobs.clone(),
        workflows: workflows.clone(),
        registry: registry_store.clone(),
        auth: auth_state.clone(),
    };
    let admin_state = AdminApiState {
        registry: registry.clone(),
        streams: Some(stream_registry),
        auth: auth_state.clone(),
        audit: Some(audit.clone()),
        // Go's tokenIssueRate/tokenIssueBurst (middleware.go): 1/sec, burst 5.
        token_issue_limiter: Arc::new(RateLimiter::new(1.0, 5.0)),
    };

    // ── Optional analytics pipeline ─────────────────────────────────────
    // `Sink::start` spawns a background task subscribed to the event bus.
    // The `Sink` handle must outlive it: the task stops when the handle's
    // oneshot cancel sender is sent *or dropped*, so letting the handle
    // fall out of scope here stopped the sink before its first event
    // (#189). Kept alive and stopped explicitly at shutdown, which also
    // runs its final flush.
    let mut analytics_pool: Option<sqlx::PgPool> = None;
    let mut analytics_sink: Option<helion_analytics::Sink<helion_analytics::PgSink>> = None;
    // Unlike `Sink`, dropping a `ReconcilerHandle` without `stop()` aborts
    // its background task (see that type's doc comment) — kept alive here
    // and stopped explicitly alongside the other background tasks below.
    let mut reconciler_handle: Option<helion_logstore::ReconcilerHandle> = None;
    let mut retention_handle: Option<helion_analytics::retention::RetentionHandle> = None;
    if let Some(analytics_cfg) = &cfg.analytics {
        tracing::info!("analytics: connecting to PostgreSQL");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&analytics_cfg.dsn)
            .await
            .context("analytics: connect to PostgreSQL")?;

        let applied = helion_analytics::migrations::migrate(&pool)
            .await
            .context("analytics: migrations failed")?;
        if applied > 0 {
            tracing::info!(count = applied, "analytics: migrations applied");
        }

        let sink_cfg = helion_analytics::SinkConfig {
            batch_size: analytics_cfg.batch_size,
            flush_interval: analytics_cfg.flush_interval,
            buffer_limit: analytics_cfg.buffer_limit,
        };
        let pg_sink = helion_analytics::PgSink::new(pool.clone(), analytics_cfg.pii.clone());
        let mut sink = helion_analytics::Sink::new(pg_sink, sink_cfg);
        sink.start(&event_bus);
        analytics_sink = Some(sink);

        tracing::info!(
            batch_size = sink_cfg.batch_size,
            buffer_limit = sink_cfg.buffer_limit,
            pii_mode = if analytics_cfg.pii.mode.is_empty() {
                "off"
            } else {
                analytics_cfg.pii.mode.as_str()
            },
            "analytics pipeline enabled"
        );

        if analytics_cfg.retention_days > 0 {
            retention_handle =
                helion_analytics::retention::spawn(pool.clone(), analytics_cfg.retention_days);
            tracing::info!(
                retention_days = analytics_cfg.retention_days,
                "analytics retention cron enabled"
            );
        }

        // ── Log-store reconciler (feature 28, #133) ──────────────────────
        // Only meaningful once the analytics DB is up, since it confirms
        // against `job_log_entries` and `job_log_run_entries`; opt-in via
        // HELION_LOGSTORE_RECONCILE,
        // same "unset means disabled" shape as `analytics` itself — mirrors
        // Go's inline wiring in `cmd/helion-coordinator/main.go`.
        let reconcile_enabled = std::env::var("HELION_LOGSTORE_RECONCILE")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        if reconcile_enabled {
            let log_store = helion_logstore::PersistentLogStore::new(log_store_db.clone());
            let confirmer = helion_analytics::LogConfirmer::new(pool.clone());
            let reconciler_cfg = helion_logstore::ReconcilerConfig {
                interval: Duration::from_secs(
                    (config::env_int("HELION_LOGSTORE_RECONCILE_INTERVAL_MIN", 10).max(1) as u64)
                        * 60,
                ),
                min_age: Duration::from_secs(
                    (config::env_int("HELION_LOGSTORE_RECONCILE_MIN_AGE_MIN", 5).max(1) as u64)
                        * 60,
                ),
                batch_size: config::env_int("HELION_LOGSTORE_RECONCILE_BATCH", 200).max(1) as usize,
            };
            tracing::info!(
                interval = ?reconciler_cfg.interval,
                min_age = ?reconciler_cfg.min_age,
                batch_size = reconciler_cfg.batch_size,
                "log-store reconciler enabled"
            );
            reconciler_handle = Some(helion_logstore::spawn(log_store, confirmer, reconciler_cfg));
        }

        analytics_pool = Some(pool);
    }

    let log_state = LogApiState {
        jobs: jobs.clone(),
        auth: auth_state.clone(),
        log_store: Arc::new(helion_logstore::PersistentLogStore::new(
            log_store_db.clone(),
        )),
    };

    let mut app = axum::Router::new()
        .merge(cluster_router(cluster_state))
        .merge(job_router(job_state))
        .merge(workflow_router(workflow_state))
        .merge(service_router(service_state))
        .merge(registry_router(registry_api_state))
        .merge(artifact_router(artifact_state))
        .merge(groups_router(groups_state))
        .merge(webhook_router(webhooks_state))
        .merge(secret_policy_router(secret_policy_state))
        .merge(revocation_router(revocation_state))
        .merge(shares_router(shares_state))
        .merge(admin_router(admin_state))
        .merge(ws_router(ws_state))
        .merge(log_router(log_state));

    // Secretstore admin routes (rotate/status, feature 30, #149) — only
    // reachable when envelope encryption is actually configured, mirroring
    // Go's `SetSecretStoreAdmin` only registering these handlers when the
    // persister has a live keyring.
    if let Some(keyring) = secret_ring.clone() {
        let secretstore_admin_state = SecretStoreAdminApiState {
            jobs: jobs.clone(),
            workflows: workflows.clone(),
            federation: federation_store.clone(),
            webhooks: webhook_store.clone(),
            keyring,
            auth_store: auth_store_for_admin,
            audit: Some(audit.clone()),
            auth: auth_state.clone(),
            webauthn_tier: cfg.webauthn_tier,
        };
        app = app.merge(secretstore_admin_router(secretstore_admin_state));
    }

    // Operator-cert issuance. The reply carries a private key and its P12
    // password came in the request, so, like Go, the route exists only when
    // the REST listener is TLS.
    if cfg.client_cert_tier != helion_api::ClientCertTier::Off {
        app = app.merge(operator_cert_router(OperatorCertApiState {
            ca: bundle.ca.clone(),
            auth: auth_state.clone(),
            audit: Some(audit.clone()),
            webauthn_tier: cfg.webauthn_tier,
            // Go's issueOpCertRate/issueOpCertBurst: 1 per 10 s, burst 3.
            limiter: Arc::new(RateLimiter::new(0.1, 3.0)),
            default_ttl_days: cfg.operator_cert_ttl_days,
        }));
    }

    // Federation cluster enrollment routes (#196) — keyring-only for the
    // same reason as the store above: no keyring, nothing to seal with.
    if let Some(store) = federation_store {
        app = app.merge(federation_enrollment_router(FederationEnrollmentApiState {
            store,
            auth: auth_state.clone(),
            audit: Some(audit.clone()),
            webauthn_tier: cfg.webauthn_tier,
        }));
    }

    // WebAuthn/FIDO2 admin routes (#125) — gated on `HELION_WEBAUTHN_RP_ORIGIN`.
    // Credential storage is `RedbStore`, persisted alongside the other
    // per-domain stores under `db_root` (#138 — `RedbStore` now owns its
    // `Store` rather than borrowing it, so it fits this binary's
    // `'static` `Arc<dyn CredentialStore>` state shape).
    if let Some(wa_cfg) = &cfg.webauthn {
        let webauthn = build_webauthn(&wa_cfg.rp_id, &wa_cfg.rp_origin, &wa_cfg.rp_name)
            .context("build WebAuthn ceremony instance")?;
        let webauthn_store = helion_webauthn::RedbStore::open(db_root.join("webauthn"))
            .context("open webauthn credential store")?;
        let webauthn_state = WebAuthnApiState::new(
            webauthn,
            Arc::new(webauthn_store),
            token_manager.clone(),
            auth_state.clone(),
            Some(audit.clone()),
            cfg.webauthn_tier,
        );
        app = app.merge(webauthn_router(webauthn_state));
        tracing::info!(rp_id = %wa_cfg.rp_id, webauthn_tier = %cfg.webauthn_tier, "WebAuthn admin routes mounted");
    }

    // Analytics query routes (feature 28) — only when the pipeline above
    // connected, mirroring Go's `apiSrv.SetAnalyticsDB(pgPool)` in the same
    // opt-in block (#184).
    if let Some(pool) = &analytics_pool {
        let analytics_state =
            AnalyticsApiState::new(pool.clone(), auth_state.clone(), Some(audit.clone()))
                .with_clusters(enrolled_clusters.clone())
                .with_pqc_required(pqc_required)
                .with_webauthn_tier(cfg.webauthn_tier);
        app = app.merge(analytics_router(analytics_state));
        tracing::info!("analytics query routes mounted");
    }

    let http_addr = cfg.http_addr.clone();
    let client_cert_tier = cfg.client_cert_tier;
    let global_rps = cfg.global_rate_limit_rps;
    let global_burst = cfg.global_rate_limit_burst;
    // Persisted authz_deny / auth_failure / token_cert_cn_mismatch rows for the
    // REST auth path; see helion_api::auth_audit_scope's doc.
    let auth_audit = audit.clone();
    app = app.layer(axum::middleware::from_fn(move |req, next| {
        let auth_audit = auth_audit.clone();
        async move { helion_api::auth_audit_scope(auth_audit, req, next).await }
    }));
    // The auth.* events for the same path; see helion_api::auth_events_scope's doc.
    let auth_bus = event_bus.clone();
    app = app.layer(axum::middleware::from_fn(move |req, next| {
        let auth_bus = auth_bus.clone();
        async move { helion_api::auth_events_scope(auth_bus, req, next).await }
    }));
    // Feature 27 (#155) — the app-layer half of ClientCertTier enforcement
    // (401 on cert-less requests in `on`, audit-log in `warn`/`on`),
    // composed once around the whole router rather than threaded through
    // every AuthState. See helion_api::mtls::enforce_client_cert_tier's doc.
    app = app.layer(axum::middleware::from_fn(move |req, next| {
        let revocation_check = revocation_check.clone();
        async move {
            helion_api::enforce_client_cert_tier(
                client_cert_tier,
                Some(&revocation_check),
                req,
                next,
            )
            .await
        }
    }));
    // #119 — router-level per-client-IP rate limiting (Go's
    // globalRateLimitMiddleware), applied to every request regardless of
    // auth outcome. Composed outermost (added last, so it runs first)
    // since it's the last line of defense against a request flood that
    // never reaches a specific handler's own gating.
    if global_rps != GLOBAL_RATE || global_burst != GLOBAL_BURST {
        tracing::warn!(
            rps = global_rps,
            burst = global_burst,
            "global per-IP rate limiter overridden by HELION_RATE_LIMIT_GLOBAL_RPS/_BURST"
        );
    }
    let global_limiter = Arc::new(RateLimiter::new(global_rps, global_burst));
    app = app.layer(axum::middleware::from_fn(move |req, next| {
        let global_limiter = global_limiter.clone();
        async move { helion_api::global_rate_limit(&global_limiter, req, next).await }
    }));
    // Built here, not inside the task, so a HELION_PQC_REQUIRED refusal stops
    // startup instead of ending a background task (#199).
    let rest_tls: Option<axum_server::tls_rustls::RustlsConfig> =
        if client_cert_tier != helion_api::ClientCertTier::Off {
            // Feature 27 (#154) — both `warn` and `on` set the TLS layer to
            // verify-if-given (never require) so /healthz, /readyz, and
            // cert-less bearer-token callers keep working; the tier's
            // enforcement decision lives above this listener, at the app
            // layer, once that's wired (see helion_api::mtls module doc).
            let (rustls_cfg, rest_posture) =
                rest_server_config(&bundle.ca, &bundle.cert_pem, &bundle.key_pem, pqc_required)?;
            tracing::info!(
                listener = "rest",
                first_kx_group = %rest_posture.first_group,
                hybrid = rest_posture.offers_hybrid,
                pqc_required,
                "TLS key-exchange posture"
            );
            Some(axum_server::tls_rustls::RustlsConfig::from_config(
                rustls_cfg,
            ))
        } else {
            None
        };
    // Kept for the renewal task; a clone shares the live config.
    let rest_tls_for_renewal = rest_tls.clone();
    let http_task = tokio::spawn(async move {
        let Some(tls_config) = rest_tls else {
            let listener = tokio::net::TcpListener::bind(&http_addr)
                .await
                .with_context(|| format!("bind HTTP API listener on {http_addr}"))?;
            tracing::info!(addr = %http_addr, "HTTP API listening (plaintext)");
            return axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .context("HTTP server");
        };
        let acceptor =
            mtls::ClientCertAcceptor::new(axum_server::tls_rustls::RustlsAcceptor::new(tls_config));
        let addr: std::net::SocketAddr = http_addr
            .parse()
            .with_context(|| format!("parse HELION_HTTP_ADDR {http_addr}"))?;
        tracing::info!(addr = %http_addr, tier = %client_cert_tier, "HTTP API listening (TLS, client-cert tier active)");
        axum_server::bind(addr)
            .acceptor(acceptor)
            .serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .await
            .context("HTTPS server")
    });

    // ── Job dispatch loop ─────────────────────────────────────────────
    // Validated in Config::from_env — resource-aware is rejected there.
    let dispatch_policy = policy_from_env_value(cfg.scheduler_policy.as_deref())
        .expect("HELION_SCHEDULER already validated by Config::from_env");
    let dispatch_scheduler = Arc::new(Scheduler::new(registry.clone(), dispatch_policy));
    let node_dispatcher = Arc::new(GrpcNodeDispatcher::new(
        tokio::runtime::Handle::current(),
        node_dial.clone(),
    ));
    let dispatch_loop = Arc::new(
        DispatchLoop::new(
            jobs.clone(),
            dispatch_scheduler,
            node_dispatcher,
            Duration::from_secs(2),
        )
        .with_workflows(workflows.clone())
        .with_backends(backend_registry.clone())
        .with_artifact_store(stage_store.clone())
        .with_event_bus(event_bus.clone())
        .with_services(services.clone()),
    );
    tracing::info!("dispatch loop initialized");

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // The loop fills missing daily roots at start, then runs 60 seconds after
    // each UTC midnight, retrying a failed pass. It stops when this sender is
    // sent or dropped, so the sender is held until shutdown.
    let (daily_root_stop_tx, daily_root_stop_rx) = tokio::sync::oneshot::channel::<()>();
    let daily_root_task = {
        let daily_root_audit = audit.clone();
        tokio::spawn(async move {
            helion_audit::daily_root::run_daily_root_loop(&daily_root_audit, daily_root_stop_rx)
                .await
        })
    };
    let dispatch_task = {
        let dispatch_loop = dispatch_loop.clone();
        let shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move { dispatch_loop.run(shutdown_rx).await })
    };
    // Backend job poll task (#61); the registry is empty, so it finds nothing.
    let backend_poll_task = {
        let dispatch_loop = dispatch_loop.clone();
        let shutdown_rx = shutdown_rx.clone();
        tokio::spawn(async move { dispatch_loop.run_backend_poll(shutdown_rx).await })
    };

    // ── Background: webhook delivery dispatcher (issue #9, #129) ────────
    let webhook_dispatcher = Arc::new(helion_webhooks::Dispatcher::with_pqc_required(
        webhook_store,
        pqc_required,
    ));
    let webhook_task = tokio::spawn(webhook_dispatcher.run(event_bus.clone()));

    // ── Background: node-prune loop ─────────────────────────────────────
    let prune_task = {
        let registry = registry.clone();
        let mut shutdown_rx = shutdown_rx.clone();
        let interval = cfg.heartbeat_interval;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return;
                        }
                    }
                    _ = ticker.tick() => {
                        let evicted = registry.prune_stale_nodes();
                        if !evicted.is_empty() {
                            tracing::info!(count = evicted.len(), "pruned stale nodes");
                        }
                    }
                }
            }
        })
    };

    // ── Background: coordinator certificate renewal ─────────────────────
    // Replaces the coordinator's certificate at half of its remaining life, for
    // the gRPC and REST listeners and the node dialler. Open connections are not
    // dropped; a failed renewal keeps the old certificate and retries.
    let renewal_task = tokio::spawn(coordinator_renewal_loop(
        bundle.ca.clone(),
        cfg.coordinator_identity.clone(),
        pqc_required,
        node_dial.clone(),
        grpc_cfg_tx,
        rest_tls_for_renewal,
        bundle.cert_pem.clone(),
    ));

    // ── Wait for shutdown signal ─────────────────────────────────────────
    wait_for_shutdown_signal().await;
    tracing::info!("shutdown signal received");
    let _ = shutdown_tx.send(true);
    let _ = daily_root_stop_tx.send(());

    if let Err(err) = audit.log_coordinator_stop("graceful shutdown", None) {
        tracing::warn!(error = %err, "failed to log coordinator stop");
    }

    grpc_task.abort();
    http_task.abort();
    dispatch_task.abort();
    backend_poll_task.abort();
    prune_task.abort();
    webhook_task.abort();
    daily_root_task.abort();
    renewal_task.abort();
    drop(expiry_sweeper);
    if let Some(handle) = reconciler_handle {
        handle.stop().await;
    }
    if let Some(handle) = retention_handle {
        handle.stop().await;
    }
    if let Some(mut sink) = analytics_sink {
        sink.stop().await;
    }
    if let Some(pool) = analytics_pool {
        pool.close().await;
    }

    tracing::info!("helion-coordinator stopped");
    Ok(())
}

/// Waits for either SIGINT (Ctrl-C) or, on Unix, SIGTERM — mirrors Go's
/// `signal.NotifyContext(ctx, syscall.SIGINT, syscall.SIGTERM)`. Windows has
/// no SIGTERM equivalent tokio can listen for, so this only waits on
/// Ctrl-C there.
async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Static-scan regression guard for the keyring gate around federation
/// enrollment. It checks exactly the forms named below in this file's own
/// source; it is not a proof that no other form mounts the routes. A live
/// boot without `HELION_SECRETSTORE_KEK` is a separate, later check.
#[cfg(test)]
mod federation_gate_tests {
    #[test]
    fn federation_enrollment_is_mounted_only_behind_the_keyring() {
        let src = include_str!("main.rs");
        let count = |needle: &str| src.matches(needle).count();

        let gate = concat!("let federation", "_store = match &secret_ring {");
        assert_eq!(count(gate), 1, "store gate");
        assert_eq!(
            count(concat!("let federation", "_store")),
            1,
            "single binding"
        );
        let gate_at = src.find(gate).unwrap();

        let open = concat!("FederationClusterStore", "::open(");
        assert_eq!(count(open), 1, "single open site");
        assert!(
            src.find(open).unwrap() > gate_at,
            "open must follow the gate"
        );

        let mount_if = concat!("if let Some(store) = ", "federation_store {");
        assert_eq!(count(mount_if), 1, "mount guard");
        let mount = concat!(
            "federation_enrollment_router",
            "(FederationEnrollmentApiState {"
        );
        assert_eq!(count(mount), 1, "single mount site");
        assert!(
            src.find(mount).unwrap() > src.find(mount_if).unwrap(),
            "mount must follow the guard"
        );
    }
}
