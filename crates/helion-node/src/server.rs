// src/server.rs — implements helion_proto's NodeService. Mirrors
// internal/nodeserver/server.go's `Dispatch`/`Cancel`/`GetMetrics`, minus
// the scope explicitly deferred to Phase-4 follow-ups (see this crate's
// module doc comment in main.rs): GPU device allocation and long-running
// service jobs. A job that needs either is rejected up front with a clear
// error rather than silently dropping the behavior.
//
// ReportResult/StreamLogs (#85) ARE wired here: after a (non-rejected)
// job finishes, `report_result_and_logs` mirrors `server.go`'s
// `reportResult` + the stdout/stderr `StreamLogs` call, best-effort —
// a callback failure is logged and does not change the DispatchAck.
//
// Artifact staging (#84) IS wired here too: a job carrying inputs/
// outputs/working_dir is staged via `staging::Stager` (mirrors
// `server.go`'s "Step 2"), same stager-less-node rejection as the Go
// original. Service jobs and GPU jobs remain deferred since each needs
// its own design pass (see #84's remaining scope).

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use helion_proto::coordinator_service_client::CoordinatorServiceClient;
use helion_proto::node_service_server::NodeService;
use helion_proto::{
    Ack, ArtifactOutput, CancelRequest as PbCancelRequest, DispatchAck, DispatchRequest, Empty,
    JobResult, LogChunk, NodeMetrics,
};
use tonic::transport::Channel;
use tonic::{Request, Response, Status};

use crate::runtime_client::RuntimeClient;
use crate::runtime_proto::{ResourceLimits as RtResourceLimits, RunRequest, RunResponse};
use crate::staging::{ResolvedOutput, Stager};

pub struct Server {
    runtime: RuntimeClient,
    node_id: String,
    running_jobs: AtomicI32,
    total_jobs: AtomicI32,
    coordinator: Option<CoordinatorServiceClient<Channel>>,
    stager: Option<Arc<Stager>>,
}

impl Server {
    pub fn new(runtime_socket: impl Into<String>, node_id: impl Into<String>) -> Self {
        Self {
            runtime: RuntimeClient::new(runtime_socket),
            node_id: node_id.into(),
            running_jobs: AtomicI32::new(0),
            total_jobs: AtomicI32::new(0),
            coordinator: None,
            stager: None,
        }
    }

    /// Attaches a `Stager` used to handle jobs that carry artifact
    /// inputs/outputs. A node started without one rejects such jobs
    /// (mirrors `nodeserver.New`'s nil-stager handling in server.go).
    pub fn with_stager(mut self, stager: Stager) -> Self {
        self.stager = Some(Arc::new(stager));
        self
    }

    /// Attaches a coordinator client used for the post-job ReportResult/
    /// StreamLogs callbacks. `addr` is dialed lazily (mirrors
    /// `grpcclient.New`'s eager-but-cheap dial; `connect_lazy` defers the
    /// actual connection to first use so a coordinator that isn't up yet
    /// doesn't block node-agent startup).
    pub fn with_coordinator(mut self, addr: &str) -> anyhow::Result<Self> {
        let endpoint = if addr.starts_with("http://") || addr.starts_with("https://") {
            addr.to_string()
        } else {
            format!("http://{addr}")
        };
        let channel = Channel::from_shared(endpoint)?.connect_lazy();
        self.coordinator = Some(CoordinatorServiceClient::new(channel));
        Ok(self)
    }

    /// Mirrors `server.go`'s `reportResult` + the unconditional
    /// `StreamLogs` call on the batch-dispatch tail. Best-effort: failures
    /// are logged, never surfaced to the Dispatch caller.
    async fn report_result_and_logs(&self, job_id: &str, result: &RunResponse, outputs: &[ResolvedOutput]) {
        let Some(mut client) = self.coordinator.clone() else {
            return;
        };

        let err_msg = if !result.kill_reason.is_empty() {
            result.kill_reason.clone()
        } else {
            result.error.clone()
        };
        let success = result.exit_code == 0 && result.kill_reason.is_empty();

        if let Err(e) = client
            .report_result(JobResult {
                job_id: job_id.to_string(),
                node_id: self.node_id.clone(),
                success,
                exit_code: result.exit_code,
                error: err_msg,
                runtime: "rust".to_string(),
                outputs: outputs
                    .iter()
                    .map(|o| ArtifactOutput {
                        name: o.name.clone(),
                        uri: o.uri.0.clone(),
                        size: o.size as i64,
                        sha256: o.sha256.clone(),
                        local_path: o.local_path.clone(),
                    })
                    .collect(),
                ..Default::default()
            })
            .await
        {
            tracing::warn!(job_id, error = %e, "ReportResult failed");
        }

        if !result.stdout.is_empty() || !result.stderr.is_empty() {
            let chunks: Vec<LogChunk> = [(&result.stdout, 1u64), (&result.stderr, 2u64)]
                .into_iter()
                .filter(|(data, _)| !data.is_empty())
                .map(|(data, seq)| LogChunk {
                    job_id: job_id.to_string(),
                    node_id: self.node_id.clone(),
                    data: data.clone(),
                    seq,
                    sent_at: None,
                })
                .collect();
            if let Err(e) = client
                .stream_logs(tokio_stream::iter(chunks))
                .await
            {
                tracing::warn!(job_id, error = %e, "StreamLogs failed");
            }
        }
    }

    /// Reports a job that never reached the runtime (e.g. staging
    /// prepare/finalize failed) as a non-zero-exit failure. Mirrors
    /// `server.go`'s `reportResult(..., false, -1, msg, ...)` calls.
    async fn report_failure(&self, job_id: &str, msg: &str) {
        let Some(mut client) = self.coordinator.clone() else {
            return;
        };
        if let Err(e) = client
            .report_result(JobResult {
                job_id: job_id.to_string(),
                node_id: self.node_id.clone(),
                success: false,
                exit_code: -1,
                error: msg.to_string(),
                runtime: "rust".to_string(),
                ..Default::default()
            })
            .await
        {
            tracing::warn!(job_id, error = %e, "ReportResult failed");
        }
    }
}

#[tonic::async_trait]
impl NodeService for Server {
    async fn dispatch(
        &self,
        request: Request<DispatchRequest>,
    ) -> Result<Response<DispatchAck>, Status> {
        let req = request.into_inner();
        if req.job_id.is_empty() {
            return Err(Status::invalid_argument("job_id required"));
        }
        if req.gpus > 0 {
            return Ok(Response::new(reject(
                &req.job_id,
                "node agent does not yet support GPU dispatch (Phase-4 follow-up)",
            )));
        }
        if req.service.is_some() {
            return Ok(Response::new(reject(
                &req.job_id,
                "node agent does not yet support long-running service jobs (Phase-4 follow-up)",
            )));
        }

        self.running_jobs.fetch_add(1, Ordering::SeqCst);
        self.total_jobs.fetch_add(1, Ordering::SeqCst);
        tracing::info!(job_id = %req.job_id, command = %req.command, "job dispatched");

        // Step 2 — stage artifact inputs/outputs. Mirrors server.go: a job
        // with no bindings skips the stager entirely; a stager-less node
        // that receives bindings refuses the job rather than running it
        // blind to its declared I/O.
        let has_bindings = !req.inputs.is_empty() || !req.outputs.is_empty() || !req.working_dir.is_empty();
        let prepared = if has_bindings {
            let Some(stager) = &self.stager else {
                self.running_jobs.fetch_sub(1, Ordering::SeqCst);
                let msg = "node has no artifact stager; job declares inputs/outputs";
                self.report_failure(&req.job_id, msg).await;
                return Ok(Response::new(reject(&req.job_id, msg)));
            };
            match stager.prepare(&req.job_id, &req.working_dir, &req.inputs, &req.outputs).await {
                Ok(p) => Some(p),
                Err(e) => {
                    self.running_jobs.fetch_sub(1, Ordering::SeqCst);
                    let msg = e.to_string();
                    self.report_failure(&req.job_id, &msg).await;
                    return Ok(Response::new(reject(&req.job_id, &msg)));
                }
            }
        } else {
            None
        };

        let mut env = req.env;
        let working_dir = if let Some(p) = &prepared {
            for (k, v) in &p.env_additions {
                env.insert(k.clone(), v.clone());
            }
            p.working_dir.to_string_lossy().into_owned()
        } else {
            req.working_dir
        };

        let run_req = RunRequest {
            job_id: req.job_id.clone(),
            command: req.command,
            args: req.args,
            env,
            timeout_seconds: req.timeout_seconds,
            limits: req.limits.map(|l| RtResourceLimits {
                memory_bytes: l.memory_bytes,
                cpu_quota_us: l.cpu_quota_us,
                cpu_period_us: l.cpu_period_us,
            }),
            working_dir,
            is_service: false,
        };

        let result = self.runtime.run(run_req).await;
        self.running_jobs.fetch_sub(1, Ordering::SeqCst);

        // Finalize runs on both success and failure so the working
        // directory is always cleaned up; it only uploads outputs when
        // the runtime call succeeded with a clean exit.
        let mut outputs = Vec::new();
        if let Some(p) = prepared {
            let stager = self.stager.as_ref().expect("prepared implies stager");
            let run_succeeded = matches!(&result, Ok(r) if r.error.is_empty());
            match stager.finalize(p, run_succeeded).await {
                Ok(resolved) => outputs = resolved,
                Err(e) => {
                    tracing::error!(job_id = %req.job_id, error = %e, "staging finalize");
                    let msg = e.to_string();
                    self.report_failure(&req.job_id, &msg).await;
                    return Ok(Response::new(reject(&req.job_id, &msg)));
                }
            }
        }

        match result {
            Ok(resp) if resp.error.is_empty() => {
                self.report_result_and_logs(&req.job_id, &resp, &outputs).await;
                Ok(Response::new(DispatchAck { job_id: req.job_id, accepted: true, error: String::new() }))
            }
            Ok(resp) => {
                self.report_result_and_logs(&req.job_id, &resp, &outputs).await;
                Ok(Response::new(reject(&req.job_id, &resp.error)))
            }
            Err(e) => Ok(Response::new(reject(&req.job_id, &format!("runtime dispatch failed: {e:#}")))),
        }
    }

    async fn cancel(&self, request: Request<PbCancelRequest>) -> Result<Response<Ack>, Status> {
        let req = request.into_inner();
        match self.runtime.cancel(&req.job_id).await {
            Ok(resp) if resp.ok => Ok(Response::new(Ack { ok: true })),
            Ok(resp) => Err(Status::failed_precondition(resp.error)),
            Err(e) => Err(Status::internal(format!("runtime cancel failed: {e:#}"))),
        }
    }

    async fn get_metrics(&self, _request: Request<Empty>) -> Result<Response<NodeMetrics>, Status> {
        Ok(Response::new(NodeMetrics {
            node_id: self.node_id.clone(),
            running_jobs: self.running_jobs.load(Ordering::SeqCst),
            total_jobs: self.total_jobs.load(Ordering::SeqCst),
            cpu_percent: 0.0,
            mem_percent: 0.0,
            uptime_seconds: 0,
        }))
    }
}

fn reject(job_id: &str, error: &str) -> DispatchAck {
    DispatchAck { job_id: job_id.to_string(), accepted: false, error: error.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_proto::ServiceSpec;
    use tonic::Request;

    #[tokio::test]
    async fn dispatch_rejects_empty_job_id() {
        let server = Server::new("/nonexistent.sock", "node-1");
        let err = server
            .dispatch(Request::new(DispatchRequest { job_id: String::new(), ..Default::default() }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn dispatch_rejects_gpu_jobs() {
        let server = Server::new("/nonexistent.sock", "node-1");
        let ack = server
            .dispatch(Request::new(DispatchRequest { job_id: "j1".into(), gpus: 1, ..Default::default() }))
            .await
            .unwrap()
            .into_inner();
        assert!(!ack.accepted);
        assert!(ack.error.contains("GPU"));
    }

    #[tokio::test]
    async fn dispatch_rejects_service_jobs() {
        let server = Server::new("/nonexistent.sock", "node-1");
        let ack = server
            .dispatch(Request::new(DispatchRequest {
                job_id: "j1".into(),
                service: Some(ServiceSpec { port: 8080, health_path: "/healthz".into(), health_initial_ms: 0 }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!ack.accepted);
        assert!(ack.error.contains("service"));
    }

    #[tokio::test]
    async fn dispatch_rejects_artifact_jobs_without_stager() {
        let server = Server::new("/nonexistent.sock", "node-1");
        let ack = server
            .dispatch(Request::new(DispatchRequest {
                job_id: "j1".into(),
                inputs: vec![helion_proto::ArtifactBinding {
                    name: "DATA".into(),
                    uri: "file:///does/not/matter".into(),
                    local_path: "in/data".into(),
                    sha256: String::new(),
                }],
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!ack.accepted);
        assert!(ack.error.contains("no artifact stager"));
    }

    #[tokio::test]
    async fn dispatch_stages_inputs_and_outputs_with_stager() {
        use crate::staging::Stager;
        use helion_artifacts::{LocalStore, Store};

        let artifacts_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(artifacts_dir.path().to_str().unwrap()).await.unwrap();

        // Seed an input artifact the job will download.
        let mut payload = std::io::Cursor::new(b"training-data".to_vec());
        let input_uri = store
            .put("seed/train.bin", &mut payload, Some(13))
            .await
            .unwrap();

        let stager = Stager::new(
            std::sync::Arc::new(store),
            work_dir.path().to_path_buf(),
            false,
        );
        let server = Server::new("/nonexistent.sock", "node-1").with_stager(stager);

        let ack = server
            .dispatch(Request::new(DispatchRequest {
                job_id: "j1".into(),
                command: "/bin/echo".into(),
                inputs: vec![helion_proto::ArtifactBinding {
                    name: "DATA".into(),
                    uri: input_uri.0,
                    local_path: "in/train.bin".into(),
                    sha256: String::new(),
                }],
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        // The runtime socket doesn't exist, so the run itself fails — but
        // staging must have happened (and cleaned up) before that point,
        // not silently rejected for "no stager".
        assert!(!ack.error.contains("no artifact stager"));
        assert!(ack.error.contains("runtime dispatch failed"));
    }

    #[tokio::test]
    async fn dispatch_surfaces_runtime_connect_failure() {
        let server = Server::new("/nonexistent.sock", "node-1");
        let ack = server
            .dispatch(Request::new(DispatchRequest { job_id: "j1".into(), command: "/bin/echo".into(), ..Default::default() }))
            .await
            .unwrap()
            .into_inner();
        assert!(!ack.accepted);
        assert!(ack.error.contains("runtime dispatch failed"));
    }

    #[tokio::test]
    async fn get_metrics_reports_zero_when_idle() {
        let server = Server::new("/nonexistent.sock", "node-1");
        let metrics = server.get_metrics(Request::new(Empty {})).await.unwrap().into_inner();
        assert_eq!(metrics.node_id, "node-1");
        assert_eq!(metrics.running_jobs, 0);
        assert_eq!(metrics.total_jobs, 0);
    }

    /// Captures every `ReportResult`/`StreamLogs` call it receives so
    /// `report_result_and_logs`'s mapping (success/error/kill_reason ->
    /// `JobResult`, stdout/stderr -> `LogChunk`s) can be asserted against,
    /// same loopback-gRPC pattern `helion-api`'s dispatcher tests use.
    struct RecordingCoordinator {
        results: std::sync::Mutex<Vec<JobResult>>,
        log_chunks: std::sync::Mutex<Vec<LogChunk>>,
    }

    #[tonic::async_trait]
    impl helion_proto::coordinator_service_server::CoordinatorService for RecordingCoordinator {
        async fn register(
            &self,
            _request: Request<helion_proto::RegisterRequest>,
        ) -> Result<Response<helion_proto::RegisterResponse>, Status> {
            unimplemented!()
        }

        type HeartbeatStream = std::pin::Pin<
            Box<dyn tonic::codegen::tokio_stream::Stream<Item = Result<helion_proto::HeartbeatAck, Status>> + Send>,
        >;

        async fn heartbeat(
            &self,
            _request: Request<tonic::Streaming<helion_proto::HeartbeatMessage>>,
        ) -> Result<Response<Self::HeartbeatStream>, Status> {
            unimplemented!()
        }

        async fn report_result(&self, request: Request<JobResult>) -> Result<Response<Ack>, Status> {
            self.results.lock().unwrap().push(request.into_inner());
            Ok(Response::new(Ack { ok: true }))
        }

        async fn stream_logs(
            &self,
            request: Request<tonic::Streaming<LogChunk>>,
        ) -> Result<Response<Ack>, Status> {
            let mut stream = request.into_inner();
            while let Some(chunk) = stream.message().await? {
                self.log_chunks.lock().unwrap().push(chunk);
            }
            Ok(Response::new(Ack { ok: true }))
        }

        async fn report_service_event(
            &self,
            _request: Request<helion_proto::ServiceEvent>,
        ) -> Result<Response<Ack>, Status> {
            unimplemented!()
        }
    }

    async fn spawn_recording_coordinator() -> (std::net::SocketAddr, std::sync::Arc<RecordingCoordinator>) {
        use helion_proto::coordinator_service_server::CoordinatorServiceServer;

        let coordinator = std::sync::Arc::new(RecordingCoordinator {
            results: std::sync::Mutex::new(Vec::new()),
            log_chunks: std::sync::Mutex::new(Vec::new()),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        let served = coordinator.clone();
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(CoordinatorServiceServer::from_arc(served))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        (addr, coordinator)
    }

    #[tokio::test]
    async fn report_result_and_logs_reports_success_and_streams_output() {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let server = Server::new("/nonexistent.sock", "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();

        server
            .report_result_and_logs(
                "job-1",
                &RunResponse {
                    job_id: "job-1".into(),
                    exit_code: 0,
                    stdout: b"hello".to_vec(),
                    stderr: Vec::new(),
                    error: String::new(),
                    kill_reason: String::new(),
                },
                &[],
            )
            .await;

        let results = coordinator.results.lock().unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        assert_eq!(results[0].node_id, "node-1");
        assert_eq!(results[0].runtime, "rust");

        let chunks = coordinator.log_chunks.lock().unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].data, b"hello");
    }

    #[tokio::test]
    async fn report_result_and_logs_prefers_kill_reason_as_error() {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let server = Server::new("/nonexistent.sock", "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();

        server
            .report_result_and_logs(
                "job-1",
                &RunResponse {
                    job_id: "job-1".into(),
                    exit_code: -1,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    error: "exec failed".into(),
                    kill_reason: "OOMKilled".into(),
                },
                &[],
            )
            .await;

        let results = coordinator.results.lock().unwrap();
        assert_eq!(results.len(), 1);
        assert!(!results[0].success);
        assert_eq!(results[0].error, "OOMKilled");
    }
}
