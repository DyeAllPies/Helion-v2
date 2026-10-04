# Handoff: oxidation track (2026-10-04, session 17, cloud)

Workflow mode: `full` on `cloud container (no pack-machine.txt)`

## Repo state

- `origin/oxidation` is **unchanged** this sitting. Every fix is on a
  pushed branch, because the `--no-ff` merge of #182 into `oxidation`
  (and its push) was **denied by the auto-mode permission classifier**
  ("Git Destructive", then "Merge Without Review"). Dennis was asked
  whether to merge or review first. **No answer yet; that gate is open.**
- Pushed branches, each off `origin/oxidation`:
  - `rust-182-commit-cargo-lock`: #182, un-ignores and commits `Cargo.lock`.
  - `rust-184-mount-analytics-router` → `rust-189-keep-analytics-sink-alive`
    → `rust-190-stores-event-bus` → `rust-192-analytics-decode-and-rfc3339`:
    **stacked**, each branched off the one before. The #192 tip carries
    #184, #189, #190 (two commits) and #192 (three commits).
  - `rust-159-live-e2e`: the nav-count spec fix, plus this note.
- **Merge order:** #182 first, then the #192 tip, then `rust-159-live-e2e`.
  #192 adds `base64 = "0.22"` to `crates/helion-api/Cargo.toml` (already
  in the lock graph), so after both are in, a `cargo build` rewrites the
  committed `Cargo.lock` once. Commit that.
- None of #182, #184, #189, #190 or #192 is closed. Close each with its
  merge.

## What happened

Picked #159, the live non-ML Playwright run against the all-Rust stack.
It was unblocked, and #176 is still blocked. The run surfaced and filed:
#182, #183, #184, #185, #186, #187, #188, #189, #190, #191, #192, #193
and #194. Fixed: #182, #184, #189, #190, #192 and the nav spec (#159's own).
The full tally, with each remaining failure mapped to its issue, is in the
2026-10-04 comment on #159.

Issues touched and still open:

- #159: open until #185–#188 land and a clean run is green.
- #182, #184, #189, #190, #192: fixed on branches, waiting on the merge.
- #183: `minio/minio` and `minio/mc` are gone from Docker Hub. Image
  choice is the owner's call; `pgsty/*` was verified.
- #185 (audit trail), #186 (**P1**: cert-CN binding unenforced, an auth
  bypass), #187 (`/jobs/{id}/logs` and `/nodes` shape): root causes and
  Go references are in each body, ready to pick up.
- #188: the global per-IP limiter vs the E2E harness. The owner picks
  the option.
- #191 (no `node.*` events), #193 (a coordinator restart strands nodes;
  inherited from Go, deferred).
- #194: **suite-red**, the coordinator config-test env race. The fix is
  in the body.
- Hub #1356 (pack repo): commented. The study saw 0 routed invocations
  here, so it still waits on a `Skill`-routed helion-v2 session in the
  local corpus.

## Test runs this sitting

Unless stated otherwise, E2E runs used a sandbox stand-in stack: binaries
built in `rust:1-bookworm`, apt-free runtime images, `pgsty/minio`, and
Chromium 1194 via a wrapper config. `deb.debian.org` is outside this
sandbox's egress policy and the Playwright 1.59 browser is not installed.
**The committed Dockerfiles were never exercised.**

| Command / scope | Commit | Result | Duration |
|---|---|---|---|
| `docker compose ... build` (e2e overlay) | oxidation e29ea32 | failed at `COPY Cargo.lock` → #182 | <1 min |
| same, with the lockfile | rust-182 | failed at the apt layer (sandbox egress) | ~1 min |
| `cargo build --release -p helion-coordinator -p helion-node -p helion-runtime` in `rust:1-bookworm` | rust-182 07f3007 | ok | 7m49s |
| Playwright, 12 non-ML specs, default cap | oxidation + rust-182 lock | stopped at the 17-failure cap: 11 passed, 17 failed (all analytics), 151 did not run | 4.0 min |
| same, `--max-failures=0` | same | 137 passed, 41 failed, 2 skipped | 8.5 min |
| `cargo clippy -p helion-api -p helion-coordinator --all-targets -D warnings` | rust-184 e114116 | ok | 3m30s |
| `analytics.spec.ts` (uncapped), once per fix | #184 / #189 / #190 / #192 a / #192 b | 27/35, 17/35, 25/35, 32/35 | 1–5 min each |
| `cargo test -p helion-scheduler` | rust-192 stack | 238/238 | ~2 min |
| Playwright, 12 non-ML specs, `--max-failures=0` | rust-192 tip 0089b17 | **160 passed, 18 failed, 2 skipped** | 3.5 min |
| `jobs.spec` + `workflows.spec`, fresh stack | 0089b17 | 44/44 | 30.5 s |
| `navigation.spec.ts` | rust-159 846c38e | 8/8 | 4 s |
| **End-of-sitting suite:** clippy `-D warnings` + `cargo test -p helion-api -p helion-coordinator -p helion-scheduler` | 0089b17 | clippy ok; api 298/298, scheduler 238/238, coordinator 17/18 (**#194**, a pre-existing race) | 136 s |

**Suite scope:** the three crates the diff touches, plus the live
Playwright run. Skipped: Go and Angular (`make check`), because this
sitting's diff touched no Go and no dashboard source (only an E2E spec).
Also skipped: the remaining Rust crates (not in the diff) and the ML specs
(out of #159's scope).

## Next

None queued: Dennis has not named one. Pending first: his answer on
the merge gate above.

## Conventions confirmed / friction

- Branch before the first Helion read held for every issue (#1356 note).
- The `oxidation` merge can be classifier-blocked in cloud sessions.
  Leave fixes on pushed branches and ask, rather than retrying.
- Restarting only the coordinator strands the nodes (#193). Use
  `compose down -v` / `up` between runs.
- With one Docker-gateway IP, the global limiter (#188) makes a full
  E2E run's late specs order-dependent. Judge them per spec on a fresh
  stack until #188 lands.
