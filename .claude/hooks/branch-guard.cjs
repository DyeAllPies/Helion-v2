// PreToolUse guard: blocks an Edit/Write onto one of helion-v2's integration
// branches. helion-v2-conventions states the rule in prose — "integration
// branches changes land *on*, not a workspace to edit in place" — and records
// the near-miss it did not prevent: a 2026-06 session caught itself mid-edit
// still on `oxidation` for #87, with that instruction in context. That is the
// mechanical-obligation criterion from skill-maintenance, so it is a hook now
// (issue #73).
//
// This is deliberately NOT the same shape as bioavanced-v2's branch-guard,
// which filters checkout/push *destinations* against an allowlist. helion-v2
// has two integration branches (`dev` for the Go backlog, `oxidation` for the
// Rust rewrite) and both are legitimate checkout targets — work *lands* on
// them. What is illegitimate is *editing while standing on one*. So the guard
// keys on the branch at HEAD, not on where a git command points, and the
// matcher is Edit|Write|NotebookEdit rather than Bash.
//
// Work branches are unrestricted by design. helion-v2-conventions allows
// `issue-<N>-<slug>`, `rust-<N>-<slug>`, and an otherwise-descriptive
// `<verb>-<slug>` for non-issue work — that last form has no enumerable
// shape, so an allowlist of work-branch names is not writable. Blocking the
// three known-protected names and permitting everything else is the only
// version of this rule that does not misfire on legitimate branches.
//
// Coverage, stated honestly:
//  - Only Edit/Write/NotebookEdit. A file written via a Bash heredoc or
//    `Set-Content` on an integration branch is NOT caught. junction-write-
//    guard.cjs covers Bash for its own concern; this one does not, because
//    matching "writes a file" across arbitrary shell is not something text-
//    matching does honestly. The prose rule is still the rule.
//  - Writes to paths outside the repo (scratchpad, another project) are
//    allowed — the branch has no bearing on them.
//  - `git push` to `main` is not matched here. helion-v2-conventions makes
//    that an ask-every-time step; that is judgment, not a non-negotiable.
const { execSync } = require('child_process');
const path = require('path');

// The branches changes land on, never in. `main` included: pushing it ships.
const PROTECTED = new Set(['main', 'dev', 'oxidation']);

let raw = '';
process.stdin.on('data', (chunk) => (raw += chunk));
process.stdin.on('end', () => {
  let filePath = '';
  try {
    filePath = String(JSON.parse(raw).tool_input.file_path || '');
  } catch (e) {
    process.exit(0);
  }
  if (!filePath) {
    process.exit(0);
  }

  let branch = '';
  let repoRoot = '';
  try {
    const opts = { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] };
    branch = execSync('git rev-parse --abbrev-ref HEAD', opts).trim();
    repoRoot = execSync('git rev-parse --show-toplevel', opts).trim();
  } catch (e) {
    // Not a git repo, or git unavailable — nothing to assert.
    process.exit(0);
  }

  if (!PROTECTED.has(branch)) {
    process.exit(0);
  }

  // Only files inside this repo are governed by this repo's branch.
  const rel = path.relative(path.resolve(repoRoot), path.resolve(filePath));
  if (rel.startsWith('..') || path.isAbsolute(rel)) {
    process.exit(0);
  }

  console.log(
    JSON.stringify({
      decision: 'block',
      reason:
        `Blocked: you are on \`${branch}\`, which is an integration branch — ` +
        'per helion-v2-conventions it is a branch changes land *on*, not a ' +
        'workspace to edit in place. This applies to doc-only and ' +
        'skill-authoring sessions with no tracked issue, not just code.\n\n' +
        'Create the work branch first, then re-apply this edit — the ' +
        'uncommitted diff carries over, so nothing is lost if you have ' +
        'already started. Naming: `issue-<N>-<slug>` for Go work tied to an ' +
        'issue, `rust-<N>-<slug>` for rust-rewrite work, otherwise a ' +
        'descriptive `<verb>-<slug>`.\n\n' +
        'This hook only sees Edit/Write/NotebookEdit — routing the same write ' +
        'through Bash is not permission to take it.',
    })
  );
  process.exit(0);
});
