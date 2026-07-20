# Handoff — 2026-07-20 (session 4)

## Repo state

- Branch: `oxidation`, **3 commits ahead of `origin/oxidation`** (not yet
  pushed this session — confirm with the user before pushing, per this
  repo's git-safety defaults). Working tree clean. Three scratch branches
  (`rust-168-revoke-node-route`, `rust-169-workflow-param-substitution`,
  `rust-170-workflow-dry-run`) were each merged `--no-ff` and deleted.
- Verified in Docker this session (`scripts/rust-docker-check.sh`, cached
  named volumes): `helion-api`/`helion-coordinator`/`helion-scheduler`
  build clean, `clippy -D warnings` clean, tests green for every touched
  crate (helion-api 264, helion-coordinator 16, helion-scheduler 238 — 0
  failed anywhere). `docker builder prune -f` run after each issue's
  check, per this repo's target-growth gate.

## What happened this session

Picked up the prior session's own wrap-up-audit findings: **#168, #169,
#170**, in that order (per the prior handoff's recommendation — #168 was
the only P2 and the one with real security-surface weight).

**#168** — ported Go's admin `POST /admin/nodes/{id}/revoke`
(`handlers_admin.go::handleRevokeNode`) as a new `admin_handlers.rs`,
admin-gated the same way `job_handlers::reveal_secret` is. Calls both
`NodeRegistry::revoke_node` and `CoordinatorServer::cancel_stream` (#135) —
the latter via a new cloneable `CoordinatorServer::stream_registry()`
handle, since the gRPC server owns the only `CoordinatorServer` value and
moves it into `tonic`'s service wrapper before the REST router is built,
so the REST route can never hold `&CoordinatorServer` directly.

**#169** — wired `workflow_params::substitute_params*` into
`WorkflowStore::start`. Turned out bigger than the issue title suggested:
`start` wasn't just missing the substitution pass, it was discarding each
`WorkflowJob`'s own `JobSpec` template entirely (only `workflow_id` was
ever stamped onto the materialized job's spec) — so `command`/`args`/`env`
never reached the real dispatched job at all, substitution aside. Added
`materialize_job_spec`, which copies the template and substitutes
`Workflow::params` into `command`/`args`/`env` only, then stamps
`workflow_id`.

**#170** — ported `?dry_run=` to `POST /workflows`, mirroring
`handleSubmitWorkflow`'s dry-run branch (every validator + DAG check
fires, `submit`/`start` are skipped, no ID reservation so a repeat ID is
allowed). Added `Workflow::validate_dag` (public wrapper around the
crate-private `dag_jobs()`/`helion_dag::validate_dag()` pair
`WorkflowStore::submit` already used) since the dry-run path lives in
`helion-api` and can't call `submit()` itself. `job_handlers::{SubmitQuery,
parse_dry_run}` made `pub(crate)` and shared with `workflow_handlers`
rather than duplicated.

## Issue filed this session (wrap-up audit catch)

- **#171** (P3) — Go's `recordSubmission` (feature 28, publishes a
  `submission.recorded` analytics event from every job/workflow submit
  path, dry-run included) has no Rust port anywhere in `helion-api`.
  Discovered while closing #170: the Go dry-run branch calls
  `recordSubmission` right where the Rust port's dry-run branch ends, with
  nothing to call. Not scoped into #170 itself since it's a pre-existing
  gap on every submit path (real and dry-run, jobs and workflows), not
  something #170 introduced.

## Suggested next group

Nothing named by the user this session — **none queued**. Still open and
worth knowing about, unchanged from the prior handoff: **#171** (this
session's own filing, P3), **#114** (P3, deferred — live-Postgres parity
pass on `pg_sink.rs`, no session has had a local DB yet), **#122** (CI flip
to Rust-only — deliberately still blocked per #65's original gate
sequencing; check that issue before assuming it's unblocked).

## Conventions confirmed / friction this session

- **`cargo fmt -p <crate>` run on a crate that predates this repo's
  current rustfmt defaults reformats the entire file, not just touched
  lines** — hit this on `helion-api`/`helion-coordinator`/`helion-scheduler`,
  which have no `rustfmt.toml` and were apparently never rustfmt-clean to
  begin with (`rustfmt --check` on files this session didn't touch still
  shows diffs). A scoped `cargo fmt -p` run turned ~4 lines of real edits
  into a ~40-file, ~1500-line diff. Recovered by `git checkout --` on every
  unintended file and hand-applying just the real edits — but the bulk
  `git checkout --` itself needed the user's explicit sign-off (the
  permission classifier blocks bulk discards, correctly). **Do not run
  `cargo fmt` scoped to a crate/workspace on this repo — check syntax with
  `rustfmt --check <specific files just edited>` instead, and don't act on
  or fix pre-existing diffs in files you didn't touch.**
- `scripts/rust-docker-check.sh <cargo-subcommand> -p <crate> [-p
  <crate>...]` continues to work exactly as documented for per-issue
  clippy/test checks; `docker builder prune -f` after each issue keeps the
  target-growth gate satisfied without touching `cargo clean` (which fails
  against the Docker-managed named volume, per this repo's own gotchas
  register).
