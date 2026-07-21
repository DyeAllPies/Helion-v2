// PostToolUse checkpoint: fires after a `git push` that ends an iteration,
// reminding the session to invoke wrap-up before drafting any summary
// (issue #73). Adapted from bioavanced-v2's hook of the same name, which was
// scoped down after firing twice per iteration: the intermediate work-branch
// push and the integration-branch push both matched, and only the second one
// actually ends the iteration.
//
// The helion-v2 difference is the branch vocabulary. Work branches here are
// `issue-<N>-<slug>` and `rust-<N>-<slug>` (helion-v2-conventions), and there
// are *two* integration branches — `dev` for the Go backlog, `oxidation` for
// the Rust rewrite — where bioavanced-v2 has one. A push naming only a work
// branch is skipped; a push naming `dev`, `oxidation`, or `main` fires, as
// does a bare `git push` with no branch argument, which cannot be resolved
// here.
//
// Non-issue work uses a descriptive `<verb>-<slug>` branch with no enumerable
// shape, so those pushes fire too. That is the fail-safe direction: an extra
// reminder costs one paragraph, a missed wrap-up costs the friction audit and
// the HANDOFF rotation.
let raw = '';
process.stdin.on('data', (chunk) => (raw += chunk));
process.stdin.on('end', () => {
  let command = '';
  try {
    command = String(JSON.parse(raw).tool_input.command || '');
  } catch (e) {
    process.exit(0);
  }

  // Anchored to command positions (start of command or after a separator) so a
  // `git push` merely mentioned inside a string/commit-message doesn't
  // false-fire (observed in bioavanced-v2 2026-07-03: fired on a printf whose
  // payload contained "git push"). Known residual: a string payload containing
  // a literal `&& git push` still matches — inherent to text-matching without
  // a shell parser. Acceptable: a false fire costs one self-explaining
  // reminder, nothing blocks.
  const pushMatch = /(^|\n|&&|\|\||;|\|)\s*git\s+(-\S+\s+)*push\b([^\n&|;]*)/.exec(command);
  if (!pushMatch) {
    process.exit(0);
  }

  const rest = pushMatch[3] || '';
  const targetsIntegrationOrMain = /\b(dev|oxidation|main)\b/.test(rest);
  const targetsOnlyWorkBranch =
    /\b(issue-\d+\S*|rust-\d+\S*)/.test(rest) && !targetsIntegrationOrMain;

  // Skip only when the push explicitly names a work branch and nothing else
  // (e.g. `git push -u origin issue-73-foo`, `git push origin --delete
  // rust-12-bar`). A bare `git push` (no branch arg) or one naming an
  // integration branch/main still fires.
  if (targetsOnlyWorkBranch) {
    process.exit(0);
  }

  console.log(
    JSON.stringify({
      decision: 'block',
      reason:
        '(The git push succeeded — this is a workflow checkpoint, not an error.) ' +
        'If this push ends an iteration or task: invoke the wrap-up skill via the ' +
        'Skill tool NOW, before drafting any summary. A fresh Skill call is required ' +
        'every time — having its text in context from earlier (or from a compact ' +
        'summary) is not an invocation, and reconstructing its checklist from memory ' +
        'does not count. If this push is mid-task (more slices coming), continue ' +
        'working; the requirement applies to the push that ends the task.',
    })
  );
  process.exit(0);
});
