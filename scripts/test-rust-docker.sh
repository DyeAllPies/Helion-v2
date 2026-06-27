#!/usr/bin/env bash
# scripts/test-rust-docker.sh
#
# Runs `cargo build/clippy/test --workspace` for the Rust workspace
# (crates/helion-runtime, crates/helion-proto, and anything added by later
# rust-rewrite phases) inside the same rust:1 Docker image CI uses. This is
# the only way to exercise crates/helion-runtime on a Windows dev machine —
# it's Unix-only (tokio::net gates UnixListener/UnixStream on cfg(unix)) and
# WSL on this machine doesn't have a Rust toolchain installed (see
# helion-conventions' note on treating WSL as CI-tier tooling).
#
# Mirrors CI's test-rust job (.github/workflows/ci.yml): install protoc,
# cargo build --workspace, cargo clippy --workspace -D warnings, cargo test.
#
# This is a last-local-check tool, same tier as `make test-race` and
# `make test-e2e` — run it once before pushing a finished Rust-rewrite
# phase/crate (or any meaningful crates/ change), not per-iteration on
# every small edit. For routine iteration, review the diff by hand and let
# CI's Linux runner be the verification.
#
# NOT YET VERIFIED END-TO-END: written by mirroring test-race.sh's proven
# `docker run` pattern, but never actually run (Docker daemon was off when
# this was authored). Don't fully trust it until someone runs it for real
# and confirms it builds/clippys/tests cleanly — fix this comment once that
# happens.
#
# Usage:
#   ./scripts/test-rust-docker.sh

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"

if ! command -v docker >/dev/null 2>&1; then
  echo "FAIL: Docker is required (no Rust toolchain runs natively on Windows for crates/helion-runtime)." >&2
  echo "Install Docker Desktop, or run this from WSL with a Rust toolchain installed." >&2
  exit 1
fi

echo "==> cargo build/clippy/test --workspace (Docker rust:1-bookworm)"
# MSYS_NO_PATHCONV=1 disables Git-Bash path translation on Windows so that
# /src inside the container isn't rewritten to a Windows path.
MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$ROOT_DIR":/src \
  -w //src \
  rust:1-bookworm \
  bash -c "
    set -euo pipefail
    apt-get update -y >/dev/null && apt-get install -y --no-install-recommends protobuf-compiler >/dev/null
    cargo build --workspace
    cargo clippy --workspace -- -D warnings
    cargo test --workspace
  "
