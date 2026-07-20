# Handoff — 2026-07-20

## Repo state

- Branch: `oxidation`, up to date with `origin/oxidation` (pushed, commit
  `149cb8b`). No pending merges or unpushed work. Scratch branch
  `rust-122-ci-flip` was merged `--no-ff` and deleted.
- Working tree clean.

## What happened this session

Picked up #122 (flip CI to Rust-only) via the `rust-rewrite` skill. Its
blocking sub-issues (#127-131, #133, #137, #139) were confirmed closed,
so it looked ready — it wasn't. Verification (not implementation) was
the actual work:

- Read the Rust coordinator's source directly and confirmed the full
  REST surface (every router the non-ML Playwright suite needs) is
  mounted behind real TLS, and its env-var contract matches
  `docker-compose.e2e.yml`'s coordinator service, except two harmless
  no-ops (`HELION_SCHEDULER`, `HELION_EXTRA_SANS` — see #160, #157).
- Attempted a live bring-up (scratch compose overlay, since removed) and
  hit a real, previously-unexercised bug on the first try: `S3Store`
  panicked without `aws_config::BehaviorVersion::latest()` set. Fixed,
  clippy+test verified via `scripts/rust-docker-check.sh`, merged as
  part of **#158 (closed)**.
- Did **not** complete a live Playwright run — the session made several
  process mistakes along the way (over-delegating to agents, running
  full Docker rebuilds instead of the cheap cached script, asserting
  unverified claims about build caching) that the user had to interrupt
  repeatedly. Full retrospective filed in the skills-pack repo
  (`dyeallpies-skills-pack#42`, `#45`, `#46`).

## What's next (explicitly, not guessed)

The user did not name a specific next issue to pick up next session.
Do not treat this as "none queued" by default, though — the dependency
chain below is real and self-evident from this session's findings:

- **#161** (swap E2E node1/node2 to `Dockerfile.node-full-rust`) blocks
- **#159** (run the actual 11-spec non-ML Playwright suite against the
  live all-Rust stack) blocks
- **#122** itself (the CI-flip edit to `.github/workflows/ci.yml`)

**#157** (security review: hardcoded mTLS `domain_name` + dead
`HELION_EXTRA_SANS`) needs a human decision before any of the above
ships to `main` — it's not code-blocking, but it's a real open question.

**#160** (dead `HELION_SCHEDULER` env var) is independent, low-priority,
not blocking anything.

## Conventions/lessons this session surfaced (already fixed in skills, not repeated here)

- `rust-rewrite`'s "leave the full suite out" gate needs to be treated
  as a hard rule even when Docker is on — a full Playwright/E2E
  Docker-compose run is not the cheap per-issue check. Use
  `scripts/rust-docker-check.sh` (cached named volumes) for
  compile/clippy/test signal first.
- Don't edit skills-pack files directly from a consuming repo's
  session — file an issue in `dyeallpies-skills-pack` instead (see
  `#43`, `#44`).
- New helion-v2 issues get `deferred` + a priority label; do **not**
  also run `gh project item-add 4` — that step is being removed from
  the wrap-up overlay (`dyeallpies-skills-pack#47`).
