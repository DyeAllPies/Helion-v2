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
mod gpu;
mod labels;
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
    #[arg(long, env = "HELION_COORDINATOR_IDENTITY", default_value = "helion-coordinator")]
    coordinator_identity: String,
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
                tracing::info!(path = ca_path, attempt, "waiting for coordinator CA cert file");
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

/// Builds an mTLS-configured coordinator channel trusting `ca_cert`, and
/// presenting `identity` when given. `expected_coordinator_identity` must
/// match the SAN the target coordinator was issued (#162:
/// `helion_auth::Bundle::new_coordinator_bundle`'s `identity` param,
/// `helion-coordinator`'s `HELION_COORDINATOR_IDENTITY`) — this node's own
/// `--coordinator-identity`/`HELION_COORDINATOR_IDENTITY` is how it's told
/// which one to trust, rather than both sides sharing one hardcoded
/// literal.
///
/// `identity: None` is the bootstrap case: the coordinator's gRPC listener
/// requires `client_auth_optional` (see #140) precisely because a joining
/// node has no cert the coordinator's CA recognizes yet, so the initial
/// `Register` call presents no client cert at all rather than an
/// unverifiable self-signed one. Once `Register` returns a
/// coordinator-issued cert, the channel is rebuilt with `identity: Some(..)`
/// for `Heartbeat` and callbacks, which then authenticates normally.
fn mtls_channel(
    endpoint: &str,
    ca_pem: &str,
    identity: Option<(&str, &str)>,
    expected_coordinator_identity: &str,
    pqc_required: bool,
) -> Result<Channel> {
    // TLS 1.3 only (#204): tonic's `ClientTlsConfig` cannot restrict protocol
    // versions, so the rustls config is built by hand and a custom connector
    // performs the handshake. `tls13_client_config` installs the process-default
    // hybrid CryptoProvider before the builder reads it.
    let mut cfg = helion_pqcrypto::ca::tls13_client_config(ca_pem, identity)?;
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    helion_pqcrypto::strict::enforce_client_config("node coordinator client", pqc_required, &cfg)?;
    let cfg = std::sync::Arc::new(cfg);
    let server_name = rustls::pki_types::ServerName::try_from(expected_coordinator_identity.to_string())
        .context("invalid coordinator identity as TLS server name")?;

    let connector = tower::service_fn(move |uri: tonic::transport::Uri| {
        let cfg = cfg.clone();
        let server_name = server_name.clone();
        async move {
            let host = uri.host().unwrap_or_default().trim_matches(|c| c == '[' || c == ']').to_string();
            let port = uri.port_u16().unwrap_or(443);
            let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
            tcp.set_nodelay(true)?;
            let tls = tokio_rustls::TlsConnector::from(cfg).connect(server_name, tcp).await?;
            if tls.get_ref().1.alpn_protocol() != Some(b"h2".as_slice()) {
                return Err(std::io::Error::other("coordinator did not negotiate ALPN h2"));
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
struct ReconnectCtx {
    endpoint: String,
    ca_cert_pem: String,
    coordinator_identity: String,
    pqc_required: bool,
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
async fn register_and_start_heartbeat(
    mut client: CoordinatorServiceClient<Channel>,
    node_id: String,
    advertise_address: String,
    running_jobs: std::sync::Arc<std::sync::atomic::AtomicI32>,
    total_gpus: u32,
    gpu_allocator: std::sync::Arc<crate::gpu::GpuAllocator>,
    reconnect: Option<ReconnectCtx>,
) -> Result<(CoordinatorServiceClient<Channel>, Option<(String, String)>)> {
    let capacity = capacity::detect();
    let register_resp = client
        .register(RegisterRequest {
            node_id: node_id.clone(),
            address: advertise_address.clone(),
            certificate: Vec::new(),
            labels: labels::gather_node_labels().into_iter().collect(),
        })
        .await
        .context(
            "register with coordinator (if this is a TLS handshake failure, check that \
             --coordinator-identity/HELION_COORDINATOR_IDENTITY matches the coordinator's own \
             HELION_COORDINATOR_IDENTITY — see #172)",
        )?
        .into_inner();

    tracing::info!(
        heartbeat_interval_seconds = register_resp.heartbeat_interval_seconds,
        "registered with coordinator"
    );

    let mut client = client;
    let mut issued: Option<(String, String)> = None;
    if let Some(ctx) = reconnect {
        if !register_resp.signed_certificate.is_empty() {
            let (cert_pem, key_pem) = split_signed_certificate(&register_resp.signed_certificate)?;
            let channel = mtls_channel(
                &ctx.endpoint,
                &ctx.ca_cert_pem,
                Some((&cert_pem, &key_pem)),
                &ctx.coordinator_identity,
                ctx.pqc_required,
            )?;
            client = CoordinatorServiceClient::new(channel);
            issued = Some((cert_pem, key_pem));
            tracing::info!("reconnected to coordinator with issued certificate");
        } else {
            tracing::warn!("coordinator issued no signed_certificate — staying on bootstrap channel");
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
                            sent_at: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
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
                        let command = NodeCommand::try_from(ack.command).unwrap_or(NodeCommand::None);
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

    Ok((returned_client, issued))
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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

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
    if args.coordinator_addr.is_some() {
        if args.ca_cert.is_some() {
            let posture = helion_pqcrypto::strict::enforce_process_default("node coordinator client", pqc_required)?;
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
    let advertise_address = args.advertise_address.clone().unwrap_or_else(|| args.listen.clone());
    let node_id = args.node_id.clone();
    let listener_coordinator_identity = args.coordinator_identity.clone();
    let mut node_ca_pem: Option<String> = None;
    let mut node_identity: Option<(String, String)> = None;
    let mut server = server::Server::new(args.runtime_socket, node_id.clone())
        .with_total_gpus(args.total_gpus)
        .with_advertise_address(advertise_address.clone());
    if let Some(coordinator_addr) = &args.coordinator_addr {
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
                let channel = mtls_channel(
                    &endpoint,
                    ca_cert_pem.as_str(),
                    None,
                    &args.coordinator_identity,
                    pqc_required,
                )?;
                (
                    channel,
                    Some(ReconnectCtx {
                        endpoint: endpoint.clone(),
                        ca_cert_pem,
                        coordinator_identity: args.coordinator_identity.clone(),
                        pqc_required,
                    }),
                )
            }
            None => (Channel::from_shared(endpoint)?.connect_lazy(), None),
        };
        let client = CoordinatorServiceClient::new(channel);
        let (client, issued) = register_and_start_heartbeat(
            client,
            node_id,
            advertise_address,
            server.running_jobs_handle(),
            args.total_gpus,
            server.gpu_allocator_handle(),
            reconnect,
        )
        .await?;
        node_identity = issued;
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
        let mut cfg = helion_pqcrypto::node_tls::node_listener_config(
            &ca_pem,
            &cert_pem,
            &key_pem,
            &listener_coordinator_identity,
        )?;
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        let posture = helion_pqcrypto::strict::enforce_server_config("node listener", pqc_required, &cfg)?;
        tracing::info!(
            listener = "node-grpc",
            first_kx_group = %posture.first_group,
            hybrid = posture.offers_hybrid,
            pqc_required,
            "TLS key-exchange posture"
        );
        // The config is built once and the node's certificate lives 24h, so
        // until renewal lands a node running past that lifetime is refused by
        // the coordinator's verification. The sender stays alive for the server's life.
        let (_cfg_tx, cfg_rx) = tokio::sync::watch::channel(std::sync::Arc::new(cfg));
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
    tracing::warn!("node listener is plaintext and unauthenticated (HELION_ALLOW_PLAINTEXT_DISPATCH is set)");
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
        assert_eq!(args.coordinator_identity, helion_auth::DEFAULT_COORDINATOR_IDENTITY);
    }
}
