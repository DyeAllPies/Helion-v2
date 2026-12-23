// src/service_probe.rs — Feature 17 service-readiness probe loop. Ports
// internal/nodeserver/service_prober.go's `probeService`/`emitServiceEvent`.
//
// Design mirrors the Go reference: bind target is always
// 127.0.0.1:<port><health_path> (never a non-loopback address), probes
// every `PROBE_INTERVAL`, HTTP 2xx = ready and anything else (including
// connection refused/timeout) = unhealthy, edge-triggered ServiceEvent
// emission only on a ready/unhealthy state flip, `PROBE_TIMEOUT` bounds
// each individual probe.
//
// Deviation from the Go reference: `probeService` there is launched with
// `context.Background()` (never cancelled), so the goroutine outlives
// the service job indefinitely — an orphaned-probe leak for the life of
// the node agent. Here the loop instead selects on `done`, a oneshot
// receiver that `server.rs`'s `run_and_report_service` fires when the
// job's subprocess exits, so the prober's lifetime is tied to the job
// it is probing.

use std::time::Duration;

use helion_proto::coordinator_service_client::CoordinatorServiceClient;
use helion_proto::{ServiceEvent, ServiceSpec};
use tonic::transport::Channel;

pub(crate) const PROBE_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Runs the readiness probe loop for one dispatched service job until
/// `done` fires. Never returns an error — every failure mode is a
/// transient probe-miss recorded via `ReportServiceEvent`.
pub(crate) async fn probe_service(
    mut coordinator: Option<CoordinatorServiceClient<Channel>>,
    job_id: String,
    node_id: String,
    node_address: String,
    spec: ServiceSpec,
    mut done: tokio::sync::oneshot::Receiver<()>,
) {
    if spec.port == 0 {
        return;
    }
    let url = format!("http://127.0.0.1:{}{}", spec.port, spec.health_path);
    let client = match reqwest::Client::builder().timeout(PROBE_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(job_id, error = %e, "service prober: failed to build http client");
            return;
        }
    };

    if spec.health_initial_ms > 0 {
        tokio::select! {
            _ = &mut done => return,
            _ = tokio::time::sleep(Duration::from_millis(spec.health_initial_ms as u64)) => {}
        }
    }

    let mut last_ready: Option<bool> = None;
    let mut consecutive_fails: u32 = 0;

    loop {
        let ready = probe_once(&client, &url).await;
        consecutive_fails = if ready { 0 } else { consecutive_fails + 1 };

        if last_ready != Some(ready) {
            emit_service_event(
                &mut coordinator,
                &job_id,
                &node_id,
                &node_address,
                &spec,
                ready,
                consecutive_fails,
            )
            .await;
            last_ready = Some(ready);
        }

        tokio::select! {
            _ = &mut done => return,
            _ = tokio::time::sleep(PROBE_INTERVAL) => {}
        }
    }
}

async fn probe_once(client: &reqwest::Client, url: &str) -> bool {
    match client.get(url).send().await {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

async fn emit_service_event(
    coordinator: &mut Option<CoordinatorServiceClient<Channel>>,
    job_id: &str,
    node_id: &str,
    node_address: &str,
    spec: &ServiceSpec,
    ready: bool,
    consecutive_failures: u32,
) {
    let Some(client) = coordinator else { return };
    let evt = ServiceEvent {
        job_id: job_id.to_string(),
        node_id: node_id.to_string(),
        node_address: node_address.to_string(),
        port: spec.port,
        health_path: spec.health_path.clone(),
        ready,
        consecutive_failures,
        occurred_at: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
    };
    if let Err(e) = client.report_service_event(evt).await {
        tracing::warn!(job_id, ready, error = %e, "ReportServiceEvent failed");
    }
}
