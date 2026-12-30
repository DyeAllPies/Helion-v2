#!/bin/sh
# entrypoint-node-full-rust.sh
#
# Starts the Rust runtime in the background, waits for the socket, then
# execs the Rust helion-node agent (no Go process anywhere in this image).
# Mirrors entrypoint-node-rust.sh's wait-for-socket handshake, but the
# foreground process is helion-node instead of the Go node agent, and node
# flags are built from env vars since helion-node takes CLI args, not env
# vars (only --ca-cert has a clap `env = "HELION_CA_CERT"` fallback).
#
# The Go node image's env contract:
#   HELION_COORDINATOR       default coordinator:9090
#   HELION_NODE_ID           default node-<hostname>-<PORT>, made a valid id
#                            (the Go default host:port is refused for its ':')
#   HELION_ADVERTISE_ADDRESS else HELION_NODE_ADDR, else <hostname>:<PORT>
#   HELION_WORK_ROOT         per-job working directory root
#   HELION_KEEP_WORKDIR=1    keep per-job working directories
#   HELION_ALLOWED_COMMANDS  refused: the Rust runtime has no allowlist
#   HELION_TOTAL_GPUS        default: the count nvidia-smi lists, if it runs
#   HELION_NO_STAGING=true|1 disable artifact staging

set -e

SOCKET="${HELION_RUNTIME_SOCKET:-/run/helion/runtime.sock}"
PORT="${PORT:-8080}"

# Starting anyway would drop the operator's restriction silently.
if [ -n "${HELION_ALLOWED_COMMANDS:-}" ]; then
  echo "FATAL: HELION_ALLOWED_COMMANDS is not enforced by the Rust runtime; unset it."
  exit 1
fi

echo "Starting Rust runtime (socket: $SOCKET)..."
helion-runtime --socket "$SOCKET" &
RUST_PID=$!

for i in $(seq 1 50); do
  if [ -S "$SOCKET" ]; then
    echo "Rust runtime ready."
    break
  fi
  if ! kill -0 "$RUST_PID" 2>/dev/null; then
    echo "FATAL: Rust runtime exited unexpectedly."
    exit 1
  fi
  sleep 0.2
done

if [ ! -S "$SOCKET" ]; then
  echo "FATAL: Rust runtime socket not found after 10s."
  exit 1
fi

NODE_ID="${HELION_NODE_ID:-}"
if [ -z "$NODE_ID" ]; then
  NODE_ID=$(printf 'node-%s-%s' "$(hostname)" "$PORT" | tr -c 'a-zA-Z0-9-' '-' | cut -c1-63 | sed 's/-*$//')
fi
ADVERTISE="${HELION_ADVERTISE_ADDRESS:-${HELION_NODE_ADDR:-$(hostname):$PORT}}"

GPUS="${HELION_TOTAL_GPUS:-}"
if [ -z "$GPUS" ] && command -v nvidia-smi >/dev/null 2>&1; then
  # A failing nvidia-smi prints its error on stdout, so count only on success.
  if out=$(nvidia-smi --list-gpus 2>/dev/null); then
    GPUS=$(printf '%s\n' "$out" | grep -c . || true)
  fi
fi

set -- --listen "0.0.0.0:${PORT}" --runtime-socket "$SOCKET" --node-id "$NODE_ID" \
  --coordinator-addr "${HELION_COORDINATOR:-coordinator:9090}" \
  --advertise-address "$ADVERTISE"

if [ -n "$GPUS" ]; then
  set -- "$@" --total-gpus "$GPUS"
fi
if [ -n "${HELION_WORK_ROOT:-}" ]; then
  set -- "$@" --stage-work-root "$HELION_WORK_ROOT"
fi
if [ "${HELION_KEEP_WORKDIR:-}" = "1" ]; then
  set -- "$@" --keep-workdir
fi
if [ "${HELION_NO_STAGING:-}" = "true" ] || [ "${HELION_NO_STAGING:-}" = "1" ]; then
  set -- "$@" --no-staging
fi

echo "Starting Rust node agent: helion-node $*"
exec helion-node "$@"
