> **Audience:** engineers
> **Scope:** gRPC, REST, WebSocket, and event-bus contracts that shape coordinator↔node and dashboard↔coordinator traffic.
> **Depth:** reference

# Protocols

Protocol Buffers are the single source of truth for all coordinator↔node
communication. The `.proto` files live under [`../../proto/`](../../proto/)
and the Rust crates generate their gRPC stubs from them at build time
(`crates/helion-proto/build.rs`).

## 1. gRPC

### `CoordinatorService` (coordinator exposes)

```protobuf
service CoordinatorService {
  // Node registers itself; coordinator issues a signed certificate.
  rpc Register(RegisterRequest) returns (RegisterResponse);

  // Long-lived bidi stream: node sends HeartbeatMessage, coordinator
  // answers each with a HeartbeatAck (echoed seq + NodeCommand). The
  // Rust coordinator always sends NODE_COMMAND_NONE.
  rpc Heartbeat(stream HeartbeatMessage) returns (stream HeartbeatAck);

  // Node reports job completion (success, failure, or timeout).
  rpc ReportResult(JobResult) returns (Ack);

  // Node sends log chunks. The Rust node sends a job's stdout and stderr
  // once the run has ended, not while it runs.
  rpc StreamLogs(stream LogChunk) returns (Ack);

  // Node reports a service-job readiness transition (feature 17).
  rpc ReportServiceEvent(ServiceEvent) returns (Ack);
}
```

### `NodeService` (node agent exposes)

```protobuf
service NodeService {
  // Coordinator dispatches a job to this node.
  rpc Dispatch(DispatchRequest) returns (DispatchAck);

  // Coordinator requests cancellation of a running job.
  rpc Cancel(CancelRequest) returns (Ack);

  // Job counts. The Rust node reports cpu_percent, mem_percent and
  // uptime_seconds as 0, and the Rust coordinator does not call it.
  rpc GetMetrics(Empty) returns (NodeMetrics);
}
```

`DispatchRequest` carries `env` (key-value map), `timeout_seconds`, and a
`ResourceLimits` block (`memory_bytes`, `cpu_quota_us`, `cpu_period_us`)
forwarded by the node agent to the runtime. The Rust node runs every job
through `helion-runtime` (`--runtime-socket`), which applies the limits with
cgroup v2 on Linux. A job that asks for limits the runtime cannot apply is
refused, unless the operator set `HELION_RUNTIME_LIMITS=best-effort`.

### ML additions

Two proto additions in `proto/node.proto` shipped with features 11–19:

```protobuf
message DispatchRequest {
  // ... existing fields ...
  repeated ArtifactBinding inputs  = 8;    // feature 12
  repeated ArtifactBinding outputs = 9;
  ServiceSpec              service = 12;   // feature 17
  uint32                   gpus    = 11;   // feature 15
  map<string, string>      node_selector = 10; // feature 14
}

message ArtifactBinding {
  string name       = 1;
  string uri        = 2;
  string local_path = 3;
  string sha256     = 4;  // feature 13 — verified-download attestation
}

message ServiceSpec {
  uint32 port              = 1;
  string health_path       = 2;
  uint32 health_initial_ms = 3;
}
```

One new `ReportServiceEvent` RPC on `CoordinatorService` that the
node-side prober calls on ready/unhealthy transitions
(see [components.md § 5.5](components.md#55-service-mode)).

## 2. REST

Every submit/register endpoint below accepts the `?dry_run=true` query
parameter (feature 24). A dry-run request runs through the full
middleware chain (auth → rate limit → body cap → validators), then
returns `200 OK` with `{"dry_run": true, ...}` instead of performing any
durable write or dispatch. A job or workflow dry run still publishes
`submission.recorded` on the event bus with `dry_run: true`; a dataset or
model dry run publishes nothing. Dry-run emits a distinct audit event
(`job_dry_run`, `workflow_dry_run`, `dataset.dry_run`, `model.dry_run`) so
reviewers can filter probes from real submissions. Accepted values
(case-insensitive), the same on every endpoint: `1`/`true`/`yes` (truthy) and
`0`/`false`/`no`/empty (falsy). Any other value returns `400` so a typo never
silently becomes a real submission.

The Rust coordinator refuses, at submit, a job id, workflow id or workflow
job name that is empty, is over 128 bytes, holds `/`, `\` or a control
character, or is `.` or `..`; other characters are accepted, and ids
already stored are not re-checked. The Go coordinator refused only empty
ones. A workflow job's id is `{workflow_id}/{name}`.

| Method | Path | Auth | Description |
|---|---|---|---|
| `GET` | `/healthz` | none | Liveness probe |
| `GET` | `/readyz` | none | Readiness probe with subsystem checks |
| `POST` | `/jobs` | Bearer | Submit job `{id, command, args, env, timeout_seconds, limits, priority, resources, retry_policy}` (`?dry_run=true`) |
| `GET` | `/jobs` | Bearer | List jobs (paginated, sorted newest-first, filterable by status) |
| `GET` | `/jobs/{id}` | Bearer | Get single job |
| `POST` | `/jobs/{id}/cancel` | Bearer | Cancel a non-terminal job, or stop a `serve_ready` node service (its status stays `serve_ready`) |
| `GET` | `/jobs/{id}/logs` | Bearer | Retrieve stored job stdout/stderr (`?tail=N`). The Rust coordinator returns one run: `?run_id=` picks another, `runs` lists those stored. The Go coordinator returned every stored chunk. The Rust coordinator files a chunk under the run the node names (`LogChunk.run_id`), unless that run is later than the job's current one, and under the current run if none is named. Both nodes name the run; a node built before it did names none, so its late output can be filed under the newer run |
| `POST` | `/workflows` | Bearer | Submit workflow DAG `{id, name, priority, jobs}` (`?dry_run=true`) |
| `GET` | `/workflows` | Bearer | List workflows (paginated) |
| `GET` | `/workflows/{id}` | Bearer | Get workflow with job statuses |
| `DELETE` | `/workflows/{id}` | Bearer | Cancel a running workflow |
| `GET` | `/workflows/{id}/lineage` | Bearer | Feature 18 — DAG + job status + ResolvedOutputs + registered models |
| `GET` | `/nodes` | Bearer | List registered nodes with capacity |
| `GET` | `/audit` | Bearer (admin) | Paginated audit log |
| `GET` | `/audit/verify` | Bearer (admin) | Verify the daily audit roots; reports the first bad day |
| `GET` | `/metrics` | Bearer | Cluster metrics as JSON |
| `GET` | `/metrics/prometheus` | none, or `X-Prometheus-Scrape-Token` | Prometheus text metrics. The header is required when `HELION_PROMETHEUS_SCRAPE_TOKEN` is set |
| `POST` | `/admin/nodes/{id}/revoke` | Bearer (admin) | Revoke node registration |
| `POST` | `/admin/tokens` | Bearer (admin) | Issue scoped JWT `{subject, role, ttl_hours, bind_to_cert_cn?}` |
| `DELETE` | `/admin/tokens/{jti}` | Bearer (admin) | Immediately revoke a token by JTI |
| `POST` | `/admin/jobs/{id}/reveal-secret` | Bearer (admin) | Feature 26 — read back a declared secret env value `{key, reason}`. Reason is mandatory and audited; every other reject by the handler is audited too (a rate-limit `429` is not). Rate-limited 1/5s. |
| `POST` | `/admin/operator-certs` | Bearer (admin) | Feature 27 — mint a PKCS#12 client-cert bundle `{common_name, ttl_days, p12_password}`. Returns cert + key + P12 once. Rate-limited 1/10s. Mounted only when the client-cert tier is not off (the REST listener is TLS). |
| `POST` | `/admin/operator-certs/{serial}/revoke` | Bearer (admin) | Feature 31 — revoke an operator cert. |
| `GET` | `/admin/operator-certs/revocations` | Bearer (admin) | Feature 31 — list revocations. |
| `GET` | `/admin/ca/crl` | Bearer (admin) | Feature 31 — PEM-encoded X.509 CRL. |
| `POST` | `/admin/webauthn/register-begin` | Bearer (admin) | Feature 34 — start credential registration. All `/admin/webauthn` routes are mounted only when `HELION_WEBAUTHN_RP_ORIGIN` is set. |
| `POST` | `/admin/webauthn/register-finish` | Bearer (admin) | Feature 34 — persist attested credential. |
| `POST` | `/admin/webauthn/login-begin` | Bearer (admin) | Feature 34 — start assertion ceremony. |
| `POST` | `/admin/webauthn/login-finish` | Bearer (admin) | Feature 34 — mint WebAuthn-backed JWT. |
| `GET` | `/admin/webauthn/credentials` | Bearer (admin) | Feature 34 — list registered credentials. |
| `DELETE` | `/admin/webauthn/credentials/{id}` | Bearer (admin) | Feature 34 — revoke a credential. |
| `POST` | `/admin/groups` | Bearer (admin) | Feature 38 — create a group. |
| `GET` | `/admin/groups[/{name}]` | Bearer (admin) | List / fetch. |
| `DELETE` | `/admin/groups/{name}` | Bearer (admin) | Delete. |
| `POST` | `/admin/groups/{name}/members` | Bearer (admin) | Add member `{principal_id}`. |
| `DELETE` | `/admin/groups/{name}/members/{id}` | Bearer (admin) | Remove member. |
| `POST` | `/admin/resources/{kind}/share` | Owner / admin | Feature 38 — add share. |
| `GET` | `/admin/resources/{kind}/shares` | Anyone who may read the resource | List shares. |
| `DELETE` | `/admin/resources/{kind}/share` | Owner / admin | Revoke share. |
| `POST` | `/admin/secretstore/rotate` | Bearer (admin) | Feature 30 — rewrap envelopes under the active KEK version. Both secretstore routes are mounted only when a keyring is configured (`HELION_SECRETSTORE_KEK`). |
| `GET` | `/admin/secretstore/status` | Bearer (admin) | Feature 30 — loaded KEK versions + active version. |
| `POST` | `/api/datasets` | Bearer | Register a dataset `{name, version, uri, size_bytes, sha256, tags}` (`?dry_run=true`) |
| `GET` | `/api/datasets` | Bearer | List datasets (paginated) |
| `GET` | `/api/datasets/{name}/{version}` | Bearer | Fetch single dataset |
| `DELETE` | `/api/datasets/{name}/{version}` | Bearer | Delete dataset metadata (bytes remain) |
| `POST` | `/api/models` | Bearer | Register a model with lineage (`?dry_run=true`) |
| `GET` | `/api/models` | Bearer | List models (paginated) |
| `GET` | `/api/models/{name}/latest` | Bearer | Most-recently-registered version by `created_at` |
| `GET` | `/api/models/{name}/{version}` | Bearer | Fetch single model |
| `DELETE` | `/api/models/{name}/{version}` | Bearer | Delete model metadata |
| `GET` | `/api/services` | Bearer | Feature 17 — list live inference-service endpoints |
| `GET` | `/api/services/{job_id}` | Bearer | Lookup one service's upstream URL |

### Analytics endpoints (feature 09 + 28)

Mounted only when `HELION_ANALYTICS_DSN` is set. All require a Bearer token
and share a per-subject limit of 5 rps, burst 60 (see
[security/auth.md § 2](../security/auth.md#2-rate-limiting)). Every
successful query audits as `analytics.query`. The Rust coordinator publishes
no `node.*` event, so `node-reliability` gets no live node events.

| Method | Path | Description |
|---|---|---|
| `GET` | `/api/analytics/throughput` | Hourly job counts, avg + p95 duration by status |
| `GET` | `/api/analytics/node-reliability` | Per-node failure rates and health history |
| `GET` | `/api/analytics/retry-effectiveness` | Retried vs first-attempt outcomes |
| `GET` | `/api/analytics/queue-wait` | Avg / p95 pending → running wait per hour |
| `GET` | `/api/analytics/workflow-outcomes` | Workflow success / failure by day |
| `GET` | `/api/analytics/events` | Paginated raw event query with type filter. Admin only; owners read their own job output through `GET /jobs/{id}/logs` while the log cache still holds it (its TTL; `HELION_LOGSTORE_RECONCILE` shortens that) |
| `GET` | `/api/analytics/submission-history` | Feature 28 — per-operator submission history (accepted, rejected, dry-run). Admin only |
| `GET` | `/api/analytics/auth-events` | Feature 28 — logins, token mints, auth failures, rate-limits. Admin only |
| `GET` | `/api/analytics/unschedulable` | Feature 28 — selector-driven capacity gap |
| `GET` | `/api/analytics/registry-growth` | Feature 28 — dataset + model register/delete counts by day |
| `GET` | `/api/analytics/service-probe` | Feature 28 — service readiness transitions (ready ↔ unhealthy ↔ gone) |
| `GET` | `/api/analytics/artifact-throughput` | Feature 28 — upload + download bytes over time |
| `GET` | `/api/analytics/job-logs` | Feature 28 — PG-backed job log lines (not pruned by the retention cron). The Rust coordinator records the run: each row has a `run_id` string (`"0"` = not recorded), rows are ordered by run then `seq`, and one text is kept per (job, run, `seq`). The Go coordinator kept one per (job, `seq`). Job output is admin-only; owners read their own through `GET /jobs/{id}/logs` while the log cache still holds it (its TTL; `HELION_LOGSTORE_RECONCILE` shortens that) |
| `GET` | `/api/analytics/ml-runs` | Feature 40 — workflow_outcomes rollup (winner/runner-up metrics) |

## 3. WebSocket

Three read-only WebSocket endpoints on the coordinator. Each
authenticates via the **first-message pattern**: after `onopen`, the
first frame carries the Bearer token; `/ws/events` then takes one more
frame, `{"subscribe":[...]}`, with its topic patterns. Tokens NEVER travel
as URL query parameters — keeps them out of server logs, browser history,
and `Referer` headers.

| Path | Purpose |
|---|---|
| `GET /ws/jobs/{id}/logs` | Not implemented: after auth it sends an error and closes. The Rust coordinator does not look the job up, so a caller gets the same answer for an existing and a missing id, whatever token it sends; the Go one answered a missing id with `404` before auth. Read logs with `GET /jobs/{id}/logs` |
| `GET /ws/metrics` | Cluster metrics snapshot every 5 s |
| `GET /ws/events` | Event stream (client subscribes with topic patterns). Admin only: any other role gets `auth_error`, then close code 4003. `job.log` events carry job output; owners read their own through `GET /jobs/{id}/logs` while the log cache still holds it (its TTL; `HELION_LOGSTORE_RECONCILE` shortens that) |

## 4. Event bus (internal)

`helion_events::EventBus` (`crates/helion-events`) is a process-local
in-memory pub/sub. Topics use dot-notation. The Rust coordinator publishes:

- jobs: `job.submitted`, `job.transition`, `job.completed`, `job.failed`,
  `job.retrying`, `job.unschedulable`, `job.log`
- workflows: `workflow.completed`, `workflow.failed`
- ML registry and artifacts: `dataset.registered`, `dataset.deleted`,
  `model.registered`, `model.deleted`, `artifact.uploaded`,
  `artifact.downloaded`, `ml.resolve_failed`
- submissions: `submission.recorded`
- sign-ins: `auth.ok` (one per authenticated REST request), `auth.fail`,
  `auth.rate_limit` (only `POST /admin/tokens`), `auth.token_mint`. WebSocket
  first-message auth publishes no `auth.*`
- services: `service.probe_transition`

The `node.*` names are defined in `topics.rs` but nothing publishes them.

The subscribers are:

1. The WebSocket `/ws/events` stream.
2. The analytics `Sink` (feature 09), when `HELION_ANALYTICS_DSN` is set —
   batched writer to PostgreSQL.
3. The webhook dispatcher.
4. The dispatch loop: `job.completed` and `job.failed` start an extra
   dispatch pass (`run_event_trigger` in `crates/helion-api/src/dispatch.rs`).

A subscription pattern is `"*"`, a trailing `.*` (`"job.*"`), or an exact
topic.

`publish` never blocks. Each subscriber has a 256-event buffer; an event for
a full buffer is dropped for that subscriber and logged as a warning.

The log reconciler is not a subscriber: when `HELION_LOGSTORE_RECONCILE` is
set (with analytics on), it deletes from the coordinator's log store the
chunks PostgreSQL confirms it holds.

## 5. Three-tier storage (ML pipeline)

The operational dual-store (redb + optional PostgreSQL) extends
to three tiers when ML is in use:

```
                      ┌─────────────────┐
  operational metadata│      redb       │  <── ReportResult: coordinator
     + ResolvedOutputs│  (coordinator)  │      records outputs
                      └─────────────────┘

                     ┌───────────────┐    ┌───────────────┐
                     │  Node stager  │    │  Coordinator  │
                     └───────┬───────┘    └───────┬───────┘
                             │ job inputs         │ dataset uploads,
                             │ and outputs        │ backend stage-in/out
                   ┌─────────▼────────────────────▼─────────┐
 ML artifact bytes │              Object store              │
                   │    S3 / MinIO, or a local directory    │
                   └────────────────────────────────────────┘

  historical events  ┌─────────────────┐
                     │   PostgreSQL    │  <── analytics sink, opt-in
                     │   (analytics)   │
                     └─────────────────┘
```

Tier responsibilities:

| Tier | Access pattern | Backing |
|---|---|---|
| redb | Small, frequent writes (job transitions, registry, logs, auth, audit). One database per subsystem under `HELION_DB_PATH`. Authoritative for `resolved_outputs`. | [persistence.md](persistence.md). |
| Object store | Large, infrequent writes. The node stager uploads each job output on exit 0 under `jobs/<job-id>/<path>` (`s3://<bucket>/...` or `file://...`; local is the default, `HELION_ARTIFACTS_BACKEND=local`). The coordinator also writes and reads it: dataset uploads (`/api/datasets/upload-*`, multipart; with S3 a client may PUT straight to a presigned URL) and the inputs and outputs of compute-backend (Slurm) jobs. | [components.md § 5.1](components.md#51-artifact-store). |
| PostgreSQL | Historical events and summary rows. Opt-in via `HELION_ANALYTICS_DSN`. The retention cron (`HELION_ANALYTICS_RETENTION_DAYS`, off unless set) prunes old rows, never the job log tables. | [components.md § 4](components.md#4-analytics-pipeline). |

Tier-unavailability effect:

| Tier down | Effect |
|---|---|
| redb | Coordinator unusable — scheduling + registry + auth all blocked |
| Object store | ML jobs fail at input download (dispatch) or output upload (finalize), and dataset uploads fail; other jobs unaffected |
| PostgreSQL | Coordinator does not start if `HELION_ANALYTICS_DSN` is set and PostgreSQL is unreachable; once running, operational state is unaffected and analytics loses history |

Cross-job data flow is mediated by the coordinator as trust boundary
— nodes never talk to each other.

- An upstream output reaching a downstream `from` input is one the
  coordinator recorded on the upstream's job record: reported by the node via
  `ReportResult` and filtered by `attest_outputs`, or, for a compute-backend
  job, uploaded by the coordinator itself. The resolver reads it back at
  dispatch.
- `attest_outputs` drops a reported output whose name is undeclared or
  repeated, whose URI is not `file://` or `s3://` or does not end in
  `/jobs/{job_id}/{declared local_path}`, or which carries no SHA-256. It does
  not check which store, bucket or prefix precedes that suffix. An undeclared
  name, a wrong suffix and a missing SHA-256 also write a security-violation
  audit event. The reporting job still completes; a job that reads a dropped
  output through `from` fails at dispatch.
- When the resolved input carries a SHA-256, whoever stages the downstream
  input (the node stager, or the coordinator for a compute-backend job)
  verifies the bytes against it (`get_and_verify_to`) before they are
  visible. The digest is the one recorded with the output (as the node
  reported it, or as the coordinator computed it for a compute-backend job).
  A store-side change after the digest was recorded is caught. An input with
  no SHA-256 (one the submitter gave by `uri` without one, or an output
  recorded before such reports were dropped) is size-capped and not verified.

See
[guides/ml-pipelines.md § 9](../guides/ml-pipelines.md#9-security-model--token-scoping-and-attestation)
and [security/README.md § Data plane](../security/README.md#data-plane-audit-secrets-logs-analytics-see-data-planemd).
