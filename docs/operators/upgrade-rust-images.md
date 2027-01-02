> **Audience:** operators
> **Scope:** Upgrading from the Go coordinator and node images to the Rust ones.
> **Depth:** runbook

# Upgrading to the Rust images

## Images and state

- Image names and tags are unchanged (`helion-coordinator`, `helion-node`).
  They now hold Rust programs on Debian bookworm; they were static Go programs
  on alpine. There is no `apk` or `wget` now; `nc` is there.
- **State is not migrated.** The Rust coordinator does not read the Go one's
  BadgerDB: it keeps one redb directory per subsystem under `HELION_DB_PATH`.
  Jobs, workflows, the registry, the audit log, tokens and the CA start empty.
  Back up the old volume first.
- **Ownership.** The Go images already ran as uid 100, gid 101, so their
  volumes need no `chown`. A volume written by an earlier Rust image belongs to
  999:999 and needs `chown -R 100:101`. On Linux, a bind-mounted `./state` and
  `./logs` must be writable by 100:101.

## REST and enrolment

- REST is served over TLS by default, with the client-certificate tier `warn`.
  `HELION_REST_CLIENT_CERT_REQUIRED=off` gives plain HTTP. `HELION_REST_TLS` is
  ignored.
- Nodes need `HELION_NODE_JOIN_TOKEN` (the same value as on the coordinator)
  and `HELION_CA_CERT` (the coordinator's `HELION_CA_FILE`), and
  `HELION_NODE_IDENTITY_FILE` to survive a restart. Without
  `HELION_SECRETSTORE_KEK` the CA is new at every coordinator start, so restart
  the nodes after it. See
  [node enrolment](../security/node-enrolment.md).
- A node id is letters, digits and `-`, at most 63 characters, not ending in
  `-` and not all digits. A Go-style `host:port` id is refused.
  `HELION_NODE_ADDR` still works; `HELION_ADVERTISE_ADDRESS` wins over it.
  `HELION_RUNTIME` is ignored: the runtime is always the Rust one.
  `HELION_ALLOW_ISOLATION` is not read.
- A node's identity file lives in its container. A node container recreated
  while the coordinator keeps running is refused, because its id is known,
  until an operator calls `POST /admin/nodes/{id}/forget` or, without a KEK,
  restarts the coordinator.

## Jobs

- The seccomp filter and the Landlock sandbox are on by default (Linux 5.13+).
  See `HELION_RUNTIME_SECCOMP` and `HELION_RUNTIME_SANDBOX*` in
  [security/runtime.md](../security/runtime.md).
- A job with resource limits is refused without a writable cgroup v2
  hierarchy; `HELION_RUNTIME_LIMITS=best-effort` runs it without them.
- The default job timeout is 1800 s. `HELION_DEFAULT_TIMEOUT_SEC` (Go default
  300 s) is ignored.
- `HELION_ALLOWED_COMMANDS` stops the node at start.
- A job no longer inherits the node's environment. The Go node passed its own
  to a job that set no env.
- A node with no `HELION_ARTIFACTS_BACKEND` stages artifacts on its own local
  disk; the Go node refused such jobs. `HELION_NO_STAGING=true` restores the
  refusal.
- **GPU.** There is no CUDA image variant. The node counts GPUs with
  `nvidia-smi` or takes `HELION_TOTAL_GPUS`. GPU jobs under seccomp and
  Landlock are not verified.

## Coordinator settings

- `HELION_WEBAUTHN_RPID`, `_ORIGINS` and `_DISPLAY` are now
  `HELION_WEBAUTHN_RP_ID`, `HELION_WEBAUTHN_RP_ORIGIN` (one origin) and
  `HELION_WEBAUTHN_RP_NAME`.
- `HELION_EXTRA_SANS` stops startup.
- `HELION_RATE_LIMIT_RPS` is not read.
- `HELION_SCHEDULER=resource-aware` is refused.
- `HELION_ANALYTICS_PII_MODE=hash_actor` with `HELION_ANALYTICS_PII_SALT` is
  honoured by the server and `analytics backfill`; any value but `hash_actor`,
  `off` or empty stops startup. It hashes the actor and operator_cn columns,
  `workflow_outcomes.owner_principal` and the identity fields of `events.data`.
  The Go coordinator hashes only the actor and operator_cn columns, so the
  `events.data` and `owner_principal` it wrote keep the raw name. Rows stored
  before stay as they are, and a name can still appear elsewhere: see the column
  list in
  [persistence.md](../architecture/persistence.md#compromise-semantics).
- `HELION_ANALYTICS_RETENTION_DAYS` is honoured (up to 36500; 0 or negative
  means off; anything else stops startup).
- `HELION_AUDIT_TTL` is read: seconds or `<n>d`, `0` never expires, default 90
  days, up to 36500 days; it applies to events written from then on. The Go
  coordinator did not read it (90 days fixed), whatever its docs said.
- `HELION_NODE_CERT_TTL_HOURS` is honoured (1 to 87600; else startup stops).
  The coordinator's own first certificate after a start still lasts 24 hours.
  A stored node record still lives 24 hours, so even with a longer certificate,
  a node that kept running through a coordinator outage of more than 24 hours is
  not restored and must register again: restart it so it registers again, since a
  running node does not do so by itself before its next renewal.
- `HELION_ENV_DENYLIST_EXCEPTIONS` is honoured; a malformed rule stops startup.
- `HELION_CA_CERT_TTL_DAYS` set to a non-empty value other than `730` stops
  startup; the CA lasts 730 days.
- `HELION_OPERATOR_CERT_TTL_DAYS` is read (1 to 3650, default 90; else startup
  stops) and applies to a request with no `ttl_days`. The Go REST route did not
  read it (90 days fixed).

## CLI programs

`helion-run` and `helion-issue-op-cert` are also built from `crates/helion-cli`
(`cargo build --release -p helion-cli`). What differs from the Go programs:

- `helion-run` reads `HELION_CA_FILE` for an `https` URL.
- A `HELION_CA_FILE` with no usable certificate, an empty one included, is
  refused. In a bundle, the ML-DSA key of the first certificate judges
  co-signatures.
- One PEM block in `HELION_CA_FILE` that does not decode (bad base64, or BEGIN
  and END labels that differ) refuses the whole file; the Go program skipped
  it.
- `helion-run` takes its proxy from `HTTP_PROXY` or `HTTPS_PROXY`, by the URL's
  scheme, and from `NO_PROXY`, never from `ALL_PROXY`. Unlike the Go program,
  a SOCKS proxy or a value that is not an `http` or `https` URL is an error.
  `NO_PROXY` is matched as the Go program matches it, except that the
  coordinator's host is tried both as written and in its normal form: with
  `http://127.1`, which counts as the local host, no proxy is used. With
  `HELION_CA_FILE` set, an `https` proxy's own certificate is checked against
  that file too, so the connection is refused unless the file holds its CA.
- `helion-run` offers TLS 1.3 only, to the coordinator and to an `https` proxy.
  One that speaks only TLS 1.2 is refused.
- Redirects are not followed.
- A P12 written over a wider-mode file is tightened to 0600.
- With `HELION_PQC_REQUIRED=1`, the URL must be `https`, `HELION_CA_FILE` must
  be set and name a CA with an ML-DSA key, and `--insecure-skip-verify` is
  refused.

## Kubernetes

The chart in `deploy/helm` is written for these images but has not been installed
on a cluster. You create two Secrets, and copy the CA certificate into the second
after the coordinator's first start: see
[the chart's README](../../deploy/helm/README.md). The Go release's data is not
migrated.
