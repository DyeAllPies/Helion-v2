//! Coordinator-side gRPC client surface for Phase 4 ("Node agent & gRPC
//! surface"). [`GrpcNodeDispatcher`] is the production implementation of
//! `helion_scheduler::recovery::NodeDispatcher` the module doc comment on
//! that trait calls out as missing — it dials a node's `NodeService`
//! (proto/node.proto) over gRPC and sends the `Dispatch` RPC.
//!
//! This crate is also where the rest of Phase 4 (`internal/api`'s
//! REST/WebSocket handler surface) lands — see issue #83 and its filed
//! follow-ups. [`cluster_router`]/[`ClusterApiState`] (#86's first slice,
//! `/audit` added in #91, `/metrics` added in #94) covers `/healthz`,
//! `/readyz`, `/nodes`, `/audit`, `/metrics`.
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
//! submit time and read by `job_handlers`' authz checks. [`GrpcNodeDispatcher`]
//! now sends the full `DispatchRequest` payload (command/args/env/limits/
//! inputs/outputs/node_selector/gpus/service) via [`build_dispatch_request`],
//! not just `job_id` (#77).
//!
//! [`service_router`]/[`ServiceApiState`] (#109) covers the read-only
//! `GET /api/services/{job_id}` lookup against the `ServiceRegistry` writes
//! land in via `ReportServiceEvent` (#104/#107) — see `service_handlers`'s
//! module doc comment for what's narrower than the Go original (no list
//! route in this slice).
//!
//! [`ws_router`]/[`WsApiState`] (#90) covers the WebSocket surface:
//! `/ws/events` (live fan-out off the [`helion_events::EventBus`] #110/#111
//! wired into `dispatch`/the scheduler) and the `/ws/jobs/{id}/logs`
//! not-yet-implemented stub — see `ws_handlers`'s module doc comment for
//! `/ws/metrics`, still deferred (REST `/metrics` landed in #94; the
//! WebSocket variant is a separate follow-up).
//!
//! [`registry_router`]/[`RegistryApiState`] (#112) covers the dataset/model
//! registry's 9 REST routes against `helion_registry::RegistryStore` (#96)
//! — see `registry_handlers`'s module doc comment for what's narrower than
//! the Go original (no share-mutation endpoints). `registryQueryAllow`'s
//! per-subject rate limiter is now ported via `rate_limit::RateLimiter`
//! (#118), shared with `analytics_handlers`.
//!
//! [`env_denylist`] (#108) is the feature-25 dynamic-loader env-var
//! denylist plus per-node `HELION_ENV_DENYLIST_EXCEPTIONS` overrides,
//! wired into `job_handlers::submit_job` between the authz check and the
//! dry-run short-circuit; `JobApiState::audit`/`env_denylist_exceptions`
//! also give `submit_job` its first `Arc<AuditLogger>` wiring.
//!
//! [`artifact_router`]/[`ArtifactApiState`] (#126) covers the dataset
//! upload REST surface (`upload-url`/`upload-proxy`/`multipart-init`/
//! `multipart-part`/`multipart-complete`/`multipart-abort`) backed by
//! `helion-artifacts`' `Store`/`Presigner`/`Multiparter`/`PartPutter`
//! traits — see `artifact_handlers`' module doc comment for the
//! [`ArtifactBackend`] enum that replaces Go's per-request type assertions.
//!
//! [`groups_router`]/[`GroupsApiState`] (#127) covers operator-group admin
//! CRUD (`helion_groups::GroupStore`) and [`shares_router`]/
//! [`SharesApiState`] covers the owner-or-admin resource-share CRUD surface
//! for job/workflow/dataset/model — see `groups_handlers`/`shares_handlers`'
//! module doc comments for route maps and what's narrower than the Go
//! original (no audit-event emission yet on the share-mutation routes).
//!
//! [`dispatch::DispatchLoop`] (#77) is the dispatch *loop* — polling
//! `JobStore` for pending jobs, workflow-eligibility gating, node
//! selection, and firing [`GrpcNodeDispatcher`] (or any other
//! `NodeDispatcher`) — see that module's doc comment for what's deferred
//! (artifact resolution, event-bus publishing, per-tick usage refresh,
//! retry backoff windows).

mod admin_handlers;
mod analytics_handlers;
mod artifact_handlers;
mod auth;
mod cluster_handlers;
mod coordinator_server;
mod env_denylist;
mod federation_enrollment;
mod global_rate_limit;
mod groups_handlers;
mod job_handlers;
mod log_handlers;
mod mtls;
mod rate_limit;
mod registry_handlers;
mod revocation_handlers;
mod secret_policy_handlers;
mod secretstore_admin_handlers;
mod service_handlers;
mod shares_handlers;
mod webauthn_handlers;
mod webhook_handlers;
mod workflow_handlers;
mod ws_handlers;

pub use admin_handlers::{router as admin_router, AdminApiState};
pub use analytics_handlers::{router as analytics_router, AnalyticsApiState};
pub use artifact_handlers::{router as artifact_router, ArtifactApiState, ArtifactBackend};
pub use auth::{auth_audit_scope, authz_check, AuthState, AuthenticatedPrincipal};
pub use cluster_handlers::{router as cluster_router, ClusterApiState};
pub use coordinator_server::{CoordinatorServer, StreamRegistry};
pub use env_denylist::{parse_env_denylist_exceptions, EnvDenylistException};
pub use federation_enrollment::{
    router as federation_enrollment_router, EnrolledClusters, FederationClusterStore, FederationEnrollmentApiState,
};
pub use global_rate_limit::{global_rate_limit, GLOBAL_BURST, GLOBAL_RATE};
pub use groups_handlers::{router as groups_router, GroupsApiState};
pub use job_handlers::{router as job_router, JobApiState};
pub use log_handlers::{router as log_router, LogApiState};
pub use mtls::{
    enforce_client_cert_tier, ClientCertTier, InvalidClientCertTier, MaybeVerifiedPeerCert, RevocationCheck,
    VerifiedPeerCert,
};
pub use rate_limit::RateLimiter;
pub use registry_handlers::{router as registry_router, RegistryApiState};
pub use revocation_handlers::{router as revocation_router, RevocationApiState};
pub use secret_policy_handlers::{router as secret_policy_router, SecretPolicyApiState};
pub use secretstore_admin_handlers::{router as secretstore_admin_router, SecretStoreAdminApiState};
pub use service_handlers::{router as service_router, ServiceApiState};
pub use shares_handlers::{router as shares_router, SharesApiState};
pub use webauthn_handlers::{build_webauthn, router as webauthn_router, WebAuthnApiState};
pub use webhook_handlers::{router as webhook_router, WebhooksApiState};
pub use workflow_handlers::{router as workflow_router, WorkflowApiState};
pub use ws_handlers::{router as ws_router, WsApiState};

use helion_proto::node_service_client::NodeServiceClient;
use helion_proto::{
    ArtifactBinding, DispatchRequest, ResourceLimits as ProtoResourceLimits,
    ServiceSpec as ProtoServiceSpec,
};
use helion_scheduler::node_record::NodeRecord;
use helion_scheduler::record::{ArtifactBindingRecord, JobRecord};
use helion_scheduler::recovery::NodeDispatcher;
use tonic::transport::Channel;

mod dispatch;
pub use dispatch::DispatchLoop;

/// Maps `job`'s `spec` (if any) onto the wire `DispatchRequest` the node's
/// `NodeService::Dispatch` RPC expects. Mirrors `node_dispatcher.go`'s
/// request construction. A job with no `spec` (legacy/test record) sends a
/// bare `job_id`, same as before this field mapping existed.
fn build_dispatch_request(job: &JobRecord) -> DispatchRequest {
    let Some(spec) = &job.spec else {
        return DispatchRequest { job_id: job.id.clone(), ..Default::default() };
    };
    DispatchRequest {
        job_id: job.id.clone(),
        command: spec.command.clone(),
        args: spec.args.clone(),
        env: spec.env.clone(),
        timeout_seconds: spec.timeout_seconds as i64,
        limits: spec.limits.as_ref().map(|l| ProtoResourceLimits {
            memory_bytes: l.memory_bytes,
            cpu_quota_us: l.cpu_quota_us,
            cpu_period_us: l.cpu_period_us,
        }),
        working_dir: spec.working_dir.clone(),
        inputs: spec.inputs.iter().map(to_proto_binding).collect(),
        outputs: spec.outputs.iter().map(to_proto_binding).collect(),
        node_selector: spec.node_selector.clone(),
        gpus: spec.resources.as_ref().map(|r| r.gpus).unwrap_or(0),
        service: spec.service.as_ref().map(|s| ProtoServiceSpec {
            port: s.port,
            health_path: s.health_path.clone(),
            health_initial_ms: s.health_initial_ms,
        }),
    }
}

fn to_proto_binding(b: &ArtifactBindingRecord) -> ArtifactBinding {
    ArtifactBinding {
        name: b.name.clone(),
        uri: b.uri.clone().unwrap_or_default(),
        local_path: b.local_path.clone().unwrap_or_default(),
        sha256: b.sha256.clone().unwrap_or_default(),
    }
}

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
            .dispatch(build_dispatch_request(job))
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
