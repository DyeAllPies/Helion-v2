---
name: resolve-issue
description: Pick up and resolve one (or a few related) open GitHub issues from the Helion project board. Use when asked to "work the board", "fix the next issue", "pick up a P1/P2/P3", or resolve a specific issue number in the Helion-v2 repo.
---

# Resolve a Helion GitHub issue

You're working in the Helion v2 repo (a Go-based distributed job scheduler with
an Angular dashboard). Your job is to resolve issues from the GitHub project
board — pick one up, implement it, test it, commit it, and keep the issue
accurate.

This skill exists so a fresh session can do this without re-deriving the
project conventions below from scratch. Read this file fully before starting;
don't re-explore things it already answers.

## Where the work is tracked

Everything lives on the "Helion" GitHub project board:
https://github.com/users/DyeAllPies/projects/4

- Open GitHub issues (numbered, e.g. #1-#33 as of this writing) are labeled
  `deferred` plus a priority label `P1`/`P2`/`P3`. These are real, actionable
  issues — pick them up, fix them, close them.
- Draft items on the same board (Type: "Feature spec" or "Audit") are
  historical records (implemented feature specs, past security audits), NOT
  actionable work. Don't try to "resolve" them; they're context only.
- Run `gh issue list --state open` to see the live list. Prioritize
  P1 > P2 > P3 unless told otherwise.
- There's also an unrelated project board
  (https://github.com/users/DyeAllPies/projects/2, "devops-capstone-project")
  — different repo, different domain. Ignore it entirely.

## Before picking up an issue

1. `gh issue list --state open` — see what's actually open (don't trust
   memory of a prior session; issues may have closed since).
2. `git status` and compare `git log --oneline -1` vs
   `git log --oneline origin/main -1` — **the newest local commit is not
   necessarily the latest pushed commit.** Don't assume `origin/main`
   reflects recent work; verify.
3. `git branch -a` — check for stale branches left over from previous
   sessions. Delete or archive ones that are abandoned/merged before adding
   more. Don't just pile on new branches.
4. `gh issue view <N>` to read the actual issue body before starting —
   issue descriptions in this repo are detailed (context, why-deferred,
   revisit trigger) and usually point at the originating feature doc.

## Doing the work

- Create a new branch per issue (or per logical group of tightly related
  issues) before making changes. Don't work directly on `main`. Branch naming
  convention used so far: `issue-<N>-<short-slug>` (e.g.
  `issue-10-event-driven-dag`).
- Explore the relevant package(s) before writing code — this repo favors
  small, well-documented packages under `internal/`, each with a `Store`
  interface, an in-memory `MemStore` for tests, and a `BadgerStore` for
  production (see `internal/groups` as the reference pattern: `groups.go`
  for the interface/validation, `memstore.go`, `badger.go`). HTTP handlers
  live in `internal/api/handlers_<feature>.go` and are wired into
  `internal/api/server.go` via a `Set<Feature>Store` method that both stores
  the dependency and registers routes. Coordinator wiring (constructing
  stores, calling `Set...`) happens in `cmd/helion-coordinator/main.go`.
- Match existing conventions: structured `slog` logging, `context.Context`
  first param, typed sentinel errors (`errors.New("pkg: ...")`) checked with
  `errors.Is`, audit events for admin-surface mutations (see
  `internal/audit/logger.go` for the event-name registry), and doc comments
  that explain *why*, not just what.
- Commit every fix before moving to the next one. Don't batch unrelated
  fixes into one commit, and don't leave uncommitted work lying around
  between issues.
- Once several issues are done, you can create a dev branch that unifies the
  per-issue branches before merging to main — don't merge straight to main
  per-issue unless asked.

## What NOT to do

- Do NOT run CI workflows on your branch, and do NOT run Docker locally,
  until ALL the issues you're working on in this session are fully resolved.
  CI/Docker runs are expensive — save them for the end, not per-fix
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

## When you find something else wrong

If you discover a bug, inconsistency, or follow-up item that isn't the issue
you're currently working, don't silently fix it inline and don't silently
ignore it — open a new GitHub issue for it (with appropriate labels:
typically `deferred` + a priority) so it's tracked, then get back to your
current task.

## Keeping the issue accurate

As you work an issue, update it to reflect reality — if you could only
partially address it, if the scope turned out to be different than
described, or if you had to make a judgment call, leave a comment (or edit
the issue body) explaining what you actually did and why, before closing or
moving on. `gh issue comment <N> --body "..."` is the lightweight way to do
this without closing.

## Wrapping up a session

- Push the branch (`git push -u origin <branch>`) once the issue's tests pass
  and the build is clean. Don't merge to main or open a PR unless asked.
- Report back: which issue(s), what changed (file:line references), what
  tests were added/passed, and what's still open (PR/merge decision,
  remaining issues by priority).

## Maintaining this skill

If you find yourself repeatedly fumbling navigation or usage of this repo
(where things live, how to run things, project conventions) beyond what's
written here, update this file rather than just working around the gap —
that's the whole point of it existing.
