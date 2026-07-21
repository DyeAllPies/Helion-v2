// PreToolUse guard: blocks a full-suite test run with no specific target,
// mid-iteration. resolve-issue's execution contract reserves full suites for
// the ship gate (`ship-integration-branch`, dev/oxidation overlays), and
// helion-v2-testing-conventions says the same in prose — per iteration, run
// the touched package's own tests. This is that rule's mechanical backstop
// (issue #73), the sibling of bioavanced-v2's guard of the same name.
//
// helion-v2 has four test runners rather than one, so this matches four
// shapes. Following #82's lesson, each is written to fail *safe*: a false
// block is loud and recoverable in one sentence, a missed block is neither.
//
//  1. `go test ... ./...` — the repo-wide target specifically. A targeted
//     `go test ./internal/<pkg>/...` is allowed by design; it is what
//     testing-conventions asks for per iteration. Includes `-race ./...`,
//     which testing-conventions separately records as *hanging* on Windows.
//  2. `cargo test` with no package/target selector. `-p`, `--package`,
//     `--test`, `--lib`, `--bin`, `--example`, or a trailing filter argument
//     all mark it targeted and allow it.
//  3. `ng test` with no `--include`. Unlike the others, `ng test`'s ordinary
//     invocation carries flags (`--watch=false --browsers=ChromeHeadless`),
//     so flags alone do not make it targeted — only `--include` does.
//  4. `playwright test` with no spec path. testing-conventions permits the
//     full run (3-4 min) *after* the individual specs pass; that is the
//     deliberate end-of-slice step this hook asks you to say out loud.
//
// Deliberately NOT matched, so the omissions are on the record:
//  - `make build-rust && HELION_RUNTIME=rust go test -tags rust ./...` — the
//    Rust-parity verification. The `./...` half matches rule 1, so it blocks;
//    that is intended, since testing-conventions frames it as real
//    verification, i.e. a deliberate step, not a per-iteration one.
//  - `go build ./...` / `go vet ./...` / `cargo clippy` — compile and lint,
//    not test runs. They are the cheap rung of resolve-issue's ladder and
//    should stay frictionless.
//  - CI entry points invoked as a whole (`make ci`, a workflow file). Same
//    call as bioavanced-v2's `build:ci`: a deliberate entry point, not a
//    per-iteration run.
//
// The block message says the *rule* belongs to the workflow skills and this
// hook is only its backstop; do not reword it into a "no bypass" claim, which
// the omissions above mean it cannot honour.
let raw = '';
process.stdin.on('data', (chunk) => (raw += chunk));
process.stdin.on('end', () => {
  let command = '';
  try {
    command = String(JSON.parse(raw).tool_input.command || '');
  } catch (e) {
    process.exit(0);
  }

  // Trailing context: end of command, a shell operator, or a redirect —
  // anything else means an argument was passed, i.e. a targeted run.
  const tail = '\\s*($|&&|\\|\\||;|\\||>)';
  // A run of flags, each optionally carrying a value.
  const flags = '((?:\\s+--?[A-Za-z][^\\s]*(?:[= ]\\S+)?)*)';

  // 1. `go test [flags] ./...` — the repo-wide package pattern, anywhere in
  //    the argument list, since flags may follow it.
  const goFullSuite = /\bgo\s+test\b[^\n&|;>]*\s\.\/\.\.\.(\s|$|&|\||;|>)/;

  // 2. `cargo test` with only flags after it. A package/target selector is a
  //    flag *with* a value, so those are excluded by name first.
  const cargoTargeted = /\bcargo\s+test\b[^\n&|;>]*\s(-p\b|--package\b|--test\b|--lib\b|--bin\b|--example\b)/;
  const cargoFullSuite = new RegExp(`\\bcargo\\s+test\\b${flags}${tail}`);

  // 3. `ng test` without `--include`. Flags are normal here, so only the
  //    explicit include marks it targeted.
  const ngTargeted = /\bng\s+test\b[^\n&|;>]*--include\b/;
  const ngFullSuite = new RegExp(`\\bng\\s+test\\b${flags}${tail}`);

  // 4. `playwright test` with only flags after it.
  const playwrightFullSuite = new RegExp(`\\bplaywright\\s+test\\b${flags}${tail}`);

  const hits = [
    goFullSuite.test(command) ? '`go test ./...` (repo-wide Go suite)' : null,
    !cargoTargeted.test(command) && cargoFullSuite.test(command)
      ? '`cargo test` with no `-p`/`--test`/filter (whole Rust workspace)'
      : null,
    !ngTargeted.test(command) && ngFullSuite.test(command)
      ? '`ng test` with no `--include` (whole Angular suite)'
      : null,
    playwrightFullSuite.test(command)
      ? '`playwright test` with no spec path (whole E2E suite)'
      : null,
  ].filter(Boolean);

  if (hits.length > 0) {
    console.log(
      JSON.stringify({
        decision: 'block',
        reason:
          `Blocked: this looks like a full-suite test run — ${hits[0]} — with ` +
          'no specific target. Per iteration, run only the touched ' +
          "component's own tests: `go test ./internal/<pkg>/...`, " +
          '`cargo test -p <crate>`, `ng test --include <spec>`, or a named ' +
          'playwright spec. Full suites belong to the ship gate ' +
          '(`ship-integration-branch`, dev/oxidation overlays).\n\n' +
          'If this genuinely is the ship gate, the end-of-slice full ' +
          'playwright run, or the `-tags rust` parity check, say so ' +
          'explicitly and ask Dennis before running it.\n\n' +
          'Note for `go test -race ./...` specifically: ' +
          'helion-v2-testing-conventions records it hanging mid-run on ' +
          'Windows more than once — prefer `-race` on the touched packages.\n\n' +
          'This matcher is not exhaustive (`go build ./...`, `cargo clippy`, ' +
          'and whole-CI entry points are deliberately unmatched), so finding ' +
          'another route in is not permission to take it. The workflow ' +
          "skills' full-suite-at-the-ship-gate rule is the rule; this hook " +
          'is only its mechanical backstop.',
      })
    );
  }
  process.exit(0);
});
