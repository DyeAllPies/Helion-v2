---
name: helion-conventions
description: Repo-wide conventions for Helion v2 (Go coordinator/agent + Angular dashboard) — code structure, commit/branch hygiene, and when NOT to run CI/Docker/full test suites. Use for any code change in this repo, not just issue resolution (bug fixes, refactors, ad-hoc features).
---

# Helion v2 repo conventions

Helion v2 is a Go-based distributed job scheduler with an Angular dashboard.
This skill captures conventions that apply to *any* work in this repo, not
just GitHub-issue resolution (see the `resolve-issue` skill for that
workflow specifically). For what to run before pushing, E2E/GPU/Rust-runtime
test boundaries, and the tests+security checklist, see `testing-conventions`
— read both together for any code change.

## Code structure

- This repo favors small, well-documented packages under `internal/`, each
  with a `Store` interface, an in-memory `MemStore` for tests, and a
  `BadgerStore` for production. `internal/groups` is the reference pattern:
  `groups.go` for the interface/validation, `memstore.go`, `badger.go`.
- HTTP handlers live in `internal/api/handlers_<feature>.go` and are wired
  into `internal/api/server.go` via a `Set<Feature>Store` method that both
  stores the dependency and registers routes.
- Coordinator wiring (constructing stores, calling `Set...`) happens in
  `cmd/helion-coordinator/main.go`.
- Match existing conventions: structured `slog` logging, `context.Context`
  first param, typed sentinel errors (`errors.New("pkg: ...")`) checked with
  `errors.Is`, audit events for admin-surface mutations (see
  `internal/audit/logger.go` for the event-name registry), and doc comments
  that explain *why*, not just what.
- Don't use `step_N`, `phaseN`, `phase-4`, `step3`, or other doc-relative
  labels as identifiers — for filenames, test names, symbol names, or
  inline comments. The codebase has many feature-spec/audit documents with
  overlapping step numbers across different docs/branches, so a name like
  `handlers_jobs_step3_test.go` is only decipherable by someone who knows
  *which* step 3 in *which* doc. Name by what the code does instead:
  `dispatch_step3_test.go` → `dispatch_artifact_resolve_test.go`,
  `handlers_workflows_step3_test.go` → `handlers_workflows_from_refs_test.go`,
  inline `// Step 2 — ML pipeline fields.` → `// ML pipeline artifact bindings.`

## Git hygiene

- Create a new branch per logical unit of work before making changes. Don't
  work directly on `main`. Branch naming convention: `issue-<N>-<short-slug>`
  when tied to a tracked issue, otherwise a descriptive `<verb>-<slug>`.
- Commit every fix before moving to the next one. Don't batch unrelated
  fixes into one commit, and don't leave uncommitted work lying around.
- Once several pieces of work are done, unify them on a shared `dev` branch
  before merging to `main` — don't merge straight to `main` per-change
  unless asked. **Check whether `dev` and a "merge dev into main" tracking
  issue already exist before creating either** — reuse and update them
  rather than forking duplicate integration branches/issues across
  sessions. See `ship-dev` for the full graduate-dev-to-main procedure
  (local pre-flight including Docker E2E, a `dev→main` PR for the real CI
  signal, then the final authorized merge).
- Pushing to `main` is the one truly final, irreversible action in this
  repo — it both triggers the real CI pipeline and ships. Always ask
  before doing it, every time, even if you did it earlier in the same
  session. Pushing `dev` is cheap and doesn't trigger CI at all (CI only
  fires on push/PR to `main`), so iterate freely there.

## What NOT to do

- Do NOT run CI workflows, and do NOT run Docker locally, until everything
  you intend to land in this session is fully done. CI/Docker runs are
  expensive — save them for the end, batched on the `dev` branch, not per-fix
  iteration.
- Treat WSL the same way as Docker — a heavy, CI-tier tool, not something to
  invoke casually for a quick check. On a Windows host, `runtime-rust/`
  (the Rust runtime backend) cannot build or test natively — `tokio::net`
  gates `UnixListener`/`UnixStream` on `cfg(unix)`, so the crate fails to
  compile on Windows regardless of your changes. WSL's default Ubuntu
  install on this machine does not have `cargo` installed, and installing a
  toolchain just to check a Rust diff is exactly the kind of per-iteration
  heavy tooling this convention says to avoid. For Rust-side changes: review
  the diff carefully by hand, lean on the existing test suite's patterns,
  and let `ci.yml`'s Linux job (which does build + test `runtime-rust/`)
  be the actual verification — call this out explicitly when reporting the
  change as done, rather than silently treating an unverified Rust diff as
  tested.
- There are a LOT of tests in this repo. Don't run the full suite reflexively
  after every small change — run targeted tests only when they're actually
  relevant to what you just touched (`go test ./internal/<pkg>/... -run
  <Test>`), and save full-suite runs for when you're about to wrap up.
- Stay inside the repo folder. Don't read, write, or execute anything outside
  this repo's working directory — including scratch/temp files. The harness
  defaults to a session-specific AppData/Temp scratchpad for "temporary"
  files; for this repo, use a gitignored `.tmp/` directory at the repo root
  instead, so working files stay visible and inspectable alongside the rest
  of the session's output.
- Don't worry about `gofmt -l` flagging nearly every file — this repo has a
  pervasive CRLF/LF line-ending quirk unrelated to your changes. Verify with
  `go vet ./...` and `go build ./...` instead of treating `gofmt -l` output
  as a regression signal.
- New shell scripts added from Windows land in git with mode `100644`
  because Windows filesystems have no execute bit to preserve, and Linux
  CI runners then refuse to run them (`Permission denied` / exit 126 —
  this exact thing shipped once with `scripts/docs-lint.sh`, costing a
  follow-up commit to CI). Before committing a new `*.sh` file, set the
  bit in git's index: `git update-index --chmod=+x scripts/new-thing.sh`,
  then confirm with `git ls-files --stage scripts/new-thing.sh` (expect
  `100755`, not `100644`). The file on the NTFS filesystem doesn't need
  changing — git stores the mode in its own index.

## Shared hot-path files across open issues

Scheduler/dispatch code (`internal/cluster/scheduler.go`, `policy_resource.go`,
`dispatch.go`) and other central packages get touched by multiple open
issues over time (e.g. #15's resource tracking and #20's Rust runtime
parity both reach into the dispatch path). Before picking up the next issue,
a quick skim of which open issues reference the same files you're about to
edit is cheap insurance against rebase pain later — especially if several
P2/P3s in that area are likely to be worked in the same session or week.

## When you find something else wrong

If you discover a bug, inconsistency, or follow-up item that isn't what
you're currently working on, don't silently fix it inline and don't silently
ignore it — open a new GitHub issue for it (labels: typically `deferred` +
priority) so it's tracked, then get back to your current task. The same
applies *within* a task: if part of the requested scope turns out to be a
separate concern (e.g. "merge this" when there's no dev branch yet, or a
sub-feature that's genuinely out of scope), split it into its own issue
rather than quietly doing less than asked or expanding scope unannounced.

## Wrapping up

This skill has no session of its own — it's read alongside whichever
workflow skill (`resolve-issue`, `ship-dev`, etc.) is actually driving the
task. When that workflow skill finishes, run `wrap-up` as usual; if any of
*these* conventions turned out wrong, missing, or contradicted by what you
observed in the repo, that belongs in the wrap-up report too, not just a
silent edit here.

## Maintaining this skill

If you find yourself repeatedly fumbling navigation or usage of this repo
beyond what's written here, update this file rather than just working
around the gap — that's the whole point of it existing.
