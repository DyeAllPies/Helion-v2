> **Audience:** operators
> **Scope:** Index for day-2 operations — env vars, runbooks, cert + auth rotation.
> **Depth:** runbook

# Operators

Everything needed to run a Helion cluster: environment variables, startup
checklists, rotation runbooks, and authentication setup for dashboard
operators. For design rationale behind the mitigations, see
[`../security/`](../security/).

## Files in this folder

| File | Contents |
|---|---|
| [runbook.md](runbook.md) | Security-ops checklist — restart, recovery, rotation, revocation. |
| [cert-rotation.md](cert-rotation.md) | Minting, installing, rotating, revoking operator client certificates (features 27 + 31). |
| [webauthn.md](webauthn.md) | Registering hardware authenticators and the step-up login flow (feature 34). |
| [jwt.md](jwt.md) | JWT token lifecycle — issuance, usage, revocation. |
| [docker-compose.md](docker-compose.md) | Local-dev compose workflow notes. |
| [upgrade-rust-images.md](upgrade-rust-images.md) | Upgrading from the Go images to the Rust ones. |
| [slurm.md](slurm.md) | Slurm compute backend: endpoint, token, API version, limits (#61). |

## Environment variable reference

Grouped by subsystem. For the rationale behind each control, the
`security/` cross-reference on the right side of each table points at
the exact section that owns the feature.

### Core orchestration

| Variable | Component | Default | Description |
|---|---|---|---|
| `HELION_COORDINATOR` | Node, CLI | `coordinator:9090` | Coordinator gRPC address. The CLI programs (`helion-run`, `helion-issue-op-cert`) have no default and take the HTTP(S) address. |
| `HELION_ALLOW_ISOLATION` | Node (Go build only) | `false` | Enable Linux namespace isolation (needs root / `CAP_SYS_ADMIN`). The Rust node images ignore it. |
| `HELION_RUNTIME` | Node (Go build only) | `go` | Runtime backend: `go` (subprocess) or `rust` (cgroup v2 + seccomp). `go` applies no resource limits and refuses a job that asks for them (see `HELION_RUNTIME_LIMITS`). The Rust node images ignore it: they always use the Rust runtime. |
| `HELION_RUNTIME_SOCKET` | Node | _(unset)_ | Unix socket path for the Rust runtime. |
| `HELION_RUNTIME_SANDBOX` | Runtime, Node (Rust) | on | Job filesystem sandbox (Landlock). `off`, `0` or `disabled` turns it off — see [security/runtime.md § 6](../security/runtime.md#6-job-filesystem-sandbox-225). |
| `HELION_RUNTIME_SANDBOX_READ` | Runtime | _(unset)_ | Colon-separated extra paths a job may read and execute. |
| `HELION_RUNTIME_SANDBOX_WRITE` | Runtime | _(unset)_ | Colon-separated extra paths a job may read, write and create under. |
| `HELION_RUNTIME_LIMITS` | Runtime, Node (Go) | `required` | A job asking for limits that cannot be applied is refused; `best-effort` runs it without them. This also covers the Go runtime, which can never apply limits; there it is read from the node agent's environment. The shipped Rust-runtime images cannot apply limits unless given a writable cgroup v2 hierarchy — see [architecture/runtime-rust.md § 4.1](../architecture/runtime-rust.md). |
| `HELION_DEFAULT_TIMEOUT_SEC` | Runtime (Go build only) | `300` | Fallback job timeout when `TimeoutSeconds` is unset or ≤ 0. The Rust runtime ignores it and uses 1800 s. |
| `HELION_ALLOWED_COMMANDS` | Runtime (Go build only) | _(unset)_ | Comma-separated command allowlist; unset = allow-all (dev). The Rust node images refuse to start when it is set. |
| `HELION_RATE_LIMIT_RPS` | Coordinator (Go build only) | `10` | Per-node rate limit — see [security/auth.md § 2](../security/auth.md#2-rate-limiting). The Rust coordinator does not read it: its per-node heartbeat limit is fixed at 10/s. |
| `HELION_RATE_LIMIT_GLOBAL_RPS` | Coordinator | `2` | Whole-router per-client-IP refill rate (req/s); must be > 0, a bad value refuses startup. |
| `HELION_RATE_LIMIT_GLOBAL_BURST` | Coordinator | `200` | Per-client-IP burst; must be >= 1. Raised only in the E2E overlay. |
| `HELION_SCHEDULER` | Coordinator | `roundrobin` | Scheduler policy. Options: `roundrobin`, `least`. |
| `PORT` | Node | `8080` | Node listen port. |

### Certificates and PQC

| Variable | Component | Default | Description |
|---|---|---|---|
| `HELION_CA_CERT_TTL_DAYS` | Coordinator | `730` | Internal CA certificate lifetime, fixed at 730 days: any other non-empty value stops startup. |
| `HELION_NODE_CERT_TTL_HOURS` | Coordinator | `24` | Node certificate lifetime (renewed on each Register), 1 to 87600; anything else stops startup. The coordinator's own first certificate after a start lasts 24 hours. |
| `HELION_OPERATOR_CERT_TTL_DAYS` | Coordinator | `90` | Lifetime of an operator certificate whose request has no `ttl_days`, 1 to 3650; anything else stops startup. Capped at the CA's remaining life. |
| `HELION_NODE_PINS` | Coordinator | _(unset)_ | Pre-configured cert pins `nodeID:sha256hex,…`; applies to a certificate a Register carries. |
| `HELION_CA_FILE` | All | _(unset)_ | Path to the coordinator CA PEM for in-cluster TLS. `helion-run` and `helion-issue-op-cert` trust only these certificates when it is set, and the system trust store when it is not. |
| `HELION_EXTRA_SANS` | Coordinator | _(unset)_ | Go coordinator only. Comma-separated extra names added to its certificate. The Rust coordinator refuses to start when it is set: its certificate carries `helion-coordinator` (or `HELION_COORDINATOR_IDENTITY`), `localhost`, `127.0.0.1` and `::1`, and clients must use one of those names. |
| `HELION_ALLOW_PLAINTEXT_DISPATCH` | Coordinator, Node | `0` | Development only. `1` allows plaintext `http://` node addresses on dispatch (coordinator) and dispatch without a node certificate (node); logs a warning. `HELION_PQC_REQUIRED` wins over it. |
| `HELION_NODE_JOIN_TOKEN` | Coordinator, Node | _(unset)_ | Secret a new node id needs to enrol; 32 or more visible ASCII characters, sent only over TLS. Generate with `openssl rand -hex 32`. |
| `HELION_ALLOW_OPEN_REGISTRATION` | Coordinator | `0` | Development only. `1` admits new node ids with no token; the coordinator refuses to start with it and a token both set. |
| `HELION_NODE_IDENTITY_FILE` | Node | _(unset)_ | Path of the saved node key and certificate (one file, mode `0600`). |
| `HELION_PQC_REQUIRED` | Coordinator, Node, CLI | `0` | `1` fails startup if hybrid-KEM silently downgrades to classical (Rust coordinator gRPC and REST, and the node agent; logs a `TLS key-exchange posture` line with `first_kx_group`). On the coordinator it also needs TLS on REST: with `HELION_REST_CLIENT_CERT_REQUIRED` unset or `off` the REST listener is plain HTTP and the coordinator refuses to start; set `warn` or `on`. `1` also refuses a peer certificate with no ML-DSA co-signature, and a trust anchor without one, on every Rust TLS path; `0` accepts such a certificate with a warning once per serial. See [security/crypto.md § 2](../security/crypto.md#2-post-quantum-cryptography). With `1`, `helion-run` and `helion-issue-op-cert` send nothing unless the URL is `https`, `HELION_CA_FILE` is set and `--insecure-skip-verify` is absent; the CA must carry an ML-DSA key. |
| `HELION_PQC_KEM` | Coordinator, Node, CLI | `768` | `768` or `1024`. ML-KEM level of the TLS key exchange: `768` offers X25519MLKEM768 first, `1024` offers SecP384r1MLKEM1024 (P-384 ECDH + ML-KEM-1024) first; both keep the classical groups after it. At `1024` the group applies to the gRPC listener, the node's client, the process default, and the federation and webhook clients. Those two offer SecP384r1MLKEM1024, then X25519MLKEM768, then the classical groups, and with `HELION_PQC_REQUIRED` only the two hybrid groups; sqlx (Postgres) is not reached. The `1024` group has been run only in memory, between Helion ends; a second implementation (Go 1.27 crypto/tls) and a live coordinator and node are still owed (#205). An unknown value fails startup. See [security/pqc-inventory.md](../security/pqc-inventory.md). `helion-run` and `helion-issue-op-cert` offer the same groups at this level; `1024` was not tested with them. |
| `HELION_PQC_DSA` | Coordinator, Node | `65` | `65` or `87`. ML-DSA level of the node-cert co-signature (checked in every TLS handshake and at Register). An unknown value fails startup. |
| `HELION_REST_TLS` | Coordinator (Go build only) | `on` | `off` disables REST TLS. The Rust coordinator ignores it: use `HELION_REST_CLIENT_CERT_REQUIRED` (`off` gives plain HTTP). |
| `HELION_REST_CLIENT_CERT_REQUIRED` | Coordinator | `off` (the published image sets `warn`) | `off` / `warn` / `on`. Operator-cert mTLS. See [security/operator-auth.md § 1](../security/operator-auth.md#1-browser-mtls-feature-27). |

To make a node enrol again, use `POST /admin/nodes/{id}/forget`; for the order in which to upgrade nodes and coordinator, see [security/node-enrolment.md, Node enrolment and identity](../security/node-enrolment.md).

### Tokens and auth

| Variable | Component | Default | Description |
|---|---|---|---|
| `HELION_ROTATE_TOKEN` | Coordinator | `true` | Rotate root token on each startup; `false` reuses the stored token. |
| `HELION_TOKEN_FILE` | Coordinator | `/var/lib/helion/root-token` | Path the rotated root token is written to (mode `0600`). |
| `HELION_TOKEN` | CLI | _(unset)_ | Bearer token attached to all API requests. The example `submit.py` scripts read it too. |
| `HELION_JOB_ID` | CLI | _(unset)_ | Stable job ID for idempotent retries. |
| `HELION_WEBAUTHN_RPID` | Coordinator (Go build only) | _(unset)_ | Effective domain (no scheme/port). Rust: `HELION_WEBAUTHN_RP_ID`. |
| `HELION_WEBAUTHN_DISPLAY` | Coordinator (Go build only) | _(unset)_ | Display name shown in the browser's touch prompt. Rust: `HELION_WEBAUTHN_RP_NAME`. |
| `HELION_WEBAUTHN_ORIGINS` | Coordinator (Go build only) | _(unset)_ | Comma-separated permitted full-origin URLs. Rust: `HELION_WEBAUTHN_RP_ORIGIN`. |
| `HELION_WEBAUTHN_RP_ORIGIN` | Coordinator | _(unset)_ | One full-origin URL. Setting it turns WebAuthn on. |
| `HELION_WEBAUTHN_RP_ID` | Coordinator | `localhost` | Effective domain (no scheme/port) for WebAuthn. |
| `HELION_WEBAUTHN_RP_NAME` | Coordinator | `Helion` | Display name shown in the browser's touch prompt. |
| `HELION_AUTH_WEBAUTHN_REQUIRED` | Coordinator | `off` | `off` / `warn` / `on`. See [security/operator-auth.md § 3](../security/operator-auth.md#3-webauthn--fido2-feature-34). |

### Audit, analytics, logs

| Variable | Component | Default | Description |
|---|---|---|---|
| `HELION_AUDIT_TTL` | Coordinator | `90d` | Audit log TTL: seconds or `<n>d`, up to 36500 days; `0` disables expiry. Applies to events written from then on. |
| `HELION_ANALYTICS_DSN` | Coordinator | _(unset)_ | PostgreSQL DSN; when set, enables the analytics pipeline and the `/api/analytics/*` surface. |
| `HELION_ANALYTICS_FLUSH_MS` | Coordinator | `500` | Sink batch-flush interval. E2E cluster pins this to `200` for snappy assertions. |
| `HELION_ANALYTICS_PII_MODE` | Coordinator | _(unset)_ | `hash_actor` hashes JWT subjects in analytics actor columns, in the server and `analytics backfill`; `off` or empty stores them unhashed, and any other value stops startup. See [security/data-plane.md § 6](../security/data-plane.md#6-analytics-pii-mode-feature-28). |
| `HELION_ANALYTICS_PII_SALT` | Coordinator | _(unset)_ | Salt for `hash_actor`. Empty is accepted with a warning, but unsalted hashes can be brute-forced. |
| `HELION_ANALYTICS_RETENTION_DAYS` | Coordinator | `0` | Retention cron over feature-28 tables (excluding `job_log_entries` and `job_log_run_entries`), up to 36500 days. `0` or negative disables; a non-integer or larger value stops startup. |
| `HELION_LOGSTORE_RECONCILE` | Coordinator | _(unset)_ | Opt-in to the PG-confirm-then-delete Badger log reconciler. The Rust coordinator's frees a chunk that names its run only when PostgreSQL holds a row for that run written since the chunk. |
| `HELION_LOGSTORE_RECONCILE_MIN_AGE_MIN` | Coordinator | `5` | MinAge safety margin on the reconciler. |

### Secret storage (feature 30)

| Variable | Component | Default | Description |
|---|---|---|---|
| `HELION_SECRETSTORE_KEK` | Coordinator | _(unset)_ | 32-byte KEK for envelope encryption of secret env and webhook signing secrets at rest. Hex (64 chars) or base64. See [security/crypto.md § 5](../security/crypto.md#5-encrypted-env-storage-feature-30). |
| `HELION_SECRETSTORE_KEK_VERSION` | Coordinator | `1` | Active KEK version (1–16). |
| `HELION_SECRETSTORE_KEK_V<N>` | Coordinator | _(unset)_ | Older KEK versions during rotation. |

### Artifacts and ML

| Variable | Component | Default | Description |
|---|---|---|---|
| `HELION_ARTIFACTS_BACKEND` | Coordinator, Node | `local` | `local` or `s3`. See [../guides/ml-pipelines.md](../guides/ml-pipelines.md). |
| `HELION_ARTIFACTS_S3_ENDPOINT` | Coordinator, Node | _(unset)_ | S3 endpoint (MinIO, AWS). |
| `HELION_ARTIFACTS_S3_BUCKET` | Coordinator, Node | _(unset)_ | Bucket name. |
| `HELION_ARTIFACTS_S3_ACCESS_KEY` | Coordinator, Node | _(unset)_ | Access key. |
| `HELION_ARTIFACTS_S3_SECRET_KEY` | Coordinator, Node | _(unset)_ | Secret key. |
| `HELION_ARTIFACTS_S3_USE_SSL` | Coordinator, Node | _(unset: off)_ | `1` uses TLS for the S3 endpoint. Set it in production; without it the program logs a warning and connects in the clear. |

### Slurm compute backend (#61)

| Variable | Component | Default | Description |
|---|---|---|---|
| `HELION_SLURM_URL` | Coordinator | _(unset)_ | slurmrestd origin; setting it enables the backend. See [slurm.md](slurm.md). |
| `HELION_SLURM_API_VERSION` | Coordinator | required | Pinned API version, `v0.0.40` or later. See [slurm.md](slurm.md). |
| `HELION_SLURM_USER` | Coordinator | required | Slurm user the jobs run as. See [slurm.md](slurm.md). |
| `HELION_SLURM_TOKEN_FILE` | Coordinator | _(unset)_ | File holding the JWT, re-read on every request. See [slurm.md](slurm.md). |
| `HELION_SLURM_TOKEN` | Coordinator | _(unset)_ | The JWT itself; set exactly one of this and the file. See [slurm.md](slurm.md). |
| `HELION_SLURM_WORK_DIR` | Coordinator | required | Absolute working directory for a job with none. See [slurm.md](slurm.md). |
| `HELION_SLURM_STAGE_DIR` | Coordinator | _(unset)_ | Directory shared with the compute nodes; set, jobs with inputs or outputs are accepted. See [slurm.md](slurm.md). |
| `HELION_SLURM_STAGE_DIR_REMOTE` | Coordinator | stage dir | The stage directory's path on the compute nodes, when it differs. See [slurm.md](slurm.md). |
| `HELION_SLURM_BACKEND_NAME` | Coordinator | `slurm` | Name a job's `backend` field uses. See [slurm.md](slurm.md). |
| `HELION_SLURM_PARTITION` | Coordinator | _(unset)_ | Partition for every job. See [slurm.md](slurm.md). |
| `HELION_SLURM_ACCOUNTING` | Coordinator | `0` | `1` asks `slurmdbd` about jobs `slurmctld` forgot. See [slurm.md](slurm.md). |
| `HELION_SLURM_MAX_IN_FLIGHT` | Coordinator | `0` | In-flight cap; `0` is none. See [slurm.md](slurm.md). |
| `HELION_SLURM_CA_FILE` | Coordinator | _(unset)_ | Extra PEM trust anchors for https. See [slurm.md](slurm.md). |
| `HELION_SLURM_ALLOW_HTTP` | Coordinator | `0` | `1` accepts plain `http://` to a non-loopback host. See [slurm.md](slurm.md). |

### Runtime hardening (feature 25)

| Variable | Component | Default | Description |
|---|---|---|---|
| `HELION_ENV_DENYLIST_EXCEPTIONS` | Coordinator | _(unset)_ | Per-node denylist overrides; a malformed rule stops startup. See [security/runtime.md § 2](../security/runtime.md#2-dangerous-env-denylist-feature-25). |
