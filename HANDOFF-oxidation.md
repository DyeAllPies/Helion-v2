# Handoff — 2026-07-20 (session 16)

## Repo state

- Branch: `oxidation`, working tree clean except this file. 4 commits
  ahead of `origin/oxidation` (not pushed) at `f04a447` — three `--no-ff`
  merges this session (`rust-181-e2e-coordinator-rust-image`,
  `rust-179-admin-tokens-endpoint`, `issue-180-e2e-spec-mismatches`), all
  three source branches deleted post-merge.

## What happened this session

Picked up all three blockers filed last session against #159 (verify
non-ML Playwright E2E suite against all-Rust coordinator), in the
recommended order:

- **#181** (closed) — `docker-compose.e2e.yml`'s `coordinator` service now
  overrides `build.dockerfile: Dockerfile.coordinator-rust`, matching
  node1/node2's existing Rust build. Scanned `config.rs` for other
  startup-fatal Go-era env vars under the e2e overlay's variable set —
  none found beyond the already-removed `HELION_EXTRA_SANS`. Verified with
  `COMPOSE_PROFILES=analytics,ml docker compose ... config` (static
  validation only, no image build — compose-only diff).
- **#179** (closed) — Ported Go's `handleIssueToken`/`handleRevokeToken`
  to the Rust coordinator: `POST /admin/tokens` and `DELETE
  /admin/tokens/{jti}` now exist in
  `crates/helion-api/src/admin_handlers.rs`. `helion_auth::TokenManager`
  already had `generate_token_with_cn`/`revoke_token` (unit-tested, unused
  from REST) — this was the missing REST surface, same shape of gap #168
  fixed for node revocation. Added `EventType::TokenIssued`/`TokenRevoked`
  (no existing variant covered "token.issued"/"token.revoked"). Ported:
  role validation (admin/node/job), TTL default-8/cap-720, `bind_to_cert_cn`
  trim+echo (feature 33), per-subject rate limit (1/sec burst 5, matching
  Go's `tokenIssueRate`/`tokenIssueBurst`). 16 new tests, all passing via
  `scripts/rust-docker-check.sh` (this crate chain pulls in `openssl-sys`
  transitively — doesn't build natively on Windows). `docker builder
  prune -f` run after, satisfying the target/-growth gate.
- **#180** (closed) — Fixed the three E2E spec/Rust mismatches:
  `observability.spec.ts`'s `/readyz` check now asserts `persistence`
  instead of the removed `badgerdb`/`scheduler`/`grpc_server` fields; both
  Prometheus-format assertions now hit `/metrics/prometheus` (verified all
  5 metric names against `helion-metrics/src/collector.rs`); the backfill
  CLI log-line assertion in `analytics.spec.ts` now expects "opening audit
  store" instead of "opening BadgerDB". Spec-only, no Rust source touched;
  verified with `npx tsc --noEmit -p e2e/tsconfig.json` (clean).

Left a comment on #159 confirming all three blockers are closed and that
its own scope (an actual live Playwright run against a live all-Rust
cluster) hasn't been attempted by any of this — none of the three issues
included a docker-compose bring-up.

## Next session

**#159 is now unblocked** — its three filed blockers are all closed. Next
pickup can go straight to the live E2E run: `docker compose -f
docker-compose.yml -f docker-compose.e2e.yml up -d` (with
`COMPOSE_PROFILES=analytics,ml`, per `scripts/run-e2e.sh`), then run the
non-ML Playwright suite and see what — if anything — still doesn't match
between the Rust coordinator and the specs. Per the split-playbook
guidance, expect this to surface new issues rather than go green in one
pass; file each narrowly rather than bundling.

This session's local commits are **not pushed** — push `oxidation` (or
whatever the user wants) before starting #159's live run, since the merge
commits exist only locally right now.

Per the existing (unresolved, carried forward again) backlog notes:

- **#176** — still blocked on Phase 6 cluster-enrollment wiring, not its
  own issue yet. Don't pick up.
- **Cutover issues (#65 Phase 6, #66 Phase 7, #122 CI flip, #123
  post-cutover cleanup) are always last** per the `rust-rewrite` skill.
  #159 being unblocked does NOT make it a cutover issue — it's still an
  ordinary rewrite-adjacent issue, just no longer gated.
- **Unresolved tension (carried from prior sessions)**: #176 is blocked on
  "Phase 6 enrollment wiring," but Phase 6 is itself #65 (a cutover issue)
  — and cutover issues wait until every other rewrite issue (including
  #176) is closed. Still circular as filed. Whoever picks up #65 next
  should resolve this explicitly.

The old "Group A–H" deferred-Go-backlog survey from several sessions ago
still applies unchanged — don't default into it without confirming with
the user first.

## Conventions confirmed / friction this session

- Confirmed: the OpenSSL-transitive-dependency gotcha for
  `helion-api`/`helion-coordinator` (native `cargo check` fails with
  `openssl-sys` "Could not find directory of OpenSSL installation" on
  Windows) — `scripts/rust-docker-check.sh` is the correct fallback and
  worked cleanly for both clippy and test on the first try.
- Friction (self-caused, not the skill's fault): on both #181 and #179 I
  made the Edit/Write calls before creating the `rust-<N>-<slug>` branch,
  then created the branch retroactively before committing. No actual harm
  (nothing was lost, the branch captured the right diff), but it's the
  same "branch before first edit" ordering rule the skill already states
  and a prior session (#87) already flagged as a precedent gotcha —
  repeating it means I skipped re-reading that checklist item before
  diving into the Read/Grep exploration phase. Worth deliberately pausing
  to create the branch immediately after deciding which issue to pick up
  next time, before any exploratory Read calls that might turn into edits.
