---
name: testing-conventions
description: Helion v2 testing, verification, and CI conventions — what to run before pushing, how to debug E2E failures fast, GPU/Rust-runtime test boundaries, and the tests+security checklist every change needs. Use for any code change in this repo alongside helion-conventions.
---

# Helion v2 testing & verification conventions

This skill captures testing-process conventions for Helion v2. For code
structure, git hygiene, and the "don't run CI/Docker per-iteration" framing,
see `helion-conventions` — read both; this one goes deeper on *what* to run
and *when*. For anything Docker-specific (caching, Windows/Git-Bash traps,
hygiene), see `helion-docker`.

## Before every push

Run `make check` before every `git push`:

1. `go vet` + `golangci-lint` (errcheck, unused vars, etc.)
2. `go test ./internal/... ./tests/integration/...`
3. `go test -coverprofile` with coverage report
4. `npx ng lint` (ESLint for TS — catches unused imports, `no-explicit-any`)
5. `npx ng test --watch=false --browsers=ChromeHeadless --code-coverage`

`make check` intentionally skips Rust tests (needs Linux) and E2E/Docker
tests — CI runs those separately. Fix every error before pushing: for
errcheck, use `if err :=` for important decodes, `_ =` for intentionally
ignored paths; for TS, use specific types instead of `any` and remove
unused imports.

**Exceptions to the full check:**

- **Docs-only changes** (`docs/**`, `examples/*/README.md`, other non-code
  files): skip `go build`/`go test`/`ng test`/lint entirely. Instead: grep
  for broken relative links (the kind that shift when files move between
  folders) and `git status --short` to confirm the diff is what you
  expected, then commit. If a commit touches both docs and code, run the
  normal flow for the code side only.
- **Infra changes** (`docker-compose*.yml`, `Dockerfile*`,
  `.github/workflows/**`, `scripts/run-e2e.sh`, or the coordinator's
  startup wiring around env vars / compose-expected services in
  `cmd/helion-coordinator/main.go`): `make check` is not enough — run
  `make check-full` (= `check` + `test-e2e`) before pushing. The CI and
  local E2E paths have diverged before: a `docker-compose.e2e.yml` change
  passed locally via `scripts/run-e2e.sh` (which set
  `COMPOSE_PROFILES=analytics`) but failed in CI, which invoked `docker
  compose up` directly without that profile. Don't let CI be the first
  signal on infra-shaped changes.
- **`go test -race ./...` hangs on Windows** — it has hung mid-run more
  than once, progressing through every `ok` package but never completing
  (the combined run includes `tests/integration*`). Prefer per-package
  `go test -race ./internal/<pkg>/...` on the packages actually touched.
  `make test-race` (the Dockerised CI-parallel target) is the acceptable
  full-repo path when a complete race run is actually needed.

## E2E (Playwright) workflow

- When adding or modifying E2E tests, run the new/changed spec alone first:
  `npx playwright test e2e/specs/new-spec.spec.ts --reporter=list`. Only
  run the full suite (`npx playwright test`, 3-4 min) after the individual
  test passes — a full run for every iteration wastes time and makes it
  hard to tell whether a failure is from the new test or shared-page-state
  interaction with existing tests.
- To find which tests failed after a run, list the results directory
  instead of re-running with a JSON reporter:
  `ls dashboard/test-results/` — only failed (and video-recorded) tests
  create result dirs, and the previous run's dirs already have the
  answer. Don't pipe `npx playwright test --reporter=json | python3 -c
  "..."` to find failures — that re-runs the entire suite just to extract
  information already on disk. For error detail, read
  `test-results/<test-name>/error-context.md`.

## Tests + security: part of "done," not a follow-up

Two non-negotiable habits for every feature slice, however small, without
being asked:

**1. Tests accompany every change.**

Where tests go in this repo:

- `internal/<pkg>/*_test.go` — per-package unit tests AND package-level
  cross-component tests that stay within one domain (e.g.
  `internal/cluster/dispatch_artifact_resolve_test.go` uses JobStore +
  WorkflowStore + DispatchLoop + mock dispatcher, all inside `cluster`).
- `tests/integration/` — end-to-end tests that start the full HTTP API
  server in-process (pattern: `helion_run_test.go` / `workflow_test.go`).
  Use this tier when the slice spans the REST boundary; don't duplicate
  package-level tests here.
- `tests/integration/security/` — security-focused e2e tests (mTLS,
  revocation).
- `tests/bench/` — perf benchmarks.
- `tests/unit/` — currently empty; package-level tests belong next to the
  code, not here.

What to test per change: every new validator gets happy-path + rejection
cases; every new state transition gets a persistence + rollback test;
every new cross-component seam (dispatch ↔ stager, API ↔ cluster,
coordinator ↔ node) gets an in-package integration test, plus a
`tests/integration/<feature>_test.go` if it also crosses the HTTP
boundary; a regression found during implementation gets a *named*
invariant test that would fail again if the bug came back.

**Test-size budget: no big-file tests (MB is the ceiling, never GB).**
GitHub Actions runners have limited disk/memory/time — GB-sized tests are
flaky on CI and rot once skipped. Large-size properties (no-OOM
streaming, chunked hashing, bounded memory during download) are
*architectural* guarantees from the code shape (`io.Copy` +
`io.TeeReader` + `io.LimitedReader`), not something you need a multi-GB
payload to observe — prove them functionally with a right-sized payload
(tens of KB to a few MB) against an `io.Discard` destination. If a test
genuinely needs >10 MiB, justify it in the test comment and skip under
`-short` (`testing.Short()`).

**2. Security integration is part of "done."** This project has a
concrete security contract in `docs/security/` (`crypto.md`, `auth.md`,
`operator-auth.md`, `runtime.md`, `data-plane.md`): hybrid PQ key
exchange (ML-KEM-768 / X25519), ML-DSA-65 node certificates, JWT + rate
limits on the REST API, audit events on every security-relevant action.
For every new feature, actively answer these without being asked:

- **Wire-protocol changes?** Confirm the traffic rides the existing
  mTLS/PQ channel, or design new signing/HMAC if it doesn't.
- **New node-attested data?** Add a coordinator-side attestation gate
  like `attestOutputs` (scheme pin + shape + prefix/suffix match) — a
  compromised node must not be able to poison coordinator state with
  freely-chosen metadata.
- **New submit-time inputs?** Run them through the shared validators
  (`validateArtifactBindings`, `validateNodeSelector`,
  `isAllowedArtifactScheme`, ...) rather than writing parallel rules.
  Reject NUL/control bytes, cap lengths, pin schemes.
- **New cross-job or cross-tenant data flow?** Use `GetAndVerify` when a
  SHA is known, not plain `Get`.
- **New persisted fields?** Think about whether they're audited —
  SECURITY.md §6 lists the taxonomy.
- **New permissions?** Think RBAC (admin vs. submitter) — see
  `handleGetJob` for the existing per-job pattern.

**Priority note:** the *primary* threat is a compromised node/coordinator
running malicious jobs. Controls that block that (node-ID cross-check,
`attestOutputs` scheme+prefix match, input-URI scheme pin, submit
validators) are higher priority than defence-in-depth controls (TLS
warnings, store probes, `GetAndVerify` against bit-rot). Both matter;
tier the work accordingly when scoping a slice.

**3. A security/safety gap you notice — even one you didn't introduce and
even one matching pre-existing behavior — gets a `gh issue create`, not
just a code comment or a line in the session's summary.** "It matches
what Go already does" or "it's deliberate, per the route's own doc
comment" is not the same as "someone reviewed this and decided it's
acceptable" — the first is an observation, the second needs a record.
A 2026-07 session added an unauthenticated Prometheus scrape route
(`GET /metrics/prometheus`, #132) that intentionally skips auth to
mirror Go's `promHandler` branch, wrote a code comment explaining why,
and moved on — no issue, because the reasoning felt settled in the
moment. The user caught it afterward: unauthenticated access to cluster
metrics with no documented network mitigation is a standing gap whether
or not the code is "correct" relative to its Go counterpart, and it
needed to be discoverable by the next session, not buried in a commit's
doc comment. Filed as #147. Apply this to auth gaps, missing rate
limits, unvalidated inputs crossing a trust boundary, secrets logged or
returned where they shouldn't be, and any other item that would appear
in a security review if one were run — the wrap-up audit's "finding
needs a destination" rule covers these the same as capability gaps, but
call it out explicitly here since security findings are easy to
rationalize away as "matches existing behavior" instead of flagged.

## GPU tests

GitHub Actions free-tier runners have no GPU. A test whose pass/fail
depends on `nvidia-smi`, CUDA context creation, or real device compute
must be gated behind a build tag (`//go:build gpu`) and skipped when the
tag is absent — document the tag in the test file comment.

- **Unit-test the scheduling/policy layer without hardware.** GPU as a
  bin-packing resource dimension is testable with pure Go against a
  fabricated `Resources{GPUs: 2}` — prefer mocking `nvidia-smi` output or
  injecting label maps over hitting the device.
- **Integration tests that need a real GPU stay out of `tests/`.** Put
  them under an explicit manual-run harness (a `scripts/` script or a
  `make test-gpu` target) the developer opts into; document driver
  version / `NVIDIA_VISIBLE_DEVICES` prerequisites.
- **Keep developer-laptop GPU runs small** — one test at a time, seconds
  not minutes, smoke-level ("can we see a device, run `echo ok`, exit
  clean"). The point is catching plumbing bugs, not benchmarking CUDA.
- **Default the binary path on non-GPU hosts.** Node-agent label
  auto-detection (`gpu=<model>` when `nvidia-smi` succeeds) must be
  best-effort — failure to probe just means no label, not an error.

Example shape: `TestNodeRegistration_ReportsGPULabel` runs in CI with a
stubbed probe (pure Go); `TestNodeRegistration_RealNvidiaSmi_GPU` lives
behind `//go:build gpu` + a manual harness script; a scheduler test like
`TestResourcePolicy_GPUBinPacking` fabricates nodes/jobs in pure Go.

## Rust runtime parity

The repo ships two runtime backends: `internal/runtime/go_runtime.go`
(default subprocess executor) and `crates/helion-runtime/` (hardened executor with
cgroup v2 + seccomp-bpf), talking over a Unix socket via
`internal/runtime/rust_client.go` / `internal/runtime/ipc.go` /
`proto/runtime.proto`. A node picks one via `HELION_RUNTIME=go|rust`.

**Standing rule:** any change touching `runtime.RunRequest`, the IPC
encoding, or runtime-owned semantics (workdir, env, GPU allocation,
resource limits, cancellation, exit reasons) must explicitly answer one
of:

1. **Wired through to Rust** — extend `proto/runtime.proto`,
   `encodeRunRequest` in `ipc.go`, and `executor.rs`; add a mirroring
   `crates/helion-runtime/` test.
2. **Handled above the runtime** — implementation lives in
   nodeserver/stager/coordinator, and the runtime only sees pre-resolved
   values (e.g. artifact staging sets `HELION_INPUT_*` env before calling
   `rt.Run`, so Rust needs no changes).
3. **Deferred for Rust, documented loudly** — note the gap in the feature
   doc's "Rust runtime parity" subsection and add a follow-up entry to
   `docs/planned-features/deferred/README.md`. A node with
   `HELION_RUNTIME=rust` should fail the affected feature loudly (refuse
   the job, clear error) rather than silently degrading.

**Why this matters:** a Go-side change always builds and unit-tests
cleanly, because `RustClient.Run` accepts the new `RunRequest` field and
silently drops anything the IPC encoder doesn't know about — CI stays
green while the Rust deployment is broken underneath. This has bitten the
repo twice (`WorkingDir`, fixed after the fact in 506680d; `GPUs`,
Go-only and Rust deployments would silently lose CUDA isolation).
**`go test ./...` being green is not evidence of Rust parity** — the Rust
binary builds in a separate Cargo workspace the Go suite never executes;
real verification needs `make build-rust && HELION_RUNTIME=rust go test
-tags rust ./...`, or careful manual reading of
`crates/helion-runtime/src/executor.rs`. On a Windows dev machine this
can't be built/tested natively at all — see `helion-conventions`' note on
`crates/helion-runtime` needing Linux. Per-iteration, call out explicitly
when a Rust-side diff goes unverified rather than treating it as tested;
`make test-rust-docker` is the one local path that actually builds and
clippys `crates/helion-runtime` on Windows, but during the Rust rewrite
it's an end-of-rewrite gate, not a per-change one — see
`helion-conventions`' "What NOT to do" section for the fixed order
(all rust-rewrite issues merged to `oxidation` → `make test-rust-docker`
once → CI → `main`). Outside the rewrite (a one-off `crates/helion-runtime`
fix), the older framing still applies: run it once the change is
otherwise finished, as the final local gate before pushing, same role
`make test-race`/`test-e2e` play for their respective gaps.

Practical workflow per slice: when extending `RunRequest`, immediately
check `internal/runtime/ipc.go:encodeRunRequest` — if the new field isn't
encoded there, it doesn't reach Rust. Grep `proto/runtime.proto` for the
concept; if absent, decide between extending the proto+Rust executor or
doing the work above the runtime. If deferred, the nodeserver should
fail-closed when dispatching the affected job to a Rust-runtime node.

## Don't pipe `cargo build`/`test`/`clippy` through `tail` in the background

Running `cargo <cmd> ... 2>&1 | tail -N` via the Bash tool's
`run_in_background` reports the *pipeline's* exit code in the completion
notification — which is `tail`'s exit code, not cargo's. A 2026-07
session ran `cargo test -p helion-api ... | tail -80` this way and the
notification said "completed (exit code 0)" while the actual run had
failed to even build (an unrelated pre-existing `openssl-sys` link
error via `webauthn-rs` — see `helion-docker`'s gotchas.md). The 0 was
`tail`'s, not cargo's. Caught only by reading the output file directly
and grepping for `error:`/`test result:` rather than trusting the
notification summary — do that every time, not just when something
feels off. `scripts/rust-docker-check.sh` already avoids this trap for
its own invocations (captures `BUILD_EXIT=`/`CLIPPY_EXIT=`/`TEST_EXIT=`
explicitly), but a plain ad hoc `cargo ... | tail` command doesn't get
that protection for free.

## Rust build-artifact hygiene

`cargo build`/`test`/`clippy` write to `target/debug/` and never clean up
after themselves — `incremental/` and `deps/` grow without bound across
issues/crates and are pure rebuild cache, not anything that needs to
survive between sessions. A 2026-06 session found `target/` at 44GB
(`deps/` 29GB + `incremental/` 15GB) from routine per-issue rust-rewrite
testing, never cleaned — none of it was ever committed (`.git` stayed
~27MB throughout), so it's a local-disk problem, not a git-history one.

Run `cargo clean` at the end of every rust-rewrite issue's session (after
the final `cargo clippy -D warnings && cargo test` pass, before merging),
not just when disk pressure is already noticeable — the cost is a slower
next build, which is cheap next to tens of GB of stale incremental
artifacts.

Same problem hits `dashboard/.angular/cache/` (gitignored, Angular CLI's
incremental build cache) from routine `ng test`/`ng lint`/`ng serve`
runs — the same 2026-06 session found it at 19GB, bigger than the Rust
`target/` had been. Run `npx ng cache clean` (from `dashboard/`)
periodically, e.g. at the end of a session that touched the dashboard,
same reasoning as `cargo clean` above.

Docker accumulates the same way, but its hygiene routine (what's safe to
prune vs. what's a stray from another project on the same machine, and
which named volumes/images are meant to persist across sessions) now
lives in `helion-docker`'s "Docker hygiene" section — check there at the
end of any session that ran `docker build`/`docker compose build`/
`make test-rust-docker`/`rust-docker-check.sh`, don't restate it here.

## Maintaining this skill

If a verification step here turns out wrong, stale, or missing something
you had to discover the hard way, update this file directly — that's the
point of it existing. Surface the gap in the session's wrap-up too (see
`wrap-up`), don't just silently edit.
