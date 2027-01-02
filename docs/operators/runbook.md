> **Audience:** operators
> **Scope:** Day-2 ops checklist — restart, rotation, revocation, troubleshooting.
> **Depth:** runbook

# Helion v2 — Security Operations Guide

Operational checklists, environment variables, and troubleshooting for the
security subsystem. For the threat model and architecture, see [security/](../security/).

---

## Environment variables

| Variable | Default | Description |
|---|---|---|
| `HELION_AUDIT_TTL` | `7776000` (90 days) | Audit event TTL in seconds or `<n>d`, up to 36500 days; `0` = no expiry |
| `HELION_TOKEN_FILE` | `/var/lib/helion/root-token` | Path where root token is written (mode `0600`) |
| `HELION_ROTATE_TOKEN` | `true` | Rotate root token on every restart |

---

## First-start checklist

- [ ] **Save the root token.** It is written to `HELION_TOKEN_FILE` (default
      `/var/lib/helion/root-token`, mode `0600`). Store it in a password manager.
- [ ] **Verify TLS with Wireshark.** Confirm `x25519_mlkem768 (0x6399)` appears in the
      ClientHello supported_groups extension.
- [ ] **Confirm audit logging.** Submit a test job and verify a `job_submit` event appears
      at `GET /audit`.
- [ ] **Test rate limiting.** Send a burst of HTTP requests past the per-IP limit
      (`HELION_RATE_LIMIT_GLOBAL_BURST`) and confirm `429` responses. This limit writes
      no audit event; only a node that sends too many heartbeats writes `rate_limit_hit`.

---

## Saving the root token

```bash
export HELION_ROOT_TOKEN="eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9..."
echo "export HELION_ROOT_TOKEN=\"$HELION_ROOT_TOKEN\"" >> ~/.helion_env
chmod 600 ~/.helion_env
source ~/.helion_env
```

---

## Production recommendations

1. Rotate root token periodically (every 90 days).
2. Monitor `auth_failure` events — alert on sustained spikes.
3. Export audit log to a SIEM for long-term retention.
4. Restrict coordinator API access via firewall / VPN.
5. Enable Kubernetes `NetworkPolicy` to limit pod-to-pod traffic.

---

## Troubleshooting

### "token revoked or invalid JTI"

The JTI record is absent from the coordinator's store (revoked, expired TTL, or DB
wiped). Generate a new root token by restarting the coordinator against an empty `HELION_DB_PATH`.

### Rate limit hit immediately

A `429` from the HTTP API usually comes from the per-IP limit over all routes; raise
`HELION_RATE_LIMIT_GLOBAL_RPS` or `HELION_RATE_LIMIT_GLOBAL_BURST` and restart the
coordinator. The per-node heartbeat limit is fixed at 10/s and cannot be raised.

### Node rejected with Unauthenticated

The node may be revoked, or the coordinator has a new CA: it makes one at a restart with
an empty `HELION_DB_PATH`, and at every restart without `HELION_SECRETSTORE_KEK`. After a
new CA, restart each node agent with the coordinator's new CA certificate; the agent drops
its old certificate itself and enrols again. A revoked node id stays refused, so join
the machine under a new id. An empty `HELION_DB_PATH` also forgets every revocation:
revoke such a node again before you share the join token.

### WebSocket connection fails (4001 or no data)

WebSocket auth uses first-message pattern: the client must send
`{"type":"auth","token":"<jwt>"}` as the first frame after connecting. The
server replies `{"type":"auth_ok"}` on success or closes with code 4001 on
failure. Verify the token has not expired and is being sent as the first frame.

### Seccomp or OOMKilled in job result

Expected behaviour — the Rust runtime enforces syscall and memory limits. Check the
coordinator audit log for a `security_violation` event with details about the violation.
If the limits are too restrictive, adjust via the job submission request fields.

## Jobs when a node or the coordinator goes away (Rust coordinator)

- A job whose node stops sending heartbeats is sent to that node again, once no
  dispatch call for the job is still open. If the node stays unreachable for
  about ten minutes the job ends `lost` (a job adopted after a coordinator
  restart goes back to `pending`). While a node still answers dispatch calls
  but its heartbeats are missing and it accepts the job sent again, the wait
  doubles after each send, from one send interval (10 seconds) up to ten
  minutes, and the job does not end `lost`. A returning heartbeat or a new
  registration ends the wait. A node that stops answering during a wait is
  noticed at the next send, so `lost` can come up to about ten minutes later.
  A node that is forgotten or revoked ends the wait at the next send interval.
- A node that registers again (after a restart, or when a Rust node renews its
  certificate) is sent its unfinished jobs again. One that restarted starts them
  from the beginning; one still running them only acknowledges.
- A job is not guaranteed to run only once. If a job finished but its report
  never reached the coordinator, a later re-send (coordinator restart, node
  registering again, missed heartbeats) runs it again. Make jobs safe to repeat.
  While a node answers but its heartbeats are missing, a batch job whose report
  was lost runs again on each send; the sends thin out to one every ten
  minutes and go on until the job is cancelled or the node is forgotten or
  revoked. While the node stays healthy and does not register
  again, such a job stays `dispatching`; cancel it.
- A batch job whose node machine vanishes without closing the connection (power
  loss, network cut) while a dispatch call (the first or a re-sent one) is still
  open may stay `dispatching`, since the coordinator sends no keepalive. Cancel
  it.
- After a re-run is refused because the node still runs the earlier run, log
  output the earlier run sends afterwards is stored with the new run.
- A Go node agent (an image built before the Go source was removed) did not stop
  staging on a cancel. On its default `HELION_RUNTIME=go` it accepted the cancel
  and ignored it; on `rust` the coordinator repeated it for about a minute.

## Running services

A service job whose first ready report arrived reads `serve_ready` and keeps
running. A live run on a three-node cluster (2027-01-02) reached `serve_ready`
on the first ready report, completed a workflow whose last step is a service,
and a cancel ended the service's process, removed it from `/api/services`,
and its status stayed `serve_ready`. Not covered by a test or that run: that exit code, usage and
outputs are not recorded, that there is no retry and that dependants are not
revisited; a coordinator or node restart, an unreachable or silent node, and a
lost result report.

- `serve_ready` is final. A later exit or failure leaves the status; exit code, usage
  and outputs are not recorded, there is no retry, and dependants are not revisited.
  Seccomp and OOMKilled are still audited.
- A `serve_ready` service is no longer watched or sent again: a coordinator or node
  restart does not start it again, and an unreachable node does not make it `lost`.
- A node that only stops heartbeating keeps its services listed. A node agent that
  restarts, or a result report lost while the coordinator was down, leaves the service
  counted and listed: cancel the job (a second time if the first stopped a process the
  restarted agent no longer tracked).
- A Go node never confirmed that it did not run the job: it answered OK on its
  default runtime and `NotFound` on `rust`, also when it could not reach that
  runtime. A cancel did not clear such a service there; revoking the node did.
- A workflow retry that would reset a running service is refused (409) until the
  service is cancelled and has ended.
