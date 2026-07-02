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
#     target/ persists across issues, giving real incremental builds.
#   - No need to `cargo clean` after every issue to keep the Windows host
#     disk from bloating (the old bind-mounted target/ triggered that) —
#     the target volume lives in Docker's own storage, which is already
#     covered by testing-conventions' end-of-session `docker builder
#     prune -f` housekeeping, not a per-issue `cargo clean`.
#
# Usage:
#   ./scripts/rust-docker-check.sh [cargo subcommand args...]
#   ./scripts/rust-docker-check.sh build -p helion-node -p helion-coordinator
#   ./scripts/rust-docker-check.sh clippy -p helion-api -- -D warnings
#   ./scripts/rust-docker-check.sh test -p helion-persistence
#
# With no args, runs build + clippy + test for the whole workspace (same
# as test-rust-docker.sh, but cached).

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BASE_IMAGE="helion-rust-dev-base:latest"
REGISTRY_VOL="helion-cargo-registry"
GIT_VOL="helion-cargo-git"
TARGET_VOL="helion-rust-target"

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

CMD="cargo build --workspace"
CLIPPY_CMD="cargo clippy --workspace -- -D warnings"
TEST_CMD="cargo test --workspace"
if [ "$#" -gt 0 ]; then
  CMD="cargo $*"
  CLIPPY_CMD=""
  TEST_CMD=""
fi

echo "==> Running in Docker ($BASE_IMAGE), cached registry+target volumes"
MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$ROOT_DIR":/src \
  -v "$REGISTRY_VOL":/usr/local/cargo/registry \
  -v "$GIT_VOL":/usr/local/cargo/git \
  -v "$TARGET_VOL":/cargo-target \
  -e CARGO_TARGET_DIR=/cargo-target \
  -w //src \
  "$BASE_IMAGE" \
  bash -c "
    set -uo pipefail
    $CMD > /tmp/build.log 2>&1 && BUILD_EXIT=0 || BUILD_EXIT=\$?
    echo BUILD_EXIT=\$BUILD_EXIT
    tail -n 200 /tmp/build.log
    if [ \$BUILD_EXIT -ne 0 ]; then exit \$BUILD_EXIT; fi
    if [ -n '$CLIPPY_CMD' ]; then
      $CLIPPY_CMD > /tmp/clippy.log 2>&1 && CLIPPY_EXIT=0 || CLIPPY_EXIT=\$?
      echo CLIPPY_EXIT=\$CLIPPY_EXIT
      tail -n 200 /tmp/clippy.log
      if [ \$CLIPPY_EXIT -ne 0 ]; then exit \$CLIPPY_EXIT; fi
    fi
    if [ -n '$TEST_CMD' ]; then
      $TEST_CMD > /tmp/test.log 2>&1 && TEST_EXIT=0 || TEST_EXIT=\$?
      echo TEST_EXIT=\$TEST_EXIT
      tail -n 200 /tmp/test.log
      if [ \$TEST_EXIT -ne 0 ]; then exit \$TEST_EXIT; fi
    fi
  "
