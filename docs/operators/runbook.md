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
| `HELION_RATE_LIMIT_RPS` | `10` | Per-node rate limit (jobs/second). Go build only; the Rust coordinator's heartbeat limit is fixed at 10/s |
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
- [ ] **Test rate limiting.** Submit burst traffic and confirm `ResourceExhausted` responses
      and `rate_limit_hit` audit events.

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

The JTI record is absent from BadgerDB (revoked, expired TTL, or DB wiped). Generate a
new root token by restarting the coordinator against an empty BadgerDB.

### Rate limit hit immediately

The burst is exhausted or the rate is set too low. In the Go build, increase
`HELION_RATE_LIMIT_RPS` and restart the coordinator; the Rust coordinator's per-node
limit is fixed.

### Node rejected with Unauthenticated

The node's certificate may be revoked or the CA has been regenerated (coordinator restarted
against empty BadgerDB). Delete the node's certificate on disk and let it re-register.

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
- Go node agent with the Rust coordinator: staging for a service job runs under
  the dispatch call, so a broken call stops it; staging for a batch job has no
  time limit; a cancel does not stop staging on a Go node. On the default
  `HELION_RUNTIME=go` the node accepts that cancel and ignores it, so the job
  runs on after staging. With `HELION_RUNTIME=rust` the coordinator repeats it
  for about a minute, so only a job that stages longer runs on. With the Go
  coordinator the call's deadline bounds staging.

## Running services

A service job whose first ready report arrived reads `serve_ready` and keeps
running. None of this has been run.

- `serve_ready` is final. A later exit or failure leaves the status; exit code, usage
  and outputs are not recorded, there is no retry, and dependants are not revisited.
  Seccomp and OOMKilled are still audited.
- A `serve_ready` service is no longer watched or sent again: a coordinator or node
  restart does not start it again, and an unreachable node does not make it `lost`.
- A node that only stops heartbeating keeps its services listed. A node agent that
  restarts, or a result report lost while the coordinator was down, leaves the service
  counted and listed: cancel the job (a second time if the first stopped a process the
  restarted agent no longer tracked).
- A Go node never confirms that it does not run the job: it answers OK on its default
  runtime and `NotFound` on `rust`, also when it cannot reach that runtime. A cancel
  therefore cannot clear such a service there; revoking the node does.
- A workflow retry that would reset a running service is refused (409) until the
  service is cancelled and has ended.
