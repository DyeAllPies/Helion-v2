#!/usr/bin/env bash
# scripts/run-e2e.sh
#
# One-command E2E test runner for local development.
#
# Usage:
#   ./scripts/run-e2e.sh              # headless (default)
#   ./scripts/run-e2e.sh --headed     # visible browser
#   ./scripts/run-e2e.sh --ui         # Playwright interactive UI
#
# What it does:
#   1. Builds and starts the cluster (coordinator + 2 nodes)
#   2. Exports the coordinator's CA to logs/e2e-ca.pem, then waits (over
#      HTTPS) for coordinator healthy + at least 1 node registered
#   3. Runs CI's non-ML Playwright specs (dashboard's `e2e:non-ml` script)
#      against ng serve on :4200. Extra arguments are appended to that list:
#      use them for flags such as --headed or --ui; a spec name does not
#      narrow the run.
#   4. Tears down the cluster (always, even on failure)
#
# Prerequisites:
#   - Docker + Docker Compose
#   - Node.js + npm
#   - Rust (cargo) and protoc, for the live-MinIO tests. Not needed on Windows
#     (Git Bash): there they run in Docker through scripts/rust-docker-check.sh,
#     since helion-node does not build natively
#   - Dashboard dependencies installed:  cd dashboard && npm ci
#   - Playwright browsers installed:  cd dashboard && npx playwright install chromium

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
COMPOSE_FILES="-f $ROOT_DIR/docker-compose.yml -f $ROOT_DIR/docker-compose.e2e.yml"
EXIT_CODE=0

# The E2E coordinator listens on HTTPS. Every curl pins the self-signed CA
# exported to $CA_PEM (copied out of the coordinator container below). It
# lives under logs/, not state/, which is the base compose's data mount.
API_URL="https://localhost:8080"
CA_PEM="$ROOT_DIR/logs/e2e-ca.pem"
CURL_TLS=(--cacert "$CA_PEM")
# Windows curl uses Schannel, which cannot fetch a revocation list for
# a private CA and so fails the handshake. The flag skips only that
# unavailable check; the certificate is still verified against $CA_PEM.
case "$(curl -V)" in *Schannel*) CURL_TLS+=(--ssl-revoke-best-effort) ;; esac
api_curl() { curl "${CURL_TLS[@]}" "$@"; }

# ── Helpers ──────────────────────────────────────────────────────────────────

log()  { echo "==> $*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

cleanup() {
  log "Tearing down cluster..."
  COMPOSE_PROFILES=analytics,ml docker compose $COMPOSE_FILES down -v 2>/dev/null || true
}
trap cleanup EXIT

# ── 1. Start cluster ────────────────────────────────────────────────────────

log "Starting cluster..."
# E2E overlay uses a named Docker volume (e2e-state) instead of the host
# bind mount (./state), so E2E tests never read or pollute user data.
# `docker compose down -v` removes the volume, giving each run a clean DB.
#
# COMPOSE_PROFILES=analytics,ml activates:
#   - analytics-db (PostgreSQL) — backs /api/analytics/* endpoints and
#     the dashboard /analytics page.
#   - minio + minio-bootstrap — backs the feature-11 artifact store so
#     HELION_ARTIFACTS_BACKEND=s3 (set in docker-compose.e2e.yml) has
#     something to talk to, and the feature-11 live-S3 integration
#     tests (`cargo test -p helion-artifacts --test s3_live -- --ignored`
#     with MINIO_TEST_* set) have a real endpoint.
mkdir -p "$ROOT_DIR/logs"
COMPOSE_PROFILES=analytics,ml docker compose $COMPOSE_FILES up -d --build

# ── 2. Wait for coordinator healthy ─────────────────────────────────────────

log "Exporting coordinator CA to $CA_PEM..."
# Success needs docker exec itself to succeed, so a file left by an earlier
# run is never accepted.
for i in $(seq 1 30); do
  if MSYS_NO_PATHCONV=1 docker exec helion-coordinator cat /app/state/ca.pem > "$CA_PEM" 2>/dev/null && [ -s "$CA_PEM" ]; then
    break
  fi
  if [ "$i" -eq 30 ]; then
    COMPOSE_PROFILES=analytics,ml docker compose $COMPOSE_FILES logs
    fail "Coordinator CA not written after 60s"
  fi
  sleep 2
done
# The Playwright cluster fixture reads the CA from here.
export E2E_CA_FILE="$CA_PEM"

log "Waiting for coordinator healthz..."
for i in $(seq 1 30); do
  if api_curl -sf "$API_URL/healthz" > /dev/null 2>&1; then
    log "Coordinator is healthy."
    break
  fi
  if [ "$i" -eq 30 ]; then
    COMPOSE_PROFILES=analytics,ml docker compose $COMPOSE_FILES logs
    fail "Coordinator not healthy after 60s"
  fi
  sleep 2
done

# ── 3. Wait for nodes to register ───────────────────────────────────────────

# Token file inside container is owned by user helion (mode 0600) — read via docker exec
# Double-slash prevents Git Bash (MSYS2) from converting /app/... to C:/Program Files/Git/app/...
TOKEN=$(docker exec helion-coordinator cat //app/state/root-token)
export E2E_TOKEN="$TOKEN"
log "Waiting for healthy nodes..."
for i in $(seq 1 20); do
  HEALTHY=$(api_curl -sf -H "Authorization: Bearer $TOKEN" \
    "$API_URL/nodes" 2>/dev/null \
    | node -e '
const d = JSON.parse(require("fs").readFileSync(0, "utf8"));
const nodes = Array.isArray(d) ? d : d.nodes || [];
console.log(nodes.filter((n) => n.healthy || n.health === "healthy").length);
' 2>/dev/null || echo 0)
  if [ "$HEALTHY" -ge 1 ]; then
    log "$HEALTHY healthy node(s) registered."
    break
  fi
  if [ "$i" -eq 20 ]; then
    COMPOSE_PROFILES=analytics,ml docker compose $COMPOSE_FILES logs
    fail "No healthy nodes after 60s"
  fi
  sleep 3
done

# ── 4. Run live-MinIO artifact-store integration tests ─────────────────────
#
# The S3Store and the node's Stager upload have unit coverage against fakes
# only; these ignored tests run them against the cluster's MinIO, which is up
# on 127.0.0.1:9000 with the `helion` bucket pre-created. Export the
# MINIO_TEST_* env the tests read. The first run also compiles both crates.
#
# Tests that run here:
#   - crates/helion-artifacts/tests/s3_live.rs (store round-trips, the
#     VerifyStore probe, a large object, streaming verify)
#   - helion-node's live_s3 tests (the Stager's upload)

log "Running live-MinIO artifact-store tests..."
(
  cd "$ROOT_DIR"
  export MINIO_TEST_ENDPOINT=127.0.0.1:9000
  export MINIO_TEST_BUCKET=helion
  export MINIO_TEST_ACCESS=helion
  export MINIO_TEST_SECRET=helion-dev-secret
  export MINIO_TEST_SSL=0
  export HELION_TEST_MINIO=1
  cargo_cmd=(cargo)
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*)
      # helion-node needs Unix sockets. In MinIO's network namespace the
      # endpoint above is the same address.
      export HELION_RUST_DOCKER_ARGS="--network container:helion-minio -e MINIO_TEST_ENDPOINT -e MINIO_TEST_BUCKET -e MINIO_TEST_ACCESS -e MINIO_TEST_SECRET -e MINIO_TEST_SSL"
      cargo_cmd=(bash scripts/rust-docker-check.sh)
      ;;
  esac
  status=0
  "${cargo_cmd[@]}" test --locked -p helion-artifacts --test s3_live -- --ignored || status=$?
  "${cargo_cmd[@]}" test --locked -p helion-node live_s3 -- --ignored || status=$?
  exit "$status"
) || EXIT_CODE=$?
if [ "${EXIT_CODE:-0}" -ne 0 ]; then
  log "Live-MinIO artifact tests failed (exit $EXIT_CODE); continuing to Playwright so we get the full report."
fi

# ── 5. Run Playwright ────────────────────────────────────────────────────────

log "Running Playwright E2E tests..."
cd "$ROOT_DIR/dashboard"

# CI's non-ML spec list; flags (--headed, --ui, etc.) are appended to it.
npm run e2e:non-ml -- "$@" || EXIT_CODE=$?

if [ "$EXIT_CODE" -eq 0 ]; then
  log "All E2E tests passed."
else
  log "E2E tests failed (exit code $EXIT_CODE). Run 'npm run e2e:report' for details."
fi

exit $EXIT_CODE
