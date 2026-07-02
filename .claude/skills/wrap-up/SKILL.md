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
unprompted, as part of finishing the task. **Treat "I'm about to write my
final summary to the user" as the trigger, not "did I remember to check
whether some skill mentioned wrap-up."** A 2026-07 session merged and
closed a rust-rewrite issue, went straight to a completion summary, and
only ran this audit after the user separately pushed back on where a
lesson had been recorded — the merge/close sequence never re-surfaced the
"see wrap-up" instruction at the point it mattered. If you catch yourself
composing a final "here's what I did" message for any task that touched
a skill this session, that's the cue to run this first, even if you don't
consciously recall the invoking skill's text saying so. Every skill-driven
task gets this audit, full stop — including when the answer turns out to be
"nothing to report" (see the rubber-stamp warning above): don't skip it
just because the task felt routine or small.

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
   this session list something as not done — as a promise or as a plain
   statement of fact — without a matching tracking issue?** Re-read your
   own write-ups (not just your memory of them) for phrases like "out of
   scope," "future issue," "left for," "deferred to," "revisit when," and
   also for plain enumerations like "Deferred: X, Y, Z" or "no Rust port
   exists yet for A/B/C" that don't explicitly promise a follow-up — those
   count too. **"It's not phrased as a promise" is not an exemption; a
   listed capability gap needs an issue whether or not you committed to
   filing one.** Then check whether an issue actually exists for each item
   (`gh issue list` / `gh issue view`, or a label/keyword search across
   both open and closed issues to rule out an existing one before filing a
   duplicate). Issue #21 (2026-06) shipped with exactly this gap — a close
   comment deferred two of three proposed designs to "a future issue" that
   was never filed. A 2026-07 session repeated the same failure in a new
   shape: #120's close comment enumerated ten deferred capabilities as
   flat fact ("Deferred... out of this issue's scope"), and the first pass
   of this exact audit still waved it off with "not a promise, so no
   gap" — caught only when the user asked "isn't that an issue?" directly.
   Don't rely on the user catching it either time; enumerate every item in
   your own deferred-list language and check each one, not just the ones
   phrased as commitments.
8. **Did the work touch or introduce anything security- or
   safety-relevant** — a new unauthenticated route, a relaxed validator, a
   secret that flows somewhere new, a rate limit that doesn't apply to a
   new path, a trust boundary crossed without the usual check? File an
   issue for it even when you're confident it's *correct* — "matches
   existing behavior elsewhere in the codebase" or "the route's own doc
   comment explains why" is not a substitute for a recorded decision.
   A 2026-07 session (#132) added an intentionally unauthenticated
   Prometheus scrape route, reasoned through why in a code comment, and
   moved on without filing anything — the user caught it afterward and it
   became #147. Don't wait to be asked "isn't that worth flagging?" a
   second time; treat every new or touched auth/authz/validation/secret-
   handling surface as something this checklist item makes you check
   before writing the final summary.

Only after exhausting the above: did anything work unusually smoothly
enough that it's worth confirming as the right approach going forward?
This is the exception slot, not a second checklist of equal weight — don't
pad the report with routine successes to balance out the negatives.

## A finding is not done until it has a destination

Every finding from 1-7 falls into one of two buckets, and "I mentioned it
in the wrap-up text" is not a valid resting place for either:

- **The skill's own text is wrong or missing something** (stale file path,
  a step that needs reordering, a judgement call the skill should have
  settled) → fix the skill file directly, per "What this is not" below.
- **The finding is about the codebase/product** — a missing capability, an
  architectural gap, a piece of infrastructure that turned out not to
  exist, something a future task will trip over again → **file a GitHub
  issue for it** (`gh issue create` + `gh project item-add 4 --owner
  DyeAllPies --url <issue-url>` — project number **4** ("Helion"), not a
  guess — see `helion-conventions`' "Issue tracking" section for the full
  mechanics — labeled `deferred` + a priority). A 2026-07 session guessed
  project `1` ("Lab Agile Planning", an unrelated board) instead of
  checking, boarded two issues there, and had to `gh project item-delete`
  them and re-add to `4` after noticing during this same audit step — if
  you don't already know the number, run `gh project list --owner
  DyeAllPies` rather than guessing. A sentence in
  the chat transcript is not discoverable by the next session; an issue on
  the board is. This applies even when you already fixed the gap inline as
  part of the current issue's own acceptance criteria — "I patched it" and
  "the next session can find out this was a gap" are different things, and
  a one-line issue ("X was missing until issue #N added it; flagging in
  case other call sites need the same fix") costs little.

**Auto-memory (the `type: feedback`/`project` files) is not a valid
destination for either bucket.** It's for facts about the user, the
project's state, or standing preferences — not for process lessons a
skill should have encoded. A 2026-07 session hit exactly this: a
background subagent's "tests pass" claim on the `helion-coordinator`
crate (#120) turned out false (5 real compile errors), and the general
process lesson — "verify a subagent's claimed success by re-running the
build yourself" — got written into the rust-rewrite status *memory*
file instead of into a skill, because `wrap-up` was never invoked after
the task finished (`helion-rust-rewrite`'s own "Wrapping up" section
calls for it, but nothing enforced it). The user had to catch the
misplacement and redirect it into `helion-conventions`. If you notice
yourself about to write a "takeaway" or "lesson learned" into a memory
file, that is itself the signal that you skipped this skill — stop, run
the audit above, and put the lesson in the skill it belongs to instead.
- A 2026-06 session resolving issue #44 noted in its wrap-up, as plain
  prose, that the coordinator had never wired an `artifacts.Store` into
  the API at all before that issue — a real architectural gap, not a
  skill-text problem — and then reported it as a finding instead of
  filing it. That finding evaporated with the chat. Don't repeat that:
  if you catch yourself writing "worth noting for future sessions" in the
  report, stop and file the issue before you write that sentence, not
  after.

## How to report it

State findings plainly in the final response to the user — don't bury them
in a footnote or wait for a follow-up question. A short paragraph or a
couple of bullets is enough; this is not a separate document. If, after
genuinely going through section 1-7 above, nothing held up, say so in one
line ("no friction this session") — but treat that as the rare outcome,
not the default phrasing you reach for to skip the audit. For each
finding, report both what you found *and* where it now lives (issue
number, or the skill edit you made) — a finding without a destination is
an incomplete report, not a complete one.

If a finding points at a concrete, durable fix (a skill's wording is wrong,
a step is missing, a documented default doesn't match enforcement), say
that explicitly and offer to make the edit — don't just describe the
problem and leave it for later. Past sessions losing track of skill drift
is exactly the failure mode this skill exists to prevent. If a finding
points at a codebase gap instead, file the issue per the section above —
don't substitute describing it for filing it.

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
