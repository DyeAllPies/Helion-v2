//! Coordinator-side gRPC client surface for Phase 4 ("Node agent & gRPC
//! surface"). [`GrpcNodeDispatcher`] is the production implementation of
//! `helion_scheduler::recovery::NodeDispatcher` the module doc comment on
//! that trait calls out as missing — it dials a node's `NodeService`
//! (proto/node.proto) over gRPC and sends the `Dispatch` RPC.
//!
//! This crate is also where the rest of Phase 4 (`internal/api`'s
//! REST/WebSocket handler surface) lands — see issue #83 and its filed
//! follow-ups. [`cluster_router`]/[`ClusterApiState`] (#86's first slice,
//! `/audit` added in #91) covers `/healthz`, `/readyz`, `/nodes`, `/audit`;
//! `/metrics` is still deferred pending a Rust metrics-provider equivalent.
//! [`workflow_router`]/
//! [`WorkflowApiState`] (#89) covers workflow submit/get/list/cancel/retry
//! (narrower than the Go original — see that module's doc comment for what's
//! deferred). [`job_router`]/[`JobApiState`] (#88) covers job
//! submit/get/cancel/patch/list — see `job_handlers`'s module doc comment
//! for what's narrower than the Go original. The WebSocket surface remains
//! follow-up work.
//! [`auth`]'s [`AuthenticatedPrincipal`] extractor and [`authz_check`] (#92)
//! wire `helion-auth`/`helion-authz` into `workflow_handlers`/`job_handlers`
//! — see those modules' doc comments for what's still narrower than the Go
//! original.
//!
//! `JobRecord::owner_principal` (helion-scheduler, #107) is now stamped at
//! submit time and read by `job_handlers`' authz checks. The remaining gap
//! `helion_scheduler::scheduler`, `::usage`, and `::recovery`'s module doc
//! comments flag (other job-spec fields) still applies: [`GrpcNodeDispatcher`]
//! sends a `DispatchRequest` carrying only `job_id`, not the full command
//! payload now available on `JobSpec`; wiring that through is a separate
//! follow-up from this crate's REST surface.
//!
//! [`service_router`]/[`ServiceApiState`] (#109) covers the read-only
//! `GET /api/services/{job_id}` lookup against the `ServiceRegistry` writes
//! land in via `ReportServiceEvent` (#104/#107) — see `service_handlers`'s
//! module doc comment for what's narrower than the Go original (no list
//! route in this slice).

mod auth;
mod cluster_handlers;
mod coordinator_server;
mod job_handlers;
mod service_handlers;
mod workflow_handlers;

pub use auth::{authz_check, AuthState, AuthenticatedPrincipal};
pub use cluster_handlers::{router as cluster_router, ClusterApiState};
pub use coordinator_server::CoordinatorServer;
pub use job_handlers::{router as job_router, JobApiState};
pub use service_handlers::{router as service_router, ServiceApiState};
pub use workflow_handlers::{router as workflow_router, WorkflowApiState};

use helion_proto::node_service_client::NodeServiceClient;
use helion_proto::DispatchRequest;
use helion_scheduler::node_record::NodeRecord;
use helion_scheduler::record::JobRecord;
use helion_scheduler::recovery::NodeDispatcher;
use tonic::transport::Channel;

/// Dials each node fresh per dispatch call (mirrors `node_dispatcher.go`'s
/// `GRPCNodeDispatcher`, which also does not pool connections — node
/// dispatch is infrequent enough per-node that connection reuse isn't
/// load-bearing here). `NodeDispatcher::dispatch_to_node` is sync because
/// the trait is shared with the (sync) recovery-loop call site; this
/// blocks the given Tokio runtime handle for the duration of the RPC.
pub struct GrpcNodeDispatcher {
    runtime: tokio::runtime::Handle,
}

impl GrpcNodeDispatcher {
    pub fn new(runtime: tokio::runtime::Handle) -> Self {
        Self { runtime }
    }

    async fn dispatch_async(node: &NodeRecord, job: &JobRecord) -> Result<(), String> {
        let endpoint = if node.address.starts_with("http://") || node.address.starts_with("https://") {
            node.address.clone()
        } else {
            format!("http://{}", node.address)
        };

        let channel: Channel = Channel::from_shared(endpoint)
            .map_err(|e| format!("node {}: invalid address: {e}", node.node_id))?
            .connect()
            .await
            .map_err(|e| format!("node {}: connect failed: {e}", node.node_id))?;

        let mut client = NodeServiceClient::new(channel);
        let ack = client
            .dispatch(DispatchRequest { job_id: job.id.clone(), ..Default::default() })
            .await
            .map_err(|e| format!("node {}: dispatch RPC failed: {e}", node.node_id))?
            .into_inner();

        if !ack.accepted {
            return Err(format!("node {} rejected job {}: {}", node.node_id, job.id, ack.error));
        }
        Ok(())
    }
}

impl NodeDispatcher for GrpcNodeDispatcher {
    fn dispatch_to_node(&self, node: &NodeRecord, job: &JobRecord) -> Result<(), String> {
        self.runtime.block_on(Self::dispatch_async(node, job))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_proto::node_service_server::{NodeService, NodeServiceServer};
    use helion_proto::{Ack, CancelRequest, Empty, NodeMetrics};
    use std::net::SocketAddr;
    use tonic::{Request, Response, Status};

    struct FakeNode {
        accept: bool,
    }

    #[tonic::async_trait]
    impl NodeService for FakeNode {
        async fn dispatch(
            &self,
            request: Request<DispatchRequest>,
        ) -> Result<Response<helion_proto::DispatchAck>, Status> {
            let job_id = request.into_inner().job_id;
            Ok(Response::new(helion_proto::DispatchAck {
                job_id,
                accepted: self.accept,
                error: if self.accept { String::new() } else { "no capacity".into() },
            }))
        }

        async fn cancel(&self, _request: Request<CancelRequest>) -> Result<Response<Ack>, Status> {
            Ok(Response::new(Ack { ok: true }))
        }

        async fn get_metrics(&self, _request: Request<Empty>) -> Result<Response<NodeMetrics>, Status> {
            Ok(Response::new(NodeMetrics::default()))
        }
    }

    async fn spawn_fake_node(accept: bool) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(NodeServiceServer::new(FakeNode { accept }))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn dispatch_to_node_succeeds_when_accepted() {
        let addr = spawn_fake_node(true).await;
        let handle = tokio::runtime::Handle::current();
        let dispatcher = GrpcNodeDispatcher::new(handle);
        let node = NodeRecord::new("node-1", addr.to_string());
        let job = JobRecord::new("job-1");

        let result = tokio::task::spawn_blocking(move || dispatcher.dispatch_to_node(&node, &job))
            .await
            .unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn dispatch_to_node_surfaces_rejection() {
        let addr = spawn_fake_node(false).await;
        let handle = tokio::runtime::Handle::current();
        let dispatcher = GrpcNodeDispatcher::new(handle);
        let node = NodeRecord::new("node-1", addr.to_string());
        let job = JobRecord::new("job-1");

        let result = tokio::task::spawn_blocking(move || dispatcher.dispatch_to_node(&node, &job))
            .await
            .unwrap();
        assert!(result.unwrap_err().contains("no capacity"));
    }

    #[tokio::test]
    async fn dispatch_to_node_surfaces_connect_failure() {
        let handle = tokio::runtime::Handle::current();
        let dispatcher = GrpcNodeDispatcher::new(handle);
        let node = NodeRecord::new("node-1", "127.0.0.1:1");
        let job = JobRecord::new("job-1");

        let result = tokio::task::spawn_blocking(move || dispatcher.dispatch_to_node(&node, &job))
            .await
            .unwrap();
        assert!(result.is_err());
    }
}
