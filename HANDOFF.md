# Handoff — 2026-07-20 (session 7)

## Repo state

- Branch: `oxidation`, working tree clean. No code changes this session —
  this was a backlog-routing/verification session only.

## What happened this session

Was asked to pick up the "next group" flagged by the prior handoff:
**#29 → #42 → #43** (federated analytics across clusters). Routed through
`work-issue`, which classified it as `resolve-issue` territory — but
before handing off, re-checked #29's own **"Why deferred"** section
(the prior handoff had only verified #42's stated dependency, #41, was
closed; it had not re-checked #29's own revisit triggers).

#29 lists two revisit triggers, and **neither has fired**:

1. *"Helion is deployed to a second production cluster and operators ask
   for a unified dashboard."* No evidence anywhere in the repo of a
   second-cluster deployment — this is an operational fact, not
   something an engineering session can satisfy by filing an issue.
2. *"Feature 33 (per-operator accountability) lands and we have a stable
   cross-cluster identity model to build on."* Checked for a
   feature-33 doc — none exists in-repo; the only hit is a dead link to
   the (deprecated, per last session's note) GitHub Projects board in
   `docs/operators/webauthn.md:333`. Issue #33 in *this* tracker is
   unrelated (list-endpoint scope push-down), so "feature 33" here means
   a cross-cluster identity scheme, not a numbered issue.

That second trigger, however, **does have a tracked home already**:
**#162** ("[Rust rewrite] mTLS identity is pinned to a single
coordinator, no multi-coordinator support") is exactly the missing
cross-cluster identity model — the Rust coordinator's mTLS identity is
hardcoded to the single literal `"helion-coordinator"`
(`crates/helion-auth/src/bundle.rs::new_coordinator_bundle`), so there is
currently no way for multiple coordinators to hold distinct, mutually
trusted identities — which is exactly what #42's aggregator would need
to authenticate against several coordinators safely. #162 was filed
already (post-#157 security review) specifically so this gap wouldn't
live only in a doc comment, but it's flagged "not an immediate need" and
has sat untouched.

**No new issue was needed or filed** — #162 already covers the missing
prerequisite; filing a duplicate would just be backlog noise. The gap
isn't "untracked," it's "tracked but not yet decided as in-scope."

User's direction, given this finding: work **#162 first**, then use it
as the unlock to revisit **#29/#42/#43** — or, if #162 turns out to
still leave something blocking (e.g. #42 also needs a nodes-trust-list
distribution mechanism, or SAN-list-equivalent extensibility beyond a
single fixed name), **raise a new tracked issue for whatever specific
gap remains** rather than forcing #29/#42/#43 open on an incomplete
foundation.

## Suggested next group

**Pick up #162 next.** Scope, per its own body: build a per-coordinator
mTLS identity scheme (replacing the fixed `"helion-coordinator"` CN/
`domain_name` check in `crates/helion-auth/src/bundle.rs`) and a way for
node agents (`helion-node`'s `mtls_channel`) to know which coordinator
identities to trust — the Rust-side equivalent of what Go's
`HELION_EXTRA_SANS` env var allows by extension. This is a
`rust-rewrite`-labeled issue; use the `rust-rewrite` skill, build on
`oxidation` only, same as #114 and prior sessions.

**Before closing #162**, check whether its scope alone is sufficient to
unblock #42 (the aggregator needs to authenticate against multiple
coordinators — confirm #162's per-coordinator identity + trust-list
design actually gives it a way to do that) or whether a narrower,
still-missing piece needs its own new issue (e.g. an enrollment/
credential-distribution mechanism specifically for the aggregator use
case, if #162's design doesn't already cover it). If something is still
missing after #162, **file it as a new issue** rather than stretching
#162's scope or forcing #29/#42/#43 open anyway.

**Do not pick up #29/#42/#43 directly** until #162 (and any issue it
surfaces as still-missing) is resolved — the "next group" instruction
from the prior handoff was based on an incomplete dependency check and
should not be repeated as-is.

**#159 remains off-limits per the user's standing instruction** (full
E2E docker-compose bring-up, deferred until every other fixable
rust-rewrite issue is closed) — #162 does not change that.

## Conventions confirmed / friction this session

- **New convention worth keeping**: when a "next group" pick is itself a
  design-breakdown issue (parent + numbered parts, like #29/#41/#42/#43),
  checking only the *part*'s stated dependency (#42 → #41) is not
  enough — the *parent* issue's own "Why deferred" / revisit-trigger
  section must also be re-checked, since that's where the actual gating
  condition for the whole group lives. The prior handoff's dependency
  check was correct but incomplete in scope.
- Confirmed again this session: GitHub Projects is deprecated for this
  repo (no `gh project item-add`); the only project reference found
  (`docs/operators/webauthn.md:333`, a "feature 33" link) is now a dead
  pointer into a deprecated system — worth removing/updating whenever
  that doc is next touched, though not done this session (out of scope,
  doc-only drift, not a code change).
