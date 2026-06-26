---
name: wrap-up
description: Final step for any task that invoked another Helion skill — actively hunt for and surface workflow friction (anything that didn't go smoothly) before reporting completion, without waiting to be asked. This is a friction audit, not a balanced wrap-up; the default expectation per finding is negative, and positives are the exception worth noting, not the other way round. Other skills (resolve-issue, ship-dev, helion-conventions, etc.) should reference this skill in their own "wrapping up" section rather than duplicating its instructions.
---

# Wrap up

The problem this exists to fix: skills accumulate friction over a session
(a step that didn't match what the skill promised, a permission denial that
blocked a documented default, an instruction that turned out ambiguous or
wrong) and that friction gets *noticed* in the moment but doesn't make it
into the final report unless the user happens to ask "anything worth
flagging?" afterward. By then it's a reconstruction from memory instead of
a live observation. This skill exists so the question gets asked every
time, by the workflow itself, not by the user remembering to ask it.

## When this runs

Any skill whose own "wrapping up" / "session end" section says "see
`wrap-up`" should trigger this before that skill's task is reported as
done. Don't wait for the user to ask "how did that go?" — run this
unprompted, as part of finishing the task.

## What to do

This is an audit for friction, not a status checklist. Go in assuming
something rubbed wrong somewhere — a session that produces "nothing to
report" on every run is a sign this step is being rubber-stamped, not that
the workflow is flawless. Before writing the final summary, actually
reconstruct the session step by step and interrogate each of the following
— don't settle for whatever surfaces in the first second of thinking about
it:

1. **Did anything in the skill's instructions not match what actually
   happened?** A step that assumed a file/branch/state that didn't exist, a
   command that needed different syntax than documented, a sequence that
   had to be reordered to work, a tool call that errored and needed a
   workaround.
2. **Did a permission/tool denial block a step the skill describes as
   normal or low-friction?** (e.g. a skill says "iterate freely" or "this is
   the expected default" about an action that then required explicit
   sign-off.) That's a mismatch between what the skill promises and what's
   actually enforced — worth surfacing even if you worked around it, since
   it'll recur for the next task that follows the same skill.
3. **Did you have to guess, assume, or make a judgment call the skill
   didn't cover?** If the gap is likely to recur, it's worth a line in the
   skill rather than re-guessing next time.
4. **Was any instruction in the skill stale** (referenced a file, branch,
   command, or state that's since changed)?
5. **Did you have to repeat yourself, retry, or work around a tool/agent
   misbehaving** (denial that cited stale context, a flaky command, an
   agent result that didn't match what it claimed to do)? These are
   friction even when a retry fixed it — the retry is the cost.
6. **Did the user have to correct you, redirect you, or step in with a
   decision the skill should have let you make on your own?** That's a gap
   in the skill's coverage, not just a one-off.
7. **Did any commit message, PR description, or close comment you wrote
   this session contain deferral language without a matching tracking
   issue?** Re-read your own write-ups (not just your memory of them) for
   phrases like "out of scope," "future issue," "left for," "deferred to,"
   "revisit when" — then check whether an issue actually exists for each
   one (`gh issue list` / `gh issue view`). Issue #21 (2026-06) shipped
   with exactly this gap — a close comment deferred two of three proposed
   designs to "a future issue" that was never filed, and it took the user
   spotting the phrase to catch it. Don't rely on the user catching it
   again; this is the check that's supposed to catch it first.

Only after exhausting the above: did anything work unusually smoothly
enough that it's worth confirming as the right approach going forward?
This is the exception slot, not a second checklist of equal weight — don't
pad the report with routine successes to balance out the negatives.

## How to report it

State findings plainly in the final response to the user — don't bury them
in a footnote or wait for a follow-up question. A short paragraph or a
couple of bullets is enough; this is not a separate document. If, after
genuinely going through section 1-6 above, nothing held up, say so in one
line ("no friction this session") — but treat that as the rare outcome,
not the default phrasing you reach for to skip the audit.

If a finding points at a concrete, durable fix (a skill's wording is wrong,
a step is missing, a documented default doesn't match enforcement), say
that explicitly and offer to make the edit — don't just describe the
problem and leave it for later. Past sessions losing track of skill drift
is exactly the failure mode this skill exists to prevent.

## What this is not

- Not a place to re-litigate decisions the user already made in this
  session.
- Not a request for permission to do more work — if the fix is small and
  in-scope (editing the skill file itself), just do it and say so; if it's
  bigger, flag it and ask.
- Not a substitute for the task's own summary (changed files, tests, issue
  status). This is an addendum after that, not a replacement for it.

## Maintaining this skill

If you find this skill itself producing noise (flagging trivial things) or
silence (skills keep drifting without it catching anything), fix this file
directly — it's meant to stay sharp, not become a rubber-stamp step.
