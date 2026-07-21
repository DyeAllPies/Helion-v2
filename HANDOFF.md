# Handoff — 2026-07-20 (session 13)

## Repo state

- Branch: `oxidation`, working tree clean, pushed to `origin/oxidation`
  at `1a3d604` — local and remote match. Merged `--no-ff` this session:
  `rust-177-federated-dashboard-wiring` (branch deleted post-merge).

## What happened this session

Picked up the prior handoff's explicit next step: **#177** — wired
`analytics-dashboard.component.ts` to #173's five new
`GET /api/analytics/federation/{throughput,queue-wait,node-reliability,
retry-effectiveness,workflow-outcomes}` endpoints, mirroring #43's
existing `federation-aggregate`/cluster-toggle mechanism
(`startFederationPolling` now fires all six requests per poll tick).
Throughput/queue-wait/retry-effectiveness/workflow-outcomes are fully
re-aggregated server-side across every enrolled cluster (merge
functions sum/weight-average — no per-row cluster tag), so those four
panels render unconditionally once data arrives, same as their
single-cluster counterparts. node-reliability is the one endpoint that
tags each row with its source cluster
(`ClusterTaggedNodeReliabilityRow`), so it's the only new panel the
cluster-toggle filters client-side (`filteredFederatedNodeRows`, same
shape as the existing federated submission-history table). Extracted a
shared `currentRange()` helper (`from`/`to`/`bucket`) out of `reload()`
so both the regular poll and the federation poll stay on the same
window. Added 3 new spec cases. Frontend-only change (TypeScript/
Angular), no Rust/Docker gate applies. Merged `6506d4f` → `oxidation`
at `1a3d604`.

**Filed #178** (this session's own wrap-up audit, not user-prompted):
while implementing #177's federated throughput/retry panels (which
reuse the existing single-cluster row types), found that
`crates/helion-api/src/analytics_handlers.rs`'s `ThroughputRow`/
`RetryEffectivenessRow` structs serialize their status field as
`final_status` (no `#[serde(rename)]`), but
`dashboard/src/app/shared/models/index.ts`'s `AnalyticsThroughputRow`/
`AnalyticsRetryRow` and the component both read `r.status` — always
`undefined` on the wire, so the throughput chart's Completed/Failed
lines and the retry-effectiveness card status styling have silently
rendered as flat zero / no color since whichever session first ported
these two panels from Go. Pre-existing, not introduced by #177 (#177's
federated versions of these two panels inherited the same bug by
construction). Real, unblocked bug fix — good next pickup.

## Next session

**No issue explicitly named by the user this session — do not assume
#178 or anything else without confirming first.** For reference, the
current open `rust-rewrite` backlog (`gh issue list --state open
--label rust-rewrite`):

- **#178** (new, this session) — `status`/`final_status` field mismatch
  bug, real and unblocked, described above.
- **#176** — still blocked on Phase 6 cluster-enrollment wiring (not
  filed/scheduled as its own issue yet). Don't pick up.
- **Cutover issues (#65 Phase 6, #66 Phase 7, #122 CI flip, #123
  post-cutover cleanup, #159 blocking #122) are always last** per the
  `rust-rewrite` skill — don't start any of them until every other open
  rewrite issue is closed (currently #176, #178 remain).
- **Unresolved tension from two sessions ago, still not resolved**:
  #176 is blocked on "Phase 6 enrollment wiring," but Phase 6 is itself
  #65 (a cutover issue) — and the skill says cutover issues wait until
  every other rewrite issue (including #176) is closed. That's circular
  as currently filed. Whoever picks up #65 next should resolve this
  explicitly rather than let the ordering rule and #176's scope keep
  quietly contradicting each other.

The old "Group A–H" deferred-Go-backlog survey from several sessions
ago still applies unchanged (see prior handoffs' reasoning if picking
that up is considered instead) — don't default into it without
confirming with the user first.

## Conventions confirmed / friction this session

- **Branch created after two Edit calls, not before**, violating the
  `rust-rewrite` skill's "create the branch before the first Edit/Write
  call" step — caught and corrected mid-session (created the branch
  before any further edits; the two pre-branch edits were harmless
  since nothing had been committed yet, but this could have caused a
  headache on `oxidation` directly). Re-confirm the branch exists
  *before* the first `Edit`/`Write` tool call next time, not after
  starting to read/understand the diff shape.
- **A pre-existing bug (#178) surfaced mid-implementation and almost
  went unfiled** as "out of scope, not my bug" — caught only by running
  this session's own wrap-up audit (shipping addendum item 10:
  "listed a gap without a tracking issue"). Reinforces: a capability/
  correctness gap noticed while implementing something else still needs
  its own issue, even when fixing it isn't in scope for the current one.
