#!/usr/bin/env bash
# scripts/rust-docker-check.sh
#
# Windows-session substitute for a native `cargo build/clippy/test` on
# crates that can't compile on Windows — either genuinely Unix-gated
# (tokio::net UnixListener/UnixStream) or pulled into an openssl-sys build
# script transitively (webauthn-rs, sqlx). See helion-rust-rewrite's
# gotchas.md for both triggers. This is a per-issue tool, not the
# end-of-rewrite `make test-rust-docker` gate — run it as often as needed
# to verify a single crate/change.
#
# Unlike the ad-hoc `docker run` commands sessions had been improvising
# (see gotchas.md history), this script caches BOTH the cargo registry
# and the build's target/ directory in Docker-managed named volumes,
# not the bind-mounted repo. That means:
#   - No re-downloading the dependency graph every invocation.
#   - No re-compiling every dependency from scratch every invocation —
#     target/ persists across issues in a checkout, giving real incremental
#     builds.
#   - No need to `cargo clean` after every issue to keep the Windows host
#     disk from bloating (the old bind-mounted target/ triggered that) —
#     the target volume lives in Docker's own storage, which is already
#     covered by testing-conventions' end-of-session `docker builder
#     prune -f` housekeeping, not a per-issue `cargo clean`.
#
# The registry and git volumes stay shared across checkouts. The target
# volume is per checkout, named `helion-rust-target-<hash of the checkout
# path>`; override with HELION_RUST_TARGET_VOL. Why (#211): one shared
# target volume let a worktree run another worktree's test binary, since
# cargo fingerprints key on path and mtime and every tree mounts at /src
# (seen 2026-12-09: a run from helion-v2-wt-198 executed a test that exists
# only in wt-196). Disk cost: every worktree keeps its own full target/ in
# Docker storage (a whole workspace build per tree), and nothing prunes it
# when a worktree is deleted. Clean up with:
#   docker volume ls --filter name=helion-rust-target-
#   docker volume rm <name>
# The old shared `helion-rust-target` volume is orphaned and may be removed
# with `docker volume rm helion-rust-target`.
#
# Usage:
#   ./scripts/rust-docker-check.sh [cargo subcommand args...]
#   ./scripts/rust-docker-check.sh build -p helion-node -p helion-coordinator
#   ./scripts/rust-docker-check.sh clippy -p helion-api -- -D warnings
#   ./scripts/rust-docker-check.sh test -p helion-persistence
#
# HELION_RUST_DOCKER_ARGS (empty by default) holds extra `docker run`
# arguments, split on whitespace, e.g. '--gpus all' or '-e NAME'. The cargo
# arguments are pasted into a shell command: keep them to simple words.
#
# With no args, runs build + clippy + test for the whole workspace: the
# stages of test-rust-docker.sh, but cached, and with --keep-going (build,
# clippy) and --no-fail-fast (test) so one run reports every crate. `cargo
# test` has no stable --keep-going, so a test target that does not compile
# still stops the test stage. A failing stage stops the later ones.
#
# Output:
#   Each run writes its full logs to its own directory under
#   .tmp/rust-docker-check/ in the checkout (build.log, clippy.log, test.log;
#   cargo.log when arguments are given). The path is printed at the start.
#   The logs are written as the stage runs, so a slow or hung stage can be
#   followed with `tail -f`. stdout holds only a summary of each stage: the
#   exit code, the failed tests and first error lines, and the log's tail.
#   Run directories accumulate and may be deleted at any time.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BASE_IMAGE="helion-rust-dev-base:latest"
REGISTRY_VOL="helion-cargo-registry"
GIT_VOL="helion-cargo-git"

# Per-checkout target volume name: helion-rust-target-<12 chars of a hash of
# the checkout path>. Prints the name on stdout.
target_vol_for() {
  local h=""
  if command -v sha256sum >/dev/null 2>&1; then
    h="$(printf '%s' "$1" | sha256sum | cut -d' ' -f1 | cut -c1-12)" || h=""
  elif command -v shasum >/dev/null 2>&1; then
    h="$(printf '%s' "$1" | shasum -a 256 | cut -d' ' -f1 | cut -c1-12)" || h=""
  elif command -v cksum >/dev/null 2>&1; then
    h="$(printf '%s' "$1" | cksum | cut -d' ' -f1 | cut -c1-12)" || h=""
  fi
  if [ -z "$h" ]; then
    echo "FAIL: no hash tool (sha256sum, shasum or cksum) to name the per-checkout target volume; set HELION_RUST_TARGET_VOL." >&2
    exit 1
  fi
  printf 'helion-rust-target-%s\n' "$h"
}

if [ -n "${HELION_RUST_TARGET_VOL:-}" ]; then
  TARGET_VOL="$HELION_RUST_TARGET_VOL"
  if ! [[ "$TARGET_VOL" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]]; then
    echo "FAIL: HELION_RUST_TARGET_VOL='$TARGET_VOL' is not a valid Docker volume name ([A-Za-z0-9][A-Za-z0-9_.-]*)." >&2
    exit 1
  fi
else
  TARGET_VOL="$(target_vol_for "$ROOT_DIR")"
fi

if ! command -v docker >/dev/null 2>&1; then
  echo "FAIL: Docker is required for this Windows-session Linux verification build." >&2
  exit 1
fi

if ! docker info >/dev/null 2>&1; then
  echo "FAIL: Docker daemon isn't running (docker info failed). Start Docker Desktop first." >&2
  exit 1
fi

# Build the pre-baked base image once; rebuild only if Dockerfile.rust-dev-base
# changed (docker build is a no-op cache hit otherwise, ~1s).
echo "==> Ensuring $BASE_IMAGE is up to date"
docker build -q -f "$ROOT_DIR/Dockerfile.rust-dev-base" -t "$BASE_IMAGE" "$ROOT_DIR" >/dev/null

# `cargo test` has no stable --keep-going, so a test target that does not
# compile still stops the test stage.
CMD="cargo build --workspace --keep-going"
CLIPPY_CMD="cargo clippy --workspace --all-targets --keep-going -- -D warnings"
TEST_CMD="cargo test --workspace --no-fail-fast"
BUILD_LOG="build"
if [ "$#" -gt 0 ]; then
  CMD="cargo $*"
  BUILD_LOG="cargo"
  CLIPPY_CMD=""
  TEST_CMD=""
fi

# One directory per run: no stale or shared log. Made on the host, so a Linux
# user owns it.
RUN_REL=".tmp/rust-docker-check/$(date +%Y%m%d-%H%M%S)-$$"
mkdir -p "$ROOT_DIR/$RUN_REL"
LOG_HOST="$(cygpath -m "$ROOT_DIR/$RUN_REL" 2>/dev/null || printf '%s' "$ROOT_DIR/$RUN_REL")"
echo "==> Full logs: $LOG_HOST"

# Runs inside the container. A quoted heredoc, so nothing in it needs escaping
# for the `bash -c "..."` string it is interpolated into.
summarize_fn="$(cat <<'SUMMARY'
summarize() {  # log file, exit code
  if [ "$2" -ne 0 ]; then
    echo '--- failed tests ---'
    # All of them, no line-number prefix: readers of cargo output match these at column 0.
    grep -a -E '^test .* \.\.\. FAILED$' "$1"
    echo '--- error, panic and result lines (first 40) ---'
    grep -a -n -E '^error|panicked at|^test result: FAILED' "$1" | head -n 40
  fi
  echo "--- last 20 of $(wc -l < "$1") lines of $1 ---"
  tail -n 20 "$1"
}
SUMMARY
)"

echo "==> Running in Docker ($BASE_IMAGE), registry+git shared, target volume $TARGET_VOL"
read -r -a EXTRA_ARGS <<< "${HELION_RUST_DOCKER_ARGS:-}"
MSYS_NO_PATHCONV=1 docker run --rm \
  ${EXTRA_ARGS[@]+"${EXTRA_ARGS[@]}"} \
  -v "$ROOT_DIR":/src \
  -v "$REGISTRY_VOL":/usr/local/cargo/registry \
  -v "$GIT_VOL":/usr/local/cargo/git \
  -v "$TARGET_VOL":/cargo-target \
  -e CARGO_TARGET_DIR=/cargo-target \
  -w //src \
  "$BASE_IMAGE" \
  bash -c "
    set -uo pipefail
    $summarize_fn
    $CMD > $RUN_REL/$BUILD_LOG.log 2>&1 && BUILD_EXIT=0 || BUILD_EXIT=\$?
    echo BUILD_EXIT=\$BUILD_EXIT
    summarize $RUN_REL/$BUILD_LOG.log \$BUILD_EXIT
    if [ \$BUILD_EXIT -ne 0 ]; then exit \$BUILD_EXIT; fi
    if [ -n '$CLIPPY_CMD' ]; then
      $CLIPPY_CMD > $RUN_REL/clippy.log 2>&1 && CLIPPY_EXIT=0 || CLIPPY_EXIT=\$?
      echo CLIPPY_EXIT=\$CLIPPY_EXIT
      summarize $RUN_REL/clippy.log \$CLIPPY_EXIT
      if [ \$CLIPPY_EXIT -ne 0 ]; then exit \$CLIPPY_EXIT; fi
    fi
    if [ -n '$TEST_CMD' ]; then
      $TEST_CMD > $RUN_REL/test.log 2>&1 && TEST_EXIT=0 || TEST_EXIT=\$?
      echo TEST_EXIT=\$TEST_EXIT
      summarize $RUN_REL/test.log \$TEST_EXIT
      if [ \$TEST_EXIT -ne 0 ]; then exit \$TEST_EXIT; fi
    fi
  "
