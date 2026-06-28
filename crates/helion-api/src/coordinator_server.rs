//! Coordinator-side `CoordinatorService` gRPC server. Mirrors the
//! `ReportResult`/`StreamLogs` half of `internal/grpcserver/handlers.go` —
//! the node->coordinator callbacks a node agent makes after a job
//! finishes (issue #85).
//!
//! `Register`/`Heartbeat`/`ReportServiceEvent` are a different phase's
//! scope (node registration/cert issuance and the heartbeat loop aren't
//! ported yet) and return `Status::unimplemented` here rather than being
//! silently dropped.
//!
//! Also deferred, tracked by the Phase-4 follow-ups already filed:
//! artifact-output attestation and `Runtime` stamping on `TransitionOptions`
//! (#84 — staging isn't ported, so nodes can't report outputs yet),
//! security-violation auditing for Seccomp/OOMKilled errors, and durable
//! log storage / dashboard websocket fan-out for `StreamLogs` (#86 — no
//! `internal/api` REST/WebSocket surface exists in Rust yet to fan out to).
//! `StreamLogs` here drains and acks the stream so a node's call doesn't
//! fail, without yet persisting chunks anywhere.

use std::sync::Arc;

use helion_proto::coordinator_service_server::CoordinatorService;
use helion_proto::{
    Ack, HeartbeatAck, HeartbeatMessage, JobResult, LogChunk, RegisterRequest, RegisterResponse,
    ServiceEvent,
};
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::{JobStore, JobStoreError, TransitionOptions};
use tonic::{Request, Response, Status, Streaming};

pub struct CoordinatorServer {
    jobs: Arc<JobStore>,
}

impl CoordinatorServer {
    pub fn new(jobs: Arc<JobStore>) -> Self {
        Self { jobs }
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
        _request: Request<RegisterRequest>,
    ) -> Result<Response<RegisterResponse>, Status> {
        Err(Status::unimplemented(
            "node registration is a separate rust-rewrite follow-up",
        ))
    }

    type HeartbeatStream =
        std::pin::Pin<Box<dyn tonic::codegen::tokio_stream::Stream<Item = Result<HeartbeatAck, Status>> + Send>>;

    async fn heartbeat(
        &self,
        _request: Request<Streaming<HeartbeatMessage>>,
    ) -> Result<Response<Self::HeartbeatStream>, Status> {
        Err(Status::unimplemented(
            "node heartbeat is a separate rust-rewrite follow-up",
        ))
    }

    /// Mirrors `Server.ReportResult`: pins the reporting node, runs the
    /// dispatching->running waypoint transition the state machine requires
    /// before landing on a terminal status, then completed/failed, then
    /// gives the job a chance to retry before acking.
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

        // Give the job a chance to go back to Pending before this result
        // is treated as final — a retried job should not be reported as
        // permanently failed.
        self.jobs
            .retry_if_eligible(&result.job_id, rand::random());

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

    async fn report_service_event(
        &self,
        _request: Request<ServiceEvent>,
    ) -> Result<Response<Ack>, Status> {
        Err(Status::unimplemented(
            "service-event reporting is a separate rust-rewrite follow-up",
        ))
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
