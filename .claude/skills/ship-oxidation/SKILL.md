---
name: ship-oxidation
description: Graduate the Helion Rust-rewrite "oxidation" branch to main — the end-of-rewrite gate run once after every rust-rewrite phase/crate issue is merged (cargo workspace build/clippy/test, make test-rust-docker, a Snyk scan, then an oxidation→main PR for the real CI signal), fix-forward on red, then the final authorized merge/push. Use when asked to "ship oxidation", "merge oxidation into main", "graduate oxidation", or when finishing Phase 6 (#65) of the rust rewrite.
---

# Ship oxidation → main

`oxidation` is the durable integration branch dedicated to the Rust
rewrite ("Rusty Helion"/v3) — see
[docs/architecture/rust-rewrite.md](../../../docs/architecture/rust-rewrite.md)
and the `helion-rust-rewrite` skill. It is `dev`'s sibling, not its
replacement: `dev` still exists for incidental Go-only fixes that need to
land before the rewrite finishes, but `oxidation` is the rust-rewrite's own
lane so Go work and Rust phase/crate work don't collide on one branch.
Eventually `oxidation` *is* what becomes `main` (and `dev` gets absorbed
once the rewrite completes) — this skill is the procedure for that final
step, mirrored from `ship-dev`'s dev→main procedure but adapted for the
rewrite's end-loaded gate sequence.

**Read `helion-rust-rewrite` and `helion-conventions`' "What NOT to do"
section first.** They establish the fixed order this skill is the last
step of: every rust-rewrite phase/crate issue merged to `oxidation` on
native `cargo build/clippy/test` alone → `make test-rust-docker` once,
locally → (a Snyk scan somewhere in here, exact placement unconfirmed,
see below) → this skill's `oxidation`→`main` PR for the real CI signal →
final authorized merge.

## Before starting: confirm the rewrite is actually done

Don't start this skill on a half-finished rewrite. Check the phase table
in `docs/architecture/rust-rewrite.md` and `gh issue list --label
rust-rewrite --state open` — every Phase 1-5 issue should be closed and
merged to `oxidation`, and Phase 6's own cutover work (the Go binaries
fully replaced, `dashboard/` talking to the Rust coordinator with no Go
process in the loop) should be done on `oxidation` too. If anything is
still open, that's `helion-rust-rewrite`'s job, not this skill's — stop
and flag it rather than shipping a partial rewrite to `main`.

## Local pre-flight — catch errors before spending CI minutes

This is the one point in the whole rewrite where the deferred Docker/CI
gates finally run, so don't skip straight to the PR:

1. Diff `oxidation` against `main` (`git diff main...oxidation --stat`) to
   see the full scope of what's graduating — this is usually the entire
   rewrite, not an incremental change.
2. `make test-rust-docker` — runs `cargo build/clippy/test --workspace`
   inside a `rust:1-bookworm` container, the only local way to build
   `crates/helion-runtime` on Windows (`tokio::net` gates
   `UnixListener`/`UnixStream` on `cfg(unix)`). Fix anything red here
   before moving on; this was never run per-issue during the rewrite, so
   expect it to surface things for the first time.
3. A Snyk scan belongs somewhere in this sequence — possibly before the
   full CI run rather than as part of it. This hasn't been nailed down
   yet; figure out the right invocation when you get here (check whether
   CI's workflow already runs one, e.g. `.github/workflows/ci.yml`'s
   Snyk-container-test steps) rather than assuming it's covered.
4. Once Rust crates check out, also run the Go-side equivalent
   (`make check` or `make check-full`, per `ship-dev`'s pre-flight) for
   anything in `oxidation` that isn't pure-Rust — by Phase 6 the
   coordinator/node binaries should be Rust-backed, but `dashboard/` and
   any remaining Go scaffolding still need their own gate.

## Open the PR — this is the real CI gate

Same procedure as `ship-dev`'s "Open the PR" section, with `oxidation` in
place of `dev`:

1. `gh pr create --base main --head oxidation --title "..." --body "..."`
   — reference the rust-rewrite tracking issues it bundles (Phase 0-6).
2. Wait for the `pull_request` CI run (`gh pr checks`). This is likely the
   first time `ci.yml`'s `test-rust` job runs the *complete* Rust
   workspace against a merge into `main` rather than a Linux-only local
   approximation.
3. **On red:** fix forward on `oxidation`, push again, let the PR re-run.
4. **On green:** merge/push to `main` — this is the irreversible step, so
   note it as such in the merge commit/PR description rather than pausing
   for sign-off (an unattended run has no one to give it). Verify Phase
   6's cosmetic cleanup (repo display-name rename, dropping "v2"/"v3" from
   anything that baked it in, doc sweep) is actually done per the plan
   doc's Phase 6/7 rows before merging, not after.

## Merging

- Prefer squash-merge or fast-forward to match `main`'s linear history,
  same as `ship-dev`.
- After the merge lands on `main`:
  - Close Phase 6's tracking issue (#65) and Phase 7's (#66) if its scope
    is also done, referencing the merge commit/PR.
  - Decide what happens to `dev` and `oxidation` now that `main` is Rust —
    likely retire both in favor of normal feature branches off `main`.
    Delete them once their content is confirmed fully merged into `main`
    (`git diff main...dev`/`git diff main...oxidation` both empty) — list
    the exact branch names being deleted in the close/wrap-up comment so
    there's a record, but don't block on a confirmation round.
- **Then run `wrap-up`** before reporting the graduation done.

## Maintaining this skill

This skill is unverified end-to-end — written before any rust-rewrite
phase past Phase 1 has landed, and before `make test-rust-docker` itself
has been run against a real Docker daemon. Update it once Phase 6 is
actually attempted: the Snyk placement, the exact CI behavior for a mixed
Go+Rust `oxidation` mid-rewrite, and whether `ship-dev`'s pre-flight steps
still apply cleanly once cribbed in here.
