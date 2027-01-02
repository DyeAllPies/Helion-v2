> **Audience:** engineers
> **Scope:** Coordinator, node agent, runtime, analytics pipeline, and ML subsystem internals.
> **Depth:** reference

# Components

Detailed internals for each component of the Helion v2 minimal orchestrator.
The binaries are the crates [helion-coordinator](../../crates/helion-coordinator),
[helion-node](../../crates/helion-node) and
[helion-runtime](../../crates/helion-runtime); the libraries are under `crates/`.
For the high-level architecture summary see
[architecture/README.md](README.md); for protocol contracts see
[protocols.md](protocols.md).

---

## 1. Coordinator

The coordinator is the single control-plane process
([helion-coordinator](../../crates/helion-coordinator), with
[helion-api](../../crates/helion-api) and
[helion-scheduler](../../crates/helion-scheduler)).

**Node registry.** The authoritative list of nodes with their health, running jobs,
capacity and labels ([registry.rs](../../crates/helion-scheduler/src/registry.rs)).
Persisted in redb (an embedded key-value store,
[helion-persistence](../../crates/helion-persistence)) under `nodes/{address}`; each
heartbeat rewrites the record with a TTL of 24 h (twice the heartbeat interval if
longer). A node is stale after twice the heartbeat interval. Enrolled and revoked
ids are stored without a TTL.

**Enrolment.** A new node id needs `HELION_NODE_JOIN_TOKEN` (or the development
setting `HELION_ALLOW_OPEN_REGISTRATION`). A known id must register over a client
certificate whose CN is that id
([join_policy.rs](../../crates/helion-scheduler/src/join_policy.rs), `register` in
`registry.rs`).

**Scheduler.** Filters nodes by `node_selector` and GPU count, then picks with
`round-robin` (default) or `least` (fewest running jobs,
`HELION_SCHEDULER=least`). `resource-aware` is refused at startup
([scheduler.rs](../../crates/helion-scheduler/src/scheduler.rs)).
A job with a `backend` goes to a compute backend instead of a node.
[helion-slurm](../../crates/helion-slurm) is the Slurm one; its module doc says it
has not been run against a real slurmrestd.

**Job lifecycle.** Every job moves through a strict state machine:

```
pending → scheduled → dispatching → running → completed
                                            → failed
                                            → timeout
                                            → serve_ready  (service ready; terminal; see below)
failed | timeout → retrying (transient) → pending
pending | scheduled | running → cancelled
pending → skipped  (DAG: upstream did not succeed)
pending → failed   (never reached a node, e.g. an unresolved input)
dispatching → failed  (the node refused, or the call never left)
any non-terminal → lost
```

A batch job on a node stays `dispatching` until its result is reported; `running` is
set just before the final status. A backend job becomes `running` when a poll says so.
A node service job's first ready report moves it through `running` to `serve_ready`,
which the workflow counts as success (a service step is a leaf: submit refuses a step
that depends on one), so its workflow can complete.
Cancelling a `dispatching` job, which includes a node job that is executing, marks
it `lost` (`cancel_job` in `store.rs`), and the coordinator then sends the node's
`Cancel` ([node_cancel.rs](../../crates/helion-api/src/node_cancel.rs)). A job over
its time limit is reported as `failed` with error `Timeout`; no Rust path sets the
`timeout` status itself.

A transition is persisted before the change is kept, then audited (best effort; a
failed audit write is logged).

**Retry policies.** Jobs can declare a per-job `RetryPolicy` with:
- `max_attempts`: total attempts (1 = no retry, default)
- `backoff`: `none` (fixed), `linear`, or `exponential` (default)
- `initial_delay_ms` / `max_delay_ms`: delay bounds (defaults 1000 / 60000)
- `jitter`: a boolean flag that adds 0-25% random noise against thundering herds

When a job fails or times out, `JobStore::retry_if_eligible` checks the policy. If
attempts remain, the job goes through `retrying` to `pending` with
`retry_after_nanos` set, and dispatch skips it until it is due. Exit codes 126 and
127 are never retried, and neither is a failed dispatch (below). The pure policy is
[retry.rs](../../crates/helion-scheduler/src/retry.rs); the state transitions are in
[store.rs](../../crates/helion-scheduler/src/store.rs).

**Dispatch loop.** Ticks every 2 s and on events
([dispatch.rs](../../crates/helion-api/src/dispatch.rs)). It schedules a node, moves
the job to `dispatching` and sends it over gRPC with mTLS. If the node refuses or
the call never left, the job is `failed`. If the call breaks with no answer, it is
sent again to the same node (which ignores a duplicate of a running run); if that
node stays unreachable for 10 min the job is `lost`.

**Certificate Authority.** An ECDSA P-256 root issues node certificates, which
carry an ML-DSA-65 co-signature (`HELION_PQC_DSA=87` selects ML-DSA-87). The
coordinator issues both the certificate and its private key and returns them in
`RegisterResponse` ([ca.rs](../../crates/helion-pqcrypto/src/ca.rs)).

**REST/WebSocket API.** Serves the Angular dashboard and the `helion-run` CLI. These
routes take no JWT header: `/healthz`, `/readyz`, `/metrics/prometheus` (optionally
guarded by `HELION_PROMETHEUS_SCRAPE_TOKEN`) and the upload-token routes
`/api/datasets/upload-proxy`, `multipart-part`, `multipart-complete` and
`multipart-abort`. `/metrics` (JSON) does need a JWT. WebSockets authenticate with
a first message rather than a header. `/admin/...` needs the admin role (and the
WebAuthn tier where configured).

**Certificate pinning.** The coordinator pins the SHA-256 of a certificate sent in
the Register request; pins can be preset with `HELION_NODE_PINS` and are held in
memory ([certpin.rs](../../crates/helion-scheduler/src/certpin.rs),
`enforce_cert_pin`). The Rust node agent sends that field empty, so for it the
protection is the client-certificate rule under Enrolment.

**Stream revocation.** Revocation is not immediate on the heartbeat stream.
Revoking removes the node and flags its stream; the stream is ended when its next
heartbeat message arrives, and every later call is refused
([coordinator_server.rs](../../crates/helion-api/src/coordinator_server.rs)).

**Crash recovery.** There is no grace period on restart
([recovery.rs](../../crates/helion-scheduler/src/recovery.rs), `adopt_in_flight`):
- `scheduled` and `retrying` jobs go back to `pending`.
- `dispatching` and `running` jobs stay on their node, and the dispatch loop sends
  each to that same node again once it can.
- A forgotten or revoked node's job goes back to `pending`, as does an adopted job
  whose node stays unreachable for 10 min.
- An in-flight job with no node recorded (or a backend job with no stored handle)
  is `lost`.

**Workflow / DAG engine.** Supports multi-job workflows with dependency-driven execution.

- **DAG validation.** On submission, validates the job graph using Kahn's algorithm
  for cycle detection. Rejects duplicate names, unknown references, and
  self-dependencies.
- **Job materialisation.** `WorkflowStore::start` creates a job for each workflow
  step (id `{workflow_id}/{job_name}`).
- **Dependency gating.** Three conditions control eligibility: `on_success`
  (default; accepts `serve_ready`), `on_failure` (failed or timeout) and
  `on_complete`.
- **Cascading failure.** `on_success` descendants of a failed, timed-out, lost or cancelled job,
  and any step with a dependency that ended so its condition cannot hold, are `skipped`.
  A retry refuses a step its dependencies rule out and skips such steps behind it.
- **Workflow completion.** When all jobs are terminal, the workflow is `failed` if
  any is failed, timeout, lost or cancelled, and `completed` otherwise (a skip alone is fine).
- **Cancellation.** `DELETE /workflows/{id}` marks all non-terminal jobs `lost` and
  the workflow `cancelled`. Each job on a node, ready services included, is sent
  `Cancel`. An unreachable node does not fail the request: the answer carries
  `node_cancel_error` (`node_cancel_errors` for a workflow), the attempt is audited
  as `job_node_cancel`, and it is retried for about a minute, in memory only. After
  that, or after a coordinator restart, the process may still run.

File layout (`crates/helion-scheduler/src` unless a path is given):
```
workflow.rs                 : types, errors
workflow_store.rs           : submit, start, eligible_jobs, on_job_completed,
                              cancel, retry_from_step, get, list, restore
workflow_params.rs
workflow_resolve.rs
workflow_lineage.rs
crates/helion-dag/src/lib.rs
```

---

## 2. Node agent

Each node agent ([helion-node](../../crates/helion-node)) is a long-lived process on
a worker host.

- **Registration.** Dials the coordinator. With a saved identity
  (`HELION_NODE_IDENTITY_FILE`) it presents that certificate; otherwise it registers
  with the join token and receives one. Without an identity file the key stays in
  memory, and a restarted node needs its id forgotten by an operator
  (`POST /admin/nodes/{id}/forget`). The certificate is renewed while running.
- **Heartbeat.** Maintains a bidi-streaming gRPC call at the interval the
  coordinator returns (`HELION_HEARTBEAT_SEC`, default 10 s) and reconnects on
  error. The coordinator does not poll; it passively monitors the stream.
- **Job execution.** Receives dispatch RPCs, stages artifacts and calls the runtime.
  Stdout and stderr are sent after the run ends, not in real time.
- **Metrics.** There is no `/metrics` HTTP endpoint. A gRPC `GetMetrics` returns
  running and total job counts.

---

## 3. Runtime

The node agent is a client
([runtime_client.rs](../../crates/helion-node/src/runtime_client.rs)) of the separate
[helion-runtime](../../crates/helion-runtime) process over a Unix socket
(`--runtime-socket`). In the node image the
[entrypoint](../../scripts/entrypoint-node-full-rust.sh) reads
`HELION_RUNTIME_SOCKET` and starts the runtime, then the agent, in one container.
Each connection carries one request and one response: a 4-byte type, a 4-byte
length, then protobuf ([runtime.proto](../../proto/runtime.proto)). If the socket
is unreachable, the dispatch fails.

Per job on Linux the runtime applies:

- a cgroup v2 scope (memory and CPU limits, usage figures)
- a Landlock ruleset and a seccomp-bpf allowlist, with no Linux namespaces
- a wall-clock timeout, 1800 s when the job sets none (service jobs have none)

A job that asks for limits the runtime cannot apply is not started unless
`HELION_RUNTIME_LIMITS=best-effort`. A kernel without Landlock refuses the job
unless the sandbox is opted out. The opt-outs are `HELION_RUNTIME_SECCOMP=off` and
`HELION_RUNTIME_SANDBOX=off` ([executor.rs](../../crates/helion-runtime/src/executor.rs),
[sandbox.rs](../../crates/helion-runtime/src/sandbox.rs)).
`HELION_ALLOWED_COMMANDS` was a Go-runtime feature, and the node image refuses to
start with it set. See [runtime-rust.md](runtime-rust.md).

---

## 4. Analytics pipeline

Crate: [helion-analytics](../../crates/helion-analytics)

The analytics pipeline is an opt-in subsystem (`HELION_ANALYTICS_DSN`) that exports
event data from the coordinator into PostgreSQL for historical analysis.

### Sink (`sink.rs`, `pg_sink.rs`)

Subscribes to `"*"` on the event bus and batches events in memory. Flushes to
PostgreSQL every `HELION_ANALYTICS_FLUSH_MS` (default 500) or `HELION_ANALYTICS_BATCH`
(default 100) events, whichever comes first. Each flush, in one transaction:

1. Batch-INSERTs into the `events` fact table (`ON CONFLICT DO NOTHING`).
2. Upserts `job_summary` (one row per job: status, timing, retry count).
3. Upserts `node_summary` (one row per node: registration history, job tallies).

Buffer grows up to `HELION_ANALYTICS_BUFFER` (default 10,000), then drops oldest.
Never blocks the coordinator's hot path. A failed flush is put back in the buffer.
The final flush on shutdown has no timeout.

`HELION_ANALYTICS_RETENTION_DAYS` runs a retention task.

### Migrations (`migrations.rs`)

SQL migrations are compiled in with `include_str!`. The runner creates a
`schema_migrations` tracking table and applies numbered migrations in order,
each in its own transaction. Rollback support via `.down.sql` files.

### Backfill (`backfill.rs`)

Reads the audit store under `<db path>/audit` (redb), normalises audit event types
to bus topic names (e.g. `job_state_transition` → `job.transition`), and inserts
into PostgreSQL via the same flush path. A flush updates the summary tables only
for the events its insert added to `events`, so a second backfill run counts no
event again while `events` still holds it, and rebuilds no summary for an event
`events` already holds. Where retention is on (`HELION_ANALYTICS_RETENTION_DAYS`),
an event pruned from `events` is added and counted again by a later run
(`job_summary` and `node_summary` are not pruned). Audit records carry other ids
than the live sink's events, so a job submission the live sink already stored gets
a second row in `events`.

Exposed as a one-shot subcommand of the coordinator binary
([maintenance.rs](../../crates/helion-coordinator/src/maintenance.rs)):

```
helion-coordinator analytics backfill [--pg-dsn=...] [--db-path=...]
```

Flags fall back to `HELION_ANALYTICS_DSN` / `HELION_DB_PATH` env vars. Runs
migrations before inserting so the target database may be empty. redb holds a file
lock, so the command fails fast while the coordinator is running.

### REST API ([analytics_handlers.rs](../../crates/helion-api/src/analytics_handlers.rs))

Read-only endpoints querying PostgreSQL, including:

| Endpoint | Description |
|---|---|
| `GET /api/analytics/throughput` | Hourly job counts, avg/p95 duration by status |
| `GET /api/analytics/node-reliability` | Per-node failure rates and health history |
| `GET /api/analytics/retry-effectiveness` | Retried vs first-attempt outcomes |
| `GET /api/analytics/queue-wait` | Avg/p95 pending→running wait per hour |
| `GET /api/analytics/workflow-outcomes` | Workflow success/failure by day |
| `GET /api/analytics/events` | Paginated raw event query with type filter. Admin only |

There are more: `submission-history`, `auth-events`, `unschedulable`,
`registry-growth`, `service-probe`, `artifact-throughput`, `job-logs`, `ml-runs`
and `federation-*`. `events`, `submission-history`, `auth-events`, `job-logs` and
every federation route are admin only (role plus WebAuthn tier); the others need
only a valid token.

Time-range endpoints accept `from` and `to` query parameters (RFC 3339).
Default range: last 7 days.

### Security controls

Each query handler except `federation-clusters` applies the rate limit, then the
admin gate (admin routes), then range parsing (time-range routes), then audit.

| Control | Details |
|---|---|
| JWT auth | 401 without a valid token. Admin routes answer 403 `admin_required`. |
| Rate limit | Token bucket per principal, 5 rps, burst 60, **429 Too Many Requests**. Applies to every query route except `federation-clusters`. A dashboard reload is 7 parallel calls for an admin and 5 for anyone else, polling every 2 s (dev) / 5 s (prod); an admin with enrolled federation clusters makes six more calls per tick. |
| Time-range bounds | 365 days maximum. Inverted, malformed or oversized ranges get **400 Bad Request**. |
| Pagination bounds | `/events` `limit`: default 100, maximum 1000. Non-numeric, zero or negative values fall back to the default. |
| Audit logging | The single-cluster query routes write `analytics.query` with actor and endpoint only (not `from`/`to`), written for each accepted request before the database query runs, so not only for successful ones. The federation data routes write `analytics.federation_export` (cursor, limit or cluster count) instead, and `federation-clusters` writes none. Rate-limited requests are not audited. |
| Error masking | DB errors return a generic `"internal error"`; the cause is logged server-side. |

### Connection pooling

The sink and the handlers share an `sqlx` `PgPool`.

### Workflow event emission

The `workflow.completed` / `workflow.failed` events are published by
`WorkflowStore::on_job_completed`
([workflow_store.rs](../../crates/helion-scheduler/src/workflow_store.rs)). The bus
is attached at startup with `with_event_bus`
([main.rs](../../crates/helion-coordinator/src/main.rs)). Without it the analytics
sink gets no workflow rows.

---

## 5. ML subsystems

Features 11–19 added five components on top of the base orchestrator, each with a
focused responsibility. The artifact store and the registry are always wired (a
local store by default); analytics is opt-in. See
[ml-pipelines.md](../guides/ml-pipelines.md) for the user-facing guide.

<a id="51-artifact-store---internalartifacts"></a>
### 5.1 Artifact store

Object-storage abstraction for ML job bytes
([helion-artifacts](../../crates/helion-artifacts)). The `Store` trait has `put`
(returns the URI), `get`, `stat` and `delete`; the verified reads are the functions
`get_and_verify` and `get_and_verify_to`.

Two implementations:

- **`LocalStore`**: filesystem-backed, `file://` URIs. The default, rooted at
  `HELION_ARTIFACTS_PATH` (default `./artifacts`).
- **`S3Store`**: `aws-sdk-s3` client. Enabled via `HELION_ARTIFACTS_BACKEND=s3` +
  `HELION_ARTIFACTS_S3_*` env.

An unknown backend name fails startup.

Node outputs go under key `jobs/<job-id>/<local-path>` (so
`s3://<bucket>/jobs/...` with S3). Attestation (`attest_outputs` in
[coordinator_server.rs](../../crates/helion-api/src/coordinator_server.rs)) keeps
only an output the job declared, with a SHA-256, whose URI ends with
`/jobs/<job-id>/<declared local_path>`. Others are dropped while the report itself
is accepted; an undeclared name, a wrong key or a missing SHA-256 is also recorded
as a security violation.

A workflow id and a standalone job id are one namespace (a workflow
job's id is `<workflow id>/<name>`), so `POST /jobs` and
`POST /workflows` answer 409 for an id the other kind already uses.
A pair already stored under one id is left as it is.

#### 5.1.1 Wiring

The node agent and the coordinator read the same `HELION_ARTIFACTS_*` variables,
but each opens its own store. An unset backend means `local`, not "no store".

- **Node agent.** Has no stager only with `--no-staging` (`HELION_NO_STAGING` in the
  node image). It then rejects any job with inputs, outputs or `working_dir`.
- **Coordinator.** Always opens the store, which backs the dataset upload endpoints
  (`/api/datasets/upload-url`, `/upload-proxy` and the `/multipart-*` family,
  issues #44/#45;
  [artifact_handlers.rs](../../crates/helion-api/src/artifact_handlers.rs)).
  `upload-proxy` exists for the local backend only (404 on S3); with S3,
  `upload-url` returns a presigned URL. `/upload-url` and `/multipart-init` require
  `write` on a dataset the caller would own, so job and node tokens get no upload
  link.

`POST /api/datasets` / `POST /api/models` (the registry's metadata-only
registration calls) do **not** check the store. `helion_registry`'s `validate_uri`
checks only the scheme, the length and control bytes; it does not check that the
bytes exist. This is deliberate: the registry is metadata-only by design and
accepts pointers to bytes that may live in a bucket or filesystem the coordinator
was never configured to reach (a different cluster's store, a bucket this
coordinator has no credentials for, data placed by an external `aws s3 cp`).
Adding an existence check would turn every registration into a network call with
its own failure mode, and would only be meaningful when the configured store
matches the registered URI's backend. Operators who want upload and registration to
go through a store the coordinator knows about should use the upload endpoints
above; the URI-only path remains the lower-level "I've already put the bytes
somewhere" primitive.

(Audited under issue #50; revisit if a future requirement needs the
registry to assert provenance — e.g. rejecting datasets that point
outside an allow-listed bucket — at which point this should become an
explicit, documented validation step rather than implicit trust.)

### 5.2 Staging

Node-side orchestration of per-job working directories
([staging.rs](../../crates/helion-node/src/staging.rs)):
`Stager::prepare(job_id, working_dir, inputs, outputs)` before the run and
`Stager::finalize(prepared, run_succeeded)` after it.

**Prepare:**

1. Create a workdir under `--stage-work-root` (`HELION_WORK_ROOT` in the node image), else
   `<temp dir>/helion-jobs/`. The directory name is the sanitised job id (plus the
   requested `working_dir` name if one was given). On Unix the node creates this
   directory with mode 0700, and the work root and any missing parent of it with the
   same mode when it has to make them; a work root that already exists keeps its mode.
2. Download each declared input to its `local_path`, verifying its digest. An input
   with no SHA-256 is fetched with a plain get.
3. Export `HELION_INPUT_<NAME>` and `HELION_OUTPUT_<NAME>` with absolute paths.

Inputs and outputs are size-capped.

**Finalize:**

- Outputs are uploaded only when the run succeeded: no runtime error, exit code 0
  and no kill reason. Any other job that ran uploads nothing and is reported with
  its own exit code and kill reason.
- A declared output that is missing or cannot be uploaded after a successful run
  fails the job, reported with exit code -1 and the staging error.
- Symlinked, hard-linked or non-regular outputs are refused.
- The workdir is removed unless `--keep-workdir`; a sweep removes stale ones.

Security posture: a node agent started with `--no-staging` rejects any job declaring
inputs, outputs or `working_dir` with a descriptive error rather than running the
command silently without bindings.

### 5.3 Workflow artifact resolver

`resolve_job_inputs`
([workflow_resolve.rs](../../crates/helion-scheduler/src/workflow_resolve.rs)) is
called by the dispatch loop before the split between nodes and backends. For each
input with a `from` (`<upstream>.<OUTPUT>`, split at the last dot so dotted job
names work), the upstream must be `completed`; its output's URI and SHA-256 are
filled in. The resolved inputs are persisted on the job record
(`update_resolved_inputs` in `store.rs`), with `from` kept on each entry so lineage
stays auditable.

The errors are the `ResolveError` variants `NotWorkflow`, `MalformedFrom`,
`UpstreamMissing`, `UpstreamNotCompleted` and `OutputMissing`. The job is failed
(not retried) and `ml.resolve_failed` is published.

<a id="54-registry--internalregistry"></a>
### 5.4 Registry

Dataset and model metadata store ([helion-registry](../../crates/helion-registry)),
in its own redb database at `<db path>/registry`, with keys
`datasets/<name>/<version>` and `models/<name>/<version>`.

`RegistryStore` registers, gets, lists and deletes datasets and models, and offers
`latest_model` (by creation time) and `list_by_source_job`.

`Model.source_job_id` and `Model.source_dataset` are the lineage
pointers; the registrar is trusted to stamp them correctly
(matching the broader trust model where node-reported outputs
are gated by `attest_outputs` but user-supplied metadata at the
REST boundary rides on the JWT subject).

Validation lives in [validate.rs](../../crates/helion-registry/src/validate.rs):
k8s-DNS-label charset for names, broader charset for versions, k8s-label-shaped
bounds on tags (≤32 entries, 63-byte keys, 253-byte values), infinite and NaN
rejection on metric floats, partial lineage pointer rejection.

REST surface in
[registry_handlers.rs](../../crates/helion-api/src/registry_handlers.rs): a
per-principal rate limit (2 rps, burst 30); success emits an audit event and a bus
event.

<a id="55-service-mode---internalnodeserverservice_proberg--internalclusterservice_registryg"></a>
### 5.5 Service mode

Long-running inference jobs with readiness probing
([service_probe.rs](../../crates/helion-node/src/service_probe.rs),
[service_registry.rs](../../crates/helion-scheduler/src/service_registry.rs),
[service_handlers.rs](../../crates/helion-api/src/service_handlers.rs)).

**Node-side probe.** A Dispatch with a `service` spec is acknowledged at once; the
run and the probe are detached tasks. After an optional initial delay, the probe
sends `GET http://127.0.0.1:<port><health_path>` (2 s timeout) every 5 s. A 2xx is
ready. It reports only on a change, and stops when the job's process exits.

On the first `ready` report, `report_service_event` (in `coordinator_server.rs`) moves
a node service job to `serve_ready`; a refused move is logged. That status is final
while the process runs on, so the scheduler counts its CPU, memory and GPUs until it
takes the service to have ended: the node's result, a node answer to a cancel that it
does not run the job, or the node forgotten or revoked. Limits are in the
[runbook](../operators/runbook.md#running-services).

**Coordinator-side registry.** An in-memory map, upserted on each report, backing
two endpoints:

- `GET /api/services`: list all tracked services.
- `GET /api/services/{job_id}`: one service's upstream URL.

An entry is removed when the node reports the service's result, or within one dispatch
tick of the job being cancelled or lost, or its node forgotten or revoked; a late event
does not list it again. The map is not persisted, and the node reports only changes, so
after a coordinator restart a steady service is not listed again until its
readiness flips.

**Workflow-scoped tokens.** The iris `submit.py` mints an
`admin`-role JWT (subject `workflow:<id>`, TTL 1 h) via
`POST /admin/tokens` and injects it into every job's env, for the
in-workflow scripts that call back into the registry. It is scoped
by name only: each job holds full admin rights, `/admin/*`
included. See [ml-pipelines.md § 9](../guides/ml-pipelines.md#9-security-model--token-scoping-and-attestation).
