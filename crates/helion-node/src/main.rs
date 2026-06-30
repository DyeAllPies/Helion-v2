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

mod gpu;
mod runtime_client;
mod runtime_proto;
mod server;
mod service_probe;
mod staging;

use anyhow::Result;
use clap::Parser;
use helion_proto::node_service_server::NodeServiceServer;
use staging::Stager;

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
    let mut server = server::Server::new(args.runtime_socket, args.node_id)
        .with_total_gpus(args.total_gpus)
        .with_advertise_address(advertise_address);
    if let Some(coordinator_addr) = &args.coordinator_addr {
        server = server.with_coordinator(coordinator_addr)?;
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
