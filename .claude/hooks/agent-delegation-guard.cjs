// PreToolUse guard on the Agent tool for helion-v2. Adapted from
// bioavanced-v2's guard; see issue #61 (skills-pack) for why helion-v2
// needed its own.
//
// #56 recorded an Agent call made in a *helion-v2* session without the
// mandatory Skill(agent-delegation) pre-check. Dennis' follow-up is the
// reason this file exists: "this is not the first time an agent got
// summoned arbitrarily/without the mandatory pre-check being followed. A
// soft 'mandatory pre-check' instruction embedded in a skill description
// is apparently not enough of a gate on its own." bioavanced-v2 already
// had a mechanical backstop; the project where the incident actually
// happened had no assets/ directory at all.
//
// Two blocked shapes:
//
// 1. A brief instructing a subagent to run `gh issue` create/edit/close/
//    comment itself. Issue filing stays with the primary session after it
//    reviews the report — see agent-delegation.
// 2. A large fan-out (N>=8 independent items) to any agent type.
//
// On (2), note the difference from bioavanced-v2: that project has a
// mechanically contained `test-writer` leaf agent, so its guard exempts
// it. **helion-v2 has no contained agent type yet**, so containedTypes is
// deliberately empty and every large fan-out is blocked. That is the
// correct posture rather than an oversight — with no contained target,
// there is no agent type a large fan-out can safely go to. If a contained
// leaf agent is later added under assets/agents/ with a Bash guard, add
// its name here in the same commit.
//
// helion-v2 has its own reason to distrust delegated work: the 2026-07
// oxidation session (#120) whose background agent reported green clippy/
// tests on a crate that did not compile at all — 5 real errors. See
// helion-v2-conventions, "Verifying delegated (subagent) work".
//
// 3. An Agent call made without `Skill(agent-delegation)` ever being
//    invoked this session — the "agent lock" from issue #71, which is
//    Dennis' follow-up above taken to its conclusion. Note this is the
//    project where #56's incident actually happened, so this check is the
//    direct fix for it rather than a generalisation.
//
// #71 asked whether a lock was even expressible: a PreToolUse hook sees
// the tool call, not which skill is "driving," so there is no "current
// skill" to check. Answer, verified: **it does not need one.** The
// PreToolUse payload carries `transcript_path`, so the check becomes a
// *session-ordering* one — the technique wrapup-checkpoint.cjs already
// uses — and this stays one more hook in this family rather than the
// pack-wide architectural change #61 assumed.
//
// Known residual, deliberate: one invocation anywhere in the transcript
// satisfies the check. Stricter — "invoked since the last Agent call" —
// was rejected because a legitimate 2-4 agent delegation episode would
// then need a re-invocation between each launch, making the correct
// workflow the noisy one. This closes the failure that actually happened
// (an agent summoned with no pre-check at all).
//
// Coverage, stated honestly (#76, applying #72's standard). The three
// checks do NOT have the same strength, so they do not get the same claim:
//
// - **The agent lock (3) is exact.** Verified against the harness tool
//   surface: `Agent` is the only tool that spawns a subagent. `SendMessage`
//   cannot — it addresses an agent by name or `agentId` and resumes it from
//   its transcript, so every agent it can reach already came through a
//   gated `Agent` call. `isolation: worktree|remote` and
//   `subagent_type: fork` are parameters of `Agent`, not separate paths.
//   So the matcher covers the whole spawn surface and "no bypass" is
//   literally true. Residual, out of scope by construction: a scheduled
//   cloud agent (CronCreate / the `schedule` skill) runs in a *different*
//   session, which a session-ordering lock cannot and should not gate.
// - **The gh-mutation check (1) is a heuristic.** It matches the literal
//   string `gh issue <verb>` in the brief. "File the issues you find",
//   "open a ticket per finding", or an agent that decides to file on its
//   own initiative all slip past.
// - **The fan-out check (2) is a heuristic.** It needs a literal digit
//   adjacent to a noun from a fixed list. "eight-ish files", "each of the
//   failing modules", or a spelled-out number all slip past.
//
// The two heuristics' messages therefore say the *rule* is
// agent-delegation and this hook is only its mechanical backstop — do not
// reword them into a "no bypass" claim their matchers cannot honour. Only
// the lock keeps that claim, on the recorded grounds above.
const fs = require('fs');

let raw = '';
process.stdin.on('data', (chunk) => (raw += chunk));
process.stdin.on('end', () => {
  let input;
  try {
    input = JSON.parse(raw);
  } catch (e) {
    process.exit(0);
  }

  const toolInput = input.tool_input || {};
  const prompt = String(toolInput.prompt || '');
  const subagentType = String(toolInput.subagent_type || '');

  const ghMutation = /\bgh\s+issue\s+(create|edit|close|comment|reopen)\b/i;
  if (ghMutation.test(prompt)) {
    console.log(
      JSON.stringify({
        decision: 'block',
        reason:
          'Blocked: this brief instructs the subagent to run `gh issue ' +
          'create`/edit/close/comment itself. Issue filing stays with the ' +
          'primary session — have the agent report findings back in its ' +
          'final message, then file with `gh issue create` yourself after ' +
          'reviewing them (see the agent-delegation skill: "findings ' +
          'reported back are yours to triage and file").\n\n' +
          'Rephrasing the brief so it stops naming `gh issue` is not the ' +
          'workaround: this matcher is a heuristic over the brief text, so ' +
          'a delegated filing instruction will get past it — and getting ' +
          'past it breaks the rule just the same. agent-delegation is the ' +
          'rule; this hook is only its mechanical backstop.',
      })
    );
    process.exit(0);
  }

  // The agent lock (#71). Read the transcript rather than trusting prose.
  // Unreadable transcript → let it through rather than block blind, same
  // failure posture as the JSON parse above.
  let transcript = null;
  try {
    transcript = fs.readFileSync(input.transcript_path, 'utf8');
  } catch (e) {
    transcript = null;
  }
  if (
    transcript !== null &&
    !/"name":\s*"Skill"[\s\S]{0,300}?"skill":\s*"agent-delegation"/.test(
      transcript
    )
  ) {
    console.log(
      JSON.stringify({
        decision: 'block',
        reason:
          'Blocked: the `agent-delegation` skill was never invoked this ' +
          'session, and it is the mandatory pre-check before any Agent ' +
          'call — it decides which agent type fits, what the brief may and ' +
          'may not delegate, and how the findings get verified and filed. ' +
          'A prose "mandatory pre-check" was skipped in this very project ' +
          '(issue #56), which is why it is a hook now.\n\n' +
          'Invoke the agent-delegation skill via the Skill tool, then ' +
          'retry this Agent call. A fresh Skill call is the invocation — ' +
          'having read its text before, or reconstructing its checklist ' +
          'from memory, does not count. This guard is a hard block, no ' +
          'bypass; the correct alternative is one tool call away.',
      })
    );
    process.exit(0);
  }

  // helion-v2 has no mechanically contained agent type — see header.
  const containedTypes = new Set([]);
  if (!containedTypes.has(subagentType)) {
    const batchMatch = prompt.match(
      /\b(\d+)\s+(failing\s+)?(files|tests|test files|issues|items|slices|modules|routes|crates|packages)\b/i
    );
    const count = batchMatch ? parseInt(batchMatch[1], 10) : 0;
    if (count >= 8) {
      console.log(
        JSON.stringify({
          decision: 'block',
          reason:
            `Blocked: this brief fans out ~${count} independent items to a ` +
            `single \`${subagentType || 'unspecified'}\` agent. That agent ` +
            'type has unrestricted tools (including its own Agent tool) and ' +
            'can spawn further ungoverned sub-agents.\n\n' +
            'helion-v2 has no mechanically contained leaf-agent type, so ' +
            'there is no safe target for a fan-out this size — this is a ' +
            'block, not a redirect. Either split the work into 2-4 slices ' +
            'you brief and verify individually, or do it directly. Invoke ' +
            'the agent-delegation skill first either way (that pre-check is ' +
            'exactly what was skipped in the incident this guard closes).\n\n' +
            'Whatever a subagent reports, re-run the build/lint/test ' +
            'commands yourself before acting on it — see ' +
            'helion-v2-conventions, "Verifying delegated (subagent) work".' +
            '\n\nRewording the brief so it stops naming a count is not the ' +
            'workaround: this matcher needs a literal digit next to a noun ' +
            'it recognises, so "eight-ish files" or "each failing module" ' +
            'gets past it — and getting past it breaks the rule just the ' +
            'same. agent-delegation is the rule; this hook is only its ' +
            'mechanical backstop.',
        })
      );
      process.exit(0);
    }
  }

  process.exit(0);
});
