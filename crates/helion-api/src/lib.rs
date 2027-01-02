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
//! [`WorkflowApiState`] (#89) covers workflow submit/get/list/cancel/retry/lineage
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
//! `GET /api/services` list and `GET /api/services/{job_id}` lookup against
//! the `ServiceRegistry` writes land in via `ReportServiceEvent`
//! (#104/#107) — see `service_handlers`'s module doc comment.
//!
//! [`ws_router`]/[`WsApiState`] (#90) covers the WebSocket surface:
//! `/ws/events` (admin-only live fan-out off the [`helion_events::EventBus`]
//! #110/#111 wired into `dispatch`/the scheduler) and the `/ws/jobs/{id}/logs`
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
//! (artifact resolution, event-bus publishing, per-tick usage refresh).

mod admin_handlers;
mod analytics_handlers;
mod artifact_handlers;
mod auth;
mod backend_handlers;
pub mod backend_stage;
mod cluster_handlers;
mod coordinator_server;
mod env_denylist;
mod federation_enrollment;
mod global_rate_limit;
mod groups_handlers;
mod grpc_listener;
mod job_handlers;
mod log_handlers;
mod mtls;
mod node_cancel;
mod operator_cert_handlers;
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
pub use auth::{
    auth_audit_scope, auth_events_scope, authz_check, AuthState, AuthenticatedPrincipal,
};
pub use cluster_handlers::{router as cluster_router, ClusterApiState};
pub use coordinator_server::{CoordinatorServer, StreamRegistry};
pub use env_denylist::{parse_env_denylist_exceptions, EnvDenylistException};
pub use federation_enrollment::{
    router as federation_enrollment_router, EnrolledClusters, FederationClusterStore,
    FederationEnrollmentApiState,
};
pub use global_rate_limit::{global_rate_limit, GLOBAL_BURST, GLOBAL_RATE};
pub use groups_handlers::{router as groups_router, GroupsApiState};
pub use grpc_listener::{peer_interceptor, tls_incoming, PeerAuth};
pub use job_handlers::{router as job_router, JobApiState};
pub use log_handlers::{router as log_router, LogApiState};
pub use mtls::{
    enforce_client_cert_tier, ClientCertTier, InvalidClientCertTier, MaybeVerifiedPeerCert,
    RevocationCheck, VerifiedPeerCert,
};
pub use node_cancel::NodeCanceller;
pub use operator_cert_handlers::{router as operator_cert_router, OperatorCertApiState};
pub use rate_limit::RateLimiter;
pub use registry_handlers::{router as registry_router, RegistryApiState};
pub use revocation_handlers::{router as revocation_router, RevocationApiState};
pub use secret_policy_handlers::{router as secret_policy_router, SecretPolicyApiState};
pub use secretstore_admin_handlers::{
    router as secretstore_admin_router, SecretStoreAdminApiState,
};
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
use helion_scheduler::recovery::{DispatchError, NodeDispatcher};
use tonic::transport::Channel;

mod dispatch;
#[cfg(test)]
mod dispatch_tls_tests;
pub use dispatch::DispatchLoop;

/// The attempt's id on the wire, 0 = none. A job already in flight when the
/// coordinator was upgraded has no `run_id`; its dispatch time stands in.
fn run_id(job: &JobRecord) -> i64 {
    job.run_id.or(job.dispatched_at_nanos).unwrap_or(0)
}

/// Maps `job`'s `spec` (if any) onto the wire `DispatchRequest` the node's
/// `NodeService::Dispatch` RPC expects. Mirrors `node_dispatcher.go`'s
/// request construction. A job with no `spec` (legacy/test record) sends a
/// bare `job_id`, same as before this field mapping existed.
fn build_dispatch_request(job: &JobRecord) -> DispatchRequest {
    let Some(spec) = &job.spec else {
        return DispatchRequest {
            job_id: job.id.clone(),
            run_id: run_id(job),
            ..Default::default()
        };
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
        run_id: run_id(job),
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

/// How the coordinator dials nodes (#213): TLS 1.3 with the coordinator's own
/// certificate, or (development only) plaintext.
#[derive(Clone)]
pub struct NodeDialConfig {
    /// Shared by every clone, so [`NodeDialConfig::replace_identity`] reaches all of them.
    tls: Option<std::sync::Arc<std::sync::RwLock<std::sync::Arc<rustls::ClientConfig>>>>,
    allow_plaintext: bool,
    pqc_required: bool,
    /// The ML-DSA co-signature policy of this binary, kept so a reload rebuilds
    /// the config under the same policy (and its once-per-serial memory).
    cosign: helion_pqcrypto::cosign_tls::CosignPolicy,
}

impl NodeDialConfig {
    /// Builds the dial config from the cluster CA and the coordinator's own
    /// certificate and key. `pqc_required` is `HELION_PQC_REQUIRED`;
    /// `allow_plaintext` is `HELION_ALLOW_PLAINTEXT_DISPATCH`; `cosign` is the
    /// co-signature policy built from `pqc_required`.
    pub fn from_bundle(
        ca_pem: &str,
        cert_pem: &str,
        key_pem: &str,
        pqc_required: bool,
        allow_plaintext: bool,
        cosign: helion_pqcrypto::cosign_tls::CosignPolicy,
    ) -> anyhow::Result<Self> {
        let cfg = Self::build_config(ca_pem, cert_pem, key_pem, pqc_required, &cosign)?;
        Ok(Self {
            tls: Some(std::sync::Arc::new(std::sync::RwLock::new(cfg))),
            allow_plaintext,
            pqc_required,
            cosign,
        })
    }

    fn build_config(
        ca_pem: &str,
        cert_pem: &str,
        key_pem: &str,
        pqc_required: bool,
        cosign: &helion_pqcrypto::cosign_tls::CosignPolicy,
    ) -> anyhow::Result<std::sync::Arc<rustls::ClientConfig>> {
        let mut cfg =
            helion_pqcrypto::node_tls::coordinator_dial_config(ca_pem, cert_pem, key_pem, cosign)?;
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        helion_pqcrypto::strict::enforce_client_config(
            "coordinator node dialer",
            pqc_required,
            &cfg,
        )?;
        Ok(std::sync::Arc::new(cfg))
    }

    /// Replaces the coordinator certificate used for every later connection, on
    /// this value and all its clones. The new config is fully built and checked
    /// first; on an error the old one stays. Connections already open are not
    /// touched. An error when this config has no TLS half.
    pub fn replace_identity(
        &self,
        ca_pem: &str,
        cert_pem: &str,
        key_pem: &str,
    ) -> anyhow::Result<()> {
        let Some(slot) = &self.tls else {
            anyhow::bail!("node dial config has no TLS half to replace");
        };
        let cfg = Self::build_config(ca_pem, cert_pem, key_pem, self.pqc_required, &self.cosign)?;
        match slot.write() {
            Ok(mut guard) => *guard = cfg,
            Err(poisoned) => *poisoned.into_inner() = cfg,
        }
        Ok(())
    }

    /// The config for the next connection, cloned out so no lock outlives the call.
    fn current_tls(&self) -> Option<std::sync::Arc<rustls::ClientConfig>> {
        let slot = self.tls.as_ref()?;
        Some(match slot.read() {
            Ok(guard) => std::sync::Arc::clone(&guard),
            Err(poisoned) => std::sync::Arc::clone(&poisoned.into_inner()),
        })
    }

    /// No TLS config, plaintext allowed. Development and tests only.
    pub fn plaintext_dev() -> Self {
        Self {
            tls: None,
            allow_plaintext: true,
            pqc_required: false,
            cosign: helion_pqcrypto::cosign_tls::CosignPolicy::default(),
        }
    }
}

/// Dials each node fresh per dispatch call (mirrors `node_dispatcher.go`'s
/// `GRPCNodeDispatcher`, which also does not pool connections — node
/// dispatch is infrequent enough per-node that connection reuse isn't
/// load-bearing here). `NodeDispatcher::dispatch_to_node` is sync because
/// the trait is sync; this
/// blocks the given Tokio runtime handle for the duration of the RPC.
///
/// A bare `host:port` or `https://` address is dialled over TLS 1.3 and the
/// node's certificate must be issued to the node's id. An `http://` address
/// is refused unless plaintext dispatch is explicitly allowed.
pub struct GrpcNodeDispatcher {
    runtime: tokio::runtime::Handle,
    dial: NodeDialConfig,
}

impl GrpcNodeDispatcher {
    pub fn new(runtime: tokio::runtime::Handle, dial: NodeDialConfig) -> Self {
        Self { runtime, dial }
    }

    async fn connect_channel(node: &NodeRecord, dial: &NodeDialConfig) -> Result<Channel, String> {
        let id = &node.node_id;
        if node.address.starts_with("http://") {
            if !dial.allow_plaintext {
                return Err(format!(
                    "node {id}: plaintext http:// address refused; set HELION_ALLOW_PLAINTEXT_DISPATCH=1 (development only) to allow"
                ));
            }
            if dial.pqc_required {
                return Err(format!(
                    "node {id}: plaintext dispatch refused: HELION_PQC_REQUIRED applies to node dispatch"
                ));
            }
            tracing::warn!(node = %id, address = %node.address, "dialling node in plaintext (HELION_ALLOW_PLAINTEXT_DISPATCH)");
            return Channel::from_shared(node.address.clone())
                .map_err(|e| format!("node {id}: invalid address: {e}"))?
                .connect()
                .await
                .map_err(|e| format!("node {id}: connect failed: {e}"));
        }

        let Some(cfg) = dial.current_tls() else {
            return Err(format!(
                "node {id}: address {} needs TLS but the coordinator has no node dial TLS config (HELION_ALLOW_PLAINTEXT_DISPATCH is for http:// addresses only)",
                node.address
            ));
        };
        let hostport = node
            .address
            .strip_prefix("https://")
            .unwrap_or(&node.address)
            .trim_end_matches('/')
            .to_string();
        // The certificate must belong to the node meant to be reached: the TLS
        // name is the node's id, never the address host.
        let server_name = rustls::pki_types::ServerName::try_from(id.clone())
            .map_err(|e| format!("node {id}: node id is not a valid TLS server name: {e}"))?;

        let connector = tower::service_fn(move |uri: tonic::transport::Uri| {
            let cfg = cfg.clone();
            let server_name = server_name.clone();
            async move {
                let host = uri
                    .host()
                    .unwrap_or_default()
                    .trim_matches(|c| c == '[' || c == ']')
                    .to_string();
                let port = uri.port_u16().unwrap_or(443);
                let handshake = async {
                    let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
                    tcp.set_nodelay(true)?;
                    let tls = tokio_rustls::TlsConnector::from(cfg)
                        .connect(server_name, tcp)
                        .await?;
                    if tls.get_ref().1.alpn_protocol() != Some(b"h2".as_slice()) {
                        return Err(std::io::Error::other("node did not negotiate ALPN h2"));
                    }
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
                };
                tokio::time::timeout(std::time::Duration::from_secs(10), handshake)
                    .await
                    .map_err(|_| std::io::Error::other("node TLS connect timed out"))?
            }
        });

        Channel::from_shared(format!("http://{hostport}"))
            .map_err(|e| format!("node {id}: invalid address: {e}"))?
            .connect_with_connector(connector)
            .await
            .map_err(|e| format!("node {id}: TLS connect failed: {e}"))
    }

    async fn dispatch_async(
        node: &NodeRecord,
        job: &JobRecord,
        dial: &NodeDialConfig,
    ) -> Result<(), DispatchError> {
        let channel = Self::connect_channel(node, dial)
            .await
            .map_err(DispatchError::NotSent)?;

        let mut client = NodeServiceClient::new(channel);
        let ack = client
            .dispatch(build_dispatch_request(job))
            .await
            .map_err(|e| {
                let msg = format!("node {}: dispatch RPC failed: {e}", node.node_id);
                match e.code() {
                    // The node checks the request before it starts anything.
                    tonic::Code::InvalidArgument | tonic::Code::Unimplemented => {
                        DispatchError::Refused(msg)
                    }
                    _ => DispatchError::Broken(msg),
                }
            })?
            .into_inner();

        if !ack.accepted {
            return Err(DispatchError::Refused(format!(
                "node {} rejected job {}: {}",
                node.node_id, job.id, ack.error
            )));
        }
        Ok(())
    }
}

impl NodeDispatcher for GrpcNodeDispatcher {
    fn dispatch_to_node(&self, node: &NodeRecord, job: &JobRecord) -> Result<(), String> {
        self.try_dispatch(node, job).map_err(|e| e.to_string())
    }

    fn try_dispatch(&self, node: &NodeRecord, job: &JobRecord) -> Result<(), DispatchError> {
        self.runtime
            .block_on(Self::dispatch_async(node, job, &self.dial))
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
        /// Answers `dispatch` with this gRPC status instead of an ack.
        status: Option<tonic::Code>,
    }

    #[tonic::async_trait]
    impl NodeService for FakeNode {
        async fn dispatch(
            &self,
            request: Request<DispatchRequest>,
        ) -> Result<Response<helion_proto::DispatchAck>, Status> {
            if let Some(code) = self.status {
                return Err(Status::new(code, "scripted status"));
            }
            let job_id = request.into_inner().job_id;
            Ok(Response::new(helion_proto::DispatchAck {
                job_id,
                accepted: self.accept,
                error: if self.accept {
                    String::new()
                } else {
                    "no capacity".into()
                },
            }))
        }

        async fn cancel(&self, _request: Request<CancelRequest>) -> Result<Response<Ack>, Status> {
            Ok(Response::new(Ack { ok: true }))
        }

        async fn get_metrics(
            &self,
            _request: Request<Empty>,
        ) -> Result<Response<NodeMetrics>, Status> {
            Ok(Response::new(NodeMetrics::default()))
        }
    }

    async fn spawn_fake_node(accept: bool) -> SocketAddr {
        serve_fake_node(FakeNode {
            accept,
            status: None,
        })
        .await
    }

    async fn serve_fake_node(fake: FakeNode) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(NodeServiceServer::new(fake))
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
        let dispatcher = GrpcNodeDispatcher::new(handle, NodeDialConfig::plaintext_dev());
        let node = NodeRecord::new("node-1", format!("http://{addr}"));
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
        let dispatcher = GrpcNodeDispatcher::new(handle, NodeDialConfig::plaintext_dev());
        let node = NodeRecord::new("node-1", format!("http://{addr}"));
        let job = JobRecord::new("job-1");

        let result = tokio::task::spawn_blocking(move || dispatcher.dispatch_to_node(&node, &job))
            .await
            .unwrap();
        assert!(result.unwrap_err().contains("no capacity"));
    }

    async fn try_dispatch_to(address: String) -> Result<(), DispatchError> {
        let handle = tokio::runtime::Handle::current();
        let dispatcher = GrpcNodeDispatcher::new(handle, NodeDialConfig::plaintext_dev());
        let node = NodeRecord::new("node-1", address);
        let job = JobRecord::new("job-1");
        tokio::task::spawn_blocking(move || dispatcher.try_dispatch(&node, &job))
            .await
            .unwrap()
    }

    async fn status_node(code: tonic::Code) -> String {
        let addr = serve_fake_node(FakeNode {
            accept: true,
            status: Some(code),
        })
        .await;
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn redispatch_error_kinds() {
        let rejecting = format!("http://{}", spawn_fake_node(false).await);
        let got = try_dispatch_to(rejecting).await;
        assert!(matches!(got, Err(DispatchError::Refused(_))), "{got:?}");

        let got = try_dispatch_to("http://127.0.0.1:1".to_string()).await;
        assert!(matches!(got, Err(DispatchError::NotSent(_))), "{got:?}");

        let got = try_dispatch_to(status_node(tonic::Code::Unavailable).await).await;
        assert!(matches!(got, Err(DispatchError::Broken(_))), "{got:?}");

        for code in [tonic::Code::InvalidArgument, tonic::Code::Unimplemented] {
            let got = try_dispatch_to(status_node(code).await).await;
            assert!(matches!(got, Err(DispatchError::Refused(_))), "{got:?}");
        }
    }

    #[tokio::test]
    async fn dispatch_to_node_surfaces_connect_failure() {
        let handle = tokio::runtime::Handle::current();
        let dispatcher = GrpcNodeDispatcher::new(handle, NodeDialConfig::plaintext_dev());
        let node = NodeRecord::new("node-1", "http://127.0.0.1:1");
        let job = JobRecord::new("job-1");

        let result = tokio::task::spawn_blocking(move || dispatcher.dispatch_to_node(&node, &job))
            .await
            .unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn dispatch_run_id_is_the_attempt_mark() {
        for spec in [None, Some(Default::default())] {
            let mut job = JobRecord::new("job-1");
            job.spec = spec;
            assert_eq!(build_dispatch_request(&job).run_id, 0);

            job.dispatched_at_nanos = Some(7);
            assert_eq!(build_dispatch_request(&job).run_id, 7);

            job.run_id = Some(5);
            assert_eq!(build_dispatch_request(&job).run_id, 5);
        }
    }
}
