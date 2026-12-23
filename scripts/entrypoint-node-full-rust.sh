#!/bin/sh
# entrypoint-node-full-rust.sh
#
# Starts the Rust runtime in the background, waits for the socket, then
# execs the Rust helion-node agent (no Go process anywhere in this image).
# Mirrors entrypoint-node-rust.sh's wait-for-socket handshake, but the
# foreground process is helion-node instead of the Go node agent, and node
# flags are built from env vars since helion-node takes CLI args, not env
# vars (only --ca-cert has a clap `env = "HELION_CA_CERT"` fallback).

set -e

SOCKET="${HELION_RUNTIME_SOCKET:-/run/helion/runtime.sock}"
PORT="${PORT:-8080}"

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

set -- --listen "0.0.0.0:${PORT}" --runtime-socket "$SOCKET" --node-id "${HELION_NODE_ID:?HELION_NODE_ID required}"

if [ -n "${HELION_COORDINATOR:-}" ]; then
  set -- "$@" --coordinator-addr "$HELION_COORDINATOR"
fi
if [ -n "${HELION_ADVERTISE_ADDRESS:-}" ]; then
  set -- "$@" --advertise-address "$HELION_ADVERTISE_ADDRESS"
fi
if [ -n "${HELION_TOTAL_GPUS:-}" ]; then
  set -- "$@" --total-gpus "$HELION_TOTAL_GPUS"
fi
if [ "${HELION_NO_STAGING:-}" = "true" ] || [ "${HELION_NO_STAGING:-}" = "1" ]; then
  set -- "$@" --no-staging
fi

echo "Starting Rust node agent: helion-node $*"
exec helion-node "$@"
