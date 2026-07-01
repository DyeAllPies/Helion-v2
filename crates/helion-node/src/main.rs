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

use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use helion_auth::Bundle;
use helion_proto::coordinator_service_client::CoordinatorServiceClient;
use helion_proto::node_service_server::NodeServiceServer;
use helion_proto::{HeartbeatMessage, NodeCommand, RegisterRequest};
use staging::Stager;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};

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

/// Builds the mTLS-configured coordinator channel: trusts the coordinator's
/// CA (read via `bundle.ca`) and presents `bundle`'s self-signed client
/// identity. `domain_name` must match a SAN on the coordinator's cert —
/// `helion_auth::Bundle::new_coordinator_bundle` always issues it for
/// "helion-coordinator" (see `helion-pqcrypto::CA::issue_node_cert`).
fn mtls_channel(endpoint: String, bundle: &Bundle) -> Result<Channel> {
    // Cargo unifies rustls's `ring`/`aws-lc-rs` features across this
    // binary's dependency graph (aws-sdk-s3 pulls aws-lc-rs), so rustls
    // refuses to auto-select a process-level CryptoProvider and panics on
    // the first ClientConfig build — same root cause as helion-pqcrypto's
    // `ensure_crypto_provider` (see its doc comment), but tonic's
    // `Endpoint::tls_config` builds its rustls ClientConfig eagerly rather
    // than lazily, so this must run before that call, not just before
    // `connect_lazy()`.
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    let identity = Identity::from_pem(bundle.cert_pem.as_bytes(), bundle.key_pem.as_bytes());
    let ca_cert = Certificate::from_pem(bundle.ca.cert_pem().as_bytes());
    let tls = ClientTlsConfig::new().domain_name("helion-coordinator").ca_certificate(ca_cert).identity(identity);
    Ok(Channel::from_shared(endpoint)?.tls_config(tls)?.connect_lazy())
}

fn normalize_endpoint(addr: &str) -> String {
    if addr.starts_with("http://") || addr.starts_with("https://") {
        addr.to_string()
    } else {
        format!("http://{addr}")
    }
}

/// Registers with the coordinator, then spawns a background heartbeat
/// loop against the bidi `Heartbeat` stream — mirrors `cmd/helion-node/
/// main.go`'s `RegisterWithLabels` + the `SendHeartbeats` goroutine. On a
/// stream error the loop reconnects after a 5s backoff, matching the Go
/// original; it never exits on its own (only dropping the returned
/// `JoinHandle` — which nothing here does — would stop it).
async fn register_and_start_heartbeat(
    mut client: CoordinatorServiceClient<Channel>,
    node_id: String,
    advertise_address: String,
    running_jobs: std::sync::Arc<std::sync::atomic::AtomicI32>,
    total_gpus: u32,
) -> Result<()> {
    let capacity = capacity::detect();
    let register_resp = client
        .register(RegisterRequest {
            node_id: node_id.clone(),
            address: advertise_address.clone(),
            certificate: Vec::new(),
            labels: labels::gather_node_labels().into_iter().collect(),
        })
        .await
        .context("register with coordinator")?
        .into_inner();

    tracing::info!(
        heartbeat_interval_seconds = register_resp.heartbeat_interval_seconds,
        "registered with coordinator"
    );

    let heartbeat_interval =
        Duration::from_secs(register_resp.heartbeat_interval_seconds.max(1) as u64);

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

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let addr = args.listen.parse()?;
    let advertise_address = args.advertise_address.clone().unwrap_or_else(|| args.listen.clone());
    let node_id = args.node_id.clone();
    let mut server = server::Server::new(args.runtime_socket, node_id.clone())
        .with_total_gpus(args.total_gpus)
        .with_advertise_address(advertise_address.clone());
    if let Some(coordinator_addr) = &args.coordinator_addr {
        let endpoint = normalize_endpoint(coordinator_addr);
        let channel = match &args.ca_cert {
            Some(ca_path) => {
                let bundle = wait_for_node_bundle(ca_path).await?;
                mtls_channel(endpoint, &bundle)?
            }
            None => Channel::from_shared(endpoint)?.connect_lazy(),
        };
        let client = CoordinatorServiceClient::new(channel);
        register_and_start_heartbeat(
            client.clone(),
            node_id,
            advertise_address,
            server.running_jobs_handle(),
            args.total_gpus,
        )
        .await?;
        server = server.with_coordinator_client(client);
    }
    if !args.no_staging {
        let store = helion_artifacts::open(&helion_artifacts::Config::from_env()).await?;
        let stager = Stager::new(std::sync::Arc::from(store), args.stage_work_root, args.keep_workdir);
        server = server.with_stager(stager);
    }

    tracing::info!(%addr, "helion-node listening");
    tonic::transport::Server::builder()
        .add_service(NodeServiceServer::new(server))
        .serve(addr)
        .await?;

    Ok(())
}
