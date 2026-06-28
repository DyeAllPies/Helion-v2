---
name: helion-rust-rewrite
description: Pick up and resolve one phase/crate issue of the Helion Rust rewrite ("Rusty Helion" / v3) from the GitHub project board, on the dedicated `oxidation` integration branch. Use when asked to "work the Rust rewrite", "continue oxidation", "port <package> to Rust", "pick up a rust-rewrite issue", or resolve a specific rust-rewrite-labeled issue.
---

# Resolve a Helion Rust-rewrite issue

Your job is to port one Go package (or implement one rewrite-phase task)
to idiomatic Rust, in place on `oxidation` — the rust-rewrite's own
dedicated integration branch (split off from `dev` once the rewrite's
scope was made explicit; `dev` stays scoped to incidental Go-only fixes,
see `ship-dev`/`ship-oxidation`) — following the plan in
[`docs/architecture/rust-rewrite.md`](../../../docs/architecture/rust-rewrite.md) —
read that doc first if you haven't this session, it has the phase
breakdown, crate layout, and the architectural commitments (typestate job
lifecycle, no reflexive trait-per-struct, etc.) this skill assumes.

This skill is `resolve-issue`'s sibling, not a replacement: same
pick-up → implement → test → close → merge loop, same `helion-conventions`
and `testing-conventions` for things that don't change just because the
language did. What's different is rewrite-specific: a frozen Go reference
to check behavior against, an idiomatic-review pass, and a couple of things
worth getting wrong once and writing down rather than rediscovering per
session — which is also why this skill exists separately: those lessons
shouldn't dilute `resolve-issue`'s Go-specific guidance, and vice versa.

## Finding the work

- Issues for this effort carry the `rust-rewrite` label (filed alongside
  the usual `P1`/`P2`/`P3`). `gh issue list --state open --label
  rust-rewrite` to see what's actionable.
- Respect the phase dependency order in the plan doc's phase table — check
  an issue's `Depends on:` line before starting; don't start a Phase 2
  crate if its Phase 1 dependency isn't merged to `oxidation` yet.
- If no rust-rewrite issue exists yet for a crate the plan doc says should
  exist (e.g. Phase 1-5 issues get filed "once Phase 0 lands," per the
  plan), file it first — `gh issue create` with the `rust-rewrite` label,
  `Depends on:` line, and a scope description naming the Go package(s) it
  replaces — then board it per `helion-conventions`' "Issue tracking"
  section (a separate `gh project item-add` call, easy to forget).

## Before picking up an issue

Same git/branch hygiene as `resolve-issue` (check `git status`,
local-vs-pushed `oxidation`, stale `rust-*`/crate branches, `git branch -a`
for dangling merged-but-unintegrated work) — don't repeat that
reconnaissance here, just do it.

Additionally for this workflow:

- Confirm the `v2` branch exists and is what you'll diff against for
  behavioral parity (`git log v2 -1`). If it doesn't exist yet and you're
  *not* working the Phase 0 issue, that's Phase 0's job, not yours — stop
  and flag it rather than inventing a substitute reference point. (Phase 0
  cut `v2` from what was then `dev`'s tip, before the `dev`/`oxidation`
  split existed — that's done and historical now; if you're ever
  re-deriving Phase 0 from scratch, cut it from `oxidation`'s tip instead.)
- Read the Go package(s) the issue says you're replacing on `v2`, not on
  `oxidation` — `oxidation` may already have a partial/in-progress Rust
  version of something adjacent, and the Go original is the spec, frozen
  at the branch cut.
- If you extract reference files to `/tmp` for a subagent to read (e.g.
  via `git show v2:path > /tmp/foo.go`), know that on Windows Git Bash
  `/tmp` is **not** `C:\tmp` — it's a Git-for-Windows mount, and the
  `Read`/`Glob` tools don't resolve it the same way Bash does. Either
  write extracted files under the session's scratchpad directory (always
  an absolute Windows path, resolves identically for Bash and Read), or
  if you do use `/tmp`, run `cygpath -w /tmp` first and hand the agent the
  resulting `C:\Users\...\AppData\Local\Temp\...` path instead of the
  bare `/tmp/...` one (confirmed friction, #72 session, 2026-06).

## Doing the work

1. **Branch per crate/issue**: `rust-<N>-<short-slug>` (e.g.
   `rust-12-persistence-crate`), mirroring `resolve-issue`'s
   `issue-<N>-<slug>` convention but with a `rust-` prefix so the two
   families of branches are visually distinguishable in `git branch -a`.
2. **Read the Go reference on `v2`, then design the Rust shape — don't
   transliterate.** Ask explicitly: would an idiomatic Rust author
   structure this with ownership/enums/typestate instead of the
   Go-interface-and-struct pattern the original uses? The plan doc's
   "no 1:1 Go-package-to-Rust-module mapping" rule is the default;
   deviate only when the Go interface is doing real polymorphic work
   worth preserving (state that reasoning in the PR/close comment when you
   do).
3. **When a phase introduces a new crate dependency — or a new consumer of
   this repo's own tonic/prost-generated code — verify the actual API
   shape from source before writing code against it.** This applies to
   two distinct traps: pre-1.0 external crates (common for PQC/crypto:
   `rcgen`, `ml-kem`, `ml-dsa`, `rustls`'s own verifier-builder surface)
   change signatures across minor versions often enough that guessing
   from a half-remembered example is a poor bet — run `cargo fetch` once
   the dependency is in `Cargo.toml`, then read the vendored source
   directly under
   `~/.cargo/registry/src/index.crates.io-*/<crate>-<version>/src/` (use
   `Bash`/`Grep`, not `WebFetch` — no docs.rs round trip needed and it's
   usually faster). Confirmed in #80 (2026-06): `ml-dsa`'s `Generate` trait
   needed an explicit `features = ["rand_core"]` not on by default, and
   `rcgen` 0.14's `CertificateParams::from_ca_cert_pem` turned out to be
   `pub(crate)`-only despite being usable in the crate's own doc examples —
   both were only discoverable by reading the actual source, not by
   pattern-matching on the crate's README. The second trap: this repo's
   own `helion-proto` types do **not** live under a `helion::` submodule
   despite the proto `package helion;` declaration — `tonic::include_proto!`
   expands the generated code directly at the crate root, so the path is
   `helion_proto::DispatchRequest`/`helion_proto::node_service_server::
   NodeService`, not `helion_proto::helion::DispatchRequest`. Confirmed in
   #83 (2026-06): guessed the nested-module form, got `E0432`/unresolved-
   import errors, and had to run `cargo doc -p helion-proto --no-deps` (or
   grep `target/debug/build/helion-proto-*/out/helion.rs` directly) to
   find the real layout. Check the actual generated output the same way
   before importing from `helion-proto` (or any future tonic/prost crate
   in this workspace) rather than assuming the package name nests.
4. **Implement, with tests ported from the Go package as the parity
   baseline** (per the plan doc's testing section), then add
   Rust-idiomatic tests on top (property tests for anything with
   invariants — DAG validity, typestate transitions — are a particularly
   good fit here). The Go suite's tests typically use a generic stand-in
   proto message (`wrapperspb.StringValue`) instead of the real
   `helionpb` types, since `helionpb`'s Rust stubs don't exist yet either
   — don't assume `prost_types` ships an equivalent wrapper-message crate
   (it doesn't; `prost_types::StringValue` is not a real type as of
   prost 0.13). Define a small local `#[derive(prost::Message)]` struct
   in the test file instead, same role `wrapperspb.StringValue` plays in
   the Go suite (confirmed in `helion-persistence`/#68).
5. **Idiomatic-review pass before calling it done**: re-read your own diff
   once specifically hunting for residual Go-isms — `Arc<Mutex<...>>`
   where ownership would do, `Option<T>` used like Go's nil-checking
   instead of the type system encoding the invariant away, manual
   string-based state instead of an enum, interfaces with one
   implementation. Fix what you find or note explicitly why you didn't.
6. **Parity check**: run the new Rust path and the still-present Go path
   (if both still exist on `oxidation` at this point in the migration) against
   the same inputs where that's cheap to do, especially for anything on
   the hot path (per the plan doc, this is required for scheduler/
   persistence/gRPC serialization, optional elsewhere).
7. Run `cargo clippy -D warnings` and `cargo test` (plus `cargo llvm-cov`
   if you want the coverage number before pushing) — this is the Rust
   equivalent of `testing-conventions`' `make check`; don't skip it because
   the Go-focused command doesn't cover Rust. On Windows this only
   verifies crates that aren't Unix-gated, and that's fine: push the
   phase/crate to `oxidation` on this alone. **`make test-rust-docker` and
   any CI/Snyk run are end-of-rewrite gates, not per-issue ones** — don't
   run them here. The fixed order is: every rust-rewrite phase/crate issue
   merged to `oxidation` → `make test-rust-docker` once, locally → CI via
   Phase 6 (#65) → `oxidation` → `main` (see `ship-oxidation`). A Snyk
   scan is also part of this
   end-of-rewrite gate sequence somewhere before `main` — possibly before
   the full CI run rather than as part of it; its exact placement isn't
   nailed down yet, so confirm against #65 when you get there rather than
   assuming. See `helion-conventions`' "What NOT to do" section and
   `testing-conventions`' "Rust runtime parity" section for the full
   reasoning; don't re-derive it here.

## When a phase issue turns out too big for one session

The plan doc warns Phase 2 (`helion-scheduler`) would be "the largest
single phase" but each phase is filed as one issue regardless of size —
there's no guidance on what to do when that one issue's full scope (e.g.
the whole `internal/cluster` package — job lifecycle, dispatch, recovery,
registry, workflow orchestration) doesn't fit in one session. Resolved
once (issue #70, 2026-06): deliver the architecturally-load-bearing slice
the issue's own body calls out as the priority (here, the typestate job
lifecycle + `helion-dag`), file separate follow-up issues for each
remaining cluster of scope with explicit `Depends on:` lines, board them,
then close the original issue against its now-narrower actual deliverable
rather than leaving it open and ambiguous about what "done" means. State
in the close comment which follow-ups carry the rest forward and confirm
they don't block the next phase. Don't silently merge a partial slice and
leave the issue open with no record of what's left — that's how scope
quietly evaporates between sessions.

This can recurse: a sub-issue filed by an earlier split can itself turn
out too big, for the same reason (its file list was scoped by which Go
files exist, not by which Rust data-model fields already exist). #75
(2026-06), itself split out of #72/#73, hit this when `JobRecord` turned
out to have none of the `node_selector`/`Resources`/`WorkflowID`/`Inputs`
fields its listed Go files (`dispatch.go`, `usage.go`, `shares.go`)
actually operate on — discovered only after reading the current crate
shape, not from the issue body. Apply the same playbook again rather than
treating "this is already a follow-up issue" as a reason to force the
full original scope through anyway.

## Keeping the issue accurate / wrapping up

Identical to `resolve-issue`'s "Keeping the issue accurate" and "Wrapping
up a session" sections — close with a comment, fold into `oxidation` with
`--no-ff`, delete the branch once merged and closed, expect
confirmation requirements for the oxidation-merge/push step to vary
session to session, run `wrap-up` before ending. Don't re-derive that
here; go read it there if you need the specifics. The one addition: when
your close
comment would normally say "tested," also say what you parity-checked
against (which Go behavior, which inputs) — that's the rewrite-specific
evidence a reviewer can't get from the diff alone.

## Phase transitions are a bigger deal than a normal issue

Finishing the last issue in a phase (per the plan doc's phase table) is
worth flagging explicitly in that issue's close comment — "this closes
Phase N; Phase N+1 issues (deps satisfied: ...) can now be filed" — so the
next session doesn't have to re-derive the phase table's dependency graph
from scratch. Don't auto-file the next phase's issues yourself in the same
session unless asked; surfacing that they're now unblocked is enough.

Phase 6 (cutover: full CI on `oxidation`, `oxidation`→`main` via
`ship-oxidation`, repo display-name rename, doc sweep) and Phase 7 (docs
refresh) are higher-stakes than a normal crate-port issue, but per
`ship-oxidation`'s own update they no longer require stopping for
confirmation — proceed through pushing, merging to `main`, and renaming
the repo on green CI, and record the reasoning (CI status, scope) in the
PR/close comment instead of asking first.

## Maintaining this skill

This workflow will need real sessions before its rough edges show up —
expect it to need updates once Phase 1 actually runs (the Go reference
read, the parity-check step, and the idiomatic-review pass are written
from the plan doc's intent, not from having done it yet). If something
here turns out wrong or missing once you've actually ported a crate,
update this file in the same session rather than just working around the
gap — that's the "self-improving" half of this skill's job, same as
`resolve-issue` does for the Go backlog. Keep rewrite-specific lessons
here; keep general repo/code conventions in `helion-conventions`; keep
Go-backlog-specific lessons in `resolve-issue` — don't let the three blur.
