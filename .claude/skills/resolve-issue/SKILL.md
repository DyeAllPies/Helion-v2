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
   sessions. A branch that already has commits resolving an issue may mean
   that issue is effectively done but never closed out — check before
   re-doing the work (see "Keeping the issue accurate" below).
4. `gh issue view <N>` to read the actual issue body before starting —
   issue descriptions in this repo are detailed (context, why-deferred,
   revisit trigger) and usually point at the originating feature doc.

## Doing the work

- Branch per issue (or per logical group of tightly related issues):
  `issue-<N>-<short-slug>` (e.g. `issue-10-event-driven-dag`).
- Follow `helion-conventions` for code structure and testing discipline.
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

If you're ever unsure whether to close — e.g. the request was ambiguous
("update the issues") — ask rather than guessing; closing is a visible,
somewhat-hard-to-reverse action on a shared system.

## Wrapping up a session

- Push the branch (`git push -u origin <branch>`) once the issue's tests pass
  and the build is clean.
- Don't merge to main or open a PR unless asked — but per above, do close
  the issue and make sure the pending-merge is tracked somewhere.
- Report back: which issue(s), what changed (file:line references), what
  tests were added/passed, issue close/comment status, and what's still
  open (merge decision, remaining issues by priority).

## Maintaining this skill

If you find yourself repeatedly fumbling navigation or usage of the
issue-tracking workflow beyond what's written here, update this file rather
than just working around the gap. For general repo/code conventions, update
`helion-conventions` instead — keep the two separated by scope.
