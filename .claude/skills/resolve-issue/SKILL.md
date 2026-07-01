---
name: resolve-issue
description: Pick up and resolve one (or a few related) open GitHub issues from the Helion project board. Use when asked to "work the board", "fix the next issue", "pick up a P1/P2/P3", or resolve a specific issue number in the Helion-v2 repo.
---

# Resolve a Helion GitHub issue

Your job is to resolve issues from the GitHub project board — pick one up,
implement it, test it, commit it, and close it out accurately.

This skill covers the issue-tracking workflow specifically. For general repo
conventions (code structure, branch/commit hygiene, when not to run CI), see
the `helion-conventions` skill — read both before starting; don't re-explore
things they already answer.

## Where the work is tracked

See `helion-conventions`' "Issue tracking" section for the board URL, the
two-step `gh issue create` + `gh project item-add` mechanic, and the
unrelated board to ignore — read that first if you haven't this session.
What follows here is specific to working the backlog itself, not generic
issue-tracking mechanics.

- Open GitHub issues (numbered, e.g. #1-#33 as of this writing) are labeled
  `deferred` plus a priority label `P1`/`P2`/`P3`. These are real, actionable
  issues — pick them up, fix them, close them.
- `gh issue list --state open` only shows the 30-ish items that are *linked
  GitHub issues* on the board. It does NOT show the ~70 `DraftIssue`s
  (Type: "Feature spec" or "Audit") — pull those via `gh project item-list`
  per `helion-conventions` if you need the full picture.
- Most drafts genuinely are historical records (implemented feature specs,
  past security audits) and aren't actionable — but **don't trust the
  `Type` field alone; check the `Doc Status` field per item** (`Implemented`,
  `Open findings`, `Closed (fixed/deferred)`). A 2026-06 sweep found 45
  `Implemented` drafts still sitting in the board's `Status: Todo` column
  (cosmetic drift — the doc Status was right, the board Status column was
  stale) and 4 audit drafts mislabeled `Doc Status: Open findings` when
  their own summary tables showed 0 actually-open rows (the field was stale,
  not the doc). Both were corrected via
  `gh project item-edit --id <item-id> --project-id PVT_kwHOCKwuHc4BbvYi --field-id <field-id> --single-select-option-id <option-id>`
  (get field/option IDs with `gh project field-list 4 --owner DyeAllPies` and
  the GraphQL `field(name:"...")` query for option IDs).
- **If a draft's `Doc Status` actually says `Open findings`, don't take that
  at face value either — read the doc body's own summary table.** Only
  treat it as real open work if the table itself shows a nonzero `Open`
  count for some severity; otherwise it's stale metadata, not unswept work.
  Genuinely-open findings would be the one case where a draft *is*
  actionable — file/resolve them like any other issue.
- Run `gh issue list --state open` to see the live linked-issue list.
  Prioritize P1 > P2 > P3 unless told otherwise. Use the project item-list
  pull above to also confirm no draft has a real `Open findings`/un-Done
  status before declaring the backlog swept.
- Periodically diff `gh issue list --state all --json number` against the
  linked-issue numbers in `gh project item-list 4 --owner DyeAllPies
  --format json --limit 200` (filter `content.type == "Issue"`) to catch
  any issue that was created but never boarded; a 2026-06 session found 7
  (#34-#40) that had slipped through.

## Before picking up an issue

1. `gh issue list --state open` — see what's actually open (don't trust
   memory of a prior session; issues may have closed since).
2. `git status` and compare `git log --oneline -1` vs
   `git log --oneline origin/main -1` — **the newest local commit is not
   necessarily the latest pushed commit.** Don't assume `origin/main`
   reflects recent work; verify.
3. `git branch -a` — check for stale branches left over from previous
   sessions. A branch that already has commits resolving an issue may mean
   that issue is effectively done but never closed out — check before
   re-doing the work (see "Keeping the issue accurate" below).
   **Also check the reverse**: a branch can belong to an issue that's
   already *closed* but never got merged into `dev` — its own close
   comment may even say "pending merge to dev/main" and still get
   forgotten, because that phrase doesn't trigger any later step on its
   own. For every local/remote branch named `issue-<N>-*`, run
   `git merge-base --is-ancestor <branch> dev` — if it reports NOT merged,
   that work is sitting dangling regardless of the linked issue's state. A
   2026-06 session found 4 such branches (issues #1, #2, #6, #15, all
   closed weeks earlier) this way. Inspect each diff, confirm it's
   clean/tested/scoped, then merge into `dev` the same way the "Wrapping
   up" section below describes for a branch you just finished — including
   the close-comment follow-up noting the merge landed, and branch
   deletion once pushed.
4. `gh issue view <N>` to read the actual issue body before starting —
   issue descriptions in this repo are detailed (context, why-deferred,
   revisit trigger) and usually point at the originating feature doc.

## "Deferred" is not "do not implement"

Almost every open issue on this board carries a `deferred` label plus a
"Why deferred" section and a "Revisit trigger." Don't treat the existence of
that rationale as a stop sign, and don't require the literal trigger
condition to have fired before you'll act — a session in 2026-06 found that
reading every open issue and declining to touch any of them because no
trigger had technically fired left the entire backlog permanently
untouched, which defeats the point of having a backlog. The goal is to
*complete the system*, not to preserve every deferral indefinitely.

Before skipping an issue as "still correctly deferred," actually evaluate
the rationale against current code, not just restate it:

- Has something the issue depended on landed since it was written (a proto
  regen, a related feature, a data model)? Check, don't assume the issue
  text is still accurate — `git log`/`grep` the things it references.
- Is the stated reason for deferring still true, or was it true only
  because of a constraint that's since been resolved?
- Is the implementation actually small/mechanical despite a cautious
  writeup? Several of these issues say "the fix is N lines" in their own
  body — that's a green light, not a reason to wait.
- Is the "trigger" something that can only be reported by a hypothetical
  future operator (e.g. "revisit if a user complains")? If the underlying
  work is otherwise sound and in scope, you don't need to wait for that
  user to materialize — implementing it now is a legitimate resolution.

When you do conclude an issue should stay deferred, say *why* in concrete,
current terms (what you checked, what's still missing) — not by quoting the
issue's own "why deferred" section back at itself. If you're working through
several issues in one session and conclude a batch should stay deferred,
that's a signal to stop and check with the user rather than silently closing
out the session — declining to act on the whole backlog is a judgment call
big enough to surface, not a default.

### When the blocker is a real design change, split it into a plan of issues

Some deferred issues aren't blocked on a trigger — they're blocked because
the fix is a genuine architectural change (a new state-machine state, a new
data model) that's too large to implement as a single sitting, even though
it's clearly in scope and worth doing eventually. Issue #35 (2026-06,
service jobs as workflow DAG leaves) was this shape: it needed a new
workflow lifecycle state before the actual feature was safe to build.

Don't leave that issue sitting open as one big blocked item, and don't
silently implement a multi-day design in one shot either. Instead:

1. Design the breakdown — read the blocking issue's own "why deferred"
   section for the design sketch it usually already contains, then split
   the work into independently-actionable issues with explicit
   `Depends on:` lines pointing at each other (foundational piece first,
   then the pieces that build on it, then a test/integration issue last).
2. Confirm the breakdown with the user before filing anything — `gh issue
   create` is a visible, shared-system action; show the proposed
   issues/titles/scopes and get a yes.
3. File the new issues, each referencing the original as `Originating
   issue:`. **`gh issue create` does NOT add the issue to the project
   board** — that's a separate step (`gh project item-add 4 --owner
   DyeAllPies --url <issue-url>`). A 2026-06 session found issues #34-#40
   had been created over several sessions and never wired to the board at
   all (not stale metadata — just missing items), which would have made
   them invisible to `gh project item-list`-based sweeps. Add every new
   issue to the board in the same step you file it, and verify with
   `gh issue view <N> --json projectItems` before moving on. Closed issues
   added this way pick up `Status: Done` automatically; open ones default
   to `Status: Todo`, which is correct — no manual field edit needed.
4. Leave the original issue open as the tracking issue with a comment
   listing the new issue numbers and noting it should close once they're
   all closed and integrated — don't close it yourself without separately
   confirming that, even after the breakdown itself was approved (filing
   new issues and closing an old one are different-enough actions to need
   their own sign-off).

This is the "divide and conquer" move for issues that are correctly
deferred but not correctly *stuck* — it turns one unpickup-able issue into
several that a future session (or a different contributor) can actually
start on without re-deriving the design.

### When the issue turns out too big *after* you've already started

The above covers sizing an issue up before picking it up. The reactive
case is different: you start an issue believing it's one sitting's work,
and partway through discover it isn't — a field the issue's own
description assumed exists turns out missing, a dependency it assumed was
done turns out partial, or the surface area is just bigger once you're
actually in the code than the issue body implied (the rust-rewrite track
hit this recursively on #70 → #72/#73 → #75: a follow-up's own scope was
wrong because it was written from a stale file list, only discoverable by
reading the actual code, not the issue text).

Don't force the full original scope through because stopping feels like
admitting the issue was mis-sized, and don't quietly ship a narrower
slice without saying so either. Instead:

1. Deliver whatever slice is load-bearing — the part that's actually
   useful/correct on its own, not a half-finished partial state.
2. File separate follow-up issues for the rest, each with an explicit
   `Depends on:` line, and board them (`gh project item-add` — see
   `helion-conventions`' "Issue tracking").
3. Close the original against its narrowed deliverable, stating in the
   close comment which follow-ups carry the remaining scope and whether
   they block anything else.
4. If a follow-up's own scope turns out wrong once you're inside *it*
   too, apply this same playbook again rather than forcing it through
   because "it's already a follow-up" — this can recurse more than once.

## Doing the work

- Branch per issue (or per logical group of tightly related issues):
  `issue-<N>-<short-slug>` (e.g. `issue-10-event-driven-dag`).
- Follow `helion-conventions` for code structure and `testing-conventions`
  for what tests to add and what to run before pushing.
- Commit every fix before moving to the next one.

## Keeping the issue accurate — this is how we roll

**The default end-state for a resolved issue is closed, with a comment.**
Don't leave a finished issue sitting open "for later" — that's the gap that
caused confusion in a past session (work was done, tested, and pushed, but
issues stayed open because nothing closed them).

1. **Fully resolved, within scope:** leave a comment summarizing what
   branch/commit it's on and what was implemented (`gh issue comment <N>
   --body "..."`), then close it (`gh issue close <N> --comment "..."` or
   fold the summary into the close comment directly). Closing tracks "the
   fix exists and is pushed," not "it's merged to main" — merge is a
   separate, often-batched step (see below).
2. **Partially resolved, or scope turned out different than described:**
   comment explaining what you actually did and why, then close if the
   delivered scope is a reasonable resolution; leave open only if real work
   remains.
3. **Found something out of scope while working the issue:** don't fix it
   inline and don't ignore it — open a *new* issue for it (labels:
   `deferred` + priority), referencing the original issue, then continue.
   Example: discovering there's no `dev` branch yet to merge finished work
   into is its own issue ("merge dev into main"), not a silent addition to
   the issue you were resolving.

   **Exception: bugs that block the issue's own stated acceptance
   criteria.** A "write the missing test" issue (e.g. #39) can surface
   production bugs that make the test's own acceptance criteria
   unreachable — not unrelated work discovered along the way, but the
   actual gap the test was written to catch. Fix those inline as part of
   the same issue/branch rather than splitting them into new issues; call
   them out explicitly in the close comment (what broke, why the e2e path
   needed it) so the fix is traceable. If a found bug is unrelated to the
   issue's acceptance criteria, rule 3's "open a new issue" default still
   applies.
4. **Closing an issue whose merge to `main` is still pending:** say so
   explicitly in the close comment, and make sure a tracking issue exists
   for the merge step (open one if it doesn't) — don't let "merge this
   later" become implicit and undiscoverable. If a tracking issue (e.g.
   "merge dev into main") already exists, noting the new branch in *this*
   issue's own close comment is enough — don't also go post a comment on
   the existing tracking issue to announce it. That's an unsolicited write
   to an issue outside the one you were asked to resolve, and the auto-mode
   permission classifier will block it; let whoever runs `ship-dev` collect
   branches at merge time instead.

**Gate: before you write the close comment, re-read it for deferral
language.** Issue #21 (2026-06) shipped option 1 of three proposed designs
and the close comment said "left for a future issue if an operator
actually needs X" — but no future issue was ever filed, and it took the
user noticing the phrase in the close comment to catch it. That gap is
exactly what this gate exists to close: scan your own draft for phrases
like "out of scope," "future issue," "left for," "deferred to," "revisit
when" — if any such phrase names work that isn't covered by an existing
open issue, stop and file that issue (rule 3 above) *before* closing, not
after. Don't rely on noticing it later; the comment text itself is the
trigger.

If you're ever unsure whether to close — e.g. the request was ambiguous
("update the issues") — ask rather than guessing; closing is a visible,
somewhat-hard-to-reverse action on a shared system.

## Wrapping up a session

- Push the branch (`git push -u origin <branch>`) once the issue's tests pass
  and the build is clean.
- **Fold the branch into `dev`** (`git checkout dev` then, as a SEPARATE
  command, `git merge --no-ff issue-<N>-<slug>`) when the merge is a
  clean, conflict-free, incremental addition — this is how earlier
  resolved issues (#3, #9, #10) actually ended up integrated, and
  skipping it leaves closed-issue branches dangling as siblings of `dev`
  instead of part of its history, which `ship-dev`'s `git diff
  main...dev` would then silently miss. Keep checkout and merge as two
  calls, not one chained `&&` command: a security/auth-adjacent merge
  (see the confirmation note below) gets blocked by the permission
  classifier as a single atomic unit, and a chained command makes it
  unclear whether the checkout itself landed before retrying — a 2026-06
  session (issue #48) had to run `git branch -a` just to check. Two
  separate calls make the retry unambiguous. Run
  `go build ./... && go vet ./...` plus the targeted package tests on the
  merged `dev` afterward to confirm the merge itself didn't break anything
  (this is NOT the full CI/Docker gate — that's still `ship-dev`'s job).
  Push `dev` once it's clean.
  - If the merge has real conflicts, or you're unsure whether it's safe,
    stop and ask rather than resolving conflicts unilaterally on a shared
    branch — merging to `dev` is reversible but still a shared-resource
    action worth a beat of judgment.
  - Don't merge to `main` or open a PR unless asked — per above, do close
    the issue and make sure the pending `dev`→`main` merge is tracked in
    the tracking issue.
  - Note the merge in the tracking issue's comment thread (commit/branch
    list) so `ship-dev` has an accurate picture of what `dev` carries.
  - **Once the merge into `dev` is pushed and the issue is closed, delete
    the issue branch** — `git branch -d issue-<N>-<slug>` locally, and
    `git push origin --delete issue-<N>-<slug>` if it was pushed. A merged,
    closed-issue branch left lying around is dead weight: it doesn't show
    up in `git diff main...dev`, doesn't track any open work, and just
    accumulates as branch clutter for someone to puzzle over later. Don't
    delete it if the merge is still pending, the issue is still open, or
    you're unsure the merge is clean — only delete once both the merge and
    the close are confirmed done.
  - **Proceed through merge-to-`dev`, push, and branch-delete without
    stopping for confirmation — including for security/auth/permission-
    adjacent changes.** Earlier sessions (issues #7, #20, #21, #37) used
    `AskUserQuestion` here, but that only works in an attended session; an
    unattended run (a scheduled routine, no human present) would hang
    forever on it. Record the reasoning instead: state in the merge/close
    comment why the merge was judged safe (clean diff, tests green, scope
    matches the issue) so a human reviewing afterward has the same
    evidence an `AskUserQuestion` round would have surfaced. If a merge
    has real conflicts or the safety judgment is genuinely unclear (not
    just "this touches auth"), that's still a stop-and-flag case — note it
    in the issue rather than forcing a resolution.
- **The instant `gh issue close`/`gh pr merge`/the merge-to-`dev` `git
  merge` succeeds, stop before writing anything else and run `wrap-up`
  first** — don't compose the "here's what I did" report and then
  remember wrap-up afterward. A 2026-07 session merged and closed a
  rust-rewrite issue, wrote a "Merged and closed" chat message, and only
  ran `wrap-up` because the user separately asked "did you run wrap up
  skill?" — putting the reminder only in `wrap-up`'s own text doesn't
  work, since a session that's already skipping the invocation never
  reads that file. The enforcement has to live here, at the call site:
  treat the merge/close tool result itself as the trigger, not the
  drafting of a final summary.
- Report back: which issue(s), what changed (file:line references), what
  tests were added/passed, issue close/comment status, whether the branch
  was folded into `dev`, and what's still open (the `dev`→`main` merge
  decision, remaining issues by priority) — folding in whatever `wrap-up`
  surfaced, raising skill/workflow friction unprompted rather than only
  on request.

## Maintaining this skill

If you find yourself repeatedly fumbling navigation or usage of the
issue-tracking workflow beyond what's written here, update this file rather
than just working around the gap. For general repo/code conventions, update
`helion-conventions` instead — keep the two separated by scope.
