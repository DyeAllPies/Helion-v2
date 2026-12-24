// helion-node — Rust node agent. Implements the gRPC NodeService the
// coordinator dials (proto/node.proto), forwarding accepted jobs to the
// helion-runtime Rust process over its Unix-domain-socket IPC protocol
// (proto/runtime.proto). Replaces internal/nodeserver's server.go:
// batch-job dispatch/cancel/metrics, ReportResult/StreamLogs callbacks
// (#85), artifact staging (#84), GPU device allocation (#101, gpu.rs),
// and long-running service jobs (#102, server.rs + service_probe.rs).
//
// Usage:
//   helion-node --listen 0.0.0.0:9100 --runtime-socket /run/helion/runtime.sock --node-id node-1 --total-gpus 4

mod capacity;
#[cfg(test)]
mod dispatch_tls_tests;
mod gpu;
mod identity_store;
mod labels;
#[cfg(test)]
mod renewal_tests;
mod runtime_client;
mod runtime_proto;
mod server;
mod service_probe;
mod staging;
mod tls_listener;

use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use helion_auth::Bundle;
use helion_proto::coordinator_service_client::CoordinatorServiceClient;
use helion_proto::node_service_server::NodeServiceServer;
use helion_proto::{HeartbeatMessage, NodeCommand, RegisterRequest};
use staging::Stager;
use tonic::transport::Channel;

#[derive(Parser)]
#[command(name = "helion-node", about = "Helion Rust node agent")]
struct Args {
    /// Address the gRPC NodeService server listens on.
    #[arg(long, default_value = "0.0.0.0:9100")]
    listen: String,

    /// Unix domain socket path of the helion-runtime process this node forwards jobs to.
    #[arg(long, default_value = "/run/helion/runtime.sock")]
    runtime_socket: String,

    /// This node's identifier, reported in NodeMetrics.
    #[arg(long)]
    node_id: String,

    /// Coordinator address for the ReportResult/StreamLogs callbacks. When
    /// omitted, those callbacks are skipped (mirrors `nodeserver.New` being
    /// passed a nil `*grpcclient.Client`).
    #[arg(long)]
    coordinator_addr: Option<String>,

    /// Disables artifact staging for this node — jobs that declare
    /// inputs/outputs will be rejected (mirrors `nodeserver.New` being
    /// passed a nil `*staging.Stager`). The artifact store backend
    /// itself is still configured via `HELION_ARTIFACTS_*` env vars
    /// (see `helion_artifacts::Config`).
    #[arg(long)]
    no_staging: bool,

    /// Root directory for per-job staging working directories. Empty
    /// falls back to the OS temp dir's "helion-jobs" subdirectory.
    #[arg(long, default_value = "")]
    stage_work_root: String,

    /// Keep per-job working directories after a run instead of removing
    /// them — useful for debugging a failed job's staged inputs/outputs.
    #[arg(long)]
    keep_workdir: bool,

    /// Total whole GPUs available on this node. 0 (default) means
    /// CPU-only — jobs requesting GPUs are rejected. Must match the
    /// capacity the coordinator's scheduler believes this node has
    /// (see internal/cluster/scheduler.go's filterByGPU contract).
    #[arg(long, default_value_t = 0)]
    total_gpus: u32,

    /// This node's externally-reachable "host:port", forwarded on every
    /// ServiceEvent so the coordinator's /api/services/{id} lookup can
    /// build the upstream URL for a service job. Defaults to --listen
    /// (mirrors cmd/helion-node calling SetAdvertiseAddress with its
    /// resolved bind address after startup).
    #[arg(long)]
    advertise_address: Option<String>,

    /// Path to the coordinator's exported CA cert PEM (mirrors Go's
    /// `HELION_CA_CERT`, populated on the coordinator side by
    /// `HELION_CA_FILE`). When set, the node dials the coordinator over
    /// mTLS, trusting this CA and presenting a self-signed client
    /// identity. Required whenever --coordinator-addr is set, since the
    /// coordinator's gRPC server only accepts mTLS connections. Waits up
    /// to 60s for the file to appear (the coordinator may still be
    /// starting up).
    #[arg(long, env = "HELION_CA_CERT")]
    ca_cert: Option<String>,

    /// The coordinator identity (cert CN/SAN) this node expects when
    /// dialing over mTLS — must match whatever `HELION_COORDINATOR_IDENTITY`
    /// the target coordinator was started with (#162). Defaults to the
    /// literal `helion_auth::DEFAULT_COORDINATOR_IDENTITY` names (clap's
    /// `default_value` needs a string literal, not a const path — kept in
    /// sync by hand; see that constant's doc comment), the single-
    /// coordinator default both sides use when neither is configured
    /// otherwise. Only needs setting when more than one coordinator
    /// identity exists (e.g. this node dials a non-default coordinator in
    /// an active/standby or sharded-control-plane deployment).
    #[arg(
        long,
        env = "HELION_COORDINATOR_IDENTITY",
        default_value = "helion-coordinator"
    )]
    coordinator_identity: String,

    /// File where this node keeps the key and certificate the coordinator
    /// issued, so a restart can present them (#218). Written 0600. The join
    /// token is deliberately not an argument: it is read from
    /// `HELION_NODE_JOIN_TOKEN` so it never shows in `ps` output.
    #[arg(long, env = "HELION_NODE_IDENTITY_FILE")]
    identity_file: Option<String>,
}

/// Mirrors `cmd/helion-node/main.go`'s CA-file wait loop: the coordinator
/// may not have written its CA export yet on a fresh cluster bring-up, so
/// retry for up to 60s (30 attempts, 2s apart) before giving up.
async fn wait_for_node_bundle(ca_path: &str) -> Result<Bundle> {
    let mut last_err = None;
    for attempt in 0..30 {
        match helion_auth::new_node_bundle_from_ca_file(ca_path) {
            Ok(bundle) => return Ok(bundle),
            Err(err) => {
                tracing::info!(
                    path = ca_path,
                    attempt,
                    "waiting for coordinator CA cert file"
                );
                last_err = Some(err);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
    Err(anyhow::anyhow!(
        "timed out waiting for coordinator CA cert file at {ca_path}: {}",
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Builds the TLS 1.3 client config for the coordinator channel, trusting
/// `ca_pem` and presenting `identity` when given, and enforces
/// `HELION_PQC_REQUIRED` on it.
///
/// `identity: None` is the bootstrap case: the coordinator's gRPC listener
/// requires `client_auth_optional` (see #140) precisely because a joining
/// node has no cert the coordinator's CA recognizes yet, so the initial
/// `Register` call presents no client cert at all rather than an
/// unverifiable self-signed one. Once `Register` returns a
/// coordinator-issued cert, the channel is rebuilt with `identity: Some(..)`
/// for `Heartbeat` and callbacks, which then authenticates normally.
fn coordinator_client_config(
    ca_pem: &str,
    identity: Option<(&str, &str)>,
    pqc_required: bool,
    cosign: &helion_pqcrypto::cosign_tls::CosignPolicy,
) -> Result<std::sync::Arc<rustls::ClientConfig>> {
    // TLS 1.3 only (#204): tonic's `ClientTlsConfig` cannot restrict protocol
    // versions, so the rustls config is built by hand and a custom connector
    // performs the handshake. `tls13_client_config` installs the process-default
    // hybrid CryptoProvider before the builder reads it.
    let mut cfg = helion_pqcrypto::ca::tls13_client_config(ca_pem, identity, cosign)?;
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    helion_pqcrypto::strict::enforce_client_config("node coordinator client", pqc_required, &cfg)?;
    Ok(std::sync::Arc::new(cfg))
}

/// Builds a lazily connecting mTLS coordinator channel. Each new connection
/// reads the current client config out of `cfg`, so a replaced config (the
/// renewed certificate) applies to the next reconnect while open connections
/// stay as they are. A receiver whose sender was dropped keeps its last value.
///
/// `expected_coordinator_identity` must match the SAN the target coordinator
/// was issued (#162: `helion_auth::Bundle::new_coordinator_bundle`'s
/// `identity` param, `helion-coordinator`'s `HELION_COORDINATOR_IDENTITY`) —
/// this node's own `--coordinator-identity`/`HELION_COORDINATOR_IDENTITY` is
/// how it's told which one to trust, rather than both sides sharing one
/// hardcoded literal.
fn mtls_channel(
    endpoint: &str,
    cfg: tokio::sync::watch::Receiver<std::sync::Arc<rustls::ClientConfig>>,
    expected_coordinator_identity: &str,
) -> Result<Channel> {
    let server_name =
        rustls::pki_types::ServerName::try_from(expected_coordinator_identity.to_string())
            .context("invalid coordinator identity as TLS server name")?;

    let connector = tower::service_fn(move |uri: tonic::transport::Uri| {
        // Cloned out before the async block: no watch borrow lives across an await.
        let cfg: std::sync::Arc<rustls::ClientConfig> = std::sync::Arc::clone(&cfg.borrow());
        let server_name = server_name.clone();
        async move {
            let host = uri
                .host()
                .unwrap_or_default()
                .trim_matches(|c| c == '[' || c == ']')
                .to_string();
            let port = uri.port_u16().unwrap_or(443);
            let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
            tcp.set_nodelay(true)?;
            let tls = tokio_rustls::TlsConnector::from(cfg)
                .connect(server_name, tcp)
                .await?;
            if tls.get_ref().1.alpn_protocol() != Some(b"h2".as_slice()) {
                return Err(std::io::Error::other(
                    "coordinator did not negotiate ALPN h2",
                ));
            }
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
        }
    });

    // The connector does the TLS; tonic's own connector rejects an `https`
    // URI that has no tonic tls config, so the endpoint URI uses `http`.
    // `normalize_endpoint(.., true)` still yields `https://` and is rewritten here.
    let endpoint = match endpoint.strip_prefix("https://") {
        Some(rest) => format!("http://{rest}"),
        None => endpoint.to_string(),
    };
    Ok(Channel::from_shared(endpoint)?.connect_with_connector_lazy(connector))
}

/// The node listener's TLS config: TLS 1.3, ALPN h2, only the coordinator may
/// call it, key exchange checked against `HELION_PQC_REQUIRED`. Shared by
/// startup and renewal.
fn node_listener_server_config(
    ca_pem: &str,
    cert_pem: &str,
    key_pem: &str,
    coordinator_identity: &str,
    pqc_required: bool,
    cosign: &helion_pqcrypto::cosign_tls::CosignPolicy,
) -> Result<(
    std::sync::Arc<rustls::ServerConfig>,
    helion_pqcrypto::strict::KxPosture,
)> {
    let mut cfg = helion_pqcrypto::node_tls::node_listener_config(
        ca_pem,
        cert_pem,
        key_pem,
        coordinator_identity,
        cosign,
    )?;
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let posture =
        helion_pqcrypto::strict::enforce_server_config("node listener", pqc_required, &cfg)?;
    Ok((std::sync::Arc::new(cfg), posture))
}

/// Splits `RegisterResponse.signed_certificate` (cert PEM + key PEM,
/// concatenated — see `helion_scheduler::registry::RegisterOutcome`'s doc
/// comment) back into its two PEM blocks by block type.
fn split_signed_certificate(bytes: &[u8]) -> Result<(String, String)> {
    let text = std::str::from_utf8(bytes).context("signed_certificate is not valid UTF-8")?;
    const KEY_MARKER: &str = "-----BEGIN PRIVATE KEY-----";
    let split_at = text
        .find(KEY_MARKER)
        .context("signed_certificate missing private key PEM block")?;
    Ok((text[..split_at].to_string(), text[split_at..].to_string()))
}

/// `mtls_channel` always performs TLS in its own connector and rewrites an
/// `https://` URI to `http://` for tonic, so the scheme chosen here does not
/// decide whether the channel is encrypted. `tls` only selects the scheme of
/// a bare `host:port` address: `https://` when it will be used with
/// `mtls_channel`, `http://` for the plaintext channel.
fn normalize_endpoint(addr: &str, tls: bool) -> String {
    if addr.starts_with("http://") || addr.starts_with("https://") {
        addr.to_string()
    } else if tls {
        format!("https://{addr}")
    } else {
        format!("http://{addr}")
    }
}

/// Endpoint + trust root needed to rebuild the coordinator channel with a
/// real (coordinator-issued) client identity after `Register` succeeds.
#[derive(Clone)]
struct ReconnectCtx {
    endpoint: String,
    ca_cert_pem: String,
    coordinator_identity: String,
    pqc_required: bool,
    /// The co-signature policy of this process, shared by every rebuilt config.
    cosign: helion_pqcrypto::cosign_tls::CosignPolicy,
    /// Sent on a first `Register` over the bootstrap channel only (#218).
    join_token: Option<helion_pqcrypto::join_token::JoinToken>,
    /// Where the issued key and certificate are kept, when configured.
    identity: Option<std::sync::Arc<identity_store::IdentityStore>>,
}

/// A request carrying the join token as sensitive metadata when there is one.
/// Only ever used on the bootstrap channel, which is always TLS (`main` refuses
/// a token without `--ca-cert`).
fn with_join_token<T>(
    msg: T,
    token: &Option<helion_pqcrypto::join_token::JoinToken>,
) -> Result<tonic::Request<T>> {
    let mut req = tonic::Request::new(msg);
    if let Some(token) = token {
        let mut value = tonic::metadata::AsciiMetadataValue::try_from(token.expose_for_header())
            .context("join token is not a valid metadata value")?;
        value.set_sensitive(true);
        req.metadata_mut()
            .insert(helion_pqcrypto::join_token::METADATA_KEY, value);
    }
    Ok(req)
}

/// A token is only ever sent over TLS, which needs the CA file.
fn check_token_needs_tls(has_token: bool, has_ca_cert: bool) -> Result<()> {
    if has_token && !has_ca_cert {
        anyhow::bail!(
            "HELION_NODE_JOIN_TOKEN is set but --ca-cert/HELION_CA_CERT is not: the token is only ever sent over TLS"
        );
    }
    Ok(())
}

/// Saves the issued key and certificate; a failure is logged, never fatal.
fn save_identity(ctx: &ReconnectCtx, signed: &[u8]) {
    if let Some(store) = &ctx.identity {
        if let Err(err) = store.save(signed) {
            tracing::warn!(error = %err, "could not save the node identity file");
        }
    }
}

/// Reads and checks the saved identity file. Any failure is logged and counts as
/// absent; the file is never deleted here.
fn load_saved_identity(
    store: &identity_store::IdentityStore,
    node_id: &str,
    ctx: &ReconnectCtx,
) -> Option<(String, String)> {
    let checked = (|| -> Result<Option<(String, String)>> {
        let Some(bytes) = store.load()? else {
            return Ok(None);
        };
        let (cert_pem, key_pem) = split_signed_certificate(&bytes)?;
        helion_pqcrypto::node_identity::check_saved_identity(node_id, &cert_pem, &ctx.ca_cert_pem)?;
        check_issued_certificate(ctx, &cert_pem)?;
        Ok(Some((cert_pem, key_pem)))
    })();
    match checked {
        Ok(saved) => saved,
        Err(err) => {
            tracing::warn!("saved identity discarded: {err}");
            None
        }
    }
}

/// Registers over a channel that presents the saved certificate, with no token.
async fn register_with_saved(
    ctx: &ReconnectCtx,
    cert_pem: &str,
    key_pem: &str,
    req: RegisterRequest,
) -> Result<helion_proto::RegisterResponse> {
    let cfg = coordinator_client_config(
        &ctx.ca_cert_pem,
        Some((cert_pem, key_pem)),
        ctx.pqc_required,
        &ctx.cosign,
    )?;
    let (_tx, rx) = tokio::sync::watch::channel(cfg);
    let channel = mtls_channel(&ctx.endpoint, rx, &ctx.coordinator_identity)?;
    Ok(CoordinatorServiceClient::new(channel)
        .register(req)
        .await?
        .into_inner())
}

/// Checks the certificate the coordinator issued to this node against the
/// pinned CA's ML-DSA key before it is used, at first registration and on
/// renewal.
fn check_issued_certificate(ctx: &ReconnectCtx, cert_pem: &str) -> Result<()> {
    let anchor = helion_pqcrypto::cosign_tls::anchor_from_ca_pem(&ctx.ca_cert_pem)?;
    helion_pqcrypto::cosign_tls::judge_pem("node identity", anchor.as_ref(), cert_pem, &ctx.cosign)
        .context("issued certificate fails its ML-DSA co-signature check")?;
    Ok(())
}

/// Registers with the coordinator, then spawns a background heartbeat
/// loop against the bidi `Heartbeat` stream — mirrors `cmd/helion-node/
/// main.go`'s `RegisterWithLabels` + the `SendHeartbeats` goroutine. On a
/// stream error the loop reconnects after a 5s backoff, matching the Go
/// original; it never exits on its own (only dropping the returned
/// `JoinHandle` — which nothing here does — would stop it).
///
/// `reconnect`, when set, rebuilds the coordinator channel with the
/// cert/key `Register` just issued (see #140) so `Heartbeat` and later
/// callbacks authenticate as a real cluster member instead of reusing the
/// unauthenticated bootstrap channel. Returns the client subsequent
/// callers (e.g. `Server::with_coordinator_client`) should use.
#[allow(clippy::too_many_arguments)]
async fn register_and_start_heartbeat(
    mut client: CoordinatorServiceClient<Channel>,
    node_id: String,
    advertise_address: String,
    running_jobs: std::sync::Arc<std::sync::atomic::AtomicI32>,
    total_gpus: u32,
    gpu_allocator: std::sync::Arc<crate::gpu::GpuAllocator>,
    reconnect: Option<ReconnectCtx>,
    saved: Option<(String, String)>,
) -> Result<(
    CoordinatorServiceClient<Channel>,
    Option<(String, String)>,
    Option<tokio::sync::watch::Sender<std::sync::Arc<rustls::ClientConfig>>>,
)> {
    let capacity = capacity::detect();
    let make_request = || RegisterRequest {
        node_id: node_id.clone(),
        address: advertise_address.clone(),
        certificate: Vec::new(),
        labels: labels::gather_node_labels().into_iter().collect(),
    };

    // A saved identity registers on a channel that presents it, with no token.
    let mut resumed: Option<helion_proto::RegisterResponse> = None;
    if let (Some((cert_pem, key_pem)), Some(ctx)) = (&saved, &reconnect) {
        match register_with_saved(ctx, cert_pem, key_pem, make_request()).await {
            Ok(resp) => resumed = Some(resp),
            Err(err) => {
                tracing::warn!(error = %err, "registering with the saved identity failed — falling back to the bootstrap channel")
            }
        }
    }
    let register_resp = match resumed {
        Some(resp) => resp,
        None => {
            let request = match &reconnect {
                Some(ctx) => with_join_token(make_request(), &ctx.join_token)?,
                None => tonic::Request::new(make_request()),
            };
            client
                .register(request)
                .await
                .context(
                    "register with coordinator (if this is a TLS handshake failure, check that \
                     --coordinator-identity/HELION_COORDINATOR_IDENTITY matches the coordinator's own \
                     HELION_COORDINATOR_IDENTITY — see #172; a coordinator that already knows this \
                     node id refuses it without its certificate: ask an operator to forget the id \
                     (POST /admin/nodes/{id}/forget), then restart this node)",
                )?
                .into_inner()
        }
    };

    tracing::info!(
        heartbeat_interval_seconds = register_resp.heartbeat_interval_seconds,
        "registered with coordinator"
    );

    let mut client = client;
    let mut issued: Option<(String, String)> = None;
    let mut client_cfg_tx = None;
    if let Some(ctx) = reconnect {
        if !register_resp.signed_certificate.is_empty() {
            let (cert_pem, key_pem) = split_signed_certificate(&register_resp.signed_certificate)?;
            check_issued_certificate(&ctx, &cert_pem)?;
            save_identity(&ctx, &register_resp.signed_certificate);
            let cfg = coordinator_client_config(
                &ctx.ca_cert_pem,
                Some((&cert_pem, &key_pem)),
                ctx.pqc_required,
                &ctx.cosign,
            )?;
            let (tx, rx) = tokio::sync::watch::channel(cfg);
            let channel = mtls_channel(&ctx.endpoint, rx, &ctx.coordinator_identity)?;
            client_cfg_tx = Some(tx);
            client = CoordinatorServiceClient::new(channel);
            issued = Some((cert_pem, key_pem));
            tracing::info!("reconnected to coordinator with issued certificate");
        } else {
            tracing::warn!(
                "coordinator issued no signed_certificate — staying on bootstrap channel"
            );
        }
    }

    let heartbeat_interval =
        Duration::from_secs(register_resp.heartbeat_interval_seconds.max(1) as u64);

    let returned_client = client.clone();
    tokio::spawn(async move {
        let mut seq: u64 = 0;
        loop {
            let (outbound_tx, outbound_rx) = tokio::sync::mpsc::channel(1);
            let outbound_stream = tokio_stream::wrappers::ReceiverStream::new(outbound_rx);
            let call = client.heartbeat(outbound_stream).await;
            let mut inbound = match call {
                Ok(resp) => resp.into_inner(),
                Err(err) => {
                    tracing::warn!(error = %err, "heartbeat stream open failed — reconnecting");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };

            let sender_task = {
                let node_id = node_id.clone();
                let advertise_address = advertise_address.clone();
                let running_jobs = running_jobs.clone();
                let gpu_allocator = gpu_allocator.clone();
                tokio::spawn(async move {
                    loop {
                        seq += 1;
                        let msg = HeartbeatMessage {
                            node_id: node_id.clone(),
                            address: advertise_address.clone(),
                            running_jobs: running_jobs.load(Ordering::SeqCst),
                            seq,
                            sent_at: Some(prost_types::Timestamp::from(
                                std::time::SystemTime::now(),
                            )),
                            cpu_millicores: capacity.cpu_millicores,
                            total_memory_bytes: capacity.total_mem_bytes,
                            max_slots: capacity.max_slots,
                            total_gpus,
                            gpus_in_use: gpu_allocator.in_use() as u32,
                        };
                        if outbound_tx.send(msg).await.is_err() {
                            return;
                        }
                        tokio::time::sleep(heartbeat_interval).await;
                    }
                })
            };

            loop {
                match inbound.message().await {
                    Ok(Some(ack)) => {
                        let command =
                            NodeCommand::try_from(ack.command).unwrap_or(NodeCommand::None);
                        if command != NodeCommand::None {
                            tracing::info!(?command, "coordinator command");
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!(error = %err, "heartbeat stream error — reconnecting");
                        break;
                    }
                }
            }
            sender_task.abort();
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });

    Ok((returned_client, issued, client_cfg_tx))
}

/// Registers again with the same node id, address and labels as the first
/// call and returns the new certificate and key PEM. Through `client` (the
/// authenticated channel) while `cert_pem` is valid; through a fresh bootstrap
/// channel with no client identity once it has expired. A revoked node's
/// `Register` is refused by the coordinator, which is an error here.
async fn register_for_renewal(
    ctx: &ReconnectCtx,
    node_id: &str,
    advertise_address: &str,
    cert_pem: &str,
    client: &mut CoordinatorServiceClient<Channel>,
) -> Result<(String, String, Vec<u8>)> {
    let req = RegisterRequest {
        node_id: node_id.to_string(),
        address: advertise_address.to_string(),
        certificate: Vec::new(),
        labels: labels::gather_node_labels().into_iter().collect(),
    };
    let result = if helion_pqcrypto::renewal::is_expired(cert_pem)? {
        let cfg = coordinator_client_config(&ctx.ca_cert_pem, None, ctx.pqc_required, &ctx.cosign)?;
        let (_tx, rx) = tokio::sync::watch::channel(cfg);
        let channel = mtls_channel(&ctx.endpoint, rx, &ctx.coordinator_identity)?;
        let request = with_join_token(req, &ctx.join_token)?;
        CoordinatorServiceClient::new(channel)
            .register(request)
            .await
    } else {
        client.register(req).await
    };
    let resp = match result {
        Ok(resp) => resp.into_inner(),
        Err(status) => {
            let denied = status.code() == tonic::Code::PermissionDenied;
            let err = anyhow::Error::new(status).context("register for certificate renewal");
            return Err(if denied {
                err.context(
                    "the coordinator refused this node's id: if its certificate expired or was lost, \
                     ask an operator to forget it (POST /admin/nodes/{id}/forget); this node retries",
                )
            } else {
                err
            });
        }
    };
    if resp.signed_certificate.is_empty() {
        anyhow::bail!("coordinator issued no signed_certificate");
    }
    let (cert, key) = split_signed_certificate(&resp.signed_certificate)?;
    Ok((cert, key, resp.signed_certificate))
}

/// Renews this node's certificate for its whole life: at half of the current
/// certificate's remaining life it registers again, builds both the listener
/// config and the coordinator client config from the answer, and only then
/// replaces both, so a half-renewed node cannot exist. A failure is logged and
/// retried after `RENEWAL_RETRY` on the old configs. Never returns and never
/// stops the node.
async fn renew_node_certificate_loop(
    ctx: ReconnectCtx,
    node_id: String,
    advertise_address: String,
    mut cert_pem: String,
    mut client: CoordinatorServiceClient<Channel>,
    client_cfg_tx: tokio::sync::watch::Sender<std::sync::Arc<rustls::ClientConfig>>,
    listener_cfg_tx: tokio::sync::watch::Sender<std::sync::Arc<rustls::ServerConfig>>,
) {
    use helion_pqcrypto::renewal;
    let mut due: Option<std::time::SystemTime> = None;
    loop {
        let at = match due {
            Some(at) => at,
            None => match renewal::renew_at(&cert_pem) {
                Ok(at) => {
                    due = Some(at);
                    at
                }
                Err(err) => {
                    tracing::warn!(error = %err, "node certificate expiry unreadable — retrying");
                    tokio::time::sleep(renewal::RENEWAL_RETRY).await;
                    continue;
                }
            },
        };
        // Short steps on the wall clock: a tokio sleep does not advance while
        // the host is suspended, so a long sleep could overshoot the due time.
        let now = std::time::SystemTime::now();
        if now < at {
            let wait = at.duration_since(now).unwrap_or_default();
            tokio::time::sleep(wait.min(Duration::from_secs(300))).await;
            continue;
        }
        let renewed = async {
            let (new_cert, new_key, signed) =
                register_for_renewal(&ctx, &node_id, &advertise_address, &cert_pem, &mut client)
                    .await?;
            // Checked before any config is built or swapped: a renewal whose
            // certificate fails stays on the old configs and retries.
            check_issued_certificate(&ctx, &new_cert)?;
            save_identity(&ctx, &signed);
            let (listener_cfg, _) = node_listener_server_config(
                &ctx.ca_cert_pem,
                &new_cert,
                &new_key,
                &ctx.coordinator_identity,
                ctx.pqc_required,
                &ctx.cosign,
            )?;
            let client_cfg = coordinator_client_config(
                &ctx.ca_cert_pem,
                Some((&new_cert, &new_key)),
                ctx.pqc_required,
                &ctx.cosign,
            )?;
            Ok::<_, anyhow::Error>((new_cert, listener_cfg, client_cfg))
        }
        .await;
        match renewed {
            Ok((new_cert, listener_cfg, client_cfg)) => {
                listener_cfg_tx.send_replace(listener_cfg);
                client_cfg_tx.send_replace(client_cfg);
                let expires = renewal::not_after(&new_cert)
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs());
                tracing::info!(expires_unix = ?expires, "node certificate renewed");
                cert_pem = new_cert;
                due = None;
                if matches!(renewal::renew_at(&cert_pem), Ok(at) if at <= std::time::SystemTime::now())
                {
                    tracing::warn!("renewed node certificate is already due on this node's clock — waiting before the next renewal");
                    tokio::time::sleep(renewal::RENEWAL_RETRY).await;
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "node certificate renewal failed — keeping the current one");
                tokio::time::sleep(renewal::RENEWAL_RETRY).await;
            }
        }
    }
}

/// Periodically reaps orphaned per-job staging directories — a crashed
/// node (or one that `keep_workdir`'d a lot of failed jobs) otherwise
/// accumulates them forever, since `Stager::prepare`/`finalize` only
/// clean up the workdirs of runs that actually complete their own
/// lifecycle. Mirrors `cmd/helion-node/main.go`'s startup-only sweep, but
/// runs on `staging::SWEEP_INTERVAL` for the lifetime of the process
/// rather than once at boot.
fn spawn_stale_workdir_sweep(stager: std::sync::Arc<Stager>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(staging::SWEEP_INTERVAL).await;
            match tokio::task::spawn_blocking({
                let stager = stager.clone();
                move || stager.sweep_stale_workdirs(staging::DEFAULT_SWEEP_AGE)
            })
            .await
            {
                Ok(Ok(removed)) if removed > 0 => {
                    tracing::info!(removed, "swept stale staging workdirs");
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => tracing::warn!(error = %err, "stale workdir sweep failed"),
                Err(err) => tracing::warn!(error = %err, "stale workdir sweep task panicked"),
            }
        }
    });
}

/// Marks the node process non-dumpable (#225) so a job running as the same
/// user cannot read `/proc/<node pid>/environ` or `/mem`, or ptrace the node
/// (the proc files become root-owned). Linux only. `HELION_RUNTIME_SANDBOX`
/// set to off/0/disabled (case-insensitive) skips it, with a warning.
fn make_non_dumpable() {
    let off = std::env::var("HELION_RUNTIME_SANDBOX").is_ok_and(|v| {
        let v = v.trim();
        v.eq_ignore_ascii_case("off") || v == "0" || v.eq_ignore_ascii_case("disabled")
    });
    if off {
        tracing::warn!("HELION_RUNTIME_SANDBOX is off: the node stays readable to jobs (/proc/<pid>/environ, ptrace)");
        return;
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) takes only integer
        // arguments, touches no memory we own, and only changes a process flag.
        let rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        if rc != 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "prctl(PR_SET_DUMPABLE, 0) failed: the node stays readable to jobs"
            );
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    make_non_dumpable();

    let args = Args::parse();
    // Logged at info so a node/coordinator identity mismatch (#162/#172)
    // shows up as an obvious comparison point in both processes' logs
    // instead of only surfacing as an opaque TLS handshake failure below.
    tracing::info!(identity = %args.coordinator_identity, "expected coordinator mTLS identity");
    let pqc_params = helion_pqcrypto::paramset::PqcParams::from_env()?;
    pqc_params.require_tls_supported()?;
    pqc_params.install_default()?;
    tracing::info!(
        kem = pqc_params.kem.level(),
        dsa = pqc_params.dsa.level(),
        "PQC parameter set"
    );
    // HELION_PQC_REQUIRED (#199): the coordinator channel must offer the hybrid group.
    let pqc_required = helion_pqcrypto::strict::pqc_required_from_env()?;
    // One co-signature policy for the process (#221): every config builder and
    // the issued-certificate checks share it, and so its once-per-serial memory.
    let cosign = helion_pqcrypto::cosign_tls::CosignPolicy::deduplicating(pqc_required, |event| {
        tracing::warn!("{event}")
    });
    if args.coordinator_addr.is_some() {
        if args.ca_cert.is_some() {
            if pqc_required {
                tracing::info!("ML-DSA co-signature checked in every TLS handshake and at Register (HELION_PQC_REQUIRED=1)");
            } else {
                tracing::warn!("HELION_PQC_REQUIRED off: certificates without an ML-DSA co-signature are still accepted (logged once per serial); a forger of the ECDSA signature can omit it");
            }
            let posture = helion_pqcrypto::strict::enforce_process_default(
                "node coordinator client",
                pqc_required,
            )?;
            tracing::info!(
                listener = "node-client",
                first_kx_group = %posture.first_group,
                hybrid = posture.offers_hybrid,
                pqc_required,
                "TLS key-exchange posture"
            );
        } else if pqc_required {
            anyhow::bail!(
                "HELION_PQC_REQUIRED=1 but no --ca-cert/HELION_CA_CERT: the coordinator channel would be plaintext, with no key exchange to enforce"
            );
        }
    }
    let addr = args.listen.parse()?;
    let advertise_address = args
        .advertise_address
        .clone()
        .unwrap_or_else(|| args.listen.clone());
    let node_id = args.node_id.clone();
    let listener_coordinator_identity = args.coordinator_identity.clone();
    let mut node_ca_pem: Option<String> = None;
    let mut node_identity: Option<(String, String)> = None;
    let mut node_renewal: Option<(
        ReconnectCtx,
        CoordinatorServiceClient<Channel>,
        tokio::sync::watch::Sender<std::sync::Arc<rustls::ClientConfig>>,
    )> = None;
    let mut server = server::Server::new(args.runtime_socket, node_id.clone())
        .with_total_gpus(args.total_gpus)
        .with_advertise_address(advertise_address.clone());
    if let Some(coordinator_addr) = &args.coordinator_addr {
        let join_token = helion_pqcrypto::join_token::from_env()?;
        check_token_needs_tls(join_token.is_some(), args.ca_cert.is_some())?;
        tracing::info!(has_join_token = join_token.is_some(), "join token");
        let identity = args
            .identity_file
            .as_ref()
            .map(|p| std::sync::Arc::new(identity_store::IdentityStore::new(p)));
        if identity.is_none() {
            tracing::warn!(
                "no HELION_NODE_IDENTITY_FILE: the issued key and certificate stay in memory; after a restart this node can only re-enrol once an operator has forgotten its id"
            );
        }
        let endpoint = normalize_endpoint(coordinator_addr, args.ca_cert.is_some());
        let (channel, reconnect) = match &args.ca_cert {
            Some(ca_path) => {
                let bundle = wait_for_node_bundle(ca_path).await?;
                let ca_cert_pem = bundle.ca.cert_pem().to_string();
                node_ca_pem = Some(ca_cert_pem.clone());
                // Bootstrap channel: no client identity (see #140 — the
                // coordinator can't verify this node's throwaway self-signed
                // cert against its own CA, so it presents none at all and
                // relies on client_auth_optional + app-level pinning).
                // The sender is dropped at once: the bootstrap config never changes.
                let (_bootstrap_tx, bootstrap_rx) = tokio::sync::watch::channel(
                    coordinator_client_config(ca_cert_pem.as_str(), None, pqc_required, &cosign)?,
                );
                let channel = mtls_channel(&endpoint, bootstrap_rx, &args.coordinator_identity)?;
                (
                    channel,
                    Some(ReconnectCtx {
                        endpoint: endpoint.clone(),
                        ca_cert_pem,
                        coordinator_identity: args.coordinator_identity.clone(),
                        pqc_required,
                        cosign: cosign.clone(),
                        join_token,
                        identity: identity.clone(),
                    }),
                )
            }
            None => (Channel::from_shared(endpoint)?.connect_lazy(), None),
        };
        let client = CoordinatorServiceClient::new(channel);
        let renewal_ctx = reconnect.clone();
        let saved = match (&identity, &reconnect) {
            (Some(store), Some(ctx)) => load_saved_identity(store, &node_id, ctx),
            _ => None,
        };
        let (client, issued, issued_client_cfg_tx) = register_and_start_heartbeat(
            client,
            node_id.clone(),
            advertise_address.clone(),
            server.running_jobs_handle(),
            args.total_gpus,
            server.gpu_allocator_handle(),
            reconnect,
            saved,
        )
        .await?;
        node_identity = issued;
        node_renewal = match (renewal_ctx, issued_client_cfg_tx) {
            (Some(ctx), Some(tx)) => Some((ctx, client.clone(), tx)),
            _ => None,
        };
        server = server.with_coordinator_client(client);
    }
    if !args.no_staging {
        let store = helion_artifacts::open(&helion_artifacts::Config::from_env()).await?;
        let stager = std::sync::Arc::new(Stager::new(
            std::sync::Arc::from(store),
            args.stage_work_root,
            args.keep_workdir,
        ));
        if !args.keep_workdir {
            spawn_stale_workdir_sweep(stager.clone());
        }
        server = server.with_stager(stager);
    }

    let allow_plaintext = helion_pqcrypto::node_tls::allow_plaintext_dispatch_from_env()?;
    let identity_pair = match (node_ca_pem, node_identity) {
        (Some(ca), Some((cert, key))) => Some((ca, cert, key)),
        _ => None,
    };
    if let Some((ca_pem, cert_pem, key_pem)) = identity_pair {
        // The CA is pinned from the file read at startup (#193): a coordinator
        // restarted with a fresh CA is refused by this listener until the node
        // restarts and reads the new CA file; no hot reload yet.
        let (cfg, posture) = node_listener_server_config(
            &ca_pem,
            &cert_pem,
            &key_pem,
            &listener_coordinator_identity,
            pqc_required,
            &cosign,
        )?;
        tracing::info!(
            listener = "node-grpc",
            first_kx_group = %posture.first_group,
            hybrid = posture.offers_hybrid,
            pqc_required,
            "TLS key-exchange posture"
        );
        // The listener reads this channel for each accepted connection. The
        // renewal task owns the sender and replaces the config at half of the
        // certificate's remaining life; open connections are not dropped.
        let (listener_cfg_tx, cfg_rx) = tokio::sync::watch::channel(cfg);
        match node_renewal {
            Some((ctx, client, client_cfg_tx)) => {
                tokio::spawn(renew_node_certificate_loop(
                    ctx,
                    node_id,
                    advertise_address,
                    cert_pem,
                    client,
                    client_cfg_tx,
                    listener_cfg_tx,
                ));
            }
            None => {
                // The listener keeps the last config after its sender is dropped.
                tracing::warn!("no renewal context: this node's certificate will not be renewed");
                drop(listener_cfg_tx);
            }
        }
        let listener = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!(%addr, "helion-node listening (TLS 1.3, coordinator-only)");
        tonic::transport::Server::builder()
            .add_service(NodeServiceServer::new(server))
            .serve_with_incoming(tls_listener::tls_incoming(listener, cfg_rx))
            .await?;
        return Ok(());
    }

    if pqc_required {
        anyhow::bail!("HELION_PQC_REQUIRED=1: the node listener would be plaintext");
    }
    if !allow_plaintext {
        anyhow::bail!(
            "the node listener would be plaintext and accept dispatch from any caller: no coordinator \
             address, no --ca-cert/HELION_CA_CERT, or no certificate issued by the coordinator. \
             Set HELION_ALLOW_PLAINTEXT_DISPATCH=1 only for development"
        );
    }
    tracing::warn!(
        "node listener is plaintext and unauthenticated (HELION_ALLOW_PLAINTEXT_DISPATCH is set)"
    );
    tracing::info!(%addr, "helion-node listening");
    tonic::transport::Server::builder()
        .add_service(NodeServiceServer::new(server))
        .serve(addr)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_identity_default_matches_helion_auth_constant() {
        // Args::coordinator_identity's default_value is a string literal
        // (clap needs a literal there, not a const path) — this guards
        // against it silently drifting from helion_auth's constant, which
        // helion-coordinator's own default (`HELION_COORDINATOR_IDENTITY`
        // unset) actually issues certs for.
        let args = Args::parse_from(["helion-node", "--node-id", "n1"]);
        assert_eq!(
            args.coordinator_identity,
            helion_auth::DEFAULT_COORDINATOR_IDENTITY
        );
    }

    #[test]
    fn token_without_ca_certificate_is_refused() {
        assert!(check_token_needs_tls(true, false).is_err());
        assert!(check_token_needs_tls(true, true).is_ok());
        assert!(check_token_needs_tls(false, false).is_ok());
    }

    /// The child half of the next test: it does nothing in an ordinary run, so
    /// the shared test process never changes its own dumpable flag.
    #[test]
    #[cfg(target_os = "linux")]
    fn dumpable_child() {
        if std::env::var_os("HELION_TEST_DUMPABLE_CHILD").is_none() {
            return;
        }
        make_non_dumpable();
        // SAFETY: prctl(PR_GET_DUMPABLE) takes only integer arguments.
        let n = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) };
        println!("dumpable={n}");
    }

    /// A child process per case: the switch is read from the environment, and
    /// the test process's own environment must not change.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_node_is_non_dumpable_unless_the_sandbox_is_off() {
        for (sandbox, want) in [(None, "dumpable=0"), (Some("off"), "dumpable=1")] {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "--exact",
                "tests::dumpable_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("HELION_TEST_DUMPABLE_CHILD", "1")
            .env_remove("HELION_RUNTIME_SANDBOX");
            if let Some(v) = sandbox {
                cmd.env("HELION_RUNTIME_SANDBOX", v);
            }
            let out = cmd.output().expect("run the test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "stdout: {stdout}, stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(stdout.contains(want), "want {want}, stdout: {stdout}");
        }
    }
}
