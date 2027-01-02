> **Audience:** engineers
> **Scope:** Plan for rewriting Helion's Go coordinator/agent in Rust, dropping the "v2" name, and the issue-driven workflow used to execute it.
> **Depth:** reference

# The Rust rewrite ("Rusty Helion")

> *We came. We Go'ed. We Rust'ed.* — the v3 motto.

We have decided to rewrite Helion in Rust. The Go implementation
(`internal/`, `cmd/helion-coordinator`, `cmd/helion-node`) is the reference
implementation and the source of requirements — every behavior it exhibits
today is a spec, not a constraint. The Rust version is not a line-by-line
port: it should use Rust's ownership model, type system, and zero-cost
abstractions to produce a cleaner, more idiomatic architecture than the Go
one, not a transliteration of it.

This is not a production system. That means we optimize for *finishing a
clean v3*, not for backward compatibility, dual-stack support, or staged
rollouts to real users. There is no traffic to migrate live and no SLA to
protect — the only audience mid-rewrite is us. Treat every Go-compat shim as
a smell unless this doc says otherwise.

## Naming and versioning

- **Drop "v2" from the name.** The Rust rewrite is "Helion" (no version
  suffix in the name itself); informally it's "v3" or "Rusty Helion" during
  the transition, but no code, doc, or binary should bake "v2" or "v3" into
  itself as the rewrite completes — version it with git tags/releases, not
  the name.
- **`v2` branch is the Go snapshot.** Before any Rust code lands, cut a
  `v2` branch from the integration branch's tip at the time (in practice,
  Phase 0 cut it from what was then `dev`, before the `dev`/`oxidation`
  split below existed). That branch is the permanent, frozen reference
  implementation and the historical record of Helion v1's successor —
  equivalent to how v1 itself was retired (see commit `99d0eb0`, "docs:
  retire v1 references"). `v2` receives no new feature work once cut;
  security-critical fixes only, by exception.
- **The repository itself stays put.** No new repo, no rename mid-rewrite.
  The GitHub repo's display name can drop "-v2" once the rewrite is
  complete and `main` is Rust — that's a single admin action at the very
  end (Phase 6 below), not a precondition for starting.

## Repo / branch strategy: in-place migration, on its own integration branch

Given this isn't a production system, the simplest correct strategy wins —
with one refinement made explicit once the rewrite became the project's
primary focus: it gets its **own** integration branch, `oxidation`, rather
than sharing `dev` with whatever incidental Go-only fixes still come up.
`dev` and `oxidation` started as the same branch (split at the commit that
landed Phase 1/`helion-persistence`) and are expected to reconverge once
the rewrite finishes and `oxidation` graduates to `main` — `dev` doesn't
get a separate `main`-graduation path of its own during the rewrite, it's
just where Go fixes land in the meantime so they don't block or get
blocked by Rust phase work.

1. Cut `v2` from the integration branch's tip (frozen Go reference, see
   above).
2. Rewrite **in place, on `oxidation`**, incrementally — Rust modules land
   alongside (and then replace) their Go counterparts, package by package,
   each as its own issue/PR following the loop in
   [helion-rust-rewrite](#the-self-improving-workflow) below. `oxidation`
   is allowed to be a mixed Go+Rust binary mid-rewrite; `main` is not
   touched. Use `dev` for any Go-only fix that genuinely can't wait for the
   rewrite to finish; don't let rust-rewrite issues drift onto it.
3. Once every Go package in `internal/` and both `cmd/helion-coordinator`
   and `cmd/helion-node` have Rust replacements, and `dashboard/` talks to
   the Rust coordinator with no Go process in the loop, run full CI on
   `oxidation` (`make check-full`, Docker E2E, the works).
4. Only after `oxidation` is green end-to-end does `oxidation` → `main` go
   through `ship-oxidation`'s PR-first ritual (mirrored from `ship-dev`'s,
   adapted for the rewrite's end-loaded gate sequence).
5. After `main` is Rust, do the cosmetic cleanup pass: GitHub repo display
   name, `Cargo.toml` package names, binary names (`helion-coordinator`,
   `helion-node` stay — they were never versioned in the name), a sweep of
   docs for stray "v2"/"Go" references that no longer apply, and a
   decision on what becomes of `dev`/`oxidation` themselves now that
   `main` is Rust (see `ship-oxidation`'s "Merging" section).

We are *not* doing a clean-slate new repo. The in-place approach keeps one
git history, lets the existing conventions, testing rules and issue workflow
keep working with minimal changes throughout, and matches how every other
piece of work in this repo has shipped so far (issue → branch → integration
branch → eventually main). A new repo would only pay off if we needed Go
and Rust `main` branches to coexist for outside consumers — there are none.

## Target architecture: a Cargo workspace, not a Go-shaped Rust program

The existing `runtime-rust/` crate (cgroup v2 + seccomp-bpf job executor,
UDS IPC to the node agent — see [runtime-rust.md](runtime-rust.md)) is the
**only Rust code that predates this rewrite**. It is also the proof that a
Rust workspace approach works in this codebase already. The rewrite folds
it in as one crate among many rather than treating it as a special case.

Proposed workspace shape (names indicative, refine per-issue):

```
helion/                          # workspace root (Cargo.toml [workspace])
├── crates/
│   ├── helion-persistence/      # replaces internal/persistence — key schema, TTL
│   ├── helion-scheduler/        # replaces internal/cluster — job/workflow lifecycle
│   ├── helion-dag/              # NEW: pure graph/DAG validation + topological logic,
│   │                            #   extracted as its own crate specifically because
│   │                            #   it has no I/O — see "wasm" below
│   ├── helion-auth/             # replaces internal/auth, internal/authz, internal/pqcrypto
│   ├── helion-secretstore/      # replaces internal/secretstore
│   ├── helion-registry/         # replaces internal/registry, internal/artifacts
│   ├── helion-analytics/        # replaces internal/analytics
│   ├── helion-audit/            # replaces internal/audit
│   ├── helion-metrics/          # replaces internal/metrics
│   ├── helion-proto/            # tonic-generated gRPC stubs (replaces proto/*.go)
│   ├── helion-api/              # REST + WebSocket handlers (replaces internal/api)
│   ├── helion-cli/              # CLI programs helion-run and helion-issue-op-cert (ports of their cmd/ programs)
│   ├── helion-runtime/          # the existing runtime-rust/, absorbed as a workspace member
│   └── helion-runtime-iface/    # runtime selection trait (replaces internal/runtime)
├── bin/
│   ├── helion-coordinator/      # thin binary: wires crates together
│   └── helion-node/             # thin binary
└── dashboard/                   # unchanged Angular app (see "Dashboard" below)
```

This is a starting hypothesis, not a contract — the actual crate boundaries
should fall out of doing the work, and each phase issue below is where that
gets decided for real. The two structural commitments that *do* matter:

- **No 1:1 Go-package-to-Rust-module mapping inside a crate.** Go's
  `Store` interface + struct-with-methods pattern exists to fake the
  ownership/borrowing Rust gets for free. Don't recreate
  `trait PersistenceStore { fn get(&self) ... }` everywhere out of habit —
  reach for plain ownership, `&`/`&mut`, and enums with exhaustive `match`
  first; only introduce a trait where there's a real need for dynamic
  dispatch (e.g. the runtime selector, which genuinely has two
  implementations chosen at startup) or where Go's interface *is* doing
  real polymorphic work worth preserving.
- **Job/workflow lifecycle as a typestate, not a string/enum status field
  checked everywhere.** Go's job lifecycle is largely "a status string field
  plus scattered validation that the transition was legal." Rust can make
  illegal transitions a compile error via the typestate pattern (e.g.
  `Job<Pending>`, `Job<Running>`, `Job<Done>` as distinct types with
  `impl Job<Pending> { fn dispatch(self) -> Job<Running> }`). This is the
  single highest-leverage idiomatic-Rust win available in this rewrite —
  prioritize getting it right in `helion-scheduler` early, since
  `helion-api` and `helion-runtime-iface` will both be shaped by it.

### Why `helion-dag` is its own crate: the WebAssembly path

The hybrid dashboard decision (kept Angular, not rewritten) means the
frontend will keep doing some of its own graph rendering and workflow
validation in TypeScript today. Pulling pure, I/O-free algorithmic logic —
DAG cycle detection, topological sort, workflow-stage dependency resolution,
scheduling heuristics — into its own crate with no dependency on
persistence, gRPC, or tokio means that crate can later compile to
`wasm32-unknown-unknown` and be consumed directly from the Angular dashboard
via `wasm-bindgen`, eliminating a class of "the frontend's JS reimplements
the backend's validation logic and they drift" bugs. This is **not**
in scope for the initial rewrite — ship `helion-dag` as a normal workspace
crate first — but the crate boundary should be drawn now so the option
exists later without a second refactor. File a follow-up issue for the
actual wasm build target once `helion-dag` exists and is stable; don't
build the wasm target speculatively before there's a consumer.

### Dashboard: hybrid, not rewritten

Keep `dashboard/` as the Angular 21 SPA it is today. It talks to the
coordinator over REST + WebSocket; as long as `helion-api` preserves those
contracts (see [protocols.md](protocols.md)), the dashboard shouldn't need
structural changes — only client-side updates where a response shape
genuinely changes. Don't schedule a dashboard rewrite as part of this plan;
if API contracts drift enough to need dashboard changes, that's a normal
per-phase task on the relevant phase issue, not a separate initiative.

## Testing and parity strategy

The Go implementation is the requirements source, which makes parity
testing the main defense against silent regressions:

- **Behavioral parity, not implementation parity.** For each crate, the
  bar is "produces the same externally-observable results as the Go
  package it replaces for the same inputs" — same gRPC/REST responses,
  same persisted key schema (so `v2`-era BadgerDB data, if anyone keeps
  any, stays readable), same audit/log events. Internal structure is
  expected to differ; that's the point of the rewrite.
- **Port existing Go tests as the parity baseline**, then add Rust-idiomatic
  tests on top (property tests via `proptest` are a natural fit for
  `helion-dag` and `helion-scheduler`'s typestate transitions). Don't
  consider a crate done until its ported-test coverage matches what the Go
  package had — `testing-conventions`' coverage gates (internal/ ≥ 85%)
  are the bar to match, not necessarily the exact tool.
- **`tests/bench/`'s existing Go-vs-Rust-runtime benchmark pattern**
  generalizes: once a Go package and its Rust replacement coexist on
  `oxidation` briefly, benchmark them against each other before deleting
  the Go side. This is optional per-crate (not every replacement needs a
  benchmark) but required for anything on the hot path (scheduler,
  persistence, gRPC serialization).
- **CI gate stays Go-shaped until Phase 6.** Don't try to flip
  `.github/workflows/ci.yml` to a pure-Rust pipeline mid-rewrite;
  `oxidation` is allowed a `build` (Go) job and a `test-rust` (Rust) job
  running side by side for the whole migration, same as today. The full
  cutover to a Rust-only CI pipeline is itself a Phase 6 task, run once on
  a fully-Rust `oxidation`, not incrementally.

## Phases

Each phase is one or more GitHub issues on the project board, labeled
`rust-rewrite` (new label) plus the usual `P1`/`P2`/`P3`, worked via the
`helion-rust-rewrite` skill below. Phases are ordered by dependency, not
strict sequencing — once Phase 0 lands, Phases 1-4 can interleave if
multiple crates are independently ready, but each crate's own issue should
declare its `Depends on:` explicitly (e.g. `helion-scheduler` depends on
`helion-persistence`).

| Phase | Scope | Depends on |
|---|---|---|
| **0 — Foundation** | Cut `v2` branch. Cargo workspace skeleton, `helion-proto` (tonic codegen from existing `.proto`), CI's `test-rust` job extended to build the workspace. Absorb `runtime-rust/` as `helion-runtime`. | — |
| **1 — Persistence** | `helion-persistence`: BadgerDB-equivalent (or chosen Rust embedded KV — decide and document the choice, don't assume BadgerDB's Rust bindings are the right pick) wrapper + key schema, ported with parity tests against the Go key schema. | 0 |
| **2 — Scheduler & job lifecycle** | `helion-scheduler`: typestate job/workflow model, crash recovery, DAG validation (`helion-dag` carved out here). This is the architectural heart of the rewrite — expect it to be the largest single phase. | 1 |
| **3 — Auth & crypto** | `helion-auth`, `helion-secretstore`: JWT, mTLS/CA, PQC (ML-KEM/ML-DSA), WebAuthn, envelope encryption. Security-sensitive — extra scrutiny, parity tests against the existing security integration-test suite (`tests/integration/security/`). | 1 |
| **4 — Node agent & gRPC surface** | `helion-api`, node-side gRPC server/client, `cmd/helion-node` binary talking to `helion-runtime` over the existing UDS protocol (unchanged — the IPC boundary was already Rust-shaped). | 1, 2, 3 |
| **5 — ML subsystems & analytics** | `helion-registry`, `helion-analytics`, `helion-audit`, `helion-metrics`. Lower architectural risk, can run in parallel with 3/4 once 1 is done. | 1 |
| **6 — Cutover** | `cmd/helion-coordinator` binary is 100% Rust-backed, including every REST router (artifacts, webhooks, operator groups, secret-ACL, CRL) the Playwright E2E suite exercises — not just the register/heartbeat/dispatch smoke path. Full `make check-full` + Docker E2E green **locally** on `oxidation` first. Only once that's green does CI get flipped to a Rust-only pipeline (its own last sub-step, run once against a cluster already proven green locally) — GitHub CI is slower to iterate against and error-prone if the local Docker run hasn't already shaken out the obvious bugs. `oxidation` → `main` via `ship-oxidation`. Repo display-name rename, doc sweep for "v2"/Go references. | 1-5 |
| **7 — Docs refresh** | Rewrite `docs/architecture/*` for the Rust implementation (this doc gets folded into history once superseded), update `docs/operators/*` for any deploy/runbook changes, regenerate `docs/architecture/performance.md` with final Rust-vs-archived-Go numbers. | 6 |

File Phase 0 as a single tracking issue now; file Phase 1-5 issues once
Phase 0 lands and the workspace exists to issue them against (filing crate
issues against a workspace that doesn't exist yet just produces stale
scope). Phase 6 and 7 are each a single issue, filed now as forward-looking
trackers with `Depends on:` the relevant phases, same pattern
the issue workflow already uses for multi-step breakdowns.

## The self-improving workflow

Phases 1-5 get worked the same way the existing backlog does: pick up an
issue, implement, test, close, merge to `oxidation`. The rewrite workflow
mirrors the standard issue loop but adds rewrite-specific steps (parity
check against the frozen `v2` Go reference, an idiomatic-Rust review pass,
and feeding session learnings back into the workflow itself). This doc
stays the architectural plan, not the process doc, so the two don't drift
out of sync with each other.

**Gate sequencing is fixed and end-loaded, not per-issue**: each
phase/crate issue merges to `oxidation` on `cargo build/clippy/test` alone
(native, per-crate). `make test-rust-docker`, the Snyk scan, and the real
CI run only happen once — after every Phase 1-5 issue (and Phase 6's own
cutover work) is merged and the workspace is believed complete — not
after each individual issue. See `helion-conventions`' "What NOT to do"
section for the authoritative statement of this order; it lives there
because it's a repo-wide CI/Docker-discipline convention, not something
specific to the rewrite.

## Phase 0 decisions

| Choice | Rationale |
|---|---|
| `tonic` + Tokio for gRPC/async | Confirmed rather than assumed: `tonic` is the only mature async gRPC stack in the Rust ecosystem with first-party mTLS support, and it's already proven in this codebase (`crates/helion-runtime` is Tokio-based, and `proto/coordinator.proto`/`node.proto` now have working tonic codegen in `crates/helion-proto`). No deviation found worth taking. |
| KV store for `helion-persistence`: deferred to Phase 1, leaning `redb` | Not decided here — Phase 0 confirms the workspace can host the crate, not which store it uses. Recorded as a lean, not a decision: `redb` (pure Rust, single-file, ACID, no `unsafe` C bindings) over `sled` (still pre-1.0, less certain on-disk format stability) and a `rocksdb` wrapper (C++ dependency reintroduces the cross-compile/build-complexity problem BadgerDB's pure-Go nature avoided). Phase 1 issue should re-confirm against `helion-persistence`'s actual access patterns before locking it in. |
| KV store for `helion-persistence`: **finalized as `redb`** (Phase 1, issue #68) | The Phase 0 lean held up against real access patterns (typed put/get/delete/list-by-prefix, raw-bytes escape hatch, append-only audit log). One real gap: `redb` has no built-in TTL (BadgerDB's `WithTTL`/value-log GC). Closed it with an explicit per-entry tag byte (`0` = no expiry, `1` + 8-byte big-endian unix-nanos = expiry) checked at read time, plus a `Store::run_gc()` that finds expired entries in a read transaction and removes them in bounded write transactions — same contract as the Go store's `PutWithTTL`/`RunGC`, no BadgerDB-specific discard-ratio knob since `redb` doesn't share that GC model. |

## Open questions to resolve per-phase, not now

These are flagged so a phase issue doesn't silently skip them, not because
this doc should answer them prematurely:

- Async runtime: assume Tokio workspace-wide for consistency; only deviate
  if a specific crate (e.g. `helion-dag`, which should arguably be
  sync-only so it stays wasm-friendly) has a concrete reason not to.
