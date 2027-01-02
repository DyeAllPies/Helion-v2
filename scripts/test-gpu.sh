#!/usr/bin/env bash
# scripts/test-gpu.sh
#
# Run the tests that need a real GPU. Separate from `make test-rust` /
# `make check-full` because GitHub Actions runners don't have GPUs;
# a developer runs this locally after the normal e2e suite passes.
#
# Usage:
#   ./scripts/test-gpu.sh               # run the ignored real_gpu tests
#   ./scripts/test-gpu.sh --nocapture   # forwards extra flags to the test binary
#
# Prerequisites:
#   - An NVIDIA GPU visible to the host (check with `nvidia-smi`)
#   - Rust (cargo) and protoc
#
# On Windows (Git Bash) helion-node does not build natively, so the test runs
# in Docker through scripts/rust-docker-check.sh with `--gpus all`. That needs
# Docker Desktop with GPU support instead of Rust; the test's own output is in
# the log file it names.

set -euo pipefail

if ! command -v nvidia-smi >/dev/null 2>&1; then
  echo "nvidia-smi not found on PATH — this harness only makes sense on a GPU host." >&2
  echo "Use the regular test suite (make test-rust) for CPU-only work." >&2
  exit 1
fi

echo "== nvidia-smi inventory =="
gpus="$(nvidia-smi --list-gpus)" || { echo "$gpus" >&2; exit 1; }
if [ -z "$gpus" ]; then
  echo "nvidia-smi --list-gpus listed no GPU." >&2
  exit 1
fi
echo "$gpus"
echo

cd "$(dirname "$0")/.."

cargo_cmd=(cargo)
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    export HELION_RUST_DOCKER_ARGS="--gpus all"
    cargo_cmd=(bash scripts/rust-docker-check.sh)
    ;;
esac

echo "== cargo test -p helion-node real_gpu -- --ignored =="
"${cargo_cmd[@]}" test --locked -p helion-node real_gpu -- --ignored "$@"
