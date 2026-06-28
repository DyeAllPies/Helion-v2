// helion-node — Rust node agent. Implements the gRPC NodeService the
// coordinator dials (proto/node.proto), forwarding accepted jobs to the
// helion-runtime Rust process over its Unix-domain-socket IPC protocol
// (proto/runtime.proto). Replaces internal/nodeserver's server.go for
// the slice of scope this Phase-4 first cut covers: plain batch-job
// dispatch/cancel/metrics. See server.rs's module doc comment for what's
// deliberately deferred (artifact staging, GPU allocation, long-running
// service jobs, ReportResult/StreamLogs callbacks) — each is filed as
// its own Phase-4 follow-up issue rather than half-implemented here.
//
// Usage:
//   helion-node --listen 0.0.0.0:9100 --runtime-socket /run/helion/runtime.sock --node-id node-1

mod runtime_client;
mod runtime_proto;
mod server;

use anyhow::Result;
use clap::Parser;
use helion_proto::node_service_server::NodeServiceServer;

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
    let mut server = server::Server::new(args.runtime_socket, args.node_id);
    if let Some(coordinator_addr) = &args.coordinator_addr {
        server = server.with_coordinator(coordinator_addr)?;
    }

    tracing::info!(%addr, "helion-node listening");
    tonic::transport::Server::builder()
        .add_service(NodeServiceServer::new(server))
        .serve(addr)
        .await?;

    Ok(())
}
