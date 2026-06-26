---
name: helion-conventions
description: Repo-wide conventions for Helion v2 (Go coordinator/agent + Angular dashboard) — code structure, commit/branch hygiene, and when NOT to run CI/Docker/full test suites. Use for any code change in this repo, not just issue resolution (bug fixes, refactors, ad-hoc features).
---

# Helion v2 repo conventions

Helion v2 is a Go-based distributed job scheduler with an Angular dashboard.
This skill captures conventions that apply to *any* work in this repo, not
just GitHub-issue resolution (see the `resolve-issue` skill for that
workflow specifically).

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

## Git hygiene

- Create a new branch per logical unit of work before making changes. Don't
  work directly on `main`. Branch naming convention: `issue-<N>-<short-slug>`
  when tied to a tracked issue, otherwise a descriptive `<verb>-<slug>`.
- Commit every fix before moving to the next one. Don't batch unrelated
  fixes into one commit, and don't leave uncommitted work lying around.
- Once several pieces of work are done, unify them on a shared `dev` branch
  before merging to `main` — don't merge straight to `main` per-change
  unless asked. Open (or update) a tracking issue for "merge dev into main"
  so the pending merge + full-CI step doesn't get lost.

## What NOT to do

- Do NOT run CI workflows, and do NOT run Docker locally, until everything
  you intend to land in this session is fully done. CI/Docker runs are
  expensive — save them for the end, batched on the `dev` branch, not per-fix
  iteration.
- There are a LOT of tests in this repo. Don't run the full suite reflexively
  after every small change — run targeted tests only when they're actually
  relevant to what you just touched (`go test ./internal/<pkg>/... -run
  <Test>`), and save full-suite runs for when you're about to wrap up.
- Stay inside the repo folder. Don't read, write, or execute anything outside
  this repo's working directory.
- Don't worry about `gofmt -l` flagging nearly every file — this repo has a
  pervasive CRLF/LF line-ending quirk unrelated to your changes. Verify with
  `go vet ./...` and `go build ./...` instead of treating `gofmt -l` output
  as a regression signal.
- Mark new shell scripts executable from Windows with
  `git update-index --chmod=+x <file>.sh` — otherwise Linux CI exits 126.

## When you find something else wrong

If you discover a bug, inconsistency, or follow-up item that isn't what
you're currently working on, don't silently fix it inline and don't silently
ignore it — open a new GitHub issue for it (labels: typically `deferred` +
priority) so it's tracked, then get back to your current task. The same
applies *within* a task: if part of the requested scope turns out to be a
separate concern (e.g. "merge this" when there's no dev branch yet, or a
sub-feature that's genuinely out of scope), split it into its own issue
rather than quietly doing less than asked or expanding scope unannounced.

## Maintaining this skill

If you find yourself repeatedly fumbling navigation or usage of this repo
beyond what's written here, update this file rather than just working
around the gap — that's the whole point of it existing.
