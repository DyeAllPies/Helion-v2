# Helion v2

[![CI](https://github.com/DyeAllPies/Helion-v2/actions/workflows/ci.yml/badge.svg)](https://github.com/DyeAllPies/Helion-v2/actions/workflows/ci.yml)

A minimal distributed job scheduler written in Go — built as a student
learning project for systems programming, distributed systems theory,
container orchestration, and production security practices.

**v1 → v2 → v3:** *We came. We Go'ed. We Rust'ed.* Helion is mid-rewrite
from Go to Rust ("Rusty Helion" / v3, codename `oxidation`) — see
[docs/architecture/rust-rewrite.md](docs/architecture/rust-rewrite.md) for
the plan. This repo's `main` branch is still the Go v2 implementation
until that lands.

All project documentation lives under **[`docs/`](docs/)**. Pick a lane:

| I want to… | Start here |
|---|---|
| Read the project overview, stack, and quickstart | **[docs/README.md](docs/README.md)** |
| Understand how Helion is built (components, protocols, persistence) | [docs/architecture/](docs/architecture/) |
| Run a cluster (env vars, rotation, revocation, runbooks) | [docs/operators/](docs/operators/) |
| Write a workflow or ML pipeline | [docs/guides/](docs/guides/) |
| Understand the threat model (crypto, auth, runtime, data plane) | [docs/security/](docs/security/) |
| Contribute (feature specs, audits, deferred items) | [docs/DOCS-WORKFLOW.md](docs/DOCS-WORKFLOW.md) — process now lives on the [Helion project board](https://github.com/users/DyeAllPies/projects/4) |

---

*Dennis Alves Pedersen · April 2026*
