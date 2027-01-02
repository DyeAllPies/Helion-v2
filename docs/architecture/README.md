> **Audience:** engineers
> **Scope:** Index for the engineer-facing technical reference — how Helion is built.
> **Depth:** reference

# Architecture

Engineer-facing reference for extending Helion. For the project landing page
see [`../README.md`](../README.md); for the contributor process (templates,
audits, feature specs) see [`../DOCS-WORKFLOW.md`](../DOCS-WORKFLOW.md).

## Files in this folder

| File | Contents |
|---|---|
| [components.md](components.md) | Coordinator, node agent, runtime, analytics and ML subsystem internals. |
| [protocols.md](protocols.md) | gRPC + REST + WebSocket + event-bus contracts. |
| [persistence.md](persistence.md) | `helion-persistence` rules, key schema, TTLs, and the analytics and log stores. |
| [runtime-rust.md](runtime-rust.md) | Rust runtime: cgroup v2, seccomp, IPC protocol. |
| [dashboard.md](dashboard.md) | Angular 21 dashboard — stack, testing, local dev. |
| [performance.md](performance.md) | cgroup + seccomp overhead measurements. |
| [rust-rewrite.md](rust-rewrite.md) | History: the plan for rewriting the coordinator and agent in Rust ("Rusty Helion" / v3), and the issue-driven workflow used to execute it. |

## Repository layout

```
helion-v2/
├── crates/                     # Cargo workspace
│   ├── helion-analytics/       # PostgreSQL sink, migrations, backfill, retention
│   ├── helion-api/             # REST, WebSocket and coordinator gRPC handlers, dispatch
│   ├── helion-artifacts/       # S3 + local artifact store
│   ├── helion-audit/           # Audit log and signed daily roots
│   ├── helion-auth/            # JWT, CA bundle, root token
│   ├── helion-authz/           # Principal model and policy engine
│   ├── helion-cli/             # helion-run and helion-issue-op-cert
│   ├── helion-coordinator/     # Coordinator binary
│   ├── helion-dag/             # Workflow dependency graph
│   ├── helion-events/          # Event bus
│   ├── helion-groups/          # IAM groups store
│   ├── helion-logstore/        # Job log store, scrubber, reconciler
│   ├── helion-metrics/         # Prometheus metrics
│   ├── helion-node/            # Node agent binary
│   ├── helion-persistence/     # redb wrapper + key definitions
│   ├── helion-pqcrypto/        # CA, ML-DSA co-signature, hybrid TLS
│   ├── helion-proto/           # Generated protobuf / gRPC types
│   ├── helion-registry/        # Dataset / model registry
│   ├── helion-runtime/         # Job runtime (cgroup v2, Landlock, seccomp)
│   ├── helion-scheduler/       # Job, workflow and node stores, scheduling
│   ├── helion-secretstore/     # Envelope encryption for secrets at rest
│   ├── helion-slurm/           # Slurm compute backend
│   ├── helion-webauthn/        # WebAuthn / FIDO2
│   └── helion-webhooks/        # Outbound webhooks
├── proto/                      # .proto definitions
├── dashboard/                  # Angular 21 project
│   └── e2e/                    # Playwright E2E tests
├── deploy/
│   ├── helm/                   # Helm chart (planning-only scaffold)
│   └── k8s/                    # Raw Kubernetes manifests
├── examples/
│   ├── ml-iris/                # Reference ML pipeline (iris)
│   └── ml-mnist/               # Parallel-heterogeneous MNIST demo
├── scripts/
│   ├── run-e2e.sh              # One-command full-stack E2E runner
│   ├── run-iris-e2e.sh         # ML iris-pipeline E2E
│   └── docs-lint.sh            # docs frontmatter + line-budget gate (feature 44)
├── docs/                       # All project documentation
├── docker-compose.yml          # Local dev compose root
├── docker-compose.e2e.yml      # E2E overlay
└── .github/workflows/          # GitHub Actions CI/CD
```

## Key decisions at a glance

| Choice | Rationale |
|---|---|
| Rust | Memory safety without a GC matters specifically for code that manipulates namespaces / cgroups / seccomp — the same code `runc` and `youki` are written in. |
| gRPC + Protobuf for coordinator↔node | Typed contracts enforced at compile time, bidirectional streaming, native mTLS, language-agnostic (either end can be replaced on its own). |
| REST + JSON for the public API | Browser compatibility, dashboard simplicity, and the existing ecosystem of curl-based tooling. |
| redb for persistence | Embedded key-value store, no external process. Only `helion-persistence` uses it directly; see [persistence.md](persistence.md). |
| Angular 21 for the dashboard | Fills the enterprise-framework gap; the dashboard consumes real WebSocket streams, renders live metrics, and handles JWT auth with automatic session management — it is not a UI exercise. |
| Hybrid PQC from day one | "Better safe than sorry" on a non-production codebase means the right patterns exist if the project ever is taken to production. Secondary: harvest-now-decrypt-later resistance for deployed systems. |

## CI/CD pipeline

| Trigger | Job | Steps |
|---|---|---|
| Every push / PR | `test-rust` | `cargo clippy --all-targets -D warnings` · tests of every workspace crate under `cargo llvm-cov` · workspace coverage gate 85%, `helion-runtime` 85% |
| Every push / PR | `test-dashboard` | `npm ci` · `ng lint` · `ng test --browsers=ChromeHeadless` with coverage thresholds (85 / 60 / 85 / 85) |
| Every push / PR | `docs-lint` | Frontmatter + per-folder line-budget gate (feature 44) |
| After unit suites pass | `e2e` | Build Docker images · boot cluster · wait for healthy nodes · run Playwright non-ML specs · tear down |
| After tier 1 | `e2e-iris` → `e2e-mnist` | ML-pipeline Playwright walkthroughs chained sequentially |
| After all E2E | `snyk`, `docker` | `snyk`: CVE scan of the coordinator image only; `docker`: image build + `docker buildx` caching to GHA |

Test categories:

- **Unit tests.** In the crates, next to the code (`#[cfg(test)]`).
- **Integration tests.** `crates/*/tests/`.
- **Angular unit tests.** Karma + Jasmine. Coverage thresholds enforced by `scripts/check-dashboard-coverage.sh` because the Karma builder ignores `karma.conf.js`'s `check:` block.
- **E2E tests.** `dashboard/e2e/` — Playwright specs covering login → jobs → workflows → analytics → ML pipelines. Against a real cluster, no mocks.

## Glossary

| Term | Definition |
|---|---|
| **cgroup v2** | Linux control group v2. Used by the Rust runtime to enforce per-job CPU and memory limits. |
| **ML-DSA (Dilithium)** | NIST FIPS 204. Lattice-based digital signature algorithm. Used to sign node certificates. Resistant to quantum attacks. |
| **ML-KEM (Kyber)** | NIST FIPS 203. Lattice-based key encapsulation mechanism. Used in hybrid TLS key exchange. Resistant to quantum attacks. |
| **DaemonSet** | Kubernetes workload type that ensures one pod runs on every (or selected) node. Used for Helion node agents. |
| **gRPC** | Google RPC framework using HTTP/2 and Protocol Buffers. Supports streaming, cancellation, and mTLS natively. |
| **Harvest-now-decrypt-later** | Attack where an adversary records encrypted traffic today to decrypt once a quantum computer is available. |
| **Helm** | Package manager for Kubernetes. A chart is a parameterised collection of manifests. |
| **Hybrid TLS** | TLS that negotiates both a classical (X25519) and post-quantum (ML-KEM) key exchange simultaneously. Breaking the session requires breaking both. |
| **JTI (JWT ID)** | Unique identifier in a JWT. Storing it in the coordinator's store with a TTL enables sub-second revocation. |
| **mTLS** | Mutual TLS. Both client and server present and verify certificates. Prevents unauthorised nodes from connecting. |
| **PQC** | Post-Quantum Cryptography. NIST completed standardisation of ML-KEM and ML-DSA in 2024. |
| **redb** | Embedded key-value store written in Rust. ACID transactions, no external process. |
| **seccomp-bpf** | Linux kernel feature that restricts which syscalls a process can make. Used by the Rust runtime for job isolation. |
| **Artifact store** | Object-storage abstraction for ML job bytes. S3-compatible (MinIO in dev); `file://` fallback for local testing. Addressed by `s3://<bucket>/jobs/<job-id>/<path>`. |
| **Stager** | Node-side component that prepares a per-job working directory: downloads declared inputs before `Run()`, uploads declared outputs after exit 0. |
| **`from:` reference** | Workflow YAML syntax for "rewrite this input's URI to the upstream job's resolved output URI at dispatch time." |
| **ResolvedOutputs** | Per-job record of the `(name, uri, sha256, size)` tuples the coordinator persists once the stager uploads on exit 0. Attested via scheme + prefix + suffix + declared-name checks. |
| **Service job** | Long-running job with a `service: {port, health_path}` block. Runtime skips timeout enforcement; node runs a readiness prober. |
| **`CUDA_VISIBLE_DEVICES`** | Env var set by the runtime on GPU jobs (list of claimed device indices) and on CPU jobs running on GPU-equipped nodes (empty string, hides all devices from the process). |
