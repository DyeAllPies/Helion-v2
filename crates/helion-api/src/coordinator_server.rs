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
//! `report_result` stores the artifact outputs a node reports, attested,
//! as the job's resolved outputs before it reads Completed: the four checks
//! of Go's `attestOutputs`/`validateReportedOutput` (shape, declared name,
//! the job's own key, first-of-duplicate) are ported in `attest_outputs`.
//! Each stored output publishes `artifact.uploaded`.
//!
//! Also deferred, tracked by the Phase-4/Phase-6 follow-ups already filed:
//! `Runtime` stamping on `TransitionOptions` (#84), and
//! dashboard websocket fan-out for `StreamLogs` (#86). `StreamLogs` stores
//! each chunk in the log store, which `GET /jobs/{id}/logs` reads, and
//! publishes each stored chunk as a `job.log` event, which the analytics sink
//! writes to Postgres; `/ws/jobs/{id}/logs` is still a stub (as in Go).
//! ML-DSA cert
//! verification and coordinator-signed cert issuance for `Register`
//! (#134) now happen inside `NodeRegistry::register` when a `CA` is wired
//! via `NodeRegistry::set_ca` — this method only forwards
//! `outcome.signed_certificate` into `RegisterResponse`. Revocation-
//! triggered stream teardown ([`CoordinatorServer::cancel_stream`]) and
//! per-message heartbeat rate limiting
//! ([`CoordinatorServer::with_heartbeat_rate_limiter`]) are ported (#135).
//! [`CoordinatorServer::stream_registry`] hands out a cloneable
//! [`StreamRegistry`] handle so a REST admin route (`cluster_handlers`'s
//! `revoke_node`, #168) can trigger the same teardown `cancel_stream` does
//! without holding `&CoordinatorServer` itself: the gRPC server owns the
//! only `CoordinatorServer` value and moves it into `tonic`'s service
//! wrapper at startup, so the REST side needs an independent handle cloned
//! out beforehand. Not ported from #135's scope: the per-message
//! node-principal `ctx` stamping (feature 35) the Go handler does doesn't
//! have an equivalent consumer in this crate's streaming path.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::Principal;
use helion_events::{topics, EventBus};
use helion_logstore::{LogEntry, LogStore};
use helion_pqcrypto::join_token;
use helion_proto::coordinator_service_server::CoordinatorService;
use helion_proto::{
    Ack, HeartbeatAck, HeartbeatMessage, JobResult, LogChunk, NodeCommand, RegisterRequest,
    RegisterResponse, ServiceEvent,
};
use helion_scheduler::join_policy::JoinPolicy;
use helion_scheduler::record::{ArtifactBindingRecord, ArtifactOutputRecord, JobRecord};
use helion_scheduler::registry::{HeartbeatCapacity, NodeRegistry, RegisterAuth, RegistryError};
use helion_scheduler::service_registry::{ServiceEndpoint, ServiceRegistry};
use helion_scheduler::status::JobStatus;
use helion_scheduler::store::{JobStore, JobStoreError, JobUsageReport, TransitionOptions};
use helion_scheduler::workflow_store::WorkflowStore;
use tonic::{Request, Response, Status, Streaming};

use crate::dispatch::artifact_transfer_event;
use crate::grpc_listener::PeerAuth;
use crate::rate_limit::RateLimiter;

/// A registered heartbeat stream's cancellation handle plus a generation
/// tag. Mirrors Go's `streams map[string]chan struct{}`: `watch::Sender`
/// stands in for the closable `chan struct{}` (`send(true)` == `close`).
/// `generation` guards `unregister_stream`'s cleanup against the same race
/// `unregisterStream`'s doc comment flags — a reconnect can register a new
/// stream for the same node ID before the old stream's deferred cleanup
/// runs; without the generation check that cleanup would delete the NEW
/// stream's live entry instead of a no-op.
struct StreamHandle {
    generation: u64,
    cancel: tokio::sync::watch::Sender<bool>,
}

/// Cloneable handle onto [`CoordinatorServer`]'s stream-cancellation map,
/// independent of `&CoordinatorServer` itself (see this module's doc
/// comment for why that independence is needed). Obtained via
/// [`CoordinatorServer::stream_registry`].
#[derive(Clone, Default)]
pub struct StreamRegistry {
    streams: Arc<Mutex<HashMap<String, StreamHandle>>>,
}

impl StreamRegistry {
    /// Same effect as [`CoordinatorServer::cancel_stream`] — forcibly
    /// terminates `node_id`'s active heartbeat stream, a no-op if it has
    /// none.
    pub fn cancel(&self, node_id: &str) {
        cancel_stream_in(&self.streams, node_id);
    }
}

pub struct CoordinatorServer {
    jobs: Arc<JobStore>,
    /// `None` mirrors the Go original's `s.audit != nil` guard — audit
    /// wiring is optional so tests without a full coordinator setup don't
    /// need a `Logger`.
    audit: Option<Arc<AuditLogger>>,
    /// `None` mirrors `s.onJobCompleted != nil` — workflow notification is
    /// optional for the same reason.
    workflows: Option<Arc<WorkflowStore>>,
    /// `None` publishes no `artifact.uploaded`, `job.log` or
    /// `service.probe_transition` events.
    event_bus: Option<EventBus>,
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
    /// Active heartbeat streams by node ID (#135). Mirrors Go's
    /// `Server.streams`/`streamsMu` in `internal/grpcserver/streams.go`.
    streams: Arc<Mutex<HashMap<String, StreamHandle>>>,
    next_generation: Arc<AtomicU64>,
    /// Per-node-id heartbeat message rate limiter (#135). `None` mirrors
    /// `s.rateLimiter == nil` — no cap applied. Streaming RPCs bypass unary
    /// interceptors, so this is checked per-message inside the loop, same
    /// as the Go original.
    heartbeat_rate_limiter: Option<Arc<RateLimiter>>,
    /// Who may enrol a NEW node id (#218). Defaults to `Closed`.
    join_policy: JoinPolicy,
    /// Where `StreamLogs` chunks go. `None` drops them with a warning, for
    /// the same reason `audit` is optional.
    log_store: Option<Arc<dyn LogStore>>,
}

impl CoordinatorServer {
    pub fn new(jobs: Arc<JobStore>) -> Self {
        Self {
            jobs,
            audit: None,
            workflows: None,
            event_bus: None,
            services: None,
            registry: None,
            heartbeat_interval_seconds: 10,
            streams: Arc::new(Mutex::new(HashMap::new())),
            next_generation: Arc::new(AtomicU64::new(0)),
            heartbeat_rate_limiter: None,
            join_policy: JoinPolicy::Closed,
            log_store: None,
        }
    }

    /// Sets who may enrol a new node id (#218). Without it no new node can register.
    pub fn with_join_policy(mut self, policy: JoinPolicy) -> Self {
        self.join_policy = policy;
        self
    }

    /// Sets where `StreamLogs` chunks are stored. It must be the store the
    /// REST log route reads, or that route stays empty.
    pub fn with_log_store(mut self, store: Arc<dyn LogStore>) -> Self {
        self.log_store = Some(store);
        self
    }

    /// The node id the caller's certificate was issued to. Absence of the
    /// transport's [`PeerAuth`] is a refusal, never a pass.
    #[allow(clippy::result_large_err)] // tonic::Status is the error type gRPC code returns
    fn require_certificate<T>(&self, req: &Request<T>) -> Result<String, Status> {
        let auth = peer_auth(req)?;
        auth.node_cn
            .ok_or_else(|| Status::unauthenticated("a client certificate is required"))
    }

    /// `require_certificate`, then the certificate must name `claimed`, the node
    /// id in the message, and the node must not be revoked.
    #[allow(clippy::result_large_err)] // tonic::Status is the error type gRPC code returns
    fn require_node<T>(&self, req: &Request<T>, claimed: &str) -> Result<String, Status> {
        let cn = self.require_certificate(req)?;
        if claimed.is_empty() {
            return Err(Status::invalid_argument("node_id required"));
        }
        if cn != claimed {
            tracing::warn!(
                certificate_node = %cn,
                claimed_node = %claimed,
                "certificate does not match node_id"
            );
            return Err(Status::permission_denied(
                "certificate does not match node_id",
            ));
        }
        if let Some(registry) = &self.registry {
            if registry.is_revoked(&cn) {
                return Err(Status::permission_denied("node is revoked"));
            }
        }
        Ok(cn)
    }

    /// With a registry wired, the node must be enrolled (a forgotten id is refused).
    #[allow(clippy::result_large_err)] // tonic::Status is the error type gRPC code returns
    fn require_enrolled(&self, cn: &str) -> Result<(), Status> {
        if let Some(registry) = &self.registry {
            if !registry.is_enrolled(cn) {
                return Err(Status::permission_denied("node is not enrolled"));
            }
        }
        Ok(())
    }

    pub fn with_audit(mut self, audit: Arc<AuditLogger>) -> Self {
        self.audit = Some(audit);
        self
    }

    pub fn with_workflows(mut self, workflows: Arc<WorkflowStore>) -> Self {
        self.workflows = Some(workflows);
        self
    }

    /// Attaches an `EventBus`, enabling `artifact.uploaded`, `job.log` and
    /// `service.probe_transition` publishing.
    pub fn with_event_bus(mut self, bus: EventBus) -> Self {
        self.event_bus = Some(bus);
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
    pub fn with_registry(
        mut self,
        registry: Arc<NodeRegistry>,
        heartbeat_interval_seconds: i64,
    ) -> Self {
        self.registry = Some(registry);
        self.heartbeat_interval_seconds = heartbeat_interval_seconds;
        self
    }

    /// Mirrors `rateLimiter.Allow` wiring in `internal/grpcserver`'s
    /// `Server` — a per-node-id token bucket checked on every heartbeat
    /// message (#135, related to #118/#119's REST-route limiters but
    /// distinct since this is a streaming RPC).
    pub fn with_heartbeat_rate_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.heartbeat_rate_limiter = Some(limiter);
        self
    }

    /// Mirrors `Server.CancelStream`: forcibly terminates `node_id`'s
    /// active heartbeat stream by tripping its watch channel, same as
    /// closing the Go `chan struct{}`. A no-op if the node has no active
    /// stream. The natural caller is wherever `NodeRegistry::revoke_node`
    /// gets invoked — `cluster_handlers::revoke_node` (#168) calls this via
    /// [`Self::stream_registry`]'s cloned handle rather than through this
    /// method directly, since the REST route never holds `&CoordinatorServer`.
    pub fn cancel_stream(&self, node_id: &str) {
        cancel_stream_in(&self.streams, node_id);
    }

    /// Clones out a [`StreamRegistry`] handle sharing this server's stream
    /// map — call before `self` is moved into `tonic`'s service wrapper.
    pub fn stream_registry(&self) -> StreamRegistry {
        StreamRegistry {
            streams: Arc::clone(&self.streams),
        }
    }

    /// Audits a report refused because the job is not pinned to `node_id`, the
    /// certificate's node. A node an earlier attempt was placed on is only
    /// late, so it is recorded as stale; any other is a security violation,
    /// which shares the SIEM/alert path of Seccomp / OOMKilled.
    fn audit_refused_report(&self, job: &JobRecord, node_id: &str, report: &str, violation: &str) {
        let Some(audit) = &self.audit else {
            return;
        };
        let logged = if job.ran_on_earlier_attempt(node_id) {
            audit.log_stale_node_report(node_id, &job.id, report)
        } else {
            audit.log_security_violation(node_id, &job.id, violation)
        };
        if let Err(err) = logged {
            tracing::warn!(error = %err, "audit refused report failed");
        }
    }
}

/// Mirrors `Server.CancelStream`. Free function (rather than a
/// `CoordinatorServer` method) so the spawned per-stream task in
/// `heartbeat` — which only holds cloned `Arc`s, not `&self` — can share
/// the exact same cleanup path `CoordinatorServer::cancel_stream` uses.
fn cancel_stream_in(streams: &Mutex<HashMap<String, StreamHandle>>, node_id: &str) {
    if let Some(handle) = streams
        .lock()
        .expect("streams lock poisoned")
        .remove(node_id)
    {
        let _ = handle.cancel.send(true);
    }
}

/// Mirrors `Server.registerStream`: stores a cancellation handle for
/// `node_id`'s stream, closing (tripping) any prior one first — a
/// reconnect under the same node ID kicks out the stale stream. Returns
/// the generation tag [`unregister_stream_in`] needs to safely clean up
/// only its own entry.
fn register_stream_in(
    streams: &Mutex<HashMap<String, StreamHandle>>,
    next_generation: &AtomicU64,
    node_id: &str,
) -> (u64, tokio::sync::watch::Receiver<bool>) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let generation = next_generation.fetch_add(1, Ordering::Relaxed);
    let mut guard = streams.lock().expect("streams lock poisoned");
    if let Some(old) = guard.insert(
        node_id.to_string(),
        StreamHandle {
            generation,
            cancel: tx,
        },
    ) {
        let _ = old.cancel.send(true);
    }
    (generation, rx)
}

/// Mirrors `Server.unregisterStream`: removes `node_id`'s entry only if it
/// still belongs to `generation` — guards against deleting a newer
/// stream's live entry after a same-node-id reconnect race.
fn unregister_stream_in(
    streams: &Mutex<HashMap<String, StreamHandle>>,
    node_id: &str,
    generation: u64,
) {
    let mut guard = streams.lock().expect("streams lock poisoned");
    if guard
        .get(node_id)
        .is_some_and(|h| h.generation == generation)
    {
        guard.remove(node_id);
    }
}

/// The transport-derived identity of the caller. No extension means the
/// interceptor did not run: refuse.
#[allow(clippy::result_large_err)] // tonic::Status is the error type gRPC code returns
fn peer_auth<T>(req: &Request<T>) -> Result<PeerAuth, Status> {
    req.extensions()
        .get::<PeerAuth>()
        .cloned()
        .ok_or_else(|| Status::unauthenticated("no verified connection identity"))
}

fn registry_err_to_status(err: RegistryError) -> Status {
    match err {
        RegistryError::InvalidNodeId(_) => Status::invalid_argument(err.to_string()),
        RegistryError::Revoked(_) => Status::permission_denied(err.to_string()),
        RegistryError::FingerprintMismatch(_) => Status::permission_denied(err.to_string()),
        RegistryError::MlDsaVerification(_) => Status::permission_denied(err.to_string()),
        RegistryError::NotRegistered(_) => Status::not_found(err.to_string()),
        RegistryError::ReservedNodeId(_) => Status::permission_denied(err.to_string()),
        RegistryError::CoordinatorIdentityUnset => Status::failed_precondition(err.to_string()),
        RegistryError::Persistence(_) => Status::internal(err.to_string()),
        RegistryError::CertificateRequired(_) => Status::permission_denied(err.to_string()),
        RegistryError::JoinRefused => Status::permission_denied(err.to_string()),
        RegistryError::IssueFailed(_) => Status::internal(err.to_string()),
    }
}

/// Most reported outputs read per result; later entries are never looked at.
const MAX_REPORTED_OUTPUTS: usize = 64;
const MAX_REPORTED_URI_LEN: usize = 2048;
const MAX_REPORTED_NAME_LEN: usize = 64;
const MAX_REPORTED_LOCAL_PATH: usize = 512;

/// Outcome of [`attest_outputs`]: the outputs to store and the audit strings
/// for dropped entries that are more than a shape error, such as an undeclared
/// name, another key or a missing checksum.
struct Attested {
    kept: Vec<ArtifactOutputRecord>,
    violations: Vec<&'static str>,
}

/// Shape check ported from Go's `validateReportedOutput`.
fn reported_output_is_well_formed(o: &helion_proto::ArtifactOutput) -> bool {
    let name = o.name.as_bytes();
    if name.is_empty() || name.len() > MAX_REPORTED_NAME_LEN {
        return false;
    }
    let name_ok = name
        .iter()
        .enumerate()
        .all(|(i, b)| b.is_ascii_uppercase() || *b == b'_' || (i > 0 && b.is_ascii_digit()));
    if !name_ok {
        return false;
    }
    if o.uri.is_empty()
        || o.uri.len() > MAX_REPORTED_URI_LEN
        || !(o.uri.starts_with("file://") || o.uri.starts_with("s3://"))
        || o.uri.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return false;
    }
    o.local_path.len() <= MAX_REPORTED_LOCAL_PATH && o.size >= 0
}

/// Keeps only the reported outputs that name an output the job declared and
/// whose uri ends with that output's key under this job
/// (`/jobs/{job_id}/{declared local_path}`, the key a node uploads to). The
/// declared path is used, not the reported one, so a node cannot point an
/// output at another file under its own prefix. The reported report is
/// untrusted: declared outputs come from the stored record. A suffix match
/// cannot tell which store the uri points at (`uri_has_key` is a suffix match); that limit is shared with Go.
///
/// A report with no checksum is dropped: every node sends one, and without it
/// the downstream download cannot be verified.
fn attest_outputs(
    job_id: &str,
    declared: &[ArtifactBindingRecord],
    reported: &[helion_proto::ArtifactOutput],
) -> Attested {
    let mut out = Attested {
        kept: Vec::new(),
        violations: Vec::new(),
    };
    for o in reported.iter().take(MAX_REPORTED_OUTPUTS) {
        if !reported_output_is_well_formed(o) {
            tracing::warn!(job_id, name = %o.name, reason = "malformed", "dropping reported output");
            continue;
        }
        let Some(decl) = declared.iter().find(|d| d.name == o.name) else {
            tracing::warn!(job_id, name = %o.name, reason = "undeclared", "dropping reported output");
            out.violations.push("output_name_undeclared");
            continue;
        };
        if out.kept.iter().any(|k| k.name == o.name) {
            tracing::warn!(job_id, name = %o.name, reason = "duplicate", "dropping reported output");
            continue;
        }
        let key_ok = match decl.local_path.as_deref() {
            Some(lp) if !lp.is_empty() => {
                let key = format!("jobs/{job_id}/{}", lp.replace('\\', "/"));
                helion_artifacts::uri_has_key(&o.uri, &key)
            }
            _ => false,
        };
        if !key_ok {
            tracing::warn!(job_id, name = %o.name, reason = "key mismatch", "dropping reported output");
            out.violations.push("output_prefix_mismatch");
            continue;
        }
        if o.sha256.is_empty() {
            tracing::warn!(job_id, name = %o.name, reason = "no checksum", "dropping reported output");
            out.violations.push("output_checksum_missing");
            continue;
        }
        out.kept.push(ArtifactOutputRecord {
            name: o.name.clone(),
            uri: o.uri.clone(),
            size: o.size,
            sha256: Some(o.sha256.clone()),
        });
    }
    out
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
        let auth = peer_auth(&request)?;
        // The token is read before `into_inner`, never logged, never in an error.
        let admitted = auth.tls
            && self.join_policy.admits(
                request
                    .metadata()
                    .get(join_token::METADATA_KEY)
                    .and_then(|v| v.to_str().ok()),
            );
        let req = request.into_inner();

        if req.node_id.is_empty() {
            return Err(Status::invalid_argument("node_id required"));
        }

        let Some(registry) = &self.registry else {
            // No registry injected — mirrors the Go fallback used by the
            // mTLS-handshake test path.
            return Ok(Response::new(RegisterResponse {
                node_id: req.node_id,
                ..Default::default()
            }));
        };

        let certificate = (!req.certificate.is_empty()).then_some(req.certificate.as_slice());
        let register_auth = RegisterAuth {
            cert_cn: auth.node_cn,
            admitted,
        };
        let outcome = registry
            .register(
                &req.node_id,
                &req.address,
                req.labels.clone(),
                certificate,
                &register_auth,
            )
            .map_err(|err| {
                match &err {
                    RegistryError::JoinRefused => {
                        tracing::warn!(
                            node_id = %req.node_id,
                            reason = "join refused",
                            "register refused"
                        );
                    }
                    RegistryError::CertificateRequired(_) => {
                        tracing::warn!(
                            node_id = %req.node_id,
                            reason = "certificate required",
                            "register refused"
                        );
                    }
                    _ => {}
                }
                registry_err_to_status(err)
            })?;

        Ok(Response::new(RegisterResponse {
            node_id: req.node_id,
            heartbeat_interval_seconds: self.heartbeat_interval_seconds,
            signed_certificate: outcome.signed_certificate.unwrap_or_default(),
            ..Default::default()
        }))
    }

    type HeartbeatStream = std::pin::Pin<
        Box<dyn tonic::codegen::tokio_stream::Stream<Item = Result<HeartbeatAck, Status>> + Send>,
    >;

    /// Mirrors `Server.Heartbeat`'s bidi-stream loop: for each inbound
    /// `HeartbeatMessage`, checks the per-node-id rate limiter and the
    /// stream's revocation channel, delegates to
    /// `NodeRegistry::handle_heartbeat`, and sends back an ack. A heartbeat
    /// from a node that never called `register` terminates the stream with
    /// `NotFound`, same as the Go original's `ErrNodeNotRegistered`
    /// handling — the node must call `Register` before sending heartbeats.
    async fn heartbeat(
        &self,
        request: Request<Streaming<HeartbeatMessage>>,
    ) -> Result<Response<Self::HeartbeatStream>, Status> {
        // Identity comes from the certificate, checked before anything is spawned.
        let cn = self.require_certificate(&request)?;
        let mut inbound = request.into_inner();
        let registry = self.registry.clone();
        let rate_limiter = self.heartbeat_rate_limiter.clone();
        let audit = self.audit.clone();
        let streams = Arc::clone(&self.streams);
        let next_generation = Arc::clone(&self.next_generation);
        let (tx, rx) = tokio::sync::mpsc::channel(16);

        tokio::spawn(async move {
            // Registered on the first message that carries a node_id —
            // mirrors Go's `doneCh`/`streamNodeID`, deferred registration.
            let mut cancel_rx: Option<(String, u64, tokio::sync::watch::Receiver<bool>)> = None;

            loop {
                let msg = match inbound.message().await {
                    Ok(Some(msg)) => msg,
                    Ok(None) => break, // client closed the send side
                    Err(_) => break,   // context cancelled / network error
                };

                // Every message, before the rate limiter, the stream map and
                // the registry: the node id must be the certificate's.
                if msg.node_id.is_empty() {
                    let _ = tx
                        .send(Err(Status::invalid_argument("node_id required")))
                        .await;
                    break;
                }
                if msg.node_id != cn {
                    tracing::warn!(
                        certificate_node = %cn,
                        claimed_node = %msg.node_id,
                        "heartbeat node_id does not match certificate"
                    );
                    let _ = tx
                        .send(Err(Status::permission_denied(
                            "certificate does not match node_id",
                        )))
                        .await;
                    break;
                }
                if registry.as_ref().is_some_and(|r| r.is_revoked(&cn)) {
                    let _ = tx
                        .send(Err(Status::unauthenticated("node is revoked")))
                        .await;
                    break;
                }

                if cancel_rx.is_none() {
                    let (generation, rx_cancel) =
                        register_stream_in(&streams, &next_generation, &cn);
                    cancel_rx = Some((cn.clone(), generation, rx_cancel));
                }

                // Check whether this stream has been revoked via
                // cancel_stream. Non-blocking — mirrors Go's `select {
                // case <-doneCh: ...; default: }`.
                if let Some((node_id, _, rx_cancel)) = &cancel_rx {
                    if *rx_cancel.borrow() {
                        let _ = tx
                            .send(Err(Status::unauthenticated(format!(
                                "node {node_id} has been revoked — stream terminated"
                            ))))
                            .await;
                        break;
                    }
                }

                // Rate-limit per heartbeat message; streaming RPCs bypass
                // unary interceptors.
                if let Some(limiter) = &rate_limiter {
                    if !limiter.allow(&cn) {
                        if let Some(audit) = &audit {
                            let details = serde_json::json!({ "node_id": cn });
                            if let Err(err) = audit.log(
                                EventType::RateLimitHit,
                                &cn,
                                details,
                                Some(&Principal::node(cn.clone())),
                            ) {
                                tracing::warn!(
                                    node_id = %cn,
                                    error = %err,
                                    "audit log rate_limit_hit failed"
                                );
                            }
                        }
                        let _ = tx
                            .send(Err(Status::resource_exhausted(format!(
                                "heartbeat rate limit exceeded for node {cn}"
                            ))))
                            .await;
                        break;
                    }
                }

                if let Some(registry) = &registry {
                    let capacity = HeartbeatCapacity {
                        cpu_millicores: msg.cpu_millicores,
                        total_mem_bytes: msg.total_memory_bytes,
                        max_slots: msg.max_slots,
                        total_gpus: msg.total_gpus,
                        gpus_in_use: msg.gpus_in_use,
                    };
                    match registry.handle_heartbeat(&cn, msg.running_jobs, capacity) {
                        Ok(()) => {}
                        Err(RegistryError::NotRegistered(node_id)) => {
                            let _ = tx
                                .send(Err(Status::not_found(format!(
                                    "node not registered: call Register before sending heartbeats: {node_id}"
                                ))))
                                .await;
                            break;
                        }
                        Err(err) => {
                            tracing::error!(node_id = %cn, %err, "heartbeat handler error");
                            // Non-fatal for other errors — log and continue,
                            // same as the Go original.
                        }
                    }
                }

                let ack = HeartbeatAck {
                    seq: msg.seq,
                    command: NodeCommand::None as i32,
                };
                if tx.send(Ok(ack)).await.is_err() {
                    break; // receiver dropped
                }
            }

            // Mirrors `unregisterStream`'s deferred cleanup: only remove
            // this stream's own entry, guarded by generation so a
            // same-node-id reconnect's newer entry survives.
            if let Some((node_id, generation, _)) = cancel_rx {
                unregister_stream_in(&streams, &node_id, generation);
            }
        });

        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        Ok(Response::new(Box::pin(stream)))
    }

    /// Mirrors `Server.ReportResult`: pins the reporting node, runs the
    /// dispatching->running waypoint transition the state machine requires
    /// before landing on a terminal status, then completed/failed, audits
    /// refused reports and security violations, gives the job a chance to retry, and (if not
    /// retried) notifies the workflow system before acking.
    async fn report_result(&self, request: Request<JobResult>) -> Result<Response<Ack>, Status> {
        // The gate comes first, before any lookup (no existence oracle).
        let cn = self.require_node(&request, &request.get_ref().node_id)?;
        self.require_enrolled(&cn)?;
        let result = request.into_inner();

        let job = self.jobs.get(&result.job_id).map_err(store_err_to_status)?;

        // A job's node_id is pinned at dispatch time. A node reporting a
        // result for a job pinned to a *different* node is either a stale
        // retry after reassignment or a compromised node attempting to
        // poison another node's job — reject either way, and audit which of
        // the two it was (`audit_refused_report`). A job with no pin
        // is refused too (fail closed). The comparison is with the
        // certificate's node id, never the message's.
        match &job.node_id {
            Some(pinned) if pinned == &cn => {}
            Some(_) => {
                self.audit_refused_report(&job, &cn, "result", "node_id_mismatch");
                return Err(Status::permission_denied(format!(
                    "job {} was dispatched to a different node",
                    result.job_id
                )));
            }
            None => {
                return Err(Status::permission_denied(format!(
                    "job {} is not pinned to a node",
                    result.job_id
                )));
            }
        }

        let mut opts = TransitionOptions {
            node_id: Some(cn.clone()),
            exit_code: result.exit_code,
            err_msg: None,
            // An absent message (Go node, older agent) stays None; a field
            // is taken only when its reported flag is set.
            usage: result.usage.as_ref().map(|u| JobUsageReport {
                peak_memory_bytes: u.memory_reported.then_some(u.peak_memory_bytes),
                cpu_time_us: u.cpu_reported.then_some(u.cpu_time_us),
            }),
        };

        // Audit security violations (Seccomp, OOMKilled) reported by the node.
        // A job already finished writes none; a running service is not
        // finished.
        if !job.status().is_terminal() || job.service_running() {
            if let Some(audit) = &self.audit {
                if matches!(result.error.as_str(), "Seccomp" | "OOMKilled") {
                    if let Err(err) =
                        audit.log_security_violation(&cn, &result.job_id, &result.error)
                    {
                        tracing::warn!(error = %err, "audit security violation failed");
                    }
                }
            }
        }

        if job.status() == JobStatus::Dispatching {
            // A ready report may have moved the job to `serve_ready`, or only
            // as far as `running`, since `job` was read.
            match self
                .jobs
                .transition(&result.job_id, JobStatus::Running, opts.clone())
            {
                Ok(_)
                | Err(JobStoreError::AlreadyTerminal(_, JobStatus::ServeReady))
                | Err(JobStoreError::InvalidTransition {
                    from: JobStatus::Running,
                    ..
                }) => {}
                Err(err) => return Err(store_err_to_status(err)),
            }
        }

        // Store the outputs the node reports (untrusted) before the job
        // reads Completed. A store error fails the report so a job never
        // completes without its outputs; `Ok(false)` (already finished or
        // cancelled) is left to the final transition to reject.
        if result.success {
            let declared = job
                .spec
                .as_ref()
                .map(|s| s.outputs.as_slice())
                .unwrap_or(&[]);
            let attested = attest_outputs(&result.job_id, declared, &result.outputs);
            if !declared.is_empty() && attested.kept.len() < declared.len() {
                tracing::warn!(
                    job_id = %result.job_id,
                    declared = declared.len(),
                    kept = attested.kept.len(),
                    "fewer outputs kept than declared"
                );
            }
            if let Some(audit) = &self.audit {
                for violation in &attested.violations {
                    if let Err(err) = audit.log_security_violation(&cn, &result.job_id, violation) {
                        tracing::warn!(error = %err, "audit output violation failed");
                    }
                }
            }
            if !attested.kept.is_empty() {
                let uploaded: Vec<(String, i64)> = attested
                    .kept
                    .iter()
                    .map(|o| (o.uri.clone(), o.size))
                    .collect();
                let stored = self
                    .jobs
                    .set_resolved_outputs(&result.job_id, attested.kept)
                    .map_err(store_err_to_status)?;
                // `false` is a job already finished or cancelled, such as a
                // replayed report.
                if stored {
                    if let Some(bus) = &self.event_bus {
                        for (uri, size) in &uploaded {
                            bus.publish(artifact_transfer_event(
                                topics::ARTIFACT_UPLOADED,
                                &result.job_id,
                                uri,
                                *size,
                            ));
                        }
                    }
                }
            }
        }

        let target = if result.success {
            JobStatus::Completed
        } else {
            if !result.error.is_empty() {
                opts.err_msg = Some(result.error.clone());
            }
            JobStatus::Failed
        };

        match self.jobs.transition(&result.job_id, target, opts) {
            Ok(_) => {
                if let Some(services) = &self.services {
                    services.delete(&result.job_id);
                }
            }
            // The end of a ready service: its status is final, so there is no
            // retry, workflow notice or output.
            Err(JobStoreError::AlreadyTerminal(_, JobStatus::ServeReady)) => {
                if self
                    .jobs
                    .mark_service_ended(&result.job_id, &cn, job.dispatched_at_nanos)
                    .map_err(store_err_to_status)?
                {
                    if let Some(services) = &self.services {
                        services.delete(&result.job_id);
                    }
                    tracing::warn!(
                        job_id = %result.job_id,
                        node_id = %cn,
                        success = result.success,
                        exit_code = result.exit_code,
                        error = %result.error,
                        "a serve_ready service ended; the job keeps serve_ready"
                    );
                }
                return Ok(Response::new(Ack { ok: true }));
            }
            Err(err) => return Err(store_err_to_status(err)),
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

    /// Mirrors `Server.StreamLogs`: stores each chunk, publishes it as a
    /// `job.log` event and acks the stream. `/ws/jobs/{id}/logs` is still a
    /// stub (as in Go).
    ///
    /// A chunk is accepted only for a job pinned to the certificate's node,
    /// whether or not a store is wired. The job's status is deliberately not
    /// checked: a node sends output before `ReportResult`, so the job is
    /// normally still pinned and in flight. Output that arrives after the
    /// result (an older node, or a send that outlived the node's time limit)
    /// finds the job finished (terminal transitions keep `node_id`; only
    /// retry, rerun and requeue clear it) or unpinned.
    ///
    /// A chunk is filed under the run it names, so that late output does not
    /// pass for a newer run's. The name is the node's claim: run ids are
    /// dispatch times, so one later than the record's run (for a job with no
    /// run yet, later than now) is a run not issued, and it is not believed.
    /// Such a chunk, and one naming no run (older agent), is filed
    /// under the run the record names when it arrives. If another node has
    /// the job, the chunk is refused.
    ///
    /// Secrets are scrubbed before the write so no plaintext reaches disk.
    /// A failed write is logged, publishes no event and the stream is still
    /// acked. The event's copy of the text has NUL replaced; the stored one
    /// keeps it.
    async fn stream_logs(
        &self,
        request: Request<Streaming<LogChunk>>,
    ) -> Result<Response<Ack>, Status> {
        let cn = self.require_certificate(&request)?;
        if let Some(registry) = &self.registry {
            if registry.is_revoked(&cn) {
                return Err(Status::permission_denied("node is revoked"));
            }
        }
        self.require_enrolled(&cn)?;
        let mut stream = request.into_inner();
        while let Some(chunk) = stream.message().await? {
            if chunk.node_id != cn {
                return Err(Status::permission_denied(
                    "certificate does not match node_id",
                ));
            }
            let job = self.jobs.get(&chunk.job_id).map_err(store_err_to_status)?;
            match &job.node_id {
                Some(pinned) if pinned == &cn => {}
                Some(_) => {
                    self.audit_refused_report(&job, &cn, "log", "node_id_mismatch");
                    tracing::warn!(
                        job_id = %chunk.job_id,
                        node_id = %cn,
                        "log chunk for a job pinned to another node"
                    );
                    return Err(Status::permission_denied(
                        "job is not assigned to this node",
                    ));
                }
                // No audit, since this is no violation: a retry unpins the job,
                // and late output of that attempt is refused here until the
                // job is dispatched again.
                None => {
                    tracing::warn!(
                        job_id = %chunk.job_id,
                        node_id = %cn,
                        "log chunk for a job not assigned to any node"
                    );
                    return Err(Status::permission_denied(
                        "job is not assigned to this node",
                    ));
                }
            }
            if chunk.data.is_empty() {
                continue;
            }
            let Some(log_store) = &self.log_store else {
                tracing::warn!(
                    job_id = %chunk.job_id,
                    seq = chunk.seq,
                    "no log store wired, dropping log chunk"
                );
                continue;
            };
            let mut data = String::from_utf8_lossy(&chunk.data).into_owned();
            if let Some(spec) = job.spec.as_ref().filter(|s| !s.secret_keys.is_empty()) {
                data = helion_logstore::scrub_chunk(
                    &data,
                    &crate::log_handlers::collect_secret_values(&spec.env, &spec.secret_keys),
                );
            }
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as i64)
                .unwrap_or_default();
            let current = crate::run_id(&job);
            let bound = if current == 0 { timestamp } else { current };
            let run_id = if chunk.run_id > 0 && chunk.run_id <= bound {
                chunk.run_id
            } else {
                current
            };
            // Postgres refuses NUL in TEXT and JSONB, and one refused row fails the sink's whole batch.
            let published = self
                .event_bus
                .as_ref()
                .map(|bus| (bus, data.replace('\0', "\u{FFFD}")));
            let stored = log_store.append(LogEntry {
                job_id: chunk.job_id.clone(),
                seq: chunk.seq,
                data,
                timestamp,
                run_id,
            });
            if let Some((bus, data)) = published.filter(|_| stored.is_ok()) {
                bus.publish(helion_events::Event::new(
                    topics::JOB_LOG,
                    serde_json::json!({
                        "job_id": chunk.job_id,
                        "seq": chunk.seq as i64,
                        "data": data,
                        // A string: nanoseconds do not fit a JavaScript number.
                        "run_id": run_id.to_string(),
                    }),
                ));
            }
            if let Err(err) = stored {
                tracing::warn!(
                    job_id = %chunk.job_id,
                    seq = chunk.seq,
                    error = %err,
                    "failed to store log chunk"
                );
            }
        }
        Ok(Response::new(Ack { ok: true }))
    }

    /// Mirrors `Server.ReportServiceEvent`: updates the in-memory
    /// `ServiceRegistry` (which will back `GET /api/services/{id}` once
    /// that REST handler is ported), drives the `ServeReady` transition on
    /// the first healthy probe, and audits the readiness flip.
    async fn report_service_event(
        &self,
        request: Request<ServiceEvent>,
    ) -> Result<Response<Ack>, Status> {
        let cn = self.require_node(&request, &request.get_ref().node_id)?;
        self.require_enrolled(&cn)?;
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
        let mut ended = false;
        let mut waiting_service = false;
        if let Ok(job) = self.jobs.get(&evt.job_id) {
            // A `None` pin is a mismatch too (fail closed), and is audited, so
            // a late event after a retry is recorded as stale.
            if job.node_id.as_deref() != Some(cn.as_str()) {
                self.audit_refused_report(
                    &job,
                    &cn,
                    "service_event",
                    "service_event_node_id_mismatch",
                );
                return Err(Status::permission_denied(format!(
                    "service event for job {} was reported by the wrong node",
                    evt.job_id
                )));
            }
            owner_principal = job.owner_principal.clone();
            ended = job.process_ended();
            waiting_service = job.status() == JobStatus::Dispatching
                && job.spec.as_ref().is_some_and(|s| s.service.is_some());
        }

        // A late event must not list an ended service again.
        if ended {
            services.delete(&evt.job_id);
        } else {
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
                            + std::time::Duration::new(
                                ts.seconds.max(0) as u64,
                                ts.nanos.max(0) as u32,
                            )
                    })
                    .unwrap_or_else(std::time::SystemTime::now),
                owner_principal,
            });
            // A result can land between the first read and the upsert.
            if self.jobs.get(&evt.job_id).is_ok_and(|j| j.process_ended()) {
                services.delete(&evt.job_id);
            }
        }

        // The first healthy probe moves the job to `serve_ready` so a workflow
        // containing this service can reach completion. A node job is still
        // dispatching at its first ready report, so it passes through running.
        if evt.ready {
            let opts = TransitionOptions {
                node_id: (!evt.node_id.is_empty()).then(|| evt.node_id.clone()),
                ..Default::default()
            };
            if waiting_service {
                // A refusal shows in the move below.
                let _ = self
                    .jobs
                    .transition(&evt.job_id, JobStatus::Running, opts.clone());
            }
            match self
                .jobs
                .transition(&evt.job_id, JobStatus::ServeReady, opts)
            {
                Ok(_) => {
                    if let Some(workflows) = &self.workflows {
                        workflows.on_job_completed(&evt.job_id, JobStatus::ServeReady, &self.jobs);
                    }
                }
                // A repeated report.
                Err(JobStoreError::AlreadyTerminal(_, JobStatus::ServeReady)) => {}
                Err(err) => tracing::warn!(
                    job_id = %evt.job_id,
                    node_id = %evt.node_id,
                    %err,
                    "ready report: the job was not moved to serve_ready"
                ),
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

        // The node reports only on a readiness change, so each accepted report
        // is one transition.
        if let Some(bus) = &self.event_bus {
            bus.publish(helion_events::Event::new(
                topics::SERVICE_PROBE_TRANSITION,
                serde_json::json!({
                    "job_id": evt.job_id,
                    "new_state": if evt.ready { "ready" } else { "unhealthy" },
                    "consecutive_fails": evt.consecutive_failures,
                }),
            ));
        }

        Ok(Response::new(Ack { ok: true }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_scheduler::status::JobStatus as Status_;

    /// Attaches the identity the interceptor would derive from a TLS handshake.
    fn peer<T>(mut r: Request<T>, cn: Option<&str>) -> Request<T> {
        r.extensions_mut().insert(PeerAuth {
            tls: true,
            node_cn: cn.map(str::to_string),
        });
        r
    }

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
            TransitionOptions {
                node_id: Some(node_id.to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    }

    #[tokio::test]
    async fn report_result_success_transitions_to_completed() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let server = CoordinatorServer::new(jobs.clone());

        let resp = server
            .report_result(peer(
                Request::new(JobResult {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    success: true,
                    exit_code: 0,
                    ..Default::default()
                }),
                Some("node-1"),
            ))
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
            .report_result(peer(
                Request::new(JobResult {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    success: false,
                    exit_code: 1,
                    error: "boom".into(),
                    ..Default::default()
                }),
                Some("node-1"),
            ))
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
            .report_result(peer(
                Request::new(JobResult {
                    job_id: "job-1".into(),
                    node_id: "node-2".into(),
                    success: true,
                    ..Default::default()
                }),
                Some("node-2"),
            ))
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
            .report_result(peer(
                Request::new(JobResult {
                    job_id: "missing".into(),
                    node_id: "node-1".into(),
                    ..Default::default()
                }),
                Some("node-1"),
            ))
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
            .register(peer(
                Request::new(RegisterRequest {
                    node_id: "node-1".into(),
                    ..Default::default()
                }),
                None,
            ))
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
        let server = CoordinatorServer::new(jobs)
            .with_registry(registry.clone(), 15)
            .with_join_policy(JoinPolicy::Open);

        let resp = server
            .register(peer(
                Request::new(RegisterRequest {
                    node_id: "node-1".into(),
                    address: "10.0.0.1:9090".into(),
                    ..Default::default()
                }),
                None,
            ))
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
        let server = CoordinatorServer::new(jobs)
            .with_registry(registry, 10)
            .with_join_policy(JoinPolicy::Open);

        let err = server
            .register(peer(
                Request::new(RegisterRequest {
                    node_id: "-bad".into(),
                    ..Default::default()
                }),
                None,
            ))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    // ── heartbeat ────────────────────────────────────────────────────

    /// `Request<Streaming<T>>` can't be constructed directly outside the
    /// tonic codegen path — same loopback-gRPC pattern `stream_logs_drains_
    /// and_acks` uses.
    #[allow(clippy::result_large_err)] // tonic::Status is the error type gRPC code returns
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
                .add_service(CoordinatorServiceServer::with_interceptor(
                    server,
                    |mut r: Request<()>| -> Result<Request<()>, Status> {
                        r.extensions_mut().insert(PeerAuth {
                            tls: true,
                            node_cn: Some("node-1".into()),
                        });
                        Ok(r)
                    },
                ))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });

        helion_proto::coordinator_service_client::CoordinatorServiceClient::connect(format!(
            "http://{addr}"
        ))
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn heartbeat_from_registered_node_is_acked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_jdir, jobs) = open_store();
        let registry = open_registry(dir.path());
        registry
            .register(
                "node-1",
                "10.0.0.1:9090",
                Default::default(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        let server = CoordinatorServer::new(jobs).with_registry(registry.clone(), 10);
        let mut client = serve_heartbeat(server).await;

        let msgs = vec![HeartbeatMessage {
            node_id: "node-1".into(),
            seq: 1,
            running_jobs: 2,
            ..Default::default()
        }];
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

        // The certificate is node-1's and node-1 never registered: identity
        // passes, the registry answers NotRegistered.
        let msgs = vec![HeartbeatMessage {
            node_id: "node-1".into(),
            seq: 1,
            ..Default::default()
        }];
        let mut stream = client
            .heartbeat(tokio_stream::iter(msgs))
            .await
            .unwrap()
            .into_inner();

        let err = stream.message().await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    // ── #135: revocation-triggered stream teardown + rate limiting ─────

    #[test]
    fn register_stream_in_closes_prior_stream_on_reconnect() {
        let streams = Mutex::new(HashMap::new());
        let next_generation = AtomicU64::new(0);
        let (gen1, mut rx1) = register_stream_in(&streams, &next_generation, "node-1");
        let (gen2, _rx2) = register_stream_in(&streams, &next_generation, "node-1");
        assert_ne!(gen1, gen2);
        // The reconnect tripped the first stream's cancel channel.
        assert!(*rx1.borrow_and_update());
    }

    #[test]
    fn cancel_stream_in_trips_channel_and_removes_entry() {
        let streams = Mutex::new(HashMap::new());
        let next_generation = AtomicU64::new(0);
        let (_gen, mut rx) = register_stream_in(&streams, &next_generation, "node-1");
        assert!(!*rx.borrow());
        cancel_stream_in(&streams, "node-1");
        assert!(*rx.borrow_and_update());
        assert!(streams.lock().unwrap().is_empty());
    }

    #[test]
    fn cancel_stream_in_is_noop_for_unknown_node() {
        let streams: Mutex<HashMap<String, StreamHandle>> = Mutex::new(HashMap::new());
        cancel_stream_in(&streams, "nope"); // must not panic
        assert!(streams.lock().unwrap().is_empty());
    }

    #[test]
    fn unregister_stream_in_respects_generation_guard() {
        let streams = Mutex::new(HashMap::new());
        let next_generation = AtomicU64::new(0);
        let (gen1, _rx1) = register_stream_in(&streams, &next_generation, "node-1");
        // A stale generation (as if the old stream's deferred cleanup ran
        // after a reconnect already registered a newer one) must not
        // remove the live entry.
        let (gen2, _rx2) = register_stream_in(&streams, &next_generation, "node-1");
        unregister_stream_in(&streams, "node-1", gen1);
        assert!(streams.lock().unwrap().contains_key("node-1"));
        unregister_stream_in(&streams, "node-1", gen2);
        assert!(streams.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn heartbeat_revoked_via_cancel_stream_terminates_with_unauthenticated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_jdir, jobs) = open_store();
        let registry = open_registry(dir.path());
        registry
            .register(
                "node-1",
                "10.0.0.1:9090",
                Default::default(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        let server = CoordinatorServer::new(jobs).with_registry(registry, 10);
        // Grab a handle to the same stream registry the spawned heartbeat
        // task will use, before `server` moves into the gRPC service —
        // `cancel_stream_in`/`streams` are visible here since `tests` is a
        // descendant module of `coordinator_server`, same as any other
        // private-item access from a `#[cfg(test)]` submodule.
        let streams = Arc::clone(&server.streams);
        let mut client = serve_heartbeat(server).await;

        // Bidi-stream via an mpsc-backed sender so the test controls when
        // each message goes out, instead of a fixed `tokio_stream::iter`.
        let (msg_tx, msg_rx) = tokio::sync::mpsc::channel(4);
        let mut stream = client
            .heartbeat(tokio_stream::wrappers::ReceiverStream::new(msg_rx))
            .await
            .unwrap()
            .into_inner();

        msg_tx
            .send(HeartbeatMessage {
                node_id: "node-1".into(),
                seq: 1,
                ..Default::default()
            })
            .await
            .unwrap();
        let ack = stream.message().await.unwrap().unwrap();
        assert_eq!(ack.seq, 1);

        // Revoke node-1's stream out-of-band, same as an admin-triggered
        // NodeRegistry::revoke_node would (once a Rust REST route exists).
        cancel_stream_in(&streams, "node-1");

        msg_tx
            .send(HeartbeatMessage {
                node_id: "node-1".into(),
                seq: 2,
                ..Default::default()
            })
            .await
            .unwrap();
        let err = stream.message().await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn heartbeat_rate_limit_terminates_stream_with_resource_exhausted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_jdir, jobs) = open_store();
        let registry = open_registry(dir.path());
        registry
            .register(
                "node-1",
                "10.0.0.1:9090",
                Default::default(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
        // burst 1: the second message in the same instant exceeds it.
        let limiter = Arc::new(RateLimiter::new(0.001, 1.0));
        let server = CoordinatorServer::new(jobs)
            .with_registry(registry, 10)
            .with_heartbeat_rate_limiter(limiter);
        let mut client = serve_heartbeat(server).await;

        let msgs = vec![
            HeartbeatMessage {
                node_id: "node-1".into(),
                seq: 1,
                ..Default::default()
            },
            HeartbeatMessage {
                node_id: "node-1".into(),
                seq: 2,
                ..Default::default()
            },
        ];
        let mut stream = client
            .heartbeat(tokio_stream::iter(msgs))
            .await
            .unwrap()
            .into_inner();

        let ack = stream.message().await.unwrap().unwrap();
        assert_eq!(ack.seq, 1);
        let err = stream.message().await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::ResourceExhausted);
    }

    #[tokio::test]
    async fn report_result_node_id_mismatch_logs_security_violation() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let audit = open_audit(dir.path());
        let server = CoordinatorServer::new(jobs).with_audit(audit.clone());

        server
            .report_result(peer(
                Request::new(JobResult {
                    job_id: "job-1".into(),
                    node_id: "node-2".into(),
                    success: true,
                    ..Default::default()
                }),
                Some("node-2"),
            ))
            .await
            .unwrap_err();

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event_type,
            helion_audit::EventType::SecurityViolation
        );
    }

    #[tokio::test]
    async fn report_result_seccomp_error_logs_security_violation() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let audit = open_audit(dir.path());
        let server = CoordinatorServer::new(jobs).with_audit(audit.clone());

        server
            .report_result(peer(
                Request::new(JobResult {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    success: false,
                    error: "Seccomp".into(),
                    ..Default::default()
                }),
                Some("node-1"),
            ))
            .await
            .unwrap();

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event_type,
            helion_audit::EventType::SecurityViolation
        );
    }

    #[tokio::test]
    async fn report_result_non_security_error_does_not_audit() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let audit = open_audit(dir.path());
        let server = CoordinatorServer::new(jobs).with_audit(audit.clone());

        server
            .report_result(peer(
                Request::new(JobResult {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    success: false,
                    error: "boom".into(),
                    ..Default::default()
                }),
                Some("node-1"),
            ))
            .await
            .unwrap();

        assert!(audit
            .query_events(helion_audit::Query::default())
            .unwrap()
            .is_empty());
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
            vec![
                WorkflowJob::new("a"),
                WorkflowJob::new("b").depends_on(["a"]),
            ],
        );
        workflows.submit(wf).unwrap();
        workflows.start("wf-1", &jobs).unwrap();

        jobs.transition(
            "wf-1/a",
            JobStatus::Dispatching,
            TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();

        let server = CoordinatorServer::new(jobs.clone()).with_workflows(workflows.clone());

        server
            .report_result(peer(
                Request::new(JobResult {
                    job_id: "wf-1/a".into(),
                    node_id: "node-1".into(),
                    success: true,
                    ..Default::default()
                }),
                Some("node-1"),
            ))
            .await
            .unwrap();

        assert_eq!(
            workflows.eligible_jobs("wf-1", &jobs),
            vec!["wf-1/b".to_string()]
        );
    }

    #[tokio::test]
    async fn report_service_event_without_registry_acks_and_drops() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let server = CoordinatorServer::new(jobs.clone());

        let resp = server
            .report_service_event(peer(
                Request::new(ServiceEvent {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    ready: true,
                    ..Default::default()
                }),
                Some("node-1"),
            ))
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
        let server = CoordinatorServer::new(jobs).with_services(Arc::new(ServiceRegistry::new()));

        let err = server
            .report_service_event(peer(Request::new(ServiceEvent::default()), Some("node-1")))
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
            TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let services = Arc::new(ServiceRegistry::new());
        let server = CoordinatorServer::new(jobs.clone()).with_services(services.clone());

        let resp = server
            .report_service_event(peer(
                Request::new(ServiceEvent {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    node_address: "10.0.0.4".into(),
                    port: 8080,
                    health_path: "/healthz".into(),
                    ready: true,
                    ..Default::default()
                }),
                Some("node-1"),
            ))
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
            TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let services = Arc::new(ServiceRegistry::new());
        let server = CoordinatorServer::new(jobs.clone()).with_services(services.clone());

        server
            .report_service_event(peer(
                Request::new(ServiceEvent {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    ready: false,
                    consecutive_failures: 3,
                    ..Default::default()
                }),
                Some("node-1"),
            ))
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
            .report_service_event(peer(
                Request::new(ServiceEvent {
                    job_id: "job-1".into(),
                    node_id: "node-2".into(),
                    ready: true,
                    ..Default::default()
                }),
                Some("node-2"),
            ))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert!(services.get("job-1").is_none());
    }

    #[tokio::test]
    async fn report_service_event_audits_a_node_that_never_ran_the_job_as_a_violation() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let audit = open_audit(dir.path());
        let server = CoordinatorServer::new(jobs)
            .with_services(Arc::new(ServiceRegistry::new()))
            .with_audit(audit.clone());

        let err = server
            .report_service_event(peer(
                Request::new(ServiceEvent {
                    job_id: "job-1".into(),
                    node_id: "node-2".into(),
                    ..Default::default()
                }),
                Some("node-2"),
            ))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event_type,
            helion_audit::EventType::SecurityViolation
        );
    }

    /// Fails `job-1`'s first attempt on `node-1` and retries it.
    fn retry_off_node_1(jobs: &JobStore) {
        for status in [Status_::Running, Status_::Failed] {
            jobs.transition("job-1", status, TransitionOptions::default())
                .unwrap();
        }
        assert!(jobs.retry_if_eligible("job-1", 0.0));
    }

    fn dispatch_to_node_2(jobs: &JobStore) {
        jobs.transition(
            "job-1",
            Status_::Dispatching,
            TransitionOptions {
                node_id: Some("node-2".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    }

    /// The audit log holds `count` events, all of them stale node reports.
    fn assert_stale_reports(audit: &AuditLogger, count: usize) {
        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), count);
        for event in events {
            assert_eq!(event.event_type, helion_audit::EventType::StaleNodeReport);
        }
    }

    #[tokio::test]
    async fn stream_logs_audits_an_earlier_attempts_node_as_stale() {
        let (dir, jobs) = open_store();
        submit_retryable(&jobs);
        retry_off_node_1(&jobs);
        dispatch_to_node_2(&jobs);
        let audit = open_audit(dir.path());
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let server = CoordinatorServer::new(jobs)
            .with_audit(audit.clone())
            .with_log_store(logs.clone());
        let mut client = serve_heartbeat(server).await;

        let err = client
            .stream_logs(tokio_stream::iter(vec![chunk("job-1", 1, b"late")]))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert!(logs.get("job-1").unwrap().is_empty());
        assert_stale_reports(&audit, 1);
    }

    #[tokio::test]
    async fn report_result_audits_an_earlier_attempts_node_as_stale() {
        let (dir, jobs) = open_store();
        submit_retryable(&jobs);
        retry_off_node_1(&jobs);
        dispatch_to_node_2(&jobs);
        let audit = open_audit(dir.path());
        let server = CoordinatorServer::new(jobs).with_audit(audit.clone());

        let err = server
            .report_result(peer(
                Request::new(JobResult {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    success: true,
                    ..Default::default()
                }),
                Some("node-1"),
            ))
            .await
            .unwrap_err();

        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert_stale_reports(&audit, 1);
    }

    #[tokio::test]
    async fn report_service_event_audits_an_earlier_attempts_node_as_stale() {
        let (dir, jobs) = open_store();
        submit_retryable(&jobs);
        retry_off_node_1(&jobs);
        let audit = open_audit(dir.path());
        let services = Arc::new(ServiceRegistry::new());
        let server = CoordinatorServer::new(jobs.clone())
            .with_services(services.clone())
            .with_audit(audit.clone());
        let late = || {
            peer(
                Request::new(ServiceEvent {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    ready: true,
                    ..Default::default()
                }),
                Some("node-1"),
            )
        };

        // Unpinned first, then pinned to another node.
        let err = server.report_service_event(late()).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert_stale_reports(&audit, 1);

        dispatch_to_node_2(&jobs);
        let err = server.report_service_event(late()).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert_stale_reports(&audit, 2);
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
            .report_service_event(peer(
                Request::new(ServiceEvent {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    ready: false,
                    ..Default::default()
                }),
                Some("node-1"),
            ))
            .await
            .unwrap();

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event_type,
            helion_audit::EventType::ServiceUnhealthy
        );
    }

    /// `Request<Streaming<T>>` can't be constructed directly outside the
    /// tonic codegen path, so this exercises `stream_logs` end-to-end over
    /// a real loopback gRPC connection, same pattern as this crate's
    /// `GrpcNodeDispatcher` tests use for `NodeService`.
    #[tokio::test]
    #[allow(clippy::result_large_err)] // tonic::Status is the error type gRPC code returns
    async fn stream_logs_drains_and_acks() {
        use helion_proto::coordinator_service_client::CoordinatorServiceClient;
        use helion_proto::coordinator_service_server::CoordinatorServiceServer;

        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let server = CoordinatorServer::new(jobs);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(CoordinatorServiceServer::with_interceptor(
                    server,
                    |mut r: Request<()>| -> Result<Request<()>, Status> {
                        r.extensions_mut().insert(PeerAuth {
                            tls: true,
                            node_cn: Some("node-1".into()),
                        });
                        Ok(r)
                    },
                ))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });

        let mut client = CoordinatorServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let chunks = vec![
            LogChunk {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                data: b"out".to_vec(),
                seq: 1,
                sent_at: None,
                run_id: 0,
            },
            LogChunk {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                data: b"err".to_vec(),
                seq: 2,
                sent_at: None,
                run_id: 0,
            },
        ];
        let resp = client
            .stream_logs(tokio_stream::iter(chunks))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.ok);
    }

    fn chunk(job_id: &str, seq: u64, data: &[u8]) -> LogChunk {
        LogChunk {
            job_id: job_id.into(),
            node_id: "node-1".into(),
            data: data.to_vec(),
            seq,
            sent_at: None,
            run_id: 0,
        }
    }

    #[tokio::test]
    async fn stream_logs_stores_chunks_readable_over_rest() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        for status in [Status_::Running, Status_::Completed] {
            jobs.transition("job-1", status, TransitionOptions::default())
                .unwrap();
        }
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let server = CoordinatorServer::new(jobs.clone()).with_log_store(logs.clone());
        let mut client = serve_heartbeat(server).await;
        let run_id = crate::run_id(&jobs.get("job-1").unwrap()).to_string();

        let chunks = vec![chunk("job-1", 1, b"out"), chunk("job-1", 2, b"err")];
        let resp = client
            .stream_logs(tokio_stream::iter(chunks))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.ok);

        let (url, token) = serve_logs(dir.path(), jobs, logs).await;

        let body = get_json(&url, &token).await;
        assert_eq!(body["total"], 2);
        assert_eq!(body["entries"][0]["seq"], 1);
        assert_eq!(body["entries"][0]["data"], "out");
        assert_eq!(body["entries"][1]["seq"], 2);
        assert_eq!(body["entries"][1]["data"], "err");
        assert_eq!(body["run_id"], serde_json::Value::String(run_id));
        assert_eq!(body["runs"].as_array().map(Vec::len), Some(1));
    }

    /// Serves `GET /jobs/{id}/logs` over `jobs` and `logs`. Returns the URL of
    /// `job-1`'s output and an admin token for it.
    async fn serve_logs(
        dir: &std::path::Path,
        jobs: Arc<JobStore>,
        logs: Arc<helion_logstore::MemLogStore>,
    ) -> (String, String) {
        let auth_store =
            Arc::new(helion_persistence::Store::open(dir.join("auth-db")).expect("open"));
        let tokens = Arc::new(helion_auth::TokenManager::new(auth_store, None).unwrap());
        let token = tokens
            .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let app = crate::log_handlers::router(crate::log_handlers::LogApiState {
            jobs,
            auth: crate::auth::AuthState {
                tokens,
                groups: None,
            },
            log_store: logs,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/jobs/job-1/logs"), token)
    }

    async fn get_json(url: &str, token: &str) -> serde_json::Value {
        reqwest::Client::new()
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    fn texts(body: &serde_json::Value) -> Vec<&str> {
        body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["data"].as_str().unwrap())
            .collect()
    }

    /// Runs `job-1` twice: the first run prints "one" and "two" and fails, the
    /// second prints `second` and completes. Returns the URL and token of
    /// [`serve_logs`], and the two run ids.
    async fn serve_two_runs(
        second: Vec<LogChunk>,
    ) -> (tempfile::TempDir, String, String, [String; 2]) {
        let (dir, jobs) = open_store();
        submit_retryable(&jobs);
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let server = CoordinatorServer::new(jobs.clone()).with_log_store(logs.clone());
        let mut client = serve_heartbeat(server).await;
        let run_id = || crate::run_id(&jobs.get("job-1").unwrap()).to_string();

        let first_id = run_id();
        let first = vec![chunk("job-1", 1, b"one"), chunk("job-1", 2, b"two")];
        client.stream_logs(tokio_stream::iter(first)).await.unwrap();
        for status in [Status_::Running, Status_::Failed] {
            jobs.transition("job-1", status, TransitionOptions::default())
                .unwrap();
        }
        assert!(jobs.retry_if_eligible("job-1", 0.0));
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        dispatch_to_node_1(&jobs);
        let second_id = run_id();
        client
            .stream_logs(tokio_stream::iter(second))
            .await
            .unwrap();
        for status in [Status_::Running, Status_::Completed] {
            jobs.transition("job-1", status, TransitionOptions::default())
                .unwrap();
        }

        let (url, token) = serve_logs(dir.path(), jobs, logs).await;
        (dir, url, token, [first_id, second_id])
    }

    #[tokio::test]
    async fn get_job_logs_shows_the_current_run_and_takes_run_id() {
        let (_dir, url, token, [first, second]) =
            serve_two_runs(vec![chunk("job-1", 1, b"again")]).await;

        for query in ["", "?run_id=junk"] {
            let body = get_json(&format!("{url}{query}"), &token).await;
            assert_eq!(texts(&body), ["again"], "query {query:?}");
            assert_eq!(body["run_id"], serde_json::json!(second));
            assert_eq!(body["runs"], serde_json::json!([first, second]));
        }

        let body = get_json(&format!("{url}?run_id={first}"), &token).await;
        assert_eq!(texts(&body), ["one", "two"]);
        assert_eq!(body["run_id"], serde_json::json!(first));

        let body = get_json(&format!("{url}?tail=1&run_id={first}"), &token).await;
        assert_eq!(texts(&body), ["two"]);
    }

    #[tokio::test]
    async fn get_job_logs_shows_nothing_for_an_ended_run_that_printed_nothing() {
        let (_dir, url, token, [first, second]) = serve_two_runs(Vec::new()).await;

        let body = get_json(&url, &token).await;
        assert!(texts(&body).is_empty());
        assert_eq!(body["total"], 0);
        assert_eq!(body["run_id"], serde_json::json!(second));
        assert_eq!(body["runs"], serde_json::json!([first]));
    }

    /// Submits `job-1` with retries left and dispatches it to `node-1`.
    fn submit_retryable(jobs: &JobStore) {
        let mut record = helion_scheduler::record::JobRecord::new("job-1");
        record.retry_policy = Some(
            helion_scheduler::retry::RetryPolicy {
                max_attempts: 3,
                ..Default::default()
            }
            .into(),
        );
        jobs.submit_record(record).unwrap();
        dispatch_to_node_1(jobs);
    }

    fn dispatch_to_node_1(jobs: &JobStore) {
        jobs.transition(
            "job-1",
            Status_::Dispatching,
            TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    }

    /// Streams two chunks from the first run, ends it with `end_and_requeue`,
    /// dispatches the job again and streams one chunk from the second run.
    async fn assert_runs_kept_apart(end_and_requeue: impl FnOnce(&JobStore)) {
        let (_dir, jobs) = open_store();
        submit_retryable(&jobs);
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let server = CoordinatorServer::new(jobs.clone()).with_log_store(logs.clone());
        let mut client = serve_heartbeat(server).await;

        let first = vec![chunk("job-1", 1, b"one"), chunk("job-1", 2, b"two")];
        client.stream_logs(tokio_stream::iter(first)).await.unwrap();
        end_and_requeue(&jobs);
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        dispatch_to_node_1(&jobs);
        client
            .stream_logs(tokio_stream::iter(vec![chunk("job-1", 1, b"again")]))
            .await
            .unwrap();

        let entries = logs.get("job-1").unwrap();
        assert_eq!(entries.len(), 3);
        let current = crate::run_id(&jobs.get("job-1").unwrap());
        let shown = helion_logstore::select_run(entries, Some(current), true, None);
        assert_eq!(shown.runs.len(), 2);
        assert_eq!(shown.entries.len(), 1);
        assert_eq!(shown.entries[0].data, "again");
    }

    #[tokio::test]
    async fn stored_output_of_a_retried_run_is_kept_apart() {
        assert_runs_kept_apart(|jobs| {
            for status in [Status_::Running, Status_::Failed] {
                jobs.transition(
                    "job-1",
                    status,
                    TransitionOptions {
                        exit_code: 1,
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            assert!(jobs.retry_if_eligible("job-1", 0.0));
        })
        .await;
    }

    #[tokio::test]
    async fn stored_output_of_a_rerun_is_kept_apart() {
        assert_runs_kept_apart(|jobs| {
            jobs.cancel_job("job-1", "test").unwrap();
            jobs.reset_for_rerun("job-1").unwrap();
        })
        .await;
    }

    /// A chunk from `node-1` that names `run_id`.
    fn chunk_of_run(seq: u64, data: &[u8], run_id: i64) -> LogChunk {
        LogChunk {
            run_id,
            ..chunk("job-1", seq, data)
        }
    }

    #[tokio::test]
    async fn stream_logs_files_a_late_chunk_under_the_run_it_names() {
        let (_dir, jobs) = open_store();
        submit_retryable(&jobs);
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let server = CoordinatorServer::new(jobs.clone()).with_log_store(logs.clone());
        let mut client = serve_heartbeat(server).await;

        let first = crate::run_id(&jobs.get("job-1").unwrap());
        for status in [Status_::Running, Status_::Failed] {
            jobs.transition("job-1", status, TransitionOptions::default())
                .unwrap();
        }
        assert!(jobs.retry_if_eligible("job-1", 0.0));
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        dispatch_to_node_1(&jobs);
        let second = crate::run_id(&jobs.get("job-1").unwrap());
        assert!(first < second);

        client
            .stream_logs(tokio_stream::iter(vec![chunk_of_run(1, b"late", first)]))
            .await
            .unwrap();

        let entries = logs.get("job-1").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].run_id, first);
        let shown = helion_logstore::select_run(entries, Some(second), true, None);
        assert!(shown.entries.is_empty());
    }

    #[tokio::test]
    async fn stream_logs_ignores_a_run_later_than_the_current_one() {
        let (_dir, jobs) = open_store();
        submit_retryable(&jobs);
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let server = CoordinatorServer::new(jobs.clone()).with_log_store(logs.clone());
        let mut client = serve_heartbeat(server).await;
        let current = crate::run_id(&jobs.get("job-1").unwrap());

        client
            .stream_logs(tokio_stream::iter(vec![chunk_of_run(
                1,
                b"ahead",
                current + 1,
            )]))
            .await
            .unwrap();

        assert_eq!(logs.get("job-1").unwrap()[0].run_id, current);
    }

    #[tokio::test]
    async fn stream_logs_bounds_a_named_run_by_now_for_a_job_with_no_run() {
        let (_dir, jobs) = open_store();
        jobs.submit_record(helion_scheduler::record::JobRecord::new("job-1"))
            .unwrap();
        jobs.transition(
            "job-1",
            Status_::Scheduled,
            TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(crate::run_id(&jobs.get("job-1").unwrap()), 0);
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let server = CoordinatorServer::new(jobs).with_log_store(logs.clone());
        let mut client = serve_heartbeat(server).await;

        let chunks = vec![
            chunk_of_run(1, b"past", 5),
            chunk_of_run(2, b"ahead", i64::MAX),
        ];
        client
            .stream_logs(tokio_stream::iter(chunks))
            .await
            .unwrap();

        let runs: Vec<(u64, i64)> = logs
            .get("job-1")
            .unwrap()
            .iter()
            .map(|e| (e.seq, e.run_id))
            .collect();
        assert_eq!(runs, [(1, 5), (2, 0)]);
    }

    #[tokio::test]
    async fn stream_logs_scrubs_secrets_before_storing() {
        let (_dir, jobs) = open_store();
        let record = helion_scheduler::record::JobRecord::new("job-1").with_spec(
            helion_scheduler::record::JobSpec {
                env: HashMap::from([("TOKEN".to_string(), "s3cret".to_string())]),
                secret_keys: vec!["TOKEN".to_string()],
                ..Default::default()
            },
        );
        jobs.submit_record(record).unwrap();
        jobs.transition(
            "job-1",
            Status_::Dispatching,
            TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let server = CoordinatorServer::new(jobs).with_log_store(logs.clone());
        let mut client = serve_heartbeat(server).await;

        client
            .stream_logs(tokio_stream::iter(vec![chunk("job-1", 1, b"token=s3cret")]))
            .await
            .unwrap();

        let entries = logs.get("job-1").unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].data.contains("[REDACTED]"));
        assert!(!entries[0].data.contains("s3cret"));
    }

    #[tokio::test]
    async fn stream_logs_refuses_a_job_not_pinned_to_the_caller() {
        let (dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-other", "node-2");
        jobs.submit("job-unpinned").unwrap();
        let audit = open_audit(dir.path());
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let bus = EventBus::new(0);
        let mut sub = bus.subscribe([topics::JOB_LOG]);
        let server = CoordinatorServer::new(jobs)
            .with_audit(audit.clone())
            .with_log_store(logs.clone())
            .with_event_bus(bus.clone());
        let mut client = serve_heartbeat(server).await;

        for (job_id, code) in [
            ("job-other", tonic::Code::PermissionDenied),
            ("job-unpinned", tonic::Code::PermissionDenied),
            ("job-unknown", tonic::Code::NotFound),
        ] {
            let err = client
                .stream_logs(tokio_stream::iter(vec![chunk(job_id, 1, b"out")]))
                .await
                .unwrap_err();
            assert_eq!(err.code(), code, "{job_id}");
            assert!(logs.get(job_id).unwrap().is_empty(), "{job_id}");
        }
        tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
            .await
            .expect_err("a refused chunk published a job.log event");

        // Only the job pinned elsewhere is a security violation.
        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event_type,
            helion_audit::EventType::SecurityViolation
        );
    }

    struct FailingLogStore;

    impl LogStore for FailingLogStore {
        fn append(&self, _entry: LogEntry) -> helion_logstore::Result<()> {
            Err(helion_logstore::Error::Confirm("boom".into()))
        }

        fn get(&self, _job_id: &str) -> helion_logstore::Result<Vec<LogEntry>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn stream_logs_acks_when_the_store_fails() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let server = CoordinatorServer::new(jobs).with_log_store(Arc::new(FailingLogStore));
        let mut client = serve_heartbeat(server).await;

        let resp = client
            .stream_logs(tokio_stream::iter(vec![chunk("job-1", 1, b"out")]))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.ok);
    }

    #[tokio::test]
    async fn stream_logs_publishes_job_log_scrubbed() {
        let (_dir, jobs) = open_store();
        let record = helion_scheduler::record::JobRecord::new("job-1").with_spec(
            helion_scheduler::record::JobSpec {
                env: HashMap::from([("TOKEN".to_string(), "s3cret".to_string())]),
                secret_keys: vec!["TOKEN".to_string()],
                ..Default::default()
            },
        );
        jobs.submit_record(record).unwrap();
        jobs.transition(
            "job-1",
            Status_::Dispatching,
            TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let bus = EventBus::new(0);
        let mut sub = bus.subscribe([topics::JOB_LOG]);
        let run_id = crate::run_id(&jobs.get("job-1").unwrap()).to_string();
        let server = CoordinatorServer::new(jobs)
            .with_log_store(Arc::new(helion_logstore::MemLogStore::default()))
            .with_event_bus(bus.clone());
        let mut client = serve_heartbeat(server).await;

        client
            .stream_logs(tokio_stream::iter(vec![chunk("job-1", 1, b"token=s3cret")]))
            .await
            .unwrap();

        let event = tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
            .await
            .expect("no job.log event")
            .unwrap();
        let object = event.data;
        assert_eq!(object.as_object().unwrap().len(), 4);
        assert_eq!(object["run_id"], serde_json::Value::String(run_id));
        assert_eq!(object["job_id"], "job-1");
        assert_eq!(object["seq"], 1);
        let data = object["data"].as_str().unwrap();
        assert!(data.contains("[REDACTED]"));
        assert!(!data.contains("s3cret"));
    }

    #[tokio::test]
    async fn stream_logs_publishes_nul_replaced() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let logs = Arc::new(helion_logstore::MemLogStore::default());
        let bus = EventBus::new(0);
        let mut sub = bus.subscribe([topics::JOB_LOG]);
        let server = CoordinatorServer::new(jobs)
            .with_log_store(logs.clone())
            .with_event_bus(bus.clone());
        let mut client = serve_heartbeat(server).await;

        client
            .stream_logs(tokio_stream::iter(vec![chunk("job-1", 1, b"a\0b")]))
            .await
            .unwrap();

        let event = tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
            .await
            .expect("no job.log event")
            .unwrap();
        let object = event.data;
        assert_eq!(object["data"], "a\u{FFFD}b");
        assert_eq!(logs.get("job-1").unwrap()[0].data, "a\0b");
    }

    #[tokio::test]
    async fn stream_logs_publishes_nothing_when_the_store_fails() {
        let (_dir, jobs) = open_store();
        submit_dispatching(&jobs, "job-1", "node-1");
        let bus = EventBus::new(0);
        let mut sub = bus.subscribe([topics::JOB_LOG]);
        let server = CoordinatorServer::new(jobs)
            .with_log_store(Arc::new(FailingLogStore))
            .with_event_bus(bus.clone());
        let mut client = serve_heartbeat(server).await;

        client
            .stream_logs(tokio_stream::iter(vec![chunk("job-1", 1, b"out")]))
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
            .await
            .expect_err("an unstored chunk published a job.log event");
    }

    // ── reported outputs (#231) ──────────────────────────────────────

    fn declared(name: &str, local_path: &str) -> ArtifactBindingRecord {
        ArtifactBindingRecord {
            name: name.to_string(),
            local_path: Some(local_path.to_string()),
            ..Default::default()
        }
    }

    fn reported(name: &str, uri: &str) -> helion_proto::ArtifactOutput {
        helion_proto::ArtifactOutput {
            name: name.to_string(),
            uri: uri.to_string(),
            size: 3,
            sha256: "ab".repeat(32),
            ..Default::default()
        }
    }

    /// `job-1`, declaring output `OUT` at `out.bin`, `Dispatching` on
    /// `node-1`.
    fn submit_declaring_out(jobs: &JobStore) {
        let record = helion_scheduler::record::JobRecord::new("job-1").with_spec(
            helion_scheduler::record::JobSpec {
                outputs: vec![declared("OUT", "out.bin")],
                ..Default::default()
            },
        );
        jobs.submit_record(record).unwrap();
        jobs.transition(
            "job-1",
            Status_::Dispatching,
            TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn result_request(success: bool, output: helion_proto::ArtifactOutput) -> Request<JobResult> {
        peer(
            Request::new(JobResult {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                success,
                outputs: vec![output],
                ..Default::default()
            }),
            Some("node-1"),
        )
    }

    fn stored_outputs(jobs: &JobStore) -> Vec<ArtifactOutputRecord> {
        jobs.get("job-1").unwrap().spec.unwrap().resolved_outputs
    }

    const OUT_URI: &str = "s3://b/jobs/job-1/out.bin";

    #[tokio::test]
    async fn report_result_stores_declared_outputs_then_completes() {
        let (_dir, jobs) = open_store();
        submit_declaring_out(&jobs);
        let server = CoordinatorServer::new(jobs.clone());

        server
            .report_result(result_request(true, reported("OUT", OUT_URI)))
            .await
            .unwrap();

        assert_eq!(jobs.get("job-1").unwrap().status(), Status_::Completed);
        let outputs = stored_outputs(&jobs);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].name, "OUT");
        assert_eq!(outputs[0].uri, OUT_URI);
    }

    #[tokio::test]
    async fn report_result_failure_stores_no_outputs() {
        let (_dir, jobs) = open_store();
        submit_declaring_out(&jobs);
        let server = CoordinatorServer::new(jobs.clone());

        server
            .report_result(result_request(false, reported("OUT", OUT_URI)))
            .await
            .unwrap();

        assert!(stored_outputs(&jobs).is_empty());
    }

    #[tokio::test]
    async fn report_result_audits_an_undeclared_output() {
        let (dir, jobs) = open_store();
        submit_declaring_out(&jobs);
        let audit = open_audit(dir.path());
        let server = CoordinatorServer::new(jobs.clone()).with_audit(audit.clone());

        server
            .report_result(result_request(true, reported("OTHER", OUT_URI)))
            .await
            .unwrap();

        assert!(stored_outputs(&jobs).is_empty());
        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event_type,
            helion_audit::EventType::SecurityViolation
        );
    }

    #[tokio::test]
    async fn report_result_replay_keeps_the_first_outputs() {
        let (_dir, jobs) = open_store();
        submit_declaring_out(&jobs);
        let server = CoordinatorServer::new(jobs.clone());
        server
            .report_result(result_request(true, reported("OUT", OUT_URI)))
            .await
            .unwrap();

        server
            .report_result(result_request(
                true,
                reported("OUT", "s3://other/jobs/job-1/out.bin"),
            ))
            .await
            .unwrap_err();

        assert_eq!(stored_outputs(&jobs)[0].uri, OUT_URI);
    }

    #[tokio::test]
    async fn transfer_event_report_result_publishes_uploaded() {
        let (_dir, jobs) = open_store();
        let record = helion_scheduler::record::JobRecord::new("job-1").with_spec(
            helion_scheduler::record::JobSpec {
                outputs: vec![declared("OUT", "out.bin"), declared("LOG", "log.txt")],
                ..Default::default()
            },
        );
        jobs.submit_record(record).unwrap();
        jobs.transition(
            "job-1",
            Status_::Dispatching,
            TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let bus = EventBus::new(0);
        let mut sub = bus.subscribe([topics::ARTIFACT_UPLOADED]);
        let server = CoordinatorServer::new(jobs.clone()).with_event_bus(bus.clone());
        let log_uri = "s3://b/jobs/job-1/log.txt";
        let report = || {
            peer(
                Request::new(JobResult {
                    job_id: "job-1".into(),
                    node_id: "node-1".into(),
                    success: true,
                    outputs: vec![
                        reported("OUT", OUT_URI),
                        reported("LOG", log_uri),
                        reported("EXTRA", "s3://b/jobs/job-1/extra.bin"),
                    ],
                    ..Default::default()
                }),
                Some("node-1"),
            )
        };

        server.report_result(report()).await.unwrap();

        for uri in [OUT_URI, log_uri] {
            let event = tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
                .await
                .expect("no artifact.uploaded event")
                .unwrap();
            assert_eq!(event.topic, topics::ARTIFACT_UPLOADED);
            assert_eq!(
                event.data,
                serde_json::json!({"job_id": "job-1", "uri": uri, "bytes": 3, "duration_ms": 0})
            );
        }
        tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
            .await
            .expect_err("expected no event for the undeclared output");

        server.report_result(report()).await.unwrap_err();
        tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
            .await
            .expect_err("expected no event for a replayed report");
    }

    #[test]
    fn attest_drops_a_key_that_is_not_the_outputs() {
        let out = attest_outputs(
            "job-1",
            &[declared("OUT", "out.bin")],
            &[
                reported("OUT", "s3://b/jobs/job-2/out.bin"),
                reported("OUT", "s3://b/jobs/job-1/other.bin"),
            ],
        );

        assert!(out.kept.is_empty());
        assert_eq!(out.violations, ["output_prefix_mismatch"; 2]);
    }

    #[test]
    fn attest_matches_a_backslash_local_path() {
        let out = attest_outputs(
            "job-1",
            &[declared("OUT", "dir\\out.bin")],
            &[reported("OUT", "s3://b/jobs/job-1/dir/out.bin")],
        );

        assert_eq!(out.kept.len(), 1);
    }

    #[test]
    fn attest_keeps_the_first_of_duplicate_names() {
        let out = attest_outputs(
            "job-1",
            &[declared("OUT", "out.bin")],
            &[
                reported("OUT", OUT_URI),
                reported("OUT", "s3://other/jobs/job-1/out.bin"),
            ],
        );

        assert_eq!(out.kept.len(), 1);
        assert_eq!(out.kept[0].uri, OUT_URI);
    }

    #[test]
    fn attest_reads_only_the_first_64() {
        let names: Vec<String> = (0..65).map(|i| format!("OUT_{i}")).collect();
        let decls: Vec<_> = names.iter().map(|n| declared(n, n)).collect();
        let reports: Vec<_> = names
            .iter()
            .map(|n| reported(n, &format!("s3://b/jobs/job-1/{n}")))
            .collect();

        let out = attest_outputs("job-1", &decls, &reports);

        assert_eq!(out.kept.len(), 64);
    }

    #[test]
    fn attest_drops_a_malformed_entry_without_audit() {
        let mut negative = reported("OUT", OUT_URI);
        negative.size = -1;
        let out = attest_outputs(
            "job-1",
            &[declared("OUT", "out.bin")],
            &[reported("OUT", "http://b/jobs/job-1/out.bin"), negative],
        );

        assert!(out.kept.is_empty());
        assert!(out.violations.is_empty());
    }

    #[tokio::test]
    async fn service_ready_event_completes_the_workflow() {
        use helion_scheduler::workflow::{Workflow, WorkflowJob, WorkflowStatus};

        let dir = tempfile::tempdir().expect("tempdir");
        let (_jdir, jobs) = open_store();
        let workflows =
            Arc::new(WorkflowStore::open(dir.path().join("wf-db")).expect("open wf store"));
        let wf = Workflow::new("wf-1", "serve", "owner-1", 50, vec![WorkflowJob::new("a")]);
        workflows.submit(wf).unwrap();
        workflows.start("wf-1", &jobs).unwrap();
        for status in [Status_::Dispatching, Status_::Running] {
            let opts = TransitionOptions {
                node_id: Some("node-1".to_string()),
                ..Default::default()
            };
            jobs.transition("wf-1/a", status, opts).unwrap();
        }
        let server = CoordinatorServer::new(jobs.clone())
            .with_workflows(workflows.clone())
            .with_services(Arc::new(ServiceRegistry::new()));

        server
            .report_service_event(peer(
                Request::new(ServiceEvent {
                    job_id: "wf-1/a".into(),
                    node_id: "node-1".into(),
                    ready: true,
                    ..Default::default()
                }),
                Some("node-1"),
            ))
            .await
            .unwrap();

        assert_eq!(
            workflows.get("wf-1").unwrap().status(),
            WorkflowStatus::Completed
        );
    }

    #[tokio::test]
    async fn register_refuses_a_revoked_node_and_admits_another() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_jdir, jobs) = open_store();
        let registry = open_registry(dir.path());
        registry.revoke_node("node-1", "test").unwrap();
        let server = CoordinatorServer::new(jobs)
            .with_registry(registry.clone(), 10)
            .with_join_policy(JoinPolicy::Open);
        let request = |node_id: &str| {
            peer(
                Request::new(RegisterRequest {
                    node_id: node_id.into(),
                    address: "10.0.0.1:9090".into(),
                    ..Default::default()
                }),
                None,
            )
        };

        let err = server.register(request("node-1")).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert!(registry.lookup("node-1").is_none());

        server.register(request("node-2")).await.unwrap();
        assert!(registry.lookup("node-2").is_some());
    }

    // ── services reported from `Dispatching` (#304, #302) ────────────

    /// `job-1`, a service job, `Dispatching` on `node-1`.
    fn submit_service(jobs: &JobStore) {
        let record = helion_scheduler::record::JobRecord::new("job-1").with_spec(
            helion_scheduler::record::JobSpec {
                service: Some(helion_scheduler::record::ServiceSpecRecord {
                    port: 8080,
                    health_path: "/healthz".into(),
                    health_initial_ms: 0,
                }),
                ..Default::default()
            },
        );
        jobs.submit_record(record).unwrap();
        dispatch_to_node_1(jobs);
    }

    fn service_event(ready: bool) -> Request<ServiceEvent> {
        peer(
            Request::new(ServiceEvent {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                node_address: "10.0.0.4".into(),
                port: 8080,
                ready,
                ..Default::default()
            }),
            Some("node-1"),
        )
    }

    fn service_result(error: &str) -> Request<JobResult> {
        peer(
            Request::new(JobResult {
                job_id: "job-1".into(),
                node_id: "node-1".into(),
                success: error.is_empty(),
                error: error.to_string(),
                ..Default::default()
            }),
            Some("node-1"),
        )
    }

    /// A server with a service registry, whose `job-1` a ready report has
    /// taken from `Dispatching` to `serve_ready`.
    async fn ready_service(jobs: &Arc<JobStore>) -> (CoordinatorServer, Arc<ServiceRegistry>) {
        submit_service(jobs);
        let services = Arc::new(ServiceRegistry::new());
        let server = CoordinatorServer::new(jobs.clone()).with_services(services.clone());
        server
            .report_service_event(service_event(true))
            .await
            .unwrap();
        (server, services)
    }

    #[tokio::test]
    async fn ready_report_moves_a_dispatching_service_to_serve_ready() {
        let (_dir, jobs) = open_store();
        submit_service(&jobs);
        assert_eq!(jobs.get("job-1").unwrap().status(), Status_::Dispatching);
        let server =
            CoordinatorServer::new(jobs.clone()).with_services(Arc::new(ServiceRegistry::new()));

        server
            .report_service_event(service_event(true))
            .await
            .unwrap();

        assert_eq!(jobs.get("job-1").unwrap().status(), Status_::ServeReady);
    }

    #[tokio::test]
    async fn late_ready_report_does_not_list_an_ended_service_again() {
        let (_dir, jobs) = open_store();
        let (server, services) = ready_service(&jobs).await;
        assert!(services.get("job-1").is_some());

        server.report_result(service_result("")).await.unwrap();
        assert!(services.get("job-1").is_none(), "listed after the result");

        server
            .report_service_event(service_event(true))
            .await
            .unwrap();
        assert!(services.get("job-1").is_none(), "listed by a late report");
    }

    #[tokio::test]
    async fn result_for_a_running_service_marks_it_ended() {
        let (_dir, jobs) = open_store();
        let (server, _services) = ready_service(&jobs).await;
        assert_eq!(jobs.running_services().len(), 1);

        let ack = server
            .report_result(service_result(""))
            .await
            .unwrap()
            .into_inner();

        assert!(ack.ok);
        assert!(jobs.running_services().is_empty());
        assert_eq!(jobs.get("job-1").unwrap().status(), Status_::ServeReady);
    }

    #[tokio::test]
    async fn oom_kill_of_a_running_service_is_audited() {
        let (dir, jobs) = open_store();
        let (server, _services) = ready_service(&jobs).await;
        let audit = open_audit(dir.path());
        let server = server.with_audit(audit.clone());

        server
            .report_result(service_result("OOMKilled"))
            .await
            .unwrap();

        let events = audit.query_events(helion_audit::Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].event_type,
            helion_audit::EventType::SecurityViolation
        );
        assert_eq!(events[0].details["violation"], "OOMKilled");
    }

    #[test]
    fn attest_drops_an_output_with_no_checksum() {
        let mut unsummed = reported("OUT", OUT_URI);
        unsummed.sha256 = String::new();

        let out = attest_outputs("job-1", &[declared("OUT", "out.bin")], &[unsummed]);

        assert!(out.kept.is_empty());
        assert_eq!(out.violations, ["output_checksum_missing"]);
    }

    #[tokio::test]
    async fn probe_transition_is_published_for_ready_and_unhealthy_reports() {
        let (_dir, jobs) = open_store();
        submit_service(&jobs);
        let bus = EventBus::new(0);
        let mut sub = bus.subscribe([topics::SERVICE_PROBE_TRANSITION]);
        let server = CoordinatorServer::new(jobs)
            .with_services(Arc::new(ServiceRegistry::new()))
            .with_event_bus(bus.clone());

        for (ready, state) in [(true, "ready"), (false, "unhealthy")] {
            server
                .report_service_event(service_event(ready))
                .await
                .unwrap();
            let event = tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv())
                .await
                .expect("no service.probe_transition event")
                .unwrap();
            assert_eq!(
                event.data,
                serde_json::json!({"job_id": "job-1", "new_state": state, "consecutive_fails": 0})
            );
        }
    }
}
