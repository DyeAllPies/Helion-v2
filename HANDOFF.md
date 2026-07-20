# Handoff — 2026-07-20 (session 6)

## Repo state

- Branch: `oxidation`, pushed to `origin/oxidation`, working tree clean.
  No merges/pushes this session — the pick (#114) closed without needing
  any `helion-analytics` source change.

## What happened this session

Picked up **#114** (P3, deferred — live-Postgres parity pass on
`crates/helion-analytics/src/pg_sink.rs` against Go's
`internal/analytics/{sink.go,sink_unified.go}`), per the prior handoff's
correction that it's not environmentally blocked.

Brought up the already-defined `analytics-db` compose service
(`docker compose --profile analytics up -d analytics-db`), applied
`crates/helion-analytics/migrations/*.up.sql` directly via `psql`
(confirmed byte-identical to `internal/analytics/migrations/*.up.sql`),
then ran the **same fixture batch through both sides against the same
live database**: a throwaway `cmd/paritycheck/main.go` driving the real
Go `Sink`/`bus.Publish` path (confirmed `internal/analytics/` on
`oxidation` is byte-identical to the frozen `v2` baseline via
`git diff v2 HEAD`, so this exercised the actual frozen reference, not a
snapshot), and a throwaway `crates/helion-analytics/examples/parity_dump.rs`
calling `PgSink::flush_batch` directly. Both programs were deleted after
the run — verification-only, never committed.

Every table dump (`workflow_outcomes`, `auth_events`,
`submission_history`, `registry_mutations`, `job_log_entries`) matched
exactly across all fixtures, specifically covering the issue's called-out
risk areas: `nilIfEmpty`/`nullIfZero` NULL transcription (including the
one-off case where Go's `submission_history.actor` column is deliberately
*not* `nilIfEmpty`-wrapped, unlike every other PII column — the Rust port
matches that), the `started_at` RFC3339-nanosecond parse path (both sides
truncate identically to Postgres's microsecond precision), and the
`remote_ip::inet` cast (valid/malformed/empty all degrade identically).
Also covered #133's added scope note: `LogConfirmer::confirm_log_batch`
vs Go's `ConfirmLogBatch` (the `UNNEST`/`JOIN` query) matched on a
present, an absent-seq, and an absent-job_id candidate.

No mismatches found. Closed #114 with the full method + results recorded
in the close comment (see issue for detail) — no `helion-analytics` code
changes were needed.

## Suggested next group

**The `rust-rewrite`-labelled backlog is exhausted for now.** Full list as
of this handoff: #65, #66, #122, #123, #159, #162.

- #65/#66/#122/#123 are cutover/docs-refresh issues — always sort last,
  per the `rust-rewrite` skill.
- **#159** needs a full-stack `docker-compose.e2e.yml` bring-up; its own
  body says pick it up only after every other fixable rust-rewrite issue
  is closed. With #114 now closed, #159 is the only non-cutover item
  left, but **the user explicitly confirmed this session that #159 is
  for later only, per its own comments** — do not pick it up next.
- #162 (P3 — multi-coordinator mTLS identity) stays open but its own body
  says "not an immediate need" — informational, not an active pick either.

So there is no actionable `rust-rewrite` pick right now. Per the user's
explicit ask this session ("pick a next group of issues... something must
be groupable" out of the 36 open issues), the next group comes from the
general deferred backlog instead:

**Next group: #29 → #42 → #43 (federated analytics across clusters).**
This is a 3-part design breakdown (#29 is the parent/tracking issue,
#41/#42/#43 are its parts) that chains cleanly:
- **#41** (federation read endpoint per coordinator) is **already closed**
  — the dependency #42 lists is satisfied.
- **#42** (aggregator service — enroll coordinators, concurrent fan-out
  query + merge, backend-only, no dashboard UI) is next: unblocked, scoped,
  no known blockers.
- **#43** (dashboard cluster-scoped filters) depends on #42 and finishes
  the chain — Angular Analytics-tab cluster toggle, wiring the existing
  charts to the aggregator when filters are active.
- **#29** itself is the parent tracking issue; likely closes once #42/#43
  both land (confirm against its own body when picked up — not verified
  this session beyond checking the dependency chain).

This group was chosen because it's the only fully-dependency-unblocked
multi-issue chain visible in the open backlog (checked #41's state
directly rather than assuming from the parent issue's text) and sits
thematically closest to the analytics parity work just finished. It has
**not** been scoped or started this session.

**User instruction, this session: all fixes for #29/#42/#43 (and any
other picked-up work) are to be implemented onto `oxidation` only — not
`dev`.** This resolves the open question from the previous revision of
this handoff (the issues predate the rewrite and don't say which side to
build on). Do not port to or touch `dev`/`internal/...` (Go) for this
group; build `#42`'s aggregator service and `#43`'s dashboard filters as
new Rust/Angular work on `oxidation`, following the same rewrite
conventions (`rust-rewrite` skill) used for #114 and prior sessions.

No issue was explicitly named by the user for the next session beyond
this — the above is this session's read of the backlog, not a promise of
scope once picked up.

## Conventions confirmed / friction this session

- No friction to report — the parity-check method (dual live execution
  against the same Postgres instance, fixtures targeting the issue's own
  named risk columns) matched the issue's own scope description exactly,
  and no code changes were needed as a result.
- Confirmed again: `internal/analytics/` on `oxidation` is still
  byte-identical to the frozen `v2` tag (`git diff v2 HEAD --
  internal/analytics/` is empty) — safe to build/run directly from the
  working tree as the Go reference oracle rather than extracting a `v2`
  snapshot, as long as that diff is re-checked each time (a future session
  touching Go anywhere should not assume this stays true forever).
- GitHub Projects is deprecated for this repo as of 2026-07-20 per the
  wrap-up skill's local overlay — issue filing is `gh issue create` +
  labels only, no `gh project item-add`. Not exercised this session (no
  issues filed), but worth the next session's awareness.
