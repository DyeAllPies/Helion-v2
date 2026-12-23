// helion-runtime — Rust job execution runtime for the Helion distributed
// job coordinator.
//
// Listens on a Unix domain socket for RunRequest / CancelRequest frames from
// the Go node agent (internal/runtime/rust_client.go).  For each RunRequest:
//
//   1. Creates a cgroup v2 scope (Linux) with memory + CPU limits.
//   2. Forks the job command; in the child, installs a seccomp-bpf allowlist
//      before exec (Linux).
//   3. Waits for the child; enforces a wall-clock timeout.
//   4. Returns a RunResponse with exit code, stdout/stderr, and kill reason.
//
// Usage:
//   helion-runtime [--socket <path>]
//
// Environment:
//   RUST_LOG   tracing filter (default: info)

#[cfg(target_os = "linux")]
mod cgroups;
mod executor;
mod ipc;
mod proto;
#[cfg(target_os = "linux")]
mod sandbox;
#[cfg(target_os = "linux")]
mod seccomp_filter;

use anyhow::Result;
use clap::Parser;
use executor::Executor;
use std::sync::Arc;
use tokio::net::UnixListener;

#[derive(Parser)]
#[command(name = "helion-runtime", about = "Helion Rust job execution runtime")]
struct Args {
    /// Unix domain socket path to listen on.
    #[arg(long, default_value = "/run/helion/runtime.sock")]
    socket: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();

    // Linux: unless the operator turned the sandbox off, make this process
    // non-dumpable and remember who may talk to it (its parent, the node).
    #[cfg(target_os = "linux")]
    let sandbox_on = !sandbox::disabled();
    #[cfg(target_os = "linux")]
    let (parent_pid, my_uid) = if sandbox_on {
        if let Err(e) = sandbox::make_non_dumpable() {
            tracing::warn!("make non-dumpable failed: {}", e);
        }
        // SAFETY: getppid and geteuid take no arguments and cannot fail.
        unsafe { (libc::getppid(), libc::geteuid()) }
    } else {
        (0, 0)
    };

    // Remove stale socket file from a previous run.
    let _ = std::fs::remove_file(&args.socket);

    // Ensure the parent directory exists.
    if let Some(parent) = std::path::Path::new(&args.socket).parent() {
        std::fs::create_dir_all(parent)?;
    }

    let listener = UnixListener::bind(&args.socket)?;
    tracing::info!(socket = %args.socket, "helion-runtime listening");

    let executor = Arc::new(Executor::new());

    loop {
        let (stream, _) = listener.accept().await?;
        // Fail closed: only the runtime's parent process (same uid) may use
        // the socket. HELION_RUNTIME_SANDBOX=off lifts this.
        #[cfg(target_os = "linux")]
        if sandbox_on {
            match stream.peer_cred() {
                Ok(c) if sandbox::peer_allowed(c.pid(), c.uid(), parent_pid, my_uid) => {}
                Ok(c) => {
                    tracing::warn!(
                        peer_pid = ?c.pid(),
                        peer_uid = c.uid(),
                        "socket peer is not the runtime's parent; connection dropped"
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        "socket peer credentials unavailable ({}); connection dropped",
                        e
                    );
                    continue;
                }
            }
        }
        let exec = Arc::clone(&executor);
        tokio::spawn(async move {
            if let Err(e) = ipc::handle_connection(stream, exec).await {
                tracing::error!("connection error: {:#}", e);
            }
        });
    }
}
