> **Audience:** everyone
> **Scope:** Landing page — project description, architecture diagram, quickstart, audience lanes.
> **Depth:** reference

# Helion v3

[![CI](https://github.com/DyeAllPies/Helion-v2/actions/workflows/ci.yml/badge.svg)](https://github.com/DyeAllPies/Helion-v2/actions/workflows/ci.yml)

A minimal distributed job scheduler written in Rust — built as a student
learning project for systems programming, distributed systems theory,
container orchestration, and production-grade security practices. **Not
intended for production deployment**; the posture throughout is "better
safe than sorry" so the project exercises the right patterns for real
systems, even on code nobody will actually run in the wild.

The stack covers the full orchestrator story end-to-end: workflow / DAG
support, retry policies, resource-aware scheduling, a job state machine,
priority queues, an event bus with WebSocket push, observability (job
logs, metrics, subsystem health), an Angular dashboard, an analytics
pipeline over Postgres, an ML pipeline (artifact store, dataset/model
registry, inference services, parallel-heterogeneous training demo), and
a hybrid post-quantum security layer on top of mTLS.

## Architecture

```
┌─────────────────────────────────────────┐
│           Angular Dashboard             │
│     REST + WebSocket  ·  JWT auth       │
└──────────────────┬──────────────────────┘
                   │ HTTPS
┌──────────────────▼──────────────────────┐
│            Coordinator (Rust)           │
│  gRPC Server · Scheduler · redb         │
│  REST/WS API · Audit Log · Internal CA  │
└──────────────────┬──────────────────────┘
                   │ gRPC + mTLS + PQC
          ┌────────┴────────┐
┌─────────▼──────┐  ┌───────▼────────┐
│  Node Agent    │  │  Node Agent    │
│  Job Executor  │  │  Job Executor  │
│  Log Streamer  │  │  Log Streamer  │
└────────────────┘  └────────────────┘
        │                   │
  Runtime interface   Runtime interface
   (Rust: cgroup, Landlock, seccomp)
```

The deployment target was Kubernetes — coordinator as a `Deployment`,
node agents as a `DaemonSet`, dashboard behind an Nginx reverse proxy.
**Helm manifests live under [`../deploy/helm/`](../deploy/helm/) but have
never been exercised against a real cluster** — the project only runs
under Docker Compose and GitHub Actions CI. The chart ships as design
scaffolding, not a deployment artefact.

## Stack

| Concern | Choice | Why |
|---|---|---|
| Primary language | Rust | Memory safety without GC, including in the cgroup / Landlock / seccomp code |
| Inter-node protocol | gRPC + Protocol Buffers | Typed contracts, bidirectional streaming, mTLS-native |
| Persistence | redb | Embedded key-value store; see [architecture/persistence.md](architecture/persistence.md) |
| Dashboard | Angular 21 | Covers the enterprise framework gap; real WebSocket + auth complexity |
| Key exchange | ML-KEM / Kyber (NIST FIPS 203) | Hybrid PQC — quantum-resistant from day one |
| Signatures | ML-DSA / Dilithium (NIST FIPS 204) | Node certificate signing, hybrid with ECDSA |
| Deployment (planned, untested) | Kubernetes + Helm | Scaffold only — never run against a real cluster |
| CI/CD | GitHub Actions + Snyk | Build, lint, test, coverage gates, container image CVE scanning |

## Start here

Pick a lane based on what you're trying to do:

- **"I want to read how Helion is built"** → [`architecture/`](architecture/).
  Component internals, protocol contracts, persistence, the Rust runtime,
  the Angular dashboard, and runtime overhead figures.
- **"I want to run a cluster"** → [`operators/`](operators/). Environment
  variables, startup checklists, cert rotation runbooks, WebAuthn setup,
  JWT handling, the Docker-Compose workflow.
- **"I want to submit a workflow"** → [`guides/`](guides/). User-facing
  guides for writing workflows and ML pipelines on Helion.
- **"I want to understand the threat model"** →
  [`security/`](security/). Threat model grouped by subsystem (crypto,
  auth, operator-auth, runtime, data-plane).

For the contributor process behind feature specs, audits, and deferred
items, see [`DOCS-WORKFLOW.md`](DOCS-WORKFLOW.md).

## Quickstart

```bash
# 1. Boot the cluster (one coordinator + two node agents on a bridge net).
docker compose up --build

# 2. Build all binaries.
cargo build --workspace

# 3. Run the Rust test suite.
cargo test --workspace

# 4. Run all local gates before pushing (Rust + Angular + docs-lint).
make check

# 5. Add the Playwright E2E suite (use before pushing infra changes).
make check-full
```

CI coverage gates: Rust workspace ≥ 85% of lines, `helion-runtime` alone ≥ 85%,
dashboard 85 / 60 / 85 / 85 (statements / branches / functions / lines). Failing
any of them fails the build.

## Status and known constraints

- **Not production-deployed.** The project has never been installed against
  a real Kubernetes cluster; every validation path ends at Docker Compose
  + CI. Treat the security posture and Helm scaffolding as "what
  production would look like" rather than "what production does look like."
- **GPU scheduling is code-complete but unverified on real hardware.**
  Feature 15 ships the scheduler's GPU allocator, `CUDA_VISIBLE_DEVICES`
  pinning, and `scripts/test-gpu.sh`, which runs the ignored `real_gpu` test of
  `helion-node` on a host with an NVIDIA GPU. GitHub Actions' free tier has no
  GPU runners. See
  [feature 15 — GPU as a first-class resource](https://github.com/users/DyeAllPies/projects/4 "Helion project board").
- **Single coordinator replica.** HA would need a shared store in place of
  the per-coordinator `redb` files.
- **Linux-only isolation.** On Linux the Rust runtime isolates a job with
  cgroup v2, Landlock and seccomp (no Linux namespaces); on other systems jobs
  run without them.
- **Resource limits need a writable cgroup v2 hierarchy.** A job asking for
  `memory_bytes` or `cpu_quota_us` that cannot be applied is refused unless
  `HELION_RUNTIME_LIMITS=best-effort`, and then runs without them. See
  [architecture/runtime-rust.md](architecture/runtime-rust.md).

## Where audits and feature specs live

Audit history, feature specs, and the deferred-item backlog used to
live under `docs/` as growing archives of dated/numbered markdown
files. They've moved to the
[Helion project board](https://github.com/users/DyeAllPies/projects/4)
(feature specs and audits as draft items; deferred backlog items as
real GitHub issues), so the repo itself stays lean — no exclusion
flags needed when bundling for an AI assistant or offline review.
See [`DOCS-WORKFLOW.md`](DOCS-WORKFLOW.md) for how the process works
now.

---

*Dennis Alves Pedersen · April 2026*
