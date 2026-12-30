> **Audience:** operators
> **Scope:** Local-development Docker Compose workflow — start, stop, inspect.
> **Depth:** runbook

# Docker Compose — local dev notes

## Start the cluster

```bash
docker compose up --build
```

On Linux, before the first start, create the two mounted folders and give them
to the images' user. Docker would otherwise create them as root, and the
coordinator would stop with `Permission denied`. Docker Desktop does not need this.

```bash
mkdir -p state logs && sudo chown 100:101 state logs
```

## Stop cleanly

```bash
docker compose down
```

## Rebuild a single service after code changes

```bash
docker compose up --build coordinator
```

## View logs

```bash
docker compose logs -f coordinator
docker compose logs -f node1
```

## Notes

- Ports are bound to `127.0.0.1` only — not reachable from LAN.
- `restart: "no"` prevents containers restarting automatically during dev.
- `state/` and `logs/` are mounted as volumes so data survives container restarts.
- Nodes enrol with `HELION_NODE_JOIN_TOKEN`. The compose file has a default for
  local development only; set your own (`openssl rand -hex 32`) for anything
  else.
- The coordinator healthcheck is a TCP probe of the gRPC port. Node
  `depends_on` uses `service_healthy`.
- mTLS between coordinator and nodes is active. The coordinator writes its CA
  certificate to `./state/ca.pem`; without `HELION_SECRETSTORE_KEK` the CA is
  new at every start, so restart the nodes after the coordinator.
- JWT authentication is required on all API endpoints except `/healthz` and `/readyz`.
  The root token is written to `./state/root-token` (`HELION_TOKEN_FILE`, mode
  `0600`).
- Upgrading from the Go images: see [upgrade-rust-images.md](upgrade-rust-images.md).

## E2E test overlay

An E2E-specific compose overlay (`docker-compose.e2e.yml`) exposes the coordinator HTTP
API on host port `8080` and writes the root token to `./state/root-token` so Playwright
can read it:

```bash
# Start the E2E cluster
docker compose -f docker-compose.yml -f docker-compose.e2e.yml up -d --build

# Or use the one-command script (from project root):
make test-e2e
```

The overlay sets `HELION_ROTATE_TOKEN=false` so the token remains stable across restarts
during test development. See `scripts/run-e2e.sh` for the full lifecycle (start → wait →
test → tear down).