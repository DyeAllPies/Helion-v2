---
name: ship-dev
description: Graduate the Helion v2 dev integration branch to main — local pre-flight (including Docker E2E), a dev→main PR to get a CI signal without moving main, fix-forward on red, then the final authorized merge/push and cleanup. Use when asked to "ship dev", "merge dev into main", "graduate dev", or when finishing the merge-tracking issue opened by resolve-issue. For the Rust rewrite's own integration branch, use `ship-oxidation` instead.
---

# Ship dev → main

`dev` is the durable integration branch that accumulates resolved-but-unmerged
**Go** issue branches (see `resolve-issue`). Since the Rust rewrite started,
the Rust-rewrite track has its own dedicated integration branch,
`oxidation` (see `helion-rust-rewrite` and `ship-oxidation`) — `dev` stays
scoped to incidental Go-only fixes that need to land before the rewrite
finishes, so the two tracks don't collide on one branch. Eventually `dev`
gets absorbed once `oxidation` replaces `main`. This skill covers turning
a green `dev` into a green `main` — the phase neither `resolve-issue` nor
`helion-conventions` owns end-to-end.

**Read `helion-conventions` first** for why CI/Docker runs are deliberately
deferred until this point.

## Why this needs its own procedure

`.github/workflows/ci.yml` only triggers on `push: branches: ["main"]` and
`pull_request: branches: ["main"]`. Two consequences:

- **Pushing `dev` never runs CI.** A tracking issue that says "run CI on dev"
  is unactionable as written — there's nothing to run it on `dev` itself.
- **A direct push to `main` both runs CI and ships in the same irreversible
  step.** That's why it's gated behind explicit user authorization every
  time, not a one-time approval — treat it as final, never push to `main`
  without asking, even if you did it earlier in the same session.

The way to get a CI signal *before* that irreversible step is a **pull
request from `dev` into `main`**: the `pull_request` trigger runs the full
suite against the merge result without moving `main`. Always go through a
PR here, not a direct push — it turns "push and hope" into "see results,
then push."

## Before starting: find existing state, don't duplicate it

- `git branch -a` / `git fetch && git branch -r` — check whether `dev`
  already exists and how far it's diverged from `main` (`git log
  main..dev --oneline`). Reuse it; don't create a second integration branch.
- `gh issue list --search "merge dev into main" --state open` — check for an
  existing tracking issue (e.g. the one `resolve-issue` opens when it
  notices unmerged closed-issue branches) before opening a new one. Update
  the existing one rather than forking the tracking.

## Local pre-flight — catch errors before spending CI minutes

Docker-based E2E testing is a deliberate extra layer *before* CI, not a
replacement for it: it's slower than unit tests but far faster than a
round-trip through GitHub Actions, so run it locally first and only push
once it's green.

1. Diff `dev` against `main` (`git diff main...dev --stat`) to see what
   actually changed.
2. If nothing under `docker-compose*`, `Dockerfile*`, `.github/workflows/`,
   `scripts/run-e2e.sh`, or other cluster-startup paths changed: `make
   check` is sufficient (Go lint/test/race/coverage, Angular lint/test/
   coverage, repo hygiene). No Docker needed.
3. If infra-sensitive paths changed (or you're not sure): `make check-full`
   — this adds the Playwright E2E suite, which spins up the cluster via
   Docker Compose locally. This is the same suite CI runs, just faster to
   iterate on and free of Actions minutes.
   - If you're validating one specific new/changed E2E spec, run it alone
     first (`./scripts/run-e2e.sh <spec>` or equivalent narrowed invocation)
     before the full E2E suite — isolates failures faster than wading
     through a full Playwright run.
   - On E2E failure, check `test-results/` directly for the failing spec's
     trace/output rather than parsing the JSON reporter — faster to read.
4. Do NOT run `go test -race ./...` directly on Windows (hangs) — use `make
   test-race` or per-package runs, same as any other local testing.
5. Fix anything red locally before moving on. Don't open the PR to use CI as
   your test runner.

## Open the PR — this is the real CI gate

1. `gh pr create --base main --head dev --title "..." --body "..."` —
   reference the tracking issue and the original issue numbers it bundles.
2. Wait for the `pull_request` CI run (`gh pr checks` to poll). This runs
   the same Go/Rust/Angular/E2E matrix as a push to `main` would, without
   touching `main`.
3. **On red:** fix forward on `dev` (new commits, or amend if nothing else
   depends on the bad commit yet), push `dev` again, let the PR re-run. Do
   not force-push over commits that came from already-closed issue
   branches unless you understand why — those are the historical record of
   what `resolve-issue` closed out.
4. **On green:** this is the point to ask the user for final authorization
   to merge/push to `main` — do not merge automatically just because CI
   passed. State clearly that this step is the irreversible one.

## Merging

- This repo's `main` history is linear (no merge-commit bubbles from past
  integrations) — prefer squash-merge or fast-forward for the PR rather
  than a merge commit, to match.
- After the merge lands on `main`:
  - Close the "merge dev into main" tracking issue, referencing the merge
    commit/PR.
  - Delete the now-redundant `issue-N-*` branches (local and remote) that
    fed `dev` — they're fully captured in `main` now and left dangling
    otherwise.
  - Decide whether to delete `dev` or reset it to the new `main` for the
    next batch; don't leave it pointing at an already-merged, stale tip.
- **Then run `wrap-up`** — raise anything that didn't match this skill's
  steps (CI gate surprises, permission denials on the final merge/push,
  stale Makefile targets) before reporting the graduation done.

## Maintaining this skill

If the CI workflow triggers, the Makefile's check targets, or the
merge-style convention change, update this file — it's derived from
`.github/workflows/ci.yml` and `Makefile` as they exist today, and will
silently rot if those move without this following.
