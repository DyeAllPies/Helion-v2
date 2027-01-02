// src/server.rs — implements helion_proto's NodeService. Mirrors
// internal/nodeserver/server.go's `Dispatch`/`Cancel`/`GetMetrics`.
//
// Long-running service jobs (#102, feature 17) ARE wired here: mirrors
// `server.go`'s `runAndReportService`/`probeService` split — the
// Dispatch RPC ACKs immediately for a job carrying a `ServiceSpec`
// (`rt.Run` never returns on its own for a service, and the
// coordinator's dial is timeout-bounded), while the subprocess and its
// health-prober (service_probe.rs) continue in a detached `tokio::spawn`
// task. Unlike the Go reference's two independent goroutines (one of
// which runs on a never-cancelled `context.Background()` and so outlives
// the job indefinitely), the spawned task here owns both halves and
// signals the prober to stop via a oneshot channel once the run
// completes — no orphaned probe loop.
//
// ReportResult/StreamLogs (#85) ARE wired here: after a job that reached
// the runtime finishes, `report_result_and_logs` mirrors `server.go`'s
// stdout/stderr `StreamLogs` call followed by `reportResult`, best-effort —
// a callback failure is logged and does not change the DispatchAck. The
// output goes first (#254): the report may retry the job, which unpins it
// and gets its output refused.
//
// Artifact staging (#84) IS wired here too: a job carrying inputs/
// outputs/working_dir is staged via `staging::Stager` (mirrors
// `server.go`'s "Step 2"), same stager-less-node rejection as the Go
// original.
//
// GPU device allocation (#101) IS wired here: mirrors rust_client.go's
// CUDA_VISIBLE_DEVICES policy — a GPU job claims indices from `gpu::
// GpuAllocator` before dispatch, a CPU job on a GPU-equipped node gets
// CUDA_VISIBLE_DEVICES="" stamped (so it can't see devices it was never
// granted), and a CPU-only node leaves the env untouched. Unlike the Go
// reference's manual `defer Release`, the claim is a `gpu::Lease` whose
// `Drop` releases it — the lease is held through the runtime call and
// finalize, and released before the result is reported.
//
// A job runs in its own task, not in the Dispatch request's future: tonic
// drops that future when the caller goes away, which would free the workdir
// and GPU lease under a live job and report nothing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use helion_proto::coordinator_service_client::CoordinatorServiceClient;
use helion_proto::node_service_server::NodeService;
use helion_proto::{
    Ack, ArtifactOutput, CancelRequest as PbCancelRequest, DispatchAck, DispatchRequest, Empty,
    JobResult, JobUsage, LogChunk, NodeMetrics,
};
use tonic::transport::Channel;
use tonic::{Request, Response, Status};

use crate::gpu::{visible_devices_env, with_cuda_visible_devices, GpuAllocator, Lease};
use crate::runtime_client::RuntimeClient;
use crate::runtime_proto::{ResourceLimits as RtResourceLimits, RunRequest, RunResponse};
use crate::service_probe::probe_service;
use crate::staging::{Prepared, ResolvedOutput, Stager};

/// Bound on `StreamLogs`. The result waits behind the send and the
/// coordinator channel has no request timeout, so without it a hung stream
/// would hold the result for ever.
#[cfg(not(test))]
const LOG_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(test)]
const LOG_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How often a cancelled run is told to stop again until it ends.
const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(200);

#[derive(Clone)]
pub struct Server {
    runtime: RuntimeClient,
    node_id: String,
    address: String,
    running_jobs: Arc<AtomicI32>,
    total_jobs: Arc<AtomicI32>,
    coordinator: Option<CoordinatorServiceClient<Channel>>,
    stager: Option<Arc<Stager>>,
    gpus: Arc<GpuAllocator>,
    /// Ids of the jobs running on this node, each held by a `RunningId`.
    running_ids: RunningIds,
}

/// Per job id: the `run_id` of the run that holds it (0 = not given), whether
/// a duplicate Dispatch was accepted for it, and whether it was cancelled.
type RunningIds = Arc<Mutex<HashMap<String, (i64, bool, Arc<AtomicBool>)>>>;

/// What `Server::claim` found for a job id.
enum Claim {
    /// The id was free and is now held.
    New(RunningId),
    /// The same run holds it, or one side gave no `run_id` to tell by.
    Duplicate,
    /// A different run of the job holds it.
    OtherRun,
}

/// A claim on a job id, given up on drop.
struct RunningId {
    ids: RunningIds,
    /// `None` once `release` has given the claim up.
    id: Option<String>,
    /// Set by a Cancel for this job while the claim is held.
    cancelled: Arc<AtomicBool>,
}

impl RunningId {
    /// Gives the claim up; true if a duplicate was accepted while it was held.
    fn release(mut self) -> bool {
        let Some(id) = self.id.take() else {
            return false;
        };
        let removed = self.ids.lock().unwrap().remove(&id);
        matches!(removed, Some((_, true, _)))
    }
}

impl Drop for RunningId {
    fn drop(&mut self) {
        // A released claim must not remove again: a retry may hold the id.
        if let Some(id) = &self.id {
            self.ids.lock().unwrap().remove(id);
        }
    }
}

impl Server {
    pub fn new(runtime_socket: impl Into<String>, node_id: impl Into<String>) -> Self {
        Self {
            runtime: RuntimeClient::new(runtime_socket),
            node_id: node_id.into(),
            address: String::new(),
            running_jobs: Arc::new(AtomicI32::new(0)),
            total_jobs: Arc::new(AtomicI32::new(0)),
            coordinator: None,
            stager: None,
            gpus: Arc::new(GpuAllocator::new(0)),
            running_ids: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Claims `job_id` for the run `run_id`. A second run would share the
    /// first's GPU release and cancel entry, so the caller starts nothing
    /// unless the claim is `New`.
    ///
    /// A `Duplicate` is still acked `accepted: true`: the coordinator sends a
    /// job again after a broken call or a restart, a refusal would fail a job
    /// still `Dispatching`, and the live run's result would then be refused.
    /// That accepted duplicate is recorded on the id, so the run knows to
    /// report its failure.
    ///
    /// `OtherRun` is refused: the job was run again while an earlier run is
    /// still going here, and accepting it would record the old run's result
    /// for the new one.
    fn claim(&self, job_id: &str, run_id: i64) -> Claim {
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut ids = self.running_ids.lock().unwrap();
            if let Some((held, duplicate_accepted, _)) = ids.get_mut(job_id) {
                if *held != 0 && run_id != 0 && *held != run_id {
                    return Claim::OtherRun;
                }
                *duplicate_accepted = true;
                return Claim::Duplicate;
            }
            ids.insert(job_id.to_string(), (run_id, false, cancelled.clone()));
        }
        Claim::New(RunningId {
            ids: self.running_ids.clone(),
            id: Some(job_id.to_string()),
            cancelled,
        })
    }

    /// Sets the total whole GPUs available on this node. 0 (the default
    /// from `new`) means CPU-only — any job requesting GPUs is rejected.
    /// Must match the capacity the coordinator's scheduler believes this
    /// node has (mirrors `rust_client.NewRustClientWithGPUs`).
    pub fn with_total_gpus(mut self, total_gpus: u32) -> Self {
        self.gpus = Arc::new(GpuAllocator::new(total_gpus));
        self
    }

    /// Attaches the node's externally-reachable "host:port" address,
    /// forwarded on every `ServiceEvent` so the coordinator's
    /// `/api/services/{id}` lookup can build the upstream URL. Mirrors
    /// `server.go`'s `SetAdvertiseAddress`.
    pub fn with_advertise_address(mut self, address: impl Into<String>) -> Self {
        self.address = address.into();
        self
    }

    /// Attaches a `Stager` used to handle jobs that carry artifact
    /// inputs/outputs. A node started without one rejects such jobs
    /// (mirrors `nodeserver.New`'s nil-stager handling in server.go).
    pub fn with_stager(mut self, stager: impl Into<Arc<Stager>>) -> Self {
        self.stager = Some(stager.into());
        self
    }

    /// Attaches a coordinator client used for the post-job ReportResult/
    /// StreamLogs callbacks. `addr` is dialed lazily (mirrors
    /// `grpcclient.New`'s eager-but-cheap dial; `connect_lazy` defers the
    /// actual connection to first use so a coordinator that isn't up yet
    /// doesn't block node-agent startup).
    ///
    /// Plaintext-only: `main.rs` builds its real (mTLS) client itself and
    /// injects it via `with_coordinator_client` instead. Kept as a
    /// test-only helper for the loopback-gRPC tests below, which don't
    /// need TLS.
    #[cfg(test)]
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

    /// Attaches an already-built coordinator client — used by `main.rs` to
    /// inject the mTLS-configured client it registered/heartbeats with, so
    /// the post-job callback path (`ReportResult`/`StreamLogs`/
    /// `ReportServiceEvent`) reuses the same authenticated channel instead
    /// of dialing a second, unauthenticated one.
    pub fn with_coordinator_client(mut self, client: CoordinatorServiceClient<Channel>) -> Self {
        self.coordinator = Some(client);
        self
    }

    /// Exposes the running-jobs counter so the heartbeat loop can report
    /// live load without borrowing `&self` across the loop's lifetime.
    pub fn running_jobs_handle(&self) -> Arc<AtomicI32> {
        self.running_jobs.clone()
    }

    /// Exposes the GPU allocator so the heartbeat loop can report live
    /// `gpus_in_use` without borrowing `&self` across the loop's lifetime.
    pub fn gpu_allocator_handle(&self) -> Arc<GpuAllocator> {
        self.gpus.clone()
    }

    /// Mirrors `server.go`'s `StreamLogs` call + `reportResult` on the
    /// batch-dispatch tail, output first. `claim` is held until the output
    /// is sent. Best-effort: failures are logged, never surfaced to the
    /// Dispatch caller. Thin wrapper over the free function so the
    /// (detached, `'static`) service-job background task can call the same
    /// logic without borrowing `&self`.
    async fn report_result_and_logs(
        &self,
        job_id: &str,
        run_id: i64,
        result: &RunResponse,
        outputs: &[ResolvedOutput],
        claim: Option<RunningId>,
    ) {
        report_result_and_logs_with(
            &self.coordinator,
            &self.node_id,
            job_id,
            run_id,
            result,
            outputs,
            claim,
        )
        .await
    }

    /// Reports a job that never reached the runtime (e.g. staging
    /// prepare/finalize failed) as a non-zero-exit failure. Mirrors
    /// `server.go`'s `reportResult(..., false, -1, msg, ...)` calls. Thin
    /// wrapper, same reason as `report_result_and_logs`.
    async fn report_failure(&self, job_id: &str, msg: &str) {
        report_failure_with(&self.coordinator, &self.node_id, job_id, msg).await
    }
}

async fn report_result_and_logs_with(
    coordinator: &Option<CoordinatorServiceClient<Channel>>,
    node_id: &str,
    job_id: &str,
    run_id: i64,
    result: &RunResponse,
    outputs: &[ResolvedOutput],
    claim: Option<RunningId>,
) {
    // The output goes first, since the report may retry the job, which
    // unpins it. The claim is held over the send so a re-sent Dispatch
    // starts nothing, and is free before the report, which may bring the
    // retried job straight back.
    send_logs_with(coordinator, node_id, job_id, run_id, result).await;
    drop(claim);
    report_result_with(coordinator, node_id, job_id, result, outputs).await;
}

/// Sends a run's stdout/stderr, giving up after `LOG_SEND_TIMEOUT`.
/// Best-effort: a failed send is logged, and the caller still reports.
async fn send_logs_with(
    coordinator: &Option<CoordinatorServiceClient<Channel>>,
    node_id: &str,
    job_id: &str,
    run_id: i64,
    result: &RunResponse,
) {
    let Some(mut client) = coordinator.clone() else {
        return;
    };
    if result.stdout.is_empty() && result.stderr.is_empty() {
        return;
    }
    let chunks: Vec<LogChunk> = [(&result.stdout, 1u64), (&result.stderr, 2u64)]
        .into_iter()
        .filter(|(data, _)| !data.is_empty())
        .map(|(data, seq)| LogChunk {
            job_id: job_id.to_string(),
            node_id: node_id.to_string(),
            data: data.clone(),
            seq,
            run_id,
            sent_at: None,
        })
        .collect();
    let send = client.stream_logs(tokio_stream::iter(chunks));
    match tokio::time::timeout(LOG_SEND_TIMEOUT, send).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(job_id, error = %e, "StreamLogs failed"),
        Err(_) => tracing::warn!(
            job_id,
            "StreamLogs timed out; reporting the result without it"
        ),
    }
}

/// Whether the run succeeded, the only case in which its outputs are
/// uploaded. A job that ran and failed has an empty `error`, and looking
/// for its outputs would replace its exit code and kill reason with a
/// staging error.
fn succeeded(run: &RunResponse) -> bool {
    run.error.is_empty() && run.exit_code == 0 && run.kill_reason.is_empty()
}

/// Sends a run's `ReportResult`. No timeout: cutting it off would lose the
/// result.
async fn report_result_with(
    coordinator: &Option<CoordinatorServiceClient<Channel>>,
    node_id: &str,
    job_id: &str,
    result: &RunResponse,
    outputs: &[ResolvedOutput],
) {
    let Some(mut client) = coordinator.clone() else {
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
            node_id: node_id.to_string(),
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
            usage: result.usage.as_ref().and_then(to_coordinator_usage),
            ..Default::default()
        })
        .await
    {
        tracing::warn!(job_id, error = %e, "ReportResult failed");
    }
}

/// Copy the runtime's usage into the coordinator message. Only values whose
/// reported flag is true are copied; an unreported field stays 0 with its
/// flag false. Neither flag set yields no message, i.e. "not reported".
fn to_coordinator_usage(u: &crate::runtime_proto::JobUsage) -> Option<JobUsage> {
    if !u.memory_reported && !u.cpu_reported {
        return None;
    }
    Some(JobUsage {
        memory_reported: u.memory_reported,
        peak_memory_bytes: if u.memory_reported {
            u.peak_memory_bytes
        } else {
            0
        },
        cpu_reported: u.cpu_reported,
        cpu_time_us: if u.cpu_reported { u.cpu_time_us } else { 0 },
    })
}

async fn report_failure_with(
    coordinator: &Option<CoordinatorServiceClient<Channel>>,
    node_id: &str,
    job_id: &str,
    msg: &str,
) {
    let Some(mut client) = coordinator.clone() else {
        return;
    };
    if let Err(e) = client
        .report_result(JobResult {
            job_id: job_id.to_string(),
            node_id: node_id.to_string(),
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

/// Runs `req` on the runtime unless it is cancelled first. A Cancel can land
/// while inputs are still staging, or before the runtime has registered the
/// run, and then finds nothing to stop; so the flag is checked before the
/// call, and the runtime is told again on every `CANCEL_POLL` until the run
/// ends.
async fn run_cancellable(
    runtime: &RuntimeClient,
    req: RunRequest,
    cancelled: &AtomicBool,
) -> anyhow::Result<RunResponse> {
    if cancelled.load(Ordering::SeqCst) {
        return Ok(RunResponse {
            job_id: req.job_id,
            exit_code: -1,
            error: "cancelled before start".to_string(),
            ..Default::default()
        });
    }
    let job_id = req.job_id.clone();
    let run = runtime.run(req);
    tokio::pin!(run);
    let mut poll = tokio::time::interval(CANCEL_POLL);
    loop {
        tokio::select! {
            result = &mut run => return result,
            _ = poll.tick() => {
                if cancelled.load(Ordering::SeqCst) {
                    let _ = runtime.cancel(&job_id).await;
                }
            }
        }
    }
}

/// The service-job background runner spawned by `run_job` when a
/// request carries a `ServiceSpec`. Mirrors `server.go`'s
/// `runAndReportService`: runtime.run -> stager.finalize -> report,
/// the same tail as `run_job`'s batch path. Fires `done` once
/// the subprocess exits so `probe_service`'s loop (spawned alongside
/// this task by `run_job`) stops rather than probing a dead service
/// forever.
#[allow(clippy::too_many_arguments)]
async fn run_and_report_service(
    runtime: RuntimeClient,
    coordinator: Option<CoordinatorServiceClient<Channel>>,
    node_id: String,
    stager: Option<Arc<Stager>>,
    running_jobs: Arc<AtomicI32>,
    job_id: String,
    run_id: i64,
    run_req: RunRequest,
    prepared: Option<Prepared>,
    gpu_lease: Option<Lease>,
    claim: RunningId,
    done: tokio::sync::oneshot::Sender<()>,
) {
    let result = run_cancellable(&runtime, run_req, &claim.cancelled).await;
    running_jobs.fetch_sub(1, Ordering::SeqCst);
    let _ = done.send(());

    // Finalize runs either way so the working directory is cleaned up; it
    // uploads outputs only when `succeeded` holds.
    let mut outputs = Vec::new();
    if let Some(p) = prepared {
        let Some(stager) = &stager else {
            tracing::error!(job_id = %job_id, "staging finalize (service): stager missing for prepared job");
            return;
        };
        let run_succeeded = matches!(&result, Ok(r) if succeeded(r));
        match stager.finalize(p, run_succeeded).await {
            Ok(resolved) => outputs = resolved,
            Err(e) => {
                tracing::error!(job_id = %job_id, error = %e, "staging finalize (service)");
                drop(gpu_lease);
                // A failed upload fails the attempt, so its output is kept
                // like any other's.
                if let Ok(resp) = &result {
                    send_logs_with(&coordinator, &node_id, &job_id, run_id, resp).await;
                }
                drop(claim);
                report_failure_with(&coordinator, &node_id, &job_id, &e.to_string()).await;
                return;
            }
        }
    }

    // The device goes before the report, and so does the claim in each arm:
    // the coordinator may re-send a retried job as soon as it reads the
    // result.
    drop(gpu_lease);

    match result {
        Ok(resp) => {
            tracing::info!(
                job_id = %job_id,
                exit_code = resp.exit_code,
                kill_reason = %resp.kill_reason,
                "service job finished"
            );
            report_result_and_logs_with(
                &coordinator,
                &node_id,
                &job_id,
                run_id,
                &resp,
                &outputs,
                Some(claim),
            )
            .await;
        }
        Err(e) => {
            tracing::error!(job_id = %job_id, error = %format!("{e:#}"), "runtime error (service)");
            drop(claim);
            report_failure_with(
                &coordinator,
                &node_id,
                &job_id,
                &format!("runtime dispatch failed: {e:#}"),
            )
            .await;
        }
    }
}

impl Server {
    /// Runs one claimed job from staging to report and returns its ack.
    /// `caller` is closed once the Dispatch request has been dropped.
    async fn run_job(
        self,
        req: DispatchRequest,
        claim: RunningId,
        caller: &tokio::sync::oneshot::Sender<DispatchAck>,
    ) -> DispatchAck {
        let run_id = req.run_id;
        // Step 2 — stage artifact inputs/outputs. Mirrors server.go: a job
        // with no bindings skips the stager entirely; a stager-less node
        // that receives bindings refuses the job rather than running it
        // blind to its declared I/O.
        let has_bindings =
            !req.inputs.is_empty() || !req.outputs.is_empty() || !req.working_dir.is_empty();
        let prepared = if has_bindings {
            let Some(stager) = &self.stager else {
                self.running_jobs.fetch_sub(1, Ordering::SeqCst);
                let msg = "node has no artifact stager; job declares inputs/outputs";
                drop(claim);
                self.report_failure(&req.job_id, msg).await;
                return reject(&req.job_id, msg);
            };
            match stager
                .prepare(&req.job_id, &req.working_dir, &req.inputs, &req.outputs)
                .await
            {
                Ok(p) => Some(p),
                Err(e) => {
                    self.running_jobs.fetch_sub(1, Ordering::SeqCst);
                    let msg = e.to_string();
                    drop(claim);
                    self.report_failure(&req.job_id, &msg).await;
                    return reject(&req.job_id, &msg);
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

        // CUDA_VISIBLE_DEVICES policy mirrors rust_client.go's Run exactly:
        //   - GPU job: claim indices from the allocator, stamp the
        //     comma-separated assignment. The lease is held through the
        //     runtime call and finalize, then released before the report.
        //   - CPU job on a GPU-equipped node: stamp "" so the subprocess
        //     can't see devices the allocator never handed it — without
        //     this hide, a CPU job supplying its own CUDA_VISIBLE_DEVICES
        //     could access pinned devices.
        //   - CPU-only node: leave the env untouched.
        let gpu_lease = if req.gpus > 0 {
            match self.gpus.allocate(&req.job_id, req.gpus) {
                Ok(lease) => {
                    if let Some(lease) = &lease {
                        env =
                            with_cuda_visible_devices(&env, &visible_devices_env(lease.indices()));
                    }
                    lease
                }
                Err(e) => {
                    self.running_jobs.fetch_sub(1, Ordering::SeqCst);
                    let msg = format!("gpu: {e}");
                    // The workdir is named after the job id, so it goes
                    // before the id is free for a retry.
                    drop(prepared);
                    drop(claim);
                    self.report_failure(&req.job_id, &msg).await;
                    return reject(&req.job_id, &msg);
                }
            }
        } else if self.gpus.capacity() > 0 {
            env = with_cuda_visible_devices(&env, "");
            None
        } else {
            None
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
            is_service: req.service.is_some(),
        };

        // Feature 17 — service jobs must not block the Dispatch RPC: the
        // runtime's run call never returns on its own (is_service keeps
        // the subprocess running until Cancel), and the coordinator's
        // dial is timeout-bounded. Spawn the runtime call + prober +
        // reporting in the background and ACK immediately; Cancel
        // remains the only graceful stop path. For batch jobs below the
        // handler still waits for the ack, but the work no longer dies
        // with it.
        if let Some(spec) = req.service {
            let job_id = req.job_id.clone();
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            tokio::spawn(probe_service(
                self.coordinator.clone(),
                job_id.clone(),
                self.node_id.clone(),
                self.address.clone(),
                spec,
                done_rx,
            ));
            tokio::spawn(run_and_report_service(
                self.runtime.clone(),
                self.coordinator.clone(),
                self.node_id.clone(),
                self.stager.clone(),
                self.running_jobs.clone(),
                job_id,
                run_id,
                run_req,
                prepared,
                gpu_lease,
                claim,
                done_tx,
            ));
            return DispatchAck {
                job_id: req.job_id,
                accepted: true,
                error: String::new(),
            };
        }

        let result = run_cancellable(&self.runtime, run_req, &claim.cancelled).await;
        self.running_jobs.fetch_sub(1, Ordering::SeqCst);

        // Finalize runs either way so the working directory is cleaned up;
        // it uploads outputs only when `succeeded` holds.
        let mut outputs = Vec::new();
        if let Some(p) = prepared {
            let stager = self.stager.as_ref().expect("prepared implies stager");
            let run_succeeded = matches!(&result, Ok(r) if succeeded(r));
            match stager.finalize(p, run_succeeded).await {
                Ok(resolved) => outputs = resolved,
                Err(e) => {
                    tracing::error!(job_id = %req.job_id, error = %e, "staging finalize");
                    let msg = e.to_string();
                    drop(gpu_lease);
                    // A failed upload fails the attempt, so its output is
                    // kept like any other's.
                    if let Ok(resp) = &result {
                        send_logs_with(&self.coordinator, &self.node_id, &req.job_id, run_id, resp)
                            .await;
                    }
                    drop(claim);
                    self.report_failure(&req.job_id, &msg).await;
                    return reject(&req.job_id, &msg);
                }
            }
        }

        // The device goes before the report, and so does the claim in each
        // arm: the coordinator may re-send a retried job as soon as it reads
        // the result.
        drop(gpu_lease);

        match result {
            Ok(resp) if resp.error.is_empty() => {
                self.report_result_and_logs(&req.job_id, run_id, &resp, &outputs, Some(claim))
                    .await;
                DispatchAck {
                    job_id: req.job_id,
                    accepted: true,
                    error: String::new(),
                }
            }
            Ok(resp) => {
                self.report_result_and_logs(&req.job_id, run_id, &resp, &outputs, Some(claim))
                    .await;
                reject(&req.job_id, &resp.error)
            }
            Err(e) => {
                let duplicate_accepted = claim.release();
                let msg = format!("runtime dispatch failed: {e:#}");
                // With no caller left to read the ack, the report is the
                // only way the failure reaches the coordinator. It is also
                // needed when a duplicate was told "accepted": its sender may
                // be a restarted coordinator while the first caller is dead
                // without the node knowing.
                if caller.is_closed() || duplicate_accepted {
                    self.report_failure(&req.job_id, &msg).await;
                }
                reject(&req.job_id, &msg)
            }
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

        let claim = match self.claim(&req.job_id, req.run_id) {
            Claim::New(claim) => claim,
            Claim::Duplicate => {
                tracing::info!(job_id = %req.job_id, "job already running; not started again");
                return Ok(Response::new(DispatchAck {
                    job_id: req.job_id,
                    accepted: true,
                    error: String::new(),
                }));
            }
            Claim::OtherRun => {
                tracing::warn!(job_id = %req.job_id, "an earlier run is still going; refused");
                return Ok(Response::new(reject(
                    &req.job_id,
                    "an earlier run of this job is still going on this node; \
                     run it again once that run has ended",
                )));
            }
        };

        self.running_jobs.fetch_add(1, Ordering::SeqCst);
        self.total_jobs.fetch_add(1, Ordering::SeqCst);
        tracing::info!(job_id = %req.job_id, command = %req.command, "job dispatched");

        // Dropping `rx` with the request leaves the task running.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = self.clone();
        tokio::spawn(async move {
            let ack = server.run_job(req, claim, &tx).await;
            let _ = tx.send(ack);
        });
        rx.await
            .map(Response::new)
            .map_err(|_| Status::internal("dispatch task ended without an ack"))
    }

    async fn cancel(&self, request: Request<PbCancelRequest>) -> Result<Response<Ack>, Status> {
        let req = request.into_inner();
        // Flag a held job first: the runtime may not have it yet.
        let held = match self.running_ids.lock().unwrap().get(&req.job_id) {
            Some((_, _, cancelled)) => {
                cancelled.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        };
        match self.runtime.cancel(&req.job_id).await {
            Ok(resp) if resp.ok => Ok(Response::new(Ack { ok: true })),
            // The flag stops the run.
            _ if held => Ok(Response::new(Ack { ok: true })),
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
    DispatchAck {
        job_id: job_id.to_string(),
        accepted: false,
        error: error.to_string(),
    }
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
            .dispatch(Request::new(DispatchRequest {
                job_id: String::new(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn dispatch_rejects_gpu_jobs_on_cpu_only_node() {
        let server = Server::new("/nonexistent.sock", "node-1");
        let ack = server
            .dispatch(Request::new(DispatchRequest {
                job_id: "j1".into(),
                gpus: 1,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!ack.accepted);
        assert!(ack.error.contains("gpu"));
    }

    #[tokio::test]
    async fn dispatch_rejects_gpu_jobs_exceeding_capacity() {
        let server = Server::new("/nonexistent.sock", "node-1").with_total_gpus(2);
        let ack = server
            .dispatch(Request::new(DispatchRequest {
                job_id: "j1".into(),
                gpus: 3,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!ack.accepted);
        assert!(ack.error.contains("gpu"));
    }

    /// A socket path no other call in this process gets: the GPU tests run in parallel.
    #[cfg(unix)]
    fn gpu_socket_path() -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "helion-node-test-gpu-{}-{n}.sock",
            std::process::id()
        ))
    }

    /// Spins up a minimal fake helion-runtime over UDS that decodes the
    /// `RunRequest` it receives and echoes a trivial success response,
    /// so the GPU env-stamping that happens *before* the IPC call can be
    /// observed end to end. Unix-only: matches runtime_client.rs's own
    /// test gating, since `tokio::net::UnixListener` isn't available
    /// elsewhere.
    #[cfg(unix)]
    async fn capture_run_request_env(
        gpus: u32,
        total_gpus: u32,
    ) -> std::collections::HashMap<String, String> {
        use crate::runtime_proto::{RunRequest as PbRunRequest, RunResponse as PbRunResponse};
        use prost::Message;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let path = gpu_socket_path();
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();

        let server_task = tokio::spawn(async move {
            let (mut stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
                    .await
                    .expect("no client connected to the fake runtime within 10s")
                    .unwrap();
            let mut hdr = [0u8; 8];
            stream.read_exact(&mut hdr).await.unwrap();
            let length = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
            let mut payload = vec![0u8; length as usize];
            stream.read_exact(&mut payload).await.unwrap();
            let req = PbRunRequest::decode(payload.as_slice()).unwrap();

            let resp = PbRunResponse {
                job_id: req.job_id.clone(),
                exit_code: 0,
                ..Default::default()
            };
            let body = resp.encode_to_vec();
            let mut out_hdr = [0u8; 8];
            out_hdr[0..4].copy_from_slice(&2u32.to_be_bytes()); // MSG_RUN_RESPONSE
            out_hdr[4..8].copy_from_slice(&(body.len() as u32).to_be_bytes());
            stream.write_all(&out_hdr).await.unwrap();
            stream.write_all(&body).await.unwrap();

            req.env
        });

        let server =
            Server::new(path.to_string_lossy().into_owned(), "node-1").with_total_gpus(total_gpus);
        let ack = server
            .dispatch(Request::new(DispatchRequest {
                job_id: "j1".into(),
                command: "/bin/echo".into(),
                gpus,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(ack.accepted, "dispatch rejected: {}", ack.error);

        let env = server_task.await.unwrap();
        let _ = std::fs::remove_file(&path);
        env
    }

    #[cfg(unix)]
    #[test]
    fn gpu_socket_paths_differ_between_calls() {
        assert_ne!(gpu_socket_path(), gpu_socket_path());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_stamps_cuda_visible_devices_for_gpu_job() {
        let env = capture_run_request_env(2, 4).await;
        assert_eq!(
            env.get("CUDA_VISIBLE_DEVICES").map(String::as_str),
            Some("0,1")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_hides_devices_for_cpu_job_on_gpu_node() {
        let env = capture_run_request_env(0, 4).await;
        assert_eq!(
            env.get("CUDA_VISIBLE_DEVICES").map(String::as_str),
            Some("")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_leaves_env_untouched_on_cpu_only_node() {
        let env = capture_run_request_env(0, 0).await;
        assert!(!env.contains_key("CUDA_VISIBLE_DEVICES"));
    }

    /// Service jobs (#102) must not block Dispatch: the runtime call
    /// never returns on its own for is_service=true, so the RPC has to
    /// ACK immediately and run the subprocess + prober in the
    /// background, mirroring server.go's runAndReportService split.
    #[tokio::test]
    async fn dispatch_accepts_service_jobs_immediately() {
        let server = Server::new("/nonexistent.sock", "node-1");
        let start = std::time::Instant::now();
        let ack = server
            .dispatch(Request::new(DispatchRequest {
                job_id: "j1".into(),
                service: Some(ServiceSpec {
                    port: 8080,
                    health_path: "/healthz".into(),
                    health_initial_ms: 0,
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        // The runtime socket doesn't exist, so a synchronous run would
        // fail fast too — the real signal that Dispatch didn't block is
        // `accepted` being true (a sync path would reject on connect
        // failure) rather than elapsed time alone.
        assert!(
            ack.accepted,
            "service dispatch should ACK immediately: {}",
            ack.error
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_decrements_running_jobs_when_service_job_finishes() {
        let runtime = holding_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1");
        let req = DispatchRequest {
            job_id: "j1".into(),
            service: Some(ServiceSpec {
                port: 0,
                health_path: String::new(),
                health_initial_ms: 0,
            }),
            ..Default::default()
        };

        assert!(dispatch_ack(&server, req).await.accepted);
        within("the run to start", runtime.started).await.unwrap();
        assert_eq!(server.running_jobs.load(Ordering::SeqCst), 1);

        runtime.release.send(false).unwrap();
        within("the job to finish", async {
            while server.running_jobs.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert_eq!(server.running_jobs.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_file(&runtime.path);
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
        let store = LocalStore::new(artifacts_dir.path().to_str().unwrap())
            .await
            .unwrap();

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
            .dispatch(Request::new(DispatchRequest {
                job_id: "j1".into(),
                command: "/bin/echo".into(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!ack.accepted);
        assert!(ack.error.contains("runtime dispatch failed"));
    }

    #[tokio::test]
    async fn get_metrics_reports_zero_when_idle() {
        let server = Server::new("/nonexistent.sock", "node-1");
        let metrics = server
            .get_metrics(Request::new(Empty {}))
            .await
            .unwrap()
            .into_inner();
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
        /// When set, `report_result` records the result, then waits on it.
        hold: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
        /// How many log chunks had arrived when each result did.
        chunks_at_report: std::sync::Mutex<Vec<usize>>,
        /// When set, `stream_logs` reads every chunk, then waits on it.
        logs_hold: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
        logs_entered: tokio::sync::Notify,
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
            Box<
                dyn tonic::codegen::tokio_stream::Stream<
                        Item = Result<helion_proto::HeartbeatAck, Status>,
                    > + Send,
            >,
        >;

        async fn heartbeat(
            &self,
            _request: Request<tonic::Streaming<helion_proto::HeartbeatMessage>>,
        ) -> Result<Response<Self::HeartbeatStream>, Status> {
            unimplemented!()
        }

        async fn report_result(
            &self,
            request: Request<JobResult>,
        ) -> Result<Response<Ack>, Status> {
            let arrived = self.log_chunks.lock().unwrap().len();
            self.chunks_at_report.lock().unwrap().push(arrived);
            self.results.lock().unwrap().push(request.into_inner());
            let hold = self.hold.lock().unwrap().clone();
            if let Some(hold) = hold {
                hold.notified().await;
            }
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
            self.logs_entered.notify_one();
            let hold = self.logs_hold.lock().unwrap().clone();
            if let Some(hold) = hold {
                hold.notified().await;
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

    async fn spawn_recording_coordinator(
    ) -> (std::net::SocketAddr, std::sync::Arc<RecordingCoordinator>) {
        use helion_proto::coordinator_service_server::CoordinatorServiceServer;

        let coordinator = std::sync::Arc::new(RecordingCoordinator {
            results: std::sync::Mutex::new(Vec::new()),
            log_chunks: std::sync::Mutex::new(Vec::new()),
            hold: std::sync::Mutex::new(None),
            chunks_at_report: std::sync::Mutex::new(Vec::new()),
            logs_hold: std::sync::Mutex::new(None),
            logs_entered: tokio::sync::Notify::new(),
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
                0,
                &RunResponse {
                    job_id: "job-1".into(),
                    exit_code: 0,
                    stdout: b"hello".to_vec(),
                    stderr: Vec::new(),
                    error: String::new(),
                    kill_reason: String::new(),
                    usage: None,
                },
                &[],
                None,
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
                0,
                &RunResponse {
                    job_id: "job-1".into(),
                    exit_code: -1,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    error: "exec failed".into(),
                    kill_reason: "OOMKilled".into(),
                    usage: None,
                },
                &[],
                None,
            )
            .await;

        let results = coordinator.results.lock().unwrap();
        assert_eq!(results.len(), 1);
        assert!(!results[0].success);
        assert_eq!(results[0].error, "OOMKilled");
    }

    fn run_with_stdout() -> RunResponse {
        RunResponse {
            job_id: "job-1".into(),
            stdout: b"hello".to_vec(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn output_is_sent_before_the_result() {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let server = Server::new("/nonexistent.sock", "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();

        server
            .report_result_and_logs("job-1", 0, &run_with_stdout(), &[], None)
            .await;

        assert_eq!(*coordinator.chunks_at_report.lock().unwrap(), [1]);
    }

    #[tokio::test]
    async fn a_log_stream_that_never_answers_does_not_hold_the_result() {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        *coordinator.logs_hold.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
        let server = Server::new("/nonexistent.sock", "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();

        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            server.report_result_and_logs("job-1", 0, &run_with_stdout(), &[], None),
        )
        .await
        .expect("the result waited on the log stream");

        assert_eq!(coordinator.results.lock().unwrap().len(), 1);
    }

    #[cfg(unix)]
    async fn within<F: std::future::Future>(what: &str, future: F) -> F::Output {
        tokio::time::timeout(std::time::Duration::from_secs(10), future)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// A fake runtime that holds its one run until told how to end it.
    #[cfg(unix)]
    struct HoldingRuntime<T = bool> {
        path: std::path::PathBuf,
        started: tokio::sync::oneshot::Receiver<RunRequest>,
        release: tokio::sync::oneshot::Sender<T>,
    }

    /// `true` answers with success and some stdout, `false` hangs up.
    #[cfg(unix)]
    fn holding_runtime() -> HoldingRuntime {
        let HoldingRuntime {
            path,
            started,
            release: answer,
        } = answering_runtime();
        let (release, release_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            if release_rx.await.unwrap_or(false) {
                let _ = answer.send(RunResponse {
                    stdout: b"done".to_vec(),
                    ..Default::default()
                });
            }
        });

        HoldingRuntime {
            path,
            started,
            release,
        }
    }

    /// Answers with the released response, under the request's job id; a
    /// dropped `release` hangs up. The listener is gone once `started`
    /// resolves, so any later run on this socket fails to connect.
    #[cfg(unix)]
    fn answering_runtime() -> HoldingRuntime<RunResponse> {
        use prost::Message;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let path = gpu_socket_path();
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel::<RunResponse>();

        tokio::spawn(async move {
            let (mut stream, _) = within("a runtime connection", listener.accept())
                .await
                .unwrap();
            drop(listener);
            let mut hdr = [0u8; 8];
            within("the request header", stream.read_exact(&mut hdr))
                .await
                .unwrap();
            let length = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
            let mut payload = vec![0u8; length as usize];
            within("the request body", stream.read_exact(&mut payload))
                .await
                .unwrap();
            let req = RunRequest::decode(payload.as_slice()).unwrap();
            let job_id = req.job_id.clone();
            let _ = started_tx.send(req);

            let Ok(response) = within("the release", release_rx).await else {
                return;
            };
            let body = RunResponse { job_id, ..response }.encode_to_vec();
            let mut out_hdr = [0u8; 8];
            out_hdr[0..4].copy_from_slice(&2u32.to_be_bytes()); // MSG_RUN_RESPONSE
            out_hdr[4..8].copy_from_slice(&(body.len() as u32).to_be_bytes());
            within("the header write", stream.write_all(&out_hdr))
                .await
                .unwrap();
            within("the body write", stream.write_all(&body))
                .await
                .unwrap();
        });

        HoldingRuntime {
            path,
            started,
            release,
        }
    }

    #[cfg(unix)]
    async fn dispatch_ack(server: &Server, req: DispatchRequest) -> DispatchAck {
        within("a dispatch ack", server.dispatch(Request::new(req)))
            .await
            .unwrap()
            .into_inner()
    }

    /// Dispatches `req`, then drops the request once the runtime has the job.
    #[cfg(unix)]
    async fn dispatch_then_drop(
        server: &Server,
        req: DispatchRequest,
        started: tokio::sync::oneshot::Receiver<RunRequest>,
    ) -> RunRequest {
        let server = server.clone();
        let handle = tokio::spawn(async move { server.dispatch(Request::new(req)).await });
        let run = within("the run to start", started).await.unwrap();
        handle.abort();
        let _ = within("the dropped request", handle).await;
        run
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropped_batch_dispatch_still_finishes_and_reports() {
        use crate::staging::Stager;
        use helion_artifacts::LocalStore;

        let artifacts_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(artifacts_dir.path().to_str().unwrap())
            .await
            .unwrap();
        let stager = Stager::new(Arc::new(store), work_dir.path().to_path_buf(), false);
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let hold = Arc::new(tokio::sync::Notify::new());
        *coordinator.hold.lock().unwrap() = Some(hold.clone());

        let runtime = holding_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1")
            .with_total_gpus(1)
            .with_stager(stager)
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            gpus: 1,
            outputs: vec![helion_proto::ArtifactBinding {
                name: "MODEL".into(),
                uri: String::new(),
                local_path: "out.txt".into(),
                sha256: String::new(),
            }],
            ..Default::default()
        };

        let run = dispatch_then_drop(&server, req.clone(), runtime.started).await;
        let workdir = std::path::PathBuf::from(&run.working_dir);
        assert!(workdir.exists(), "workdir removed under a live job");
        assert_eq!(server.gpu_allocator_handle().in_use(), 1);
        assert_eq!(server.running_jobs.load(Ordering::SeqCst), 1);

        let ack = dispatch_ack(&server, req).await;
        assert!(ack.accepted, "duplicate refused: {}", ack.error);
        assert_eq!(server.running_jobs.load(Ordering::SeqCst), 1);
        assert_eq!(server.total_jobs.load(Ordering::SeqCst), 1);

        std::fs::write(workdir.join("out.txt"), b"weights").unwrap();
        runtime.release.send(true).unwrap();
        within("the result", async {
            while coordinator.results.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        {
            let results = coordinator.results.lock().unwrap();
            assert_eq!(results.len(), 1);
            assert!(results[0].success, "{}", results[0].error);
            assert_eq!(results[0].outputs.len(), 1);
            assert_eq!(results[0].outputs[0].name, "MODEL");
        }
        assert!(!workdir.exists());
        assert_eq!(server.running_jobs.load(Ordering::SeqCst), 0);
        assert_eq!(server.gpu_allocator_handle().in_use(), 0);

        // The report is still held: the id and the device must be free
        // already. The run fails only because the fake runtime is gone.
        let retry = DispatchRequest {
            job_id: "j1".into(),
            gpus: 1,
            ..Default::default()
        };
        let ack = dispatch_ack(&server, retry).await;
        assert!(!ack.accepted);
        assert!(
            ack.error.contains("runtime dispatch failed"),
            "{}",
            ack.error
        );

        hold.notify_one();
        within("the log chunk", async {
            while coordinator.log_chunks.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        let _ = std::fs::remove_file(&runtime.path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropped_dispatch_reports_a_runtime_failure() {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let runtime = holding_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            ..Default::default()
        };

        dispatch_then_drop(&server, req, runtime.started).await;
        runtime.release.send(false).unwrap();
        within("the result", async {
            while coordinator.results.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;

        let results = coordinator.results.lock().unwrap();
        assert!(!results[0].success);
        assert!(results[0].error.contains("runtime dispatch failed"));
        let _ = std::fs::remove_file(&runtime.path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_dispatch_runtime_failure_sends_no_report() {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let server = Server::new("/nonexistent.sock", "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            ..Default::default()
        };

        let ack = dispatch_ack(&server, req).await;

        assert!(!ack.accepted);
        assert!(ack.error.contains("runtime dispatch failed"));
        assert!(coordinator.results.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_failure_after_a_duplicate_is_reported() {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let runtime = holding_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            ..Default::default()
        };

        let first = tokio::spawn({
            let server = server.clone();
            let req = req.clone();
            async move { server.dispatch(Request::new(req)).await }
        });
        within("the run to start", runtime.started).await.unwrap();
        let ack = dispatch_ack(&server, req).await;
        assert!(ack.accepted, "duplicate refused: {}", ack.error);

        runtime.release.send(false).unwrap();
        let ack = within("the first ack", first)
            .await
            .unwrap()
            .unwrap()
            .into_inner();
        assert!(!ack.accepted);

        let results = coordinator.results.lock().unwrap();
        assert_eq!(results.len(), 1);
        assert!(!results[0].success);
        assert!(results[0].error.contains("runtime dispatch failed"));
        let _ = std::fs::remove_file(&runtime.path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gpu_refusal_frees_the_workdir_before_the_report() {
        use crate::staging::Stager;
        use helion_artifacts::LocalStore;

        let artifacts_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(artifacts_dir.path().to_str().unwrap())
            .await
            .unwrap();
        let stager = Stager::new(Arc::new(store), work_dir.path().to_path_buf(), false);
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let hold = Arc::new(tokio::sync::Notify::new());
        *coordinator.hold.lock().unwrap() = Some(hold.clone());

        let server = Server::new("/nonexistent.sock", "node-1")
            .with_total_gpus(1)
            .with_stager(stager)
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            gpus: 2,
            outputs: vec![helion_proto::ArtifactBinding {
                name: "MODEL".into(),
                uri: String::new(),
                local_path: "out.txt".into(),
                sha256: String::new(),
            }],
            ..Default::default()
        };

        let first = tokio::spawn({
            let server = server.clone();
            let req = req.clone();
            async move { server.dispatch(Request::new(req)).await }
        });
        within("the refusal report", async {
            while coordinator.results.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;

        // The first report stays held on its own clone; later ones return.
        *coordinator.hold.lock().unwrap() = None;
        let ack = dispatch_ack(&server, req).await;
        assert!(!ack.accepted);
        assert!(ack.error.starts_with("gpu: "), "{}", ack.error);

        hold.notify_one();
        within("the first ack", first).await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn service_job_id_runs_once() {
        let runtime = holding_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1");
        let req = DispatchRequest {
            job_id: "j1".into(),
            service: Some(ServiceSpec {
                port: 8080,
                health_path: "/healthz".into(),
                health_initial_ms: 0,
            }),
            ..Default::default()
        };

        assert!(dispatch_ack(&server, req.clone()).await.accepted);
        within("the run to start", runtime.started).await.unwrap();
        let ack = dispatch_ack(&server, req).await;

        assert!(ack.accepted, "duplicate refused: {}", ack.error);
        assert_eq!(server.total_jobs.load(Ordering::SeqCst), 1);
        runtime.release.send(true).unwrap();
        let _ = std::fs::remove_file(&runtime.path);
    }

    /// Holds run 1 of `j1`, dispatches `run_id` for the same job, then fails
    /// the held run. Returns the second ack and the failures reported, which
    /// is one only if the second call was accepted as a duplicate.
    #[cfg(unix)]
    async fn second_dispatch_while_run_one_is_held(run_id: i64) -> (DispatchAck, usize) {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let runtime = holding_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            run_id: 1,
            ..Default::default()
        };

        let first = tokio::spawn({
            let server = server.clone();
            let req = req.clone();
            async move { server.dispatch(Request::new(req)).await }
        });
        within("the run to start", runtime.started).await.unwrap();
        let second = dispatch_ack(&server, DispatchRequest { run_id, ..req }).await;
        assert_eq!(server.running_jobs.load(Ordering::SeqCst), 1);
        assert_eq!(server.total_jobs.load(Ordering::SeqCst), 1);

        runtime.release.send(false).unwrap();
        within("the first ack", first).await.unwrap().unwrap();
        let reported = coordinator.results.lock().unwrap().len();
        let _ = std::fs::remove_file(&runtime.path);
        (second, reported)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_run_id_other_run_is_refused() {
        let (ack, reported) = second_dispatch_while_run_one_is_held(2).await;
        assert!(!ack.accepted);
        assert!(ack.error.contains("earlier run"), "{}", ack.error);
        assert_eq!(reported, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_run_id_same_run_is_accepted() {
        let (ack, reported) = second_dispatch_while_run_one_is_held(1).await;
        assert!(ack.accepted, "duplicate refused: {}", ack.error);
        assert_eq!(reported, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_run_id_zero_is_accepted() {
        let (ack, reported) = second_dispatch_while_run_one_is_held(0).await;
        assert!(ack.accepted, "duplicate refused: {}", ack.error);
        assert_eq!(reported, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_duplicate_sent_while_output_is_sent_starts_nothing() {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let hold = Arc::new(tokio::sync::Notify::new());
        *coordinator.logs_hold.lock().unwrap() = Some(hold.clone());
        let runtime = holding_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            ..Default::default()
        };

        let first = tokio::spawn({
            let server = server.clone();
            let req = req.clone();
            async move { server.dispatch(Request::new(req)).await }
        });
        within("the run to start", runtime.started).await.unwrap();
        runtime.release.send(true).unwrap();
        within("the log stream", coordinator.logs_entered.notified()).await;

        let ack = dispatch_ack(&server, req).await;
        assert!(ack.accepted, "duplicate refused: {}", ack.error);
        assert_eq!(server.total_jobs.load(Ordering::SeqCst), 1);

        hold.notify_one();
        let ack = within("the first ack", first)
            .await
            .unwrap()
            .unwrap()
            .into_inner();
        assert!(ack.accepted, "{}", ack.error);
        let _ = std::fs::remove_file(&runtime.path);
    }

    /// Dispatches `j1` as run 7 and returns the run the node's one chunk
    /// names.
    #[cfg(unix)]
    async fn run_named_by_output(service: Option<ServiceSpec>) -> i64 {
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let runtime = holding_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1")
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            run_id: 7,
            service,
            ..Default::default()
        };

        let first = tokio::spawn({
            let server = server.clone();
            async move { server.dispatch(Request::new(req)).await }
        });
        within("the run to start", runtime.started).await.unwrap();
        runtime.release.send(true).unwrap();
        within("the log stream", coordinator.logs_entered.notified()).await;
        within("the first ack", first).await.unwrap().unwrap();
        let _ = std::fs::remove_file(&runtime.path);

        let chunks = coordinator.log_chunks.lock().unwrap();
        assert_eq!(chunks.len(), 1);
        chunks[0].run_id
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_names_its_run() {
        assert_eq!(run_named_by_output(None).await, 7);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn service_output_names_its_run() {
        let service = ServiceSpec {
            port: 8080,
            health_path: "/healthz".into(),
            health_initial_ms: 60_000,
        };
        assert_eq!(run_named_by_output(Some(service)).await, 7);
    }

    /// Runs a job whose declared output is never written, so the upload
    /// fails, and checks that its stdout still arrives before the result.
    #[cfg(unix)]
    async fn output_upload_failure(service: Option<ServiceSpec>) {
        use crate::staging::Stager;
        use helion_artifacts::LocalStore;

        let artifacts_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(artifacts_dir.path().to_str().unwrap())
            .await
            .unwrap();
        let stager = Stager::new(Arc::new(store), work_dir.path().to_path_buf(), false);
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let runtime = holding_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1")
            .with_stager(stager)
            .with_coordinator(&addr.to_string())
            .unwrap();
        let is_service = service.is_some();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            outputs: vec![helion_proto::ArtifactBinding {
                name: "MODEL".into(),
                uri: String::new(),
                local_path: "out.txt".into(),
                sha256: String::new(),
            }],
            service,
            ..Default::default()
        };

        let first = tokio::spawn({
            let server = server.clone();
            async move { server.dispatch(Request::new(req)).await }
        });
        within("the run to start", runtime.started).await.unwrap();
        runtime.release.send(true).unwrap();
        // A service job is acked when it starts, a batch job when it ends.
        let ack = within("the first ack", first)
            .await
            .unwrap()
            .unwrap()
            .into_inner();
        assert_eq!(ack.accepted, is_service, "{}", ack.error);
        within("the result", async {
            while coordinator.results.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;

        {
            let chunks = coordinator.log_chunks.lock().unwrap();
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0].data, b"done");
        }
        assert_eq!(*coordinator.chunks_at_report.lock().unwrap(), [1]);
        assert!(!coordinator.results.lock().unwrap()[0].success);
        let _ = std::fs::remove_file(&runtime.path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_is_sent_when_the_output_upload_fails() {
        output_upload_failure(None).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn service_output_is_sent_when_the_output_upload_fails() {
        output_upload_failure(Some(ServiceSpec {
            port: 8080,
            health_path: "/healthz".into(),
            health_initial_ms: 60_000,
        }))
        .await;
    }

    /// Runs a job that declares one output and ends as `response` says, the
    /// output written first if `write_output`. Returns the one report and the
    /// artifact store's directory.
    #[cfg(unix)]
    async fn report_of_a_run(
        service: Option<ServiceSpec>,
        response: RunResponse,
        write_output: bool,
    ) -> (JobResult, tempfile::TempDir) {
        use crate::staging::Stager;
        use helion_artifacts::LocalStore;

        let artifacts_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(artifacts_dir.path().to_str().unwrap())
            .await
            .unwrap();
        let stager = Stager::new(Arc::new(store), work_dir.path().to_path_buf(), false);
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let runtime = answering_runtime();
        let server = Server::new(runtime.path.to_string_lossy().into_owned(), "node-1")
            .with_stager(stager)
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            outputs: vec![helion_proto::ArtifactBinding {
                name: "MODEL".into(),
                uri: String::new(),
                local_path: "out.txt".into(),
                sha256: String::new(),
            }],
            service,
            ..Default::default()
        };

        let first = tokio::spawn({
            let server = server.clone();
            async move { server.dispatch(Request::new(req)).await }
        });
        let run = within("the run to start", runtime.started).await.unwrap();
        if write_output {
            let workdir = std::path::Path::new(&run.working_dir);
            std::fs::write(workdir.join("out.txt"), b"weights").unwrap();
        }
        runtime.release.send(response).unwrap();
        within("the first ack", first).await.unwrap().unwrap();
        within("the result", async {
            while coordinator.results.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        let _ = std::fs::remove_file(&runtime.path);

        let results = coordinator.results.lock().unwrap();
        assert_eq!(results.len(), 1);
        (results[0].clone(), artifacts_dir)
    }

    /// A run that exits non-zero keeps its exit code in the report, and its
    /// unwritten output is not looked for.
    #[cfg(unix)]
    async fn failed_run_keeps_its_exit_code(service: Option<ServiceSpec>) {
        let response = RunResponse {
            exit_code: 3,
            ..Default::default()
        };
        let (report, _artifacts_dir) = report_of_a_run(service, response, false).await;

        assert_eq!(report.error, "");
        assert_eq!(report.exit_code, 3);
        assert!(!report.success);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_batch_run_keeps_its_exit_code() {
        failed_run_keeps_its_exit_code(None).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_service_run_keeps_its_exit_code() {
        failed_run_keeps_its_exit_code(Some(ServiceSpec {
            port: 8080,
            health_path: "/healthz".into(),
            health_initial_ms: 60_000,
        }))
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn killed_run_that_exits_zero_uploads_nothing() {
        let response = RunResponse {
            exit_code: 0,
            kill_reason: "OOMKilled".into(),
            ..Default::default()
        };
        let (report, artifacts_dir) = report_of_a_run(None, response, true).await;

        assert!(std::fs::read_dir(artifacts_dir.path())
            .unwrap()
            .next()
            .is_none());
        assert!(report.outputs.is_empty());
        assert!(!report.success);
        assert_eq!(report.error, "OOMKilled");
    }

    /// A store whose `get` signals `entered`, then waits for `release`.
    #[cfg(unix)]
    #[derive(Default)]
    struct HeldStore {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl helion_artifacts::Store for HeldStore {
        async fn put(
            &self,
            _key: &str,
            _reader: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            _size: Option<u64>,
        ) -> helion_artifacts::store::Result<helion_artifacts::Uri> {
            unimplemented!()
        }

        async fn get(
            &self,
            _uri: &helion_artifacts::Uri,
        ) -> helion_artifacts::store::Result<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>
        {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(Box::pin(std::io::Cursor::new(b"data".to_vec())))
        }

        async fn stat(
            &self,
            _uri: &helion_artifacts::Uri,
        ) -> helion_artifacts::store::Result<helion_artifacts::store::Metadata> {
            unimplemented!()
        }

        async fn delete(
            &self,
            _uri: &helion_artifacts::Uri,
        ) -> helion_artifacts::store::Result<()> {
            unimplemented!()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn job_cancelled_while_staging_never_reaches_the_runtime() {
        use crate::staging::Stager;

        let work_dir = tempfile::tempdir().unwrap();
        let store = HeldStore::default();
        let (entered, release) = (store.entered.clone(), store.release.clone());
        let stager = Stager::new(Arc::new(store), work_dir.path().to_path_buf(), false);
        let (addr, coordinator) = spawn_recording_coordinator().await;
        let server = Server::new("/nonexistent.sock", "node-1")
            .with_stager(stager)
            .with_coordinator(&addr.to_string())
            .unwrap();
        let req = DispatchRequest {
            job_id: "j1".into(),
            command: "/bin/echo".into(),
            inputs: vec![helion_proto::ArtifactBinding {
                name: "DATA".into(),
                uri: "file:///held".into(),
                local_path: "in/data".into(),
                sha256: String::new(),
            }],
            ..Default::default()
        };

        let first = tokio::spawn({
            let server = server.clone();
            async move { server.dispatch(Request::new(req)).await }
        });
        within("the input download", entered.notified()).await;
        let cancel = PbCancelRequest {
            job_id: "j1".into(),
            ..Default::default()
        };
        let cancelled = within("the cancel ack", server.cancel(Request::new(cancel)))
            .await
            .unwrap()
            .into_inner();
        assert!(cancelled.ok);

        release.notify_one();
        let ack = within("the first ack", first)
            .await
            .unwrap()
            .unwrap()
            .into_inner();

        assert_eq!(ack.error, "cancelled before start");
        let results = coordinator.results.lock().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].error, "cancelled before start");
    }
}
