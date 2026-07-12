//! Coordinator-side `CoordinatorService` gRPC server. Mirrors
//! `internal/grpcserver/handlers.go` — the node->coordinator callbacks a
//! node agent makes on startup (`Register`), periodically (`Heartbeat`),
//! and after a job finishes (`ReportResult`, issue #85; security-violation
//! audit logging and workflow-completion notification followed in #87).
//! `ReportServiceEvent` (issue #104) is ported — see that method's doc
//! comment for what's still deferred within it. `Register`/`Heartbeat`
//! (issue #124) delegate to `helion_scheduler::registry::NodeRegistry`,
//! which already carries the validation/cert-pinning/persistence logic
//! ported from `registry_register.go`/`registry_heartbeat.go` — this
//! module only adapts the gRPC wire types to that registry's API.
//!
//! Also deferred, tracked by the Phase-4/Phase-6 follow-ups already filed:
//! artifact-output attestation and `Runtime` stamping on `TransitionOptions`
//! (#84 — staging isn't ported, so nodes can't report outputs yet), and
//! durable log storage / dashboard websocket fan-out for `StreamLogs` (#86 —
//! no `internal/api` REST/WebSocket surface exists in Rust yet to fan out
//! to). `StreamLogs` here drains and acks the stream so a node's call
//! doesn't fail, without yet persisting chunks anywhere. ML-DSA cert
//! verification and coordinator-signed cert issuance for `Register`
//! (#134) now happen inside `NodeRegistry::register` when a `CA` is wired
//! via `NodeRegistry::set_ca` — this method only forwards
//! `outcome.signed_certificate` into `RegisterResponse`. Revocation-
//! triggered stream teardown and per-message heartbeat rate limiting
//! remain deferred (#135).

use std::sync::Arc;

use helion_audit::Logger as AuditLogger;
use helion_proto::coordinator_service_server::CoordinatorService;
use helion_proto::{
    Ack, HeartbeatAck, HeartbeatMessage, JobResult, LogChunk, NodeCommand, RegisterRequest,
    RegisterResponse, ServiceEvent,
};
use helion_scheduler::registry::{HeartbeatCapacity, NodeRegistry, RegistryError};
use helion_scheduler::service_registry::{ServiceEndpoint, ServiceRegistry};
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::{JobStore, JobStoreError, TransitionOptions};
use helion_scheduler::workflow_store::WorkflowStore;
use tonic::{Request, Response, Status, Streaming};

pub struct CoordinatorServer {
    jobs: Arc<JobStore>,
    /// `None` mirrors the Go original's `s.audit != nil` guard — audit
    /// wiring is optional so tests without a full coordinator setup don't
    /// need a `Logger`.
    audit: Option<Arc<AuditLogger>>,
    /// `None` mirrors `s.onJobCompleted != nil` — workflow notification is
    /// optional for the same reason.
    workflows: Option<Arc<WorkflowStore>>,
    /// `None` mirrors `s.services == nil` — `ReportServiceEvent` acks and
    /// drops the payload (with a warning) when no registry is wired,
    /// rather than failing the node's RPC.
    services: Option<Arc<ServiceRegistry>>,
    /// `None` mirrors `s.registry == nil` in the Go original — `register`
    /// falls back to echoing the node ID (the mTLS-handshake test path),
    /// and `heartbeat` acks every message with `NODE_COMMAND_NONE` without
    /// tracking any node state.
    registry: Option<Arc<NodeRegistry>>,
    /// Cluster-wide heartbeat interval echoed in `RegisterResponse` — the
    /// node must not use a self-chosen interval. Defaults to the Go
    /// original's 10s default when no registry (and thus no coordinator
    /// config) is wired.
    heartbeat_interval_seconds: i64,
}

impl CoordinatorServer {
    pub fn new(jobs: Arc<JobStore>) -> Self {
        Self {
            jobs,
            audit: None,
            workflows: None,
            services: None,
            registry: None,
            heartbeat_interval_seconds: 10,
        }
    }

    pub fn with_audit(mut self, audit: Arc<AuditLogger>) -> Self {
        self.audit = Some(audit);
        self
    }

    pub fn with_workflows(mut self, workflows: Arc<WorkflowStore>) -> Self {
        self.workflows = Some(workflows);
        self
    }

    pub fn with_services(mut self, services: Arc<ServiceRegistry>) -> Self {
        self.services = Some(services);
        self
    }

    /// `heartbeat_interval_seconds` is echoed verbatim in every
    /// `RegisterResponse` — pass the same value the coordinator configured
    /// its `NodeRegistry`'s `stale_after` from (`heartbeat_interval`, not
    /// the derived `2x` staleness window).
    pub fn with_registry(mut self, registry: Arc<NodeRegistry>, heartbeat_interval_seconds: i64) -> Self {
        self.registry = Some(registry);
        self.heartbeat_interval_seconds = heartbeat_interval_seconds;
        self
    }
}

fn registry_err_to_status(err: RegistryError) -> Status {
    match err {
        RegistryError::InvalidNodeId(_) => Status::invalid_argument(err.to_string()),
        RegistryError::Revoked(_) => Status::permission_denied(err.to_string()),
        RegistryError::FingerprintMismatch(_) => Status::permission_denied(err.to_string()),
        RegistryError::MlDsaVerification(_) => Status::permission_denied(err.to_string()),
        RegistryError::NotRegistered(_) => Status::not_found(err.to_string()),
        RegistryError::Persistence(_) => Status::internal(err.to_string()),
    }
}

fn store_err_to_status(err: JobStoreError) -> Status {
    match err {
        JobStoreError::NotFound(id) => Status::not_found(format!("job not found: {id}")),
        other => Status::internal(other.to_string()),
    }
}

#[tonic::async_trait]
impl CoordinatorService for CoordinatorServer {
    async fn register(
        &self,
        request: Request<RegisterRequest>,
    ) -> Result<Response<RegisterResponse>, Status> {
        let req = request.into_inner();

        let Some(registry) = &self.registry else {
            // No registry injected — mirrors the Go fallback used by the
            // mTLS-handshake test path.
            return Ok(Response::new(RegisterResponse { node_id: req.node_id, ..Default::default() }));
        };

        let certificate = (!req.certificate.is_empty()).then_some(req.certificate.as_slice());
        let outcome = registry
            .register(&req.node_id, &req.address, req.labels.clone(), certificate)
            .map_err(registry_err_to_status)?;

        Ok(Response::new(RegisterResponse {
            node_id: req.node_id,
            heartbeat_interval_seconds: self.heartbeat_interval_seconds,
            signed_certificate: outcome.signed_certificate.unwrap_or_default(),
            ..Default::default()
        }))
    }

    type HeartbeatStream =
        std::pin::Pin<Box<dyn tonic::codegen::tokio_stream::Stream<Item = Result<HeartbeatAck, Status>> + Send>>;

    /// Mirrors `Server.Heartbeat`'s bidi-stream loop: for each inbound
    /// `HeartbeatMessage`, delegates to `NodeRegistry::handle_heartbeat`
    /// and sends back an ack. A heartbeat from a node that never called
    /// `register` terminates the stream with `NotFound`, same as the Go
    /// original's `ErrNodeNotRegistered` handling — the node must call
    /// `Register` before sending heartbeats.
    ///
    /// Deferred from the Go original: `CancelStream`/revocation-triggered
    /// stream teardown (needs `StreamRevoker`, not ported — see
    /// `NodeRegistry`'s module doc comment) and the node-principal /
    /// rate-limiter stamping the Go handler does per-message (no
    /// `principal`/streaming-rate-limiter equivalent exists in this crate
    /// yet).
    async fn heartbeat(
        &self,
        request: Request<Streaming<HeartbeatMessage>>,
    ) -> Result<Response<Self::HeartbeatStream>, Status> {
        let mut inbound = request.into_inner();
        let registry = self.registry.clone();
        let (tx, rx) = tokio::sync::mpsc::channel(16);

        tokio::spawn(async move {
            loop {
                let msg = match inbound.message().await {
                    Ok(Some(msg)) => msg,
                    Ok(None) => return, // client closed the send side
                    Err(_) => return,   // context cancelled / network error
                };

                if let Some(registry) = &registry {
                    let capacity = HeartbeatCapacity {
                        cpu_millicores: msg.cpu_millicores,
                        total_mem_bytes: msg.total_memory_bytes,
                        max_slots: msg.max_slots,
                        total_gpus: msg.total_gpus,
                        gpus_in_use: msg.gpus_in_use,
                    };
                    match registry.handle_heartbeat(&msg.node_id, msg.running_jobs, capacity) {
                        Ok(()) => {}
                        Err(RegistryError::NotRegistered(node_id)) => {
                            let _ = tx
                                .send(Err(Status::not_found(format!(
                                    "node not registered: call Register before sending heartbeats: {node_id}"
                                ))))
                                .await;
                            return;
                        }
                        Err(err) => {
                            tracing::error!(node_id = %msg.node_id, %err, "heartbeat handler error");
                            // Non-fatal for other errors — log and continue,
                            // same as the Go original.
                        }
                    }
                }

                let ack = HeartbeatAck { seq: msg.seq, command: NodeCommand::None as i32 };
                if tx.send(Ok(ack)).await.is_err() {
                    return; // receiver dropped
                }
            }
        });

        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        Ok(Response::new(Box::pin(stream)))
    }

    /// Mirrors `Server.ReportResult`: pins the reporting node, runs the
    /// dispatching->running waypoint transition the state machine requires
    /// before landing on a terminal status, then completed/failed, audits
    /// security violations, gives the job a chance to retry, and (if not
    /// retried) notifies the workflow system before acking.
    async fn report_result(&self, request: Request<JobResult>) -> Result<Response<Ack>, Status> {
        let result = request.into_inner();

        let job = self
            .jobs
            .get(&result.job_id)
            .map_err(store_err_to_status)?;

        // A job's node_id is pinned at dispatch time. A node reporting a
        // result for a job pinned to a *different* node is either a stale
        // retry after reassignment or a compromised node attempting to
        // poison another node's job — reject either way.
        if let Some(pinned) = &job.node_id {
            if !result.node_id.is_empty() && pinned != &result.node_id {
                if let Some(audit) = &self.audit {
                    // Security-violation channel so this surfaces on the
                    // same SIEM/alert path as Seccomp / OOMKilled.
                    if let Err(err) =
                        audit.log_security_violation(&result.node_id, &result.job_id, "node_id_mismatch")
                    {
                        tracing::warn!(error = %err, "audit node_id mismatch failed");
                    }
                }
                return Err(Status::permission_denied(format!(
                    "job {} was dispatched to a different node",
                    result.job_id
                )));
            }
        }

        let mut opts = TransitionOptions {
            node_id: (!result.node_id.is_empty()).then(|| result.node_id.clone()),
            exit_code: result.exit_code,
            err_msg: None,
        };

        if job.status() == JobStatus::Dispatching {
            self.jobs
                .transition(&result.job_id, JobStatus::Running, opts.clone())
                .map_err(store_err_to_status)?;
        }

        let target = if result.success {
            JobStatus::Completed
        } else {
            if !result.error.is_empty() {
                opts.err_msg = Some(result.error.clone());
            }
            JobStatus::Failed
        };

        self.jobs
            .transition(&result.job_id, target, opts)
            .map_err(store_err_to_status)?;

        // Audit security violations (Seccomp, OOMKilled) reported by the node.
        if let Some(audit) = &self.audit {
            if matches!(result.error.as_str(), "Seccomp" | "OOMKilled") {
                if let Err(err) =
                    audit.log_security_violation(&result.node_id, &result.job_id, &result.error)
                {
                    tracing::warn!(error = %err, "audit security violation failed");
                }
            }
        }

        // Give the job a chance to go back to Pending before this result
        // is treated as final — a retried job should not be reported as
        // permanently failed.
        if self.jobs.retry_if_eligible(&result.job_id, rand::random()) {
            return Ok(Response::new(Ack { ok: true }));
        }

        // Notify the workflow system of job completion so it can evaluate
        // downstream dependency eligibility and cascade failures.
        if let Some(workflows) = &self.workflows {
            workflows.on_job_completed(&result.job_id, target, &self.jobs);
        }

        Ok(Response::new(Ack { ok: true }))
    }

    /// Mirrors `Server.StreamLogs`'s drain loop. Durable storage and
    /// dashboard fan-out are #86's scope (no log store/websocket surface
    /// exists in Rust yet); this drains the stream and acks so the node's
    /// RPC succeeds rather than hanging or erroring.
    async fn stream_logs(
        &self,
        request: Request<Streaming<LogChunk>>,
    ) -> Result<Response<Ack>, Status> {
        let mut stream = request.into_inner();
        while let Some(chunk) = stream.message().await? {
            tracing::debug!(
                job_id = %chunk.job_id,
                node_id = %chunk.node_id,
                seq = chunk.seq,
                bytes = chunk.data.len(),
                "log chunk received"
            );
        }
        Ok(Response::new(Ack { ok: true }))
    }

    /// Mirrors `Server.ReportServiceEvent`: updates the in-memory
    /// `ServiceRegistry` (which will back `GET /api/services/{id}` once
    /// that REST handler is ported), drives the `ServeReady` transition on
    /// the first healthy probe, and audits the readiness flip.
    ///
    /// Deferred from the Go original: the analytics-mirror `eventBus`
    /// publish (no `internal/events` equivalent exists in Rust yet — see
    /// issue #100).
    async fn report_service_event(
        &self,
        request: Request<ServiceEvent>,
    ) -> Result<Response<Ack>, Status> {
        let evt = request.into_inner();

        if evt.job_id.is_empty() {
            return Err(Status::invalid_argument("job_id required"));
        }

        let Some(services) = &self.services else {
            tracing::warn!(
                job_id = %evt.job_id,
                node_id = %evt.node_id,
                "ReportServiceEvent received but registry is not wired — dropping"
            );
            return Ok(Response::new(Ack { ok: true }));
        };

        // Reject cross-node poisoning attempts, same guard as report_result.
        // Also captures the job's owner_principal (feature 36) so the
        // service-registry record inherits it.
        let mut owner_principal = String::new();
        if let Ok(job) = self.jobs.get(&evt.job_id) {
            if let Some(pinned) = &job.node_id {
                if !evt.node_id.is_empty() && pinned != &evt.node_id {
                    if let Some(audit) = &self.audit {
                        if let Err(err) = audit.log_security_violation(
                            &evt.node_id,
                            &evt.job_id,
                            "service_event_node_id_mismatch",
                        ) {
                            tracing::warn!(error = %err, "audit node mismatch failed");
                        }
                    }
                    return Err(Status::permission_denied(format!(
                        "service event for job {} was reported by the wrong node",
                        evt.job_id
                    )));
                }
            }
            owner_principal = job.owner_principal.clone();
        }

        services.upsert(ServiceEndpoint {
            job_id: evt.job_id.clone(),
            node_id: evt.node_id.clone(),
            address: evt.node_address.clone(),
            port: evt.port,
            health_path: evt.health_path.clone(),
            ready: evt.ready,
            updated_at: evt
                .occurred_at
                .as_ref()
                .map(|ts| {
                    std::time::UNIX_EPOCH
                        + std::time::Duration::new(ts.seconds.max(0) as u64, ts.nanos.max(0) as u32)
                })
                .unwrap_or_else(std::time::SystemTime::now),
            owner_principal,
        });

        // The first healthy probe moves the job out of Running so a
        // workflow containing this service can reach completion. Already-
        // ServeReady (terminal) or not-yet-Running jobs simply reject the
        // transition, which is expected and not logged as an error.
        if evt.ready
            && self
                .jobs
                .transition(
                    &evt.job_id,
                    JobStatus::ServeReady,
                    TransitionOptions {
                        node_id: (!evt.node_id.is_empty()).then(|| evt.node_id.clone()),
                        ..Default::default()
                    },
                )
                .is_ok()
        {
            if let Some(workflows) = &self.workflows {
                workflows.on_job_completed(&evt.job_id, JobStatus::ServeReady, &self.jobs);
            }
        }

        if let Some(audit) = &self.audit {
            if let Err(err) = audit.log_service_event(
                &evt.node_id,
                &evt.job_id,
                evt.ready,
                evt.port,
                &evt.health_path,
                evt.consecutive_failures,
            ) {
                tracing::warn!(error = %err, "audit service event failed");
            }
        }

        Ok(Response::new(Ack { ok: true }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_scheduler::status::JobStatus as Status_;

    fn open_store() -> (tempfile::TempDir, Arc<JobStore>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = JobStore::open(dir.path().join("db")).expect("open");
        (dir, Arc::new(store))
    }

    /// Submits a job and drives it to `Dispatching`, pinned to `node_id` —
    /// the state a job is in right before a node calls Dispatch (and thus
    /// the state ReportResult finds it in for the happy path).
    fn submit_dispatching(jobs: &JobStore, id: &str, node_id: &str) {
        jobs.submit(id).unwrap();
        jobs.transition(
            id,
            Status_::Dispatching,
            TransitionOptions { node_id: Some(node_id.to_string()), ..Default::default() },
        )
        .unwrap();
    }

    #[tokio::test]
    async fn report_result_success_transitions_to_completed() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let server = CoordinatorServer::new(jobs.clone());

        let resp = server
            .report_result(Request::new(JobResult {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                success: true,
                exit_code: 0,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(resp.ok);
        assert_eq!(jobs.get("job-1").unwrap().status(), Status_::Completed);
    }

    #[tokio::test]
    async fn report_result_failure_transitions_to_failed_with_error() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let server = CoordinatorServer::new(jobs.clone());

        server
            .report_result(Request::new(JobResult {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                success: false,
                exit_code: 1,
                error: "boom".into(),
                ..Default::default()
            }))
            .await
            .unwrap();

        let job = jobs.get("job-1").unwrap();
        assert_eq!(job.status(), Status_::Failed);
        assert_eq!(job.error, Some("boom".to_string()));
    }

    #[tokio::test]
    async fn report_result_rejects_node_id_mismatch() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let server = CoordinatorServer::new(jobs.clone());

        let err = server
            .report_result(Request::new(JobResult {
                job_id: "job-1".into(),
                node_id: "node-2".into(),
                success: true,
                ..Default::default()
            }))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        // Rejected before any transition — job is still Dispatching.
        assert_eq!(jobs.get("job-1").unwrap().status(), Status_::Dispatching);
    }

    #[tokio::test]
    async fn report_result_unknown_job_is_not_found() {
        let (_dir, jobs) = open_store();
        let server = CoordinatorServer::new(jobs);

        let err = server
            .report_result(Request::new(JobResult {
                job_id: "missing".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    fn open_audit(dir: &std::path::Path) -> Arc<AuditLogger> {
        let store = Arc::new(helion_persistence::Store::open(dir.join("audit-db")).expect("open"));
        Arc::new(AuditLogger::new(store, None))
    }

    fn open_registry(dir: &std::path::Path) -> Arc<NodeRegistry> {
        Arc::new(
            NodeRegistry::open(dir.join("node-db"), std::time::Duration::from_secs(10))
                .expect("open registry"),
        )
    }

    // ── register ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn register_without_registry_echoes_node_id() {
        let (_dir, jobs) = open_store();
        let server = CoordinatorServer::new(jobs);

        let resp = server
            .register(Request::new(RegisterRequest { node_id: "node-1".into(), ..Default::default() }))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(resp.node_id, "node-1");
    }

    #[tokio::test]
    async fn register_with_registry_records_node_and_echoes_interval() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_jdir, jobs) = open_store();
        let registry = open_registry(dir.path());
        let server = CoordinatorServer::new(jobs).with_registry(registry.clone(), 15);

        let resp = server
            .register(Request::new(RegisterRequest {
                node_id: "node-1".into(),
                address: "10.0.0.1:9090".into(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(resp.node_id, "node-1");
        assert_eq!(resp.heartbeat_interval_seconds, 15);
        assert!(registry.lookup("node-1").is_some());
    }

    #[tokio::test]
    async fn register_rejects_invalid_node_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_jdir, jobs) = open_store();
        let registry = open_registry(dir.path());
        let server = CoordinatorServer::new(jobs).with_registry(registry, 10);

        let err = server
            .register(Request::new(RegisterRequest { node_id: "-bad".into(), ..Default::default() }))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    // ── heartbeat ────────────────────────────────────────────────────

    /// `Request<Streaming<T>>` can't be constructed directly outside the
    /// tonic codegen path — same loopback-gRPC pattern `stream_logs_drains_
    /// and_acks` uses.
    async fn serve_heartbeat(
        server: CoordinatorServer,
    ) -> helion_proto::coordinator_service_client::CoordinatorServiceClient<tonic::transport::Channel>
    {
        use helion_proto::coordinator_service_server::CoordinatorServiceServer;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(CoordinatorServiceServer::new(server))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });

        helion_proto::coordinator_service_client::CoordinatorServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn heartbeat_from_registered_node_is_acked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_jdir, jobs) = open_store();
        let registry = open_registry(dir.path());
        registry.register("node-1", "10.0.0.1:9090", Default::default(), None).unwrap();
        let server = CoordinatorServer::new(jobs).with_registry(registry.clone(), 10);
        let mut client = serve_heartbeat(server).await;

        let msgs = vec![HeartbeatMessage { node_id: "node-1".into(), seq: 1, running_jobs: 2, ..Default::default() }];
        let mut stream = client
            .heartbeat(tokio_stream::iter(msgs))
            .await
            .unwrap()
            .into_inner();

        let ack = stream.message().await.unwrap().unwrap();
        assert_eq!(ack.seq, 1);
        assert_eq!(registry.lookup("node-1").unwrap().running_jobs, 2);
    }

    #[tokio::test]
    async fn heartbeat_from_unregistered_node_terminates_stream() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_jdir, jobs) = open_store();
        let registry = open_registry(dir.path());
        let server = CoordinatorServer::new(jobs).with_registry(registry, 10);
        let mut client = serve_heartbeat(server).await;

        let msgs = vec![HeartbeatMessage { node_id: "nope".into(), seq: 1, ..Default::default() }];
        let mut stream = client
            .heartbeat(tokio_stream::iter(msgs))
            .await
            .unwrap()
            .into_inner();

        let err = stream.message().await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn report_result_node_id_mismatch_logs_security_violation() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let audit = open_audit(dir.path());
        let server = CoordinatorServer::new(jobs).with_audit(audit.clone());

        server
            .report_result(Request::new(JobResult {
                job_id: "job-1".into(),
                node_id: "node-2".into(),
                success: true,
                ..Default::default()
            }))
            .await
            .unwrap_err();

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, helion_audit::EventType::SecurityViolation);
    }

    #[tokio::test]
    async fn report_result_seccomp_error_logs_security_violation() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let audit = open_audit(dir.path());
        let server = CoordinatorServer::new(jobs).with_audit(audit.clone());

        server
            .report_result(Request::new(JobResult {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                success: false,
                error: "Seccomp".into(),
                ..Default::default()
            }))
            .await
            .unwrap();

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, helion_audit::EventType::SecurityViolation);
    }

    #[tokio::test]
    async fn report_result_non_security_error_does_not_audit() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let audit = open_audit(dir.path());
        let server = CoordinatorServer::new(jobs).with_audit(audit.clone());

        server
            .report_result(Request::new(JobResult {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                success: false,
                error: "boom".into(),
                ..Default::default()
            }))
            .await
            .unwrap();

        assert!(audit.query_events(helion_audit::Query::default()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn report_result_completion_notifies_workflow_and_unblocks_downstream() {
        use helion_scheduler::workflow::{Workflow, WorkflowJob};
        use helion_scheduler::workflow_store::WorkflowStore;

        let dir = tempfile::tempdir().expect("tempdir");
        let jobs = Arc::new(JobStore::open(dir.path().join("job-db")).expect("open"));
        let workflows =
            Arc::new(WorkflowStore::open(dir.path().join("wf-db")).expect("open wf store"));

        let wf = Workflow::new(
            "wf-1",
            "pipeline",
            "owner-1",
            50,
            vec![WorkflowJob::new("a"), WorkflowJob::new("b").depends_on(["a"])],
        );
        workflows.submit(wf).unwrap();
        workflows.start("wf-1", &jobs).unwrap();

        jobs.transition(
            "wf-1/a",
            JobStatus::Dispatching,
            TransitionOptions { node_id: Some("node-1".to_string()), ..Default::default() },
        )
        .unwrap();

        let server = CoordinatorServer::new(jobs.clone()).with_workflows(workflows.clone());

        server
            .report_result(Request::new(JobResult {
                job_id: "wf-1/a".into(),
                node_id: "node-1".into(),
                success: true,
                ..Default::default()
            }))
            .await
            .unwrap();

        assert_eq!(workflows.eligible_jobs("wf-1", &jobs), vec!["wf-1/b".to_string()]);
    }

    #[tokio::test]
    async fn report_service_event_without_registry_acks_and_drops() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let server = CoordinatorServer::new(jobs.clone());

        let resp = server
            .report_service_event(Request::new(ServiceEvent {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                ready: true,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(resp.ok);
        // No registry wired, so the job is untouched.
        assert_eq!(jobs.get("job-1").unwrap().status(), Status_::Dispatching);
    }

    #[tokio::test]
    async fn report_service_event_rejects_blank_job_id() {
        let (_dir, jobs) = open_store();
        let server =
            CoordinatorServer::new(jobs).with_services(Arc::new(ServiceRegistry::new()));

        let err = server
            .report_service_event(Request::new(ServiceEvent::default()))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn report_service_event_ready_upserts_registry_and_transitions_serve_ready() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        jobs.transition(
            "job-1",
            Status_::Running,
            TransitionOptions { node_id: Some("node-1".to_string()), ..Default::default() },
        )
        .unwrap();
        let services = Arc::new(ServiceRegistry::new());
        let server = CoordinatorServer::new(jobs.clone()).with_services(services.clone());

        let resp = server
            .report_service_event(Request::new(ServiceEvent {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                node_address: "10.0.0.4".into(),
                port: 8080,
                health_path: "/healthz".into(),
                ready: true,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(resp.ok);
        let endpoint = services.get("job-1").unwrap();
        assert!(endpoint.ready);
        assert_eq!(endpoint.address, "10.0.0.4");
        assert_eq!(endpoint.port, 8080);
        assert_eq!(jobs.get("job-1").unwrap().status(), Status_::ServeReady);
    }

    #[tokio::test]
    async fn report_service_event_unhealthy_upserts_without_transition() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        jobs.transition(
            "job-1",
            Status_::Running,
            TransitionOptions { node_id: Some("node-1".to_string()), ..Default::default() },
        )
        .unwrap();
        let services = Arc::new(ServiceRegistry::new());
        let server = CoordinatorServer::new(jobs.clone()).with_services(services.clone());

        server
            .report_service_event(Request::new(ServiceEvent {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                ready: false,
                consecutive_failures: 3,
                ..Default::default()
            }))
            .await
            .unwrap();

        assert!(!services.get("job-1").unwrap().ready);
        // Not-ready events don't drive any job-status transition.
        assert_eq!(jobs.get("job-1").unwrap().status(), Status_::Running);
    }

    #[tokio::test]
    async fn report_service_event_rejects_node_id_mismatch() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let services = Arc::new(ServiceRegistry::new());
        let server = CoordinatorServer::new(jobs.clone()).with_services(services.clone());

        let err = server
            .report_service_event(Request::new(ServiceEvent {
                job_id: "job-1".into(),
                node_id: "node-2".into(),
                ready: true,
                ..Default::default()
            }))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert!(services.get("job-1").is_none());
    }

    #[tokio::test]
    async fn report_service_event_logs_audit_event() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let audit = open_audit(dir.path());
        let services = Arc::new(ServiceRegistry::new());
        let server = CoordinatorServer::new(jobs)
            .with_services(services)
            .with_audit(audit.clone());

        server
            .report_service_event(Request::new(ServiceEvent {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                ready: false,
                ..Default::default()
            }))
            .await
            .unwrap();

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, helion_audit::EventType::ServiceUnhealthy);
    }

    /// `Request<Streaming<T>>` can't be constructed directly outside the
    /// tonic codegen path, so this exercises `stream_logs` end-to-end over
    /// a real loopback gRPC connection, same pattern as this crate's
    /// `GrpcNodeDispatcher` tests use for `NodeService`.
    #[tokio::test]
    async fn stream_logs_drains_and_acks() {
        use helion_proto::coordinator_service_client::CoordinatorServiceClient;
        use helion_proto::coordinator_service_server::CoordinatorServiceServer;

        let (_dir, jobs) = open_store();
        let server = CoordinatorServer::new(jobs);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(CoordinatorServiceServer::new(server))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });

        let mut client = CoordinatorServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let chunks = vec![
            LogChunk { job_id: "job-1".into(), node_id: "node-1".into(), data: b"out".to_vec(), seq: 1, sent_at: None },
            LogChunk { job_id: "job-1".into(), node_id: "node-1".into(), data: b"err".to_vec(), seq: 2, sent_at: None },
        ];
        let resp = client
            .stream_logs(tokio_stream::iter(chunks))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.ok);
    }
}
