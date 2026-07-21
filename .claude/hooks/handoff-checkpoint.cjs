// Stop/PreCompact checkpoint: mechanically enforces wrap-up's "Session
// handoff" obligation. Scans the transcript for issue-resolution activity this
// session (`gh issue close`, `gh pr merge`). If found and no Write/Edit
// touched a handoff note, Stop is blocked with a reminder; PreCompact (which
// can't block) gets the same text as plain context. Same family as
// wrapup-checkpoint.cjs, session-cleanup-checkpoint.cjs and
// push-wrapup-checkpoint.cjs.
//
// Adapted from the pack's own profile, with one deliberate difference
// (issue #87). The pack writes a single repo-root HANDOFF.md because its
// sessions are serial. helion-v2 runs two tracks in parallel — `dev` for the
// Go backlog, `oxidation` for the Rust rewrite — and one overwritten root file
// would serialise two histories that are not serial: the note an oxidation
// session leaves is actively misleading to the next dev one. So the note is
// **per track**: HANDOFF-dev.md and HANDOFF-oxidation.md at the repo root.
//
// Track detection, cheapest-first:
//  1. HEAD is `dev` or `oxidation` -> that track.
//  2. Otherwise HEAD is a work branch; ask which integration branch it
//     descends from with `git merge-base --is-ancestor`. oxidation is checked
//     first because it was split off *from* dev, so an oxidation work branch
//     is a descendant of both and dev-first would misfile every one of them.
//  3. Neither (detached, unrelated, git unavailable) -> exit silently. A hook
//     that guesses a filename wrong is worse than one that says nothing.
//
// Coverage, stated honestly:
//  - The "already handled" check accepts a write to *either* HANDOFF-*.md,
//    not just the detected one. Detection is a heuristic; refusing to
//    acknowledge a note the session deliberately filed under the other track
//    would be the hook overriding a human call.
//  - Detection is text-matching on serialized Bash tool_input commands, the
//    same pragmatic tradeoff the sibling checkpoints make. A close/merge
//    merely *discussed* in prose doesn't fire (anchored to `"command":"`).
//  - A session that closed nothing exits silently; a false fire costs one
//    reminder.
const fs = require('fs');
const { execSync } = require('child_process');

const TRACKS = ['oxidation', 'dev']; // order matters — see header, step 2.

function detectTrack() {
  const opts = { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] };
  let branch;
  try {
    branch = execSync('git rev-parse --abbrev-ref HEAD', opts).trim();
  } catch (e) {
    return null;
  }
  if (TRACKS.includes(branch)) {
    return branch;
  }
  for (const track of TRACKS) {
    try {
      execSync(`git merge-base --is-ancestor ${track} HEAD`, opts);
      return track;
    } catch (e) {
      // Not a descendant of this track (or the ref doesn't exist) — try next.
    }
  }
  return null;
}

let raw = '';
process.stdin.on('data', (chunk) => (raw += chunk));
process.stdin.on('end', () => {
  let input;
  try {
    input = JSON.parse(raw);
  } catch (e) {
    process.exit(0);
  }

  // A blocked Stop re-fires the hook with stop_hook_active=true; letting that
  // pass is what prevents an infinite block loop.
  if (input.stop_hook_active) {
    process.exit(0);
  }

  let transcript = '';
  try {
    transcript = fs.readFileSync(input.transcript_path, 'utf8');
  } catch (e) {
    process.exit(0);
  }

  const resolutionActivity =
    /"command":"[^"]*gh\s+issue\s+close\b/.test(transcript) ||
    /"command":"[^"]*gh\s+pr\s+merge\b/.test(transcript);

  if (!resolutionActivity) {
    process.exit(0);
  }

  // Already handled this session: a Write/Edit onto any track's note.
  if (/"file_path":\s*"[^"]*HANDOFF-[A-Za-z0-9._-]+\.md"/.test(transcript)) {
    process.exit(0);
  }

  const track = detectTrack();
  if (!track) {
    process.exit(0);
  }
  const file = `HANDOFF-${track}.md`;

  const reason =
    '(Nothing failed — this is the session-handoff checkpoint.) This session ' +
    `closed an issue or merged a PR but never rotated \`${file}\`. Per the ` +
    'wrap-up skill\'s "Session handoff" section: overwrite it (one fresh ' +
    'file, not an accumulating log) with the repo state as of now, the next ' +
    'issue ONLY if the user explicitly named one (otherwise "none queued"), ' +
    'dependency notes, and the conventions observed.\n\n' +
    `helion-v2 keeps one note per track — \`${file}\` is the one for the ` +
    'branch you are on. Do NOT fold the other track\'s state into it; a ' +
    '`dev` session reading an `oxidation` note is the failure this split ' +
    'exists to prevent. If this session genuinely belongs to the other ' +
    'track, write that file instead and this check will pass.\n\n' +
    'The handoff notes are tracked — commit the rotation. Write it NOW, ' +
    'before the final summary.';

  if (input.hook_event_name === 'Stop') {
    console.log(JSON.stringify({ decision: 'block', reason }));
  } else {
    console.log(reason);
  }
  process.exit(0);
});
