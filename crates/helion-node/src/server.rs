// src/server.rs — implements helion_proto's NodeService. Mirrors
// internal/nodeserver/server.go's `Dispatch`/`Cancel`/`GetMetrics`, minus
// the scope explicitly deferred to Phase-4 follow-ups (see this crate's
// module doc comment in main.rs): artifact staging, GPU device
// allocation, long-running service jobs, and the ReportResult/StreamLogs
// callbacks to the coordinator. A job that needs any of those is
// rejected up front with a clear error rather than silently dropping the
// behavior.

use std::sync::atomic::{AtomicI32, Ordering};

use helion_proto::node_service_server::NodeService;
use helion_proto::{
    Ack, CancelRequest as PbCancelRequest, DispatchAck, DispatchRequest, Empty, NodeMetrics,
};
use tonic::{Request, Response, Status};

use crate::runtime_client::RuntimeClient;
use crate::runtime_proto::{ResourceLimits as RtResourceLimits, RunRequest};

pub struct Server {
    runtime: RuntimeClient,
    node_id: String,
    running_jobs: AtomicI32,
    total_jobs: AtomicI32,
}

impl Server {
    pub fn new(runtime_socket: impl Into<String>, node_id: impl Into<String>) -> Self {
        Self {
            runtime: RuntimeClient::new(runtime_socket),
            node_id: node_id.into(),
            running_jobs: AtomicI32::new(0),
            total_jobs: AtomicI32::new(0),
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
        if !req.inputs.is_empty() || !req.outputs.is_empty() {
            return Ok(Response::new(reject(
                &req.job_id,
                "node agent does not yet support artifact-bound jobs (Phase-4 follow-up)",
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

        let run_req = RunRequest {
            job_id: req.job_id.clone(),
            command: req.command,
            args: req.args,
            env: req.env,
            timeout_seconds: req.timeout_seconds,
            limits: req.limits.map(|l| RtResourceLimits {
                memory_bytes: l.memory_bytes,
                cpu_quota_us: l.cpu_quota_us,
                cpu_period_us: l.cpu_period_us,
            }),
            working_dir: req.working_dir,
            is_service: false,
        };

        let result = self.runtime.run(run_req).await;
        self.running_jobs.fetch_sub(1, Ordering::SeqCst);

        match result {
            Ok(resp) if resp.error.is_empty() => {
                Ok(Response::new(DispatchAck { job_id: req.job_id, accepted: true, error: String::new() }))
            }
            Ok(resp) => Ok(Response::new(reject(&req.job_id, &resp.error))),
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
}
