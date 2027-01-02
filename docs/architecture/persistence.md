> **Audience:** engineers
> **Scope:** `helion-persistence` rules, the coordinator's `redb` files and key schema, TTLs, and the analytics and log stores.
> **Depth:** reference

# helion-persistence

`crates/helion-persistence` wraps `redb`, an embedded key-value store (it
replaced the Go `internal/persistence` over BadgerDB). The coordinator opens one
`redb` file per subsystem under `HELION_DB_PATH` (default
`/var/lib/helion/db`), not one database split by prefix (see
`crates/helion-coordinator/src/main.rs`).

## Rules

**No crate other than `helion-persistence` uses `redb` directly.**
Storage goes through `Store`.

**The shared key constructors are in `src/keys.rs`.**
A few subsystems define their own prefix beside their code (revocation,
federation, upload tokens, WebAuthn, audit daily roots).

**Values are `prost` messages or bytes.**
`put`/`get`/`list` take `prost` messages. `put_raw`/`get_raw`/`scan_raw` take
bytes (audit events and log chunks as JSON, PEM and keys in `auth/`).

**TTL is explicit.**
`put`/`put_raw` never expire; `put_with_ttl`/`put_raw_with_ttl` do. `redb` has no
TTL of its own, so each value carries its expiry: an expired entry is hidden on
read, and an hourly sweep (also run at start) removes it from the `auth`,
`audit`, `upload-tokens`, `logs` and `nodes` files.

**Each `put`/`delete` is its own transaction.**
`Store` offers no multi-key transaction.

**Audit entries are append-only.**
A key holds the time and the event id, and no code updates or deletes an event;
expiry (below) is the only removal. `Store::append_audit` writes under `audit/`
too.

## Key schema

| File | Key | Value | TTL |
|---|---|---|---|
| `jobs` | `jobs/{id}` | job record (proto) | none |
| `workflows` | `workflows/{id}` | workflow record (proto) | none |
| `nodes` | `nodes/{addr}` | node record (proto), rewritten on each heartbeat | 24 h, or 2x the heartbeat interval if longer |
| `nodes` | `enrolled/{nodeID}` | enrolled/revoked marker | none |
| `auth` | `auth/jwt_secret[:enc]`, `auth/root_token[:enc]`, `auth/ca_cert`, `auth/ca_key[:enc]`, `auth/ca_mldsa_seed:enc`, `auth/audit_sign_key:enc`, `auth/audit_sign_pub` | secrets and keys | none |
| `auth` | `tokens/{jti}` | token subject (bytes) | token lifetime |
| `audit` | `audit/{unix-nanos}-{eventID}` | audit event (JSON) | `HELION_AUDIT_TTL`, default 90 days |
| `audit` | `audit_root:{YYYY-MM-DD}` | daily Merkle root | none |
| `registry` | `datasets/{name}/{version}`, `models/{name}/{version}` | proto | none |
| `groups` | `groups/{name}` | proto | none |
| `secret-policy` | `secretpolicy/rules/{id}` | proto | none |
| `webhooks` | `webhooks/{id}` | proto | none |
| `federation` | `federation/clusters/{name}` | cluster record; the file is opened only with `HELION_SECRETSTORE_KEK` | none |
| `revocation` | `crypto/revoked/{serial}` | revoked operator certificate | none |
| `upload-tokens` | `upload:dataset:{token}`, `upload:multipart:{token}` | JSON | 15 min / 24 h |
| `webauthn` | `webauthn/credentials/{id}`, `webauthn/by-operator/{handle}/{id}` | credential; only with `HELION_WEBAUTHN_RP_ORIGIN` | none |
| `logs` | `logs/{jobID}/{seq}` (no run recorded), `logs/{jobID}/{runID}.{seq}` | log chunk (JSON) | 7 days, fixed |

The job, workflow and node stores also write their own `audit/` entries (state
changes, actor `coordinator`, no TTL) into their own files; `GET /audit` reads
only the `audit` file.

Secrets at rest: with `HELION_SECRETSTORE_KEK`, job and workflow secret env
values, webhook signing secrets, and the JWT secret, root token and CA key are
sealed. Without it, secret env values, webhook signing secrets, the JWT secret
and the root token are plaintext, the CA is not persisted and audit roots are
unsigned. A webhook envelope is bound to `webhooks/{id}` as AES-GCM additional
data; the other sealed values carry none. The webhook record's URL and topics
are not authenticated. A plain webhook secret is sealed at the next start with
the KEK, and a sealed record that cannot be opened stops the start. So does a
webhook record that cannot be decoded, with or without the KEK. The rotate
sweep rewraps webhook secrets. Sealing does not scrub the file, so freed pages
and earlier backups may still hold the plain secret; re-register the webhook
with a new secret where that matters. An older build does not know the sealed
field: it signs every delivery of such a webhook with an empty key, and drops
the sealed secret for good when it records one. The webhook sealing has not
been run.

Notes on the ML additions (features 11–19):

- `datasets/` and `models/` live in the registry's own `registry` file. See
  [components.md § 5](components.md#5-ml-subsystems).
- The job record's `resolved_outputs` field is set from the node's result report
  after attestation (declared name, first of duplicates, `file://` or `s3://`
  URI whose key is `jobs/<job-id>/<local_path>`). For a compute-backend (Slurm)
  job the coordinator records it from its own uploads instead. Downstream
  `from:` references read it.
- Live inference service endpoints are held by `ServiceRegistry`
  (`helion-scheduler`) in memory only. The Rust node probes a service every 5 s
  but reports only when readiness changes
  (`crates/helion-node/src/service_probe.rs`), so after a coordinator restart a
  service whose health does not change is not listed again.

## Running tests

```
cargo test -p helion-persistence
```

## Three-tier storage (analytics + ML artifacts)

The base deployment is `redb` only. Artifact storage and analytics each have a
distinct access pattern that would be a poor fit for `redb`:

| Tier | Engine | Purpose | Opt-in | Consistency |
|---|---|---|---|---|
| Operational | `redb` (embedded) | Dispatch, heartbeats, state transitions, registry metadata, `resolved_outputs` | always on | Strong (synchronous) |
| ML artifacts | S3-compatible, else local files (`HELION_ARTIFACTS_PATH`, default `./artifacts`) | Training/model bytes | `HELION_ARTIFACTS_BACKEND=s3` for S3 | Integrity via SHA-256 |
| Analytical | PostgreSQL (external) | Historical event facts, dashboard analytics | `HELION_ANALYTICS_DSN` | Eventually consistent (flush interval `HELION_ANALYTICS_FLUSH_MS`, default 500 ms) |

Each tier's unavailability degrades a different capability:

| Tier down | Effect |
|---|---|
| `redb` | A file that cannot be opened stops the coordinator from starting |
| Object store | Jobs with artifacts fail at the node's (for a compute-backend job, the coordinator's) upload or verified download; control plane unaffected |
| PostgreSQL | With the DSN set and PostgreSQL unreachable at startup, the coordinator does not start. While running, the sink keeps events in memory up to `HELION_ANALYTICS_BUFFER` (default 10000), then drops the oldest; dashboards lose history, operational state stays intact |

Key boundaries:

- **Artifact bytes are never written into `redb`.** The node's staging moves
  them (for a compute-backend (Slurm) job, the coordinator stages them itself);
  the job record holds only `(name, uri, sha256, size)`.
- **Dashboard lineage reads no artifact bytes.**
  `GET /workflows/{id}/lineage` joins the job records with the model registry.
  Dataset uploads on the `s3` backend go straight to S3 by presigned URL.
- **PostgreSQL is never written by the operational hot path.**
  The analytics sink subscribes to the in-memory event bus and batches writes
  out-of-band; dispatch never blocks on PG.

See [guides/ml-pipelines.md](../guides/ml-pipelines.md) for the ML-side
implications and [protocols.md § Three-tier storage](protocols.md#5-three-tier-storage-ml-pipeline)
for the diagram.

## Storage tiers — audit ↔ analytics ↔ logs (feature 28)

Helion's persistence story runs on **three stores with distinct
purposes**. Knowing which to hit for a given question is the
difference between a clean forensic trail and a support escalation.

| Store           | Backing | Retention | Purpose | Query shape |
|---|---|---|---|---|
| **Audit log**   | `redb` `audit` file | `HELION_AUDIT_TTL`, default **90 days**; `0` = never expires. Values are `<n>` seconds or `<n>d`; a change applies to events written from then on | Accountability. Compliance. Security incident response. | `GET /audit` (admin), paged. |
| **Analytics (non-log)** | PostgreSQL (feature 09 + 28) | **indefinite by default**; opt-in retention via `HELION_ANALYTICS_RETENTION_DAYS` | Dashboards. Capacity planning. Trend graphs. | `GROUP BY date_trunc` aggregation + percentiles. |
| **Log store**   | PostgreSQL (`job_log_entries`, `job_log_run_entries`) — **long-term home**; `redb` `logs` file — **short-term cache** | PG: indefinite (never pruned by the retention cron); `redb`: 7 d TTL, or freed sooner by the reconciler | Per-job stdout/stderr. | `GET /jobs/{id}/logs` (`redb`, one run; `?run_id=`, `?tail=`); `GET /api/analytics/job-logs?job_id=…` (PG, admin-only, limit 500 by default and 5000 at most, per run and `seq`). |

### Why PG is the log long-term store, not redb

`redb`'s value on the log path is fast live-tail: the `/jobs/{id}/logs`
endpoint reads a key prefix. That works well early in a job's life. It stops
being a good answer at month-old-archive timescales:

- `redb` is a key-value engine; log search / filtering across jobs
  requires reading every key.
- The cache TTL (7 d) drops old chunks; there's no "rotate to S3" escape hatch.
- Operators who want SQL-shaped queries against log bytes
  (`WHERE data ILIKE '%traceback%'`) can't get there from `redb`.

PostgreSQL's log tables solve all three. The
feature-28 reconciler flips the natural deletion direction:

1. Node streams a chunk → gRPC `StreamLogs` handler.
2. The coordinator scrubs the job's declared secret values, writes the chunk to
   `redb`, and publishes `job.log` to the event bus only if the write succeeded.
3. The analytics sink writes the event to PG (`job_log_run_entries` for a line
   that names its run, otherwise `job_log_entries`).
4. The reconciler asks PG whether it holds the chunk and deletes the `redb` copy
   when it does and the entry is at least `MinAge` old.

For a job that ran once, **PG is then the only durable copy** of what the
reconciler freed. For a job that was retried or re-run:

- The coordinator keeps one text per (job, run, `seq`). Its reconciler frees a
  chunk that names its run only when PG holds a row for that run written since
  the chunk. A second execution under the same run id keeps the first text in
  PG, and its own chunk stays in the cache until the TTL.
- A chunk with no run recorded is confirmed by (job, `seq`), so a later run's
  such chunk can be lost.
- The Go coordinator keeps one text per (job, `seq`) and does not read
  `job_log_run_entries`.

### Invariants

- **Retention never prunes `job_log_entries` or `job_log_run_entries`.** It
  prunes only `artifact_transfers`, `auth_events`, `registry_mutations`,
  `service_probe_events`, `submission_history`, `unschedulable_events` and
  `events` (`RETAINED_TABLES` in `crates/helion-analytics/src/retention.rs`,
  test `never_prunes_job_logs`); the summary tables are not pruned. It runs at
  start, then daily.
- **Cached log chunks are deleted by the reconciler only when PG confirms
  them.** For a chunk with no run recorded it asks `job_log_entries` for
  (job, `seq`); for a chunk that names its run it asks `job_log_run_entries` for
  a row of that run written since the chunk. A miss means "don't delete". The
  reconciler never deletes what PG has not confirmed, so a PG outage makes it
  delete nothing; log lines the sink dropped never reach PG and are gone when
  the 7 d TTL ends.
- **Safety-margin MinAge (default 5 min)** keeps just-landed
  chunks from racing the sink's batched flush. Entries younger
  than MinAge are skipped even when PG confirms them.
- **An analytics row is not guaranteed a matching audit event.** The analytics
  sink is fed by the event bus and the audit log is written separately (job
  state transitions, for one, are not written to the `audit` file), and audit
  events expire by the TTL above. Logs are not in the audit log.

### Which store to hit

- "Who submitted this job?" → **audit log**, while the event is unexpired; the
  job record also holds `owner_principal`.
- "How many jobs per hour did we run last week?" → **analytics**.
  Time-series-shaped, fast range aggregation.
- "Show me the stdout of job X from 30 minutes ago." → **`redb`
  log cache** via `/jobs/{id}/logs`. Fast live-tail.
- "Show me the stdout of job X from 2 months ago." → **PG
  log tables** via `/api/analytics/job-logs?job_id=X`, by an admin
  (job output is admin-only there; owners read their own through `GET /jobs/{id}/logs` while the log cache still holds it (its TTL; `HELION_LOGSTORE_RECONCILE` shortens that)). The
  cached copy is long gone, but PG has the job's output (of a job run more
  than once, per run and `seq`).
- "Who logged in during the breach window?" → **audit log** (within its TTL)
  and **analytics** `auth_events`. Today only the Go coordinator writes
  `auth_events` rows, so on the shipped images use the audit log. It records
  failed auth, authz denials, token issue/revoke and WebAuthn logins, but not
  each successful token login.

### Compromise semantics

- **A compromised analytics database does NOT compromise the audit
  trail.** The audit log in `redb` is untouched. Logs are at risk
  (PG is the long-term home), but the audit log still records who did what
  through the API.
- **A compromised audit store is a full cluster compromise.** Write access to
  the files under `HELION_DB_PATH` puts audit history, job state and keys in
  play — treat it as a security incident. With a KEK, daily roots are signed by
  a key sealed in the `auth` file, so an attacker who can write the files but
  does not hold the KEK cannot re-sign a rewritten root. An attacker who deletes
  the newest roots can have the running coordinator sign those days again,
  marked late. A verifier accepts an unsigned root only before the first signed
  one, and only when it does not require signatures. [`GET /audit/verify`](../security/data-plane.md#verifying-the-chain)
  runs the check on request; nothing runs it on its own. Events expire by TTL.
- **PII handling differs.** The audit log always stores raw actor
  subjects (accountability). The analytics store can hash subjects
  via `HELION_ANALYTICS_PII_MODE=hash_actor` for privacy-minded
  deployments — dashboards still get per-subject trends via
  consistent hashing. What is hashed depends on the coordinator:
  - The Rust coordinator (server and `analytics backfill`) hashes the
    actor and operator_cn columns,
    `workflow_outcomes.owner_principal`, and the identity fields of
    `events.data` (`actor`, `owner_principal`, `resource_owner`,
    `operator_cn`, `common_name`, `subject`, `bound_to_cert_cn`,
    `required_cn`, `observed_cn`, `registered_by`, `revoked_by`). A
    node or service principal in one of these is hashed too. An authz
    denial's `reason` quotes principal ids, so it is left out of
    `events.data`. `/api/analytics/ml-runs` then shows the hash as the
    owner, and `submission-history?actor=` takes the hash.
  - The Go coordinator hashes only the actor and operator_cn columns;
    its `events.data` and `owner_principal` keep the raw name.
  - Rows stored before (by either, or with the mode off) stay as they
    are. No migration or backfill hashes them; only a later event that
    upserts the same row, such as a re-run workflow id, replaces it.

  With the mode on, a name can still appear in these columns, which
  neither coordinator hashes:
  - `events.data` (every field not listed above: command, path,
    resource name, URI, id, label, typed or reject reason, tags, error
    text, user agent; the group-member route carries the principal id
    in its path), `events.job_id` and `events.workflow_id`
  - `job_summary.job_id`, `command`, `last_error`
  - `submission_history.resource_id`, `reject_reason`, `user_agent`
  - `registry_mutations.name`, `version`, `uri`
  - `workflow_outcomes.workflow_id`, `failed_job`, `tags`
  - `unschedulable_events.job_id`, `selector`, `reason`
  - `artifact_transfers.job_id`, `uri`
  - `service_probe_events.job_id`
  - `job_log_entries` and `job_log_run_entries`: `job_id`, `data`
  - `auth_events.user_agent`, `reason` (rows only the Go coordinator
    writes today)

  IP addresses are not hashed, and node ids and addresses stay raw in
  the `node_id` and `address` columns.

### Configuration knobs

Analytics retention, PII hashing and the reconciler are off by default.
Operators opt in as their deployment grows.

- `HELION_AUDIT_TTL` — default **90 days**; `0` = never expires. Takes `<n>`
  seconds or `<n>d`, and applies to events written from then on.
- `HELION_ANALYTICS_RETENTION_DAYS` — default **0 (disabled)**.
  Set positive to prune the seven tables above of rows older than N days.
- `HELION_ANALYTICS_PII_MODE` — `off` (default) or `hash_actor`.
  Controls whether identity values are written as raw strings or
  SHA-256 hashes (which ones: see "Compromise semantics" above).
- `HELION_ANALYTICS_PII_SALT` — per-install salt prepended to the
  SHA-256. Empty salt logs a WARN at boot; rotating mid-deployment
  breaks per-subject grouping across the rotation boundary
  (documented, not automated).
- `HELION_LOGSTORE_RECONCILE` — set to any non-empty value to
  enable the `redb`→PG reconciler; it also needs `HELION_ANALYTICS_DSN`.
  Default: disabled (the 7 d TTL is the only log cleanup).
- `HELION_LOGSTORE_RECONCILE_INTERVAL_MIN` — minutes between
  reconciler sweeps. Default 10.
- `HELION_LOGSTORE_RECONCILE_MIN_AGE_MIN` — minimum age an entry
  must be before it's eligible for reconciler deletion. Default 5.
- `HELION_LOGSTORE_RECONCILE_BATCH` — candidates per PG query.
  Default 200.
