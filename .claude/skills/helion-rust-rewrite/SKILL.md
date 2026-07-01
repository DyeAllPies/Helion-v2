---
name: helion-rust-rewrite
description: Pick up and resolve one phase/crate issue of the Helion Rust rewrite ("Rusty Helion" / v3) from the GitHub project board, on the dedicated `oxidation` integration branch. Use when asked to "work the Rust rewrite", "continue oxidation", "port <package> to Rust", "pick up a rust-rewrite issue", or resolve a specific rust-rewrite-labeled issue.
---

# Resolve a Helion Rust-rewrite issue

Port one Go package (or one rewrite-phase task) to idiomatic Rust, on
`oxidation` — the rewrite's own integration branch (split off `dev`; `dev`
stays Go-only, see `ship-dev`/`ship-oxidation`). Read
[`docs/architecture/rust-rewrite.md`](../../../docs/architecture/rust-rewrite.md)
first if you haven't this session — phase breakdown, crate layout,
architectural commitments (typestate job lifecycle, no reflexive
trait-per-struct).

This skill is `resolve-issue`'s sibling: same pick-up → implement → test →
close → merge loop, same `helion-conventions`/`testing-conventions`. What's
different is rewrite-specific: a frozen Go reference for parity, an
idiomatic-review pass, and confirmed gotchas logged in
[`gotchas.md`](gotchas.md) (read only when one of its triggers applies —
don't load it by default).

## Finding the work

- `gh issue list --state open --label rust-rewrite`.
- Check each issue's `Depends on:` line against the plan doc's phase table
  — don't start a Phase N+1 crate until its Phase N dependency is merged
  to `oxidation`.
- **CI-flip and cutover issues (#122, #65, #123) are always last, not just
  another item in the list.** Per the plan doc's Phase 6 row, `.github/
  workflows/ci.yml` only flips to Rust-only once the coordinator is 100%
  Rust-backed across *every* REST router the Playwright E2E suite
  exercises — not just once the last "core" issue (e.g. #121) closes. A
  2026-07-01 session picked up #122 immediately after #121 closed, while
  #127/#128/#129/#130 (and other #120-deferral issues) were still open;
  caught before any commit landed. Before picking up a CI-flip/cutover
  issue, confirm every other open rust-rewrite issue is closed first — if
  any remain, work one of those instead regardless of how close CI-flip
  looks.
- If the plan doc calls for a crate that has no issue yet, file one
  (`rust-rewrite` label, `Depends on:` line, Go package(s) it replaces),
  then board it per `helion-conventions`' "Issue tracking" (separate `gh
  project item-add` call).

## Before picking up an issue

Same git/branch hygiene as `resolve-issue` — do that, don't repeat it
here. Additionally:

- Confirm `v2` exists (`git log v2 -1`) — it's the frozen parity baseline,
  cut at Phase 0. If it's missing and you're not doing Phase 0, stop and
  flag it rather than inventing a substitute.
- If working in a git worktree, confirm its current branch tip actually
  matches `oxidation`'s tip (`git log -1`), not just that `oxidation`
  exists — a 2026-06 session found its worktree several commits behind on
  a stale ref where `crates/` didn't even exist yet, which surfaced as a
  confusing "file not found" rather than an obvious wrong-checkout error.
  `git reset --hard oxidation` in the worktree before branching if it's
  stale.
- Read the Go package(s) being replaced on `v2`, not `oxidation` —
  `oxidation` may already hold a partial Rust version of something
  adjacent.
- Create the `rust-<N>-<short-slug>` branch (step 1 below) before the
  first Edit/Write call — see `helion-conventions`' git hygiene section
  (this is where the rule lives now; it applies to every track, not just
  `oxidation`, after a 2026-06 session caught itself mid-edit there
  for #87).

## Doing the work

1. **Branch**: `rust-<N>-<short-slug>` (mirrors `resolve-issue`'s
   `issue-<N>-<slug>`, `rust-` prefix to keep the two families visually
   distinct in `git branch -a`).
2. **Design the Rust shape from the Go reference — don't transliterate.**
   Default to no 1:1 Go-package-to-Rust-module mapping; use
   ownership/enums/typestate instead of interface-and-struct. Deviate only
   when the Go interface does real polymorphic work worth preserving, and
   say why in the close comment.
3. **Check `gotchas.md` first for the crate/API you're about to use.** If
   it's already covered there (ml-dsa, rcgen, prometheus, helion-proto's
   generated-module shape, etc.), trust that entry — don't re-derive it
   from source. Only fall back to reading vendored source
   (`~/.cargo/registry/src/index.crates.io-*/<crate>-<version>/src/`) for
   external pre-1.0 crates and this repo's own tonic/prost output when
   gotchas.md doesn't already answer it. If you do end up re-deriving
   something from source that turns out to match an existing gotchas.md
   entry, that's a signal the entry needs a clearer crate/symbol name in
   its first line — fix it so the next session's check actually matches.
4. **Implement with Go-ported tests as the parity baseline**, then add
   Rust-idiomatic tests on top (property tests fit well for DAG validity,
   typestate transitions). See `gotchas.md` if you need a
   `wrapperspb.StringValue` stand-in.
5. **Idiomatic-review pass**: re-read your diff hunting for Go-isms —
   `Arc<Mutex<...>>` where ownership would do, `Option<T>` as a nil-check
   instead of the type system encoding the invariant away, string-based
   state instead of an enum, one-impl interfaces. Fix or note explicitly
   why not.
6. **Parity check**: run new Rust path and old Go path (if both still
   exist) against the same inputs where cheap — required for
   scheduler/persistence/gRPC serialization, optional elsewhere.
7. **`cargo clippy -D warnings` && `cargo test`** (add `cargo llvm-cov` if
   you want coverage before pushing) — this is the Rust equivalent of
   `make check`. On Windows this only covers non-Unix-gated crates, and
   that's sufficient to push. **`make test-rust-docker`, CI, and Snyk are
   end-of-rewrite gates, not per-issue ones** — don't run them here. Fixed
   order: every phase/crate merged to `oxidation` → `make
   test-rust-docker` once, locally → CI via Phase 6 (#65) → `oxidation` →
   `main` (`ship-oxidation`). Snyk's exact placement in that order isn't
   nailed down — confirm against #65 rather than assuming.
8. **`cargo clean`** once clippy/test are green, per `testing-conventions`'
   "Rust build-artifact hygiene" — `target/debug` grows unbounded across
   issues otherwise (a 2026-06 session found it at 44GB). **This is a
   hard gate on the merge in "Wrapping up" below, not an optional
   last-item-on-a-list step** — a 2026-07 session (#141) ran clippy/test
   green, merged, closed the issue, and never ran `cargo clean`; the
   7.6GB `target/` sat there until a *later, unrelated* session noticed
   and cleaned it. Do not run `git merge --no-ff` into `oxidation` (the
   next step) until `cargo clean` has actually been run and you've
   confirmed it (`du -sh target` before/after, or just watch the "N files
   removed" output) — don't just recall doing it, look at the command's
   own result.

## When an issue is too big for one session

See `gotchas.md`'s phase-split entry for the resolved playbook (deliver
the load-bearing slice, file `Depends on:` follow-ups, close the original
against its narrowed scope) — it can recurse onto a follow-up issue too.

## Wrapping up

Identical to `resolve-issue`'s "Keeping the issue accurate" and "Wrapping
up a session" — close with a comment, `--no-ff` merge into `oxidation`,
delete the branch, run `wrap-up`. Two additions:

- When your close comment says "tested," also say what you parity-checked
  against (which Go behavior, which inputs).
- **`cargo clean` (step 8 above) must have actually run before the merge
  step, confirmed by its own output — not assumed done because it's on
  the list.** Treat "did I run cargo clean" as a checklist item you
  verify by looking, the same way you'd verify a subagent's "tests pass"
  claim (see `helion-conventions`' "Verifying delegated work") rather
  than trusting your own recollection of having done it.

## Phase transitions

Closing a phase's last issue (per the plan doc's phase table): flag it in
that close comment — "closes Phase N; Phase N+1 (deps satisfied: ...) can
now be filed." Don't auto-file the next phase yourself unless asked.

Phase 6 (full CI on `oxidation`, `oxidation`→`main` via `ship-oxidation`,
repo rename, doc sweep) and Phase 7 (docs refresh) don't require stopping
for confirmation either — proceed through push/merge/rename on green CI,
record the reasoning (CI status, scope) in the PR/close comment.

## Maintaining this skill

Update this file (and `gotchas.md`) in-session when something here turns
out wrong or missing — don't just work around the gap. Keep rewrite-specific
lessons here/`gotchas.md`; general repo conventions stay in
`helion-conventions`; Go-backlog lessons stay in `resolve-issue`.

**Before writing a new lesson into this file, check whether it's actually
rewrite-specific.** This skill is deliberately a thin sibling of
`resolve-issue` — pickup mechanics, branch hygiene, and wrap-up are meant
to live once in the shared skills (`helion-conventions`,
`testing-conventions`, `resolve-issue`) and be pointed to from here, not
restated. A 2026-06 review caught the branch-before-first-edit warning
duplicated almost verbatim in both this file and `resolve-issue`'s
equivalent, because each track had independently written it in after
hitting the same mistake. If a lesson you're about to add would be true
for Go-issue work too, move it to the shared skill it belongs in and
leave a one-line pointer here instead — don't let this file regrow the
duplication that review just removed.
