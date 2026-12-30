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
# cargo build --workspace, cargo clippy --workspace --all-targets -D warnings, cargo test.
#
# This is a last-local-check tool, same tier as `make test-race` and
# `make test-e2e` — run it once before pushing a finished Rust-rewrite
# phase/crate (or any meaningful crates/ change), not per-iteration on
# every small edit. For routine iteration, review the diff by hand and let
# CI's Linux runner be the verification.
#
# VERIFIED END-TO-END 2026-07-01 (#121): first real run, on a session with
# Docker Desktop actually up. Caught two real bugs:
#  1. `protobuf-compiler` alone doesn't pull in
#     `/usr/include/google/protobuf/*.proto` (the well-known types, e.g.
#     timestamp.proto) on Debian; those ship in `libprotobuf-dev`. Without
#     it, helion-proto's build.rs fails: "Import
#     \"google/protobuf/timestamp.proto\" was not found". CI's `.github/
#     workflows/ci.yml` test-rust job has the same one-package apt-get line
#     — fixed there too.
#  2. The `rust:1-bookworm` image's default toolchain has no `clippy`
#     component installed — `cargo clippy` fails with "'cargo-clippy' is not
#     installed for the toolchain". CI doesn't hit this because
#     dtolnay/rust-toolchain@stable is given `components: clippy` explicitly;
#     this script talks to the image's toolchain directly, so it needs its
#     own `rustup component add clippy`.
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
    apt-get update -y >/dev/null && apt-get install -y --no-install-recommends protobuf-compiler libprotobuf-dev >/dev/null
    rustup component add clippy >/dev/null
    cargo build --workspace
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace
  "
