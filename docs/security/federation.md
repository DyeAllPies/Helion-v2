> **Audience:** engineers + operators
> **Scope:** Security reviews of per-coordinator mTLS identity (#172), cluster enrollment credential storage (#174) and cluster enrollment (#176).
> **Depth:** reference

# Security — federation

This file holds the security reviews #172, #174 and #176, moved from [auth.md](auth.md).

## Per-coordinator mTLS identity security review (#172)

Reviewed 2026-07-20. #157's original review pinned the coordinator's mTLS
identity (cert CN/SAN) to a fixed compile-time literal specifically to
remove the class of operator misconfiguration Go's `HELION_EXTRA_SANS`
design had: two independently-set values (one per side) that have to stay
in sync with nothing but convention enforcing it. #162 reintroduced that
same shape on purpose, because supporting more than one coordinator
identity (active/standby, sharded control plane) has no solution that
doesn't involve *some* operator-set value on each side —
`HELION_COORDINATOR_IDENTITY` on the coordinator,
`--coordinator-identity`/`HELION_COORDINATOR_IDENTITY` on the node.

**Decision:** a doc-comment/log-level "keep these in sync" is acceptable
for this project's threat model — no multi-coordinator deployment exists
or is planned, and misconfiguring the identity fails closed (mTLS refuses
the connection) rather than silently trusting the wrong coordinator. An
allowlist-on-startup or a pre-connection handshake-and-compare step would
add real complexity (a second round trip, or a coordinator-side config
list to keep current) for a threat this project doesn't have yet — worth
revisiting if a real multi-coordinator deployment is ever planned, not
before.

**Diagnostics added** so a mismatch doesn't stay an opaque TLS failure
(the #140 "broken pipe" class of trap): both `helion-coordinator` and
`helion-node` now log their configured identity at `info` on startup
(`mTLS coordinator identity` / `expected coordinator mTLS identity`), and
the node's `Register` call wraps a handshake failure with a hint to check
`--coordinator-identity`/`HELION_COORDINATOR_IDENTITY` against the
coordinator's `HELION_COORDINATOR_IDENTITY` before treating it as an
unrelated connectivity problem. No protocol change — the mismatch still
surfaces at the same point (first RPC over the mTLS channel), just with
enough context in both processes' logs to diagnose it without reading
`bundle.rs`'s doc comments first.

## Cluster enrollment credential storage (#174)

`crates/helion-api/src/analytics_handlers.rs`'s `ClusterConfig` (#42)
holds a long-lived bearer token used for outbound, admin-scoped
cross-cluster API calls (`federation-aggregate` and #173's per-panel
`federation/*` endpoints). When this requirement was written,
`AnalyticsApiState.clusters` was always empty and every federation route
501'd; since #196 it is filled from the sealed enrollment store described
under "Implementation (#196)" below, and stays empty (routes still 501)
only when no keyring is configured or no cluster is enrolled. #172's precedent doesn't apply directly (that review had
concrete code, deliberately reintroducing a known-accepted risk shape);
this is instead a **binding requirement for whoever writes the Phase 6
wiring**, decided ahead of time so "plaintext env var" isn't the path of
least resistance when that session picks it up under time pressure.

**Requirement:** whatever mechanism resolves `ClusterConfig.bearer_token`
into `AnalyticsApiState.clusters` MUST source it through
`helion-secretstore`'s KEK-wrapped-at-rest storage (`KeyRing`/
`EncryptedEnvValue`, `crates/helion-secretstore/src/keyring.rs`) or an
equivalent encrypted-at-rest path — not a plaintext env var or config
file. Rationale:

- These are cross-cluster admin-scoped bearer tokens, not the
  job/workflow secrets `helion-secretstore` was originally built for,
  but the secret class (long-lived credential, operator-set, high
  blast radius if leaked — grants `federation-export`'s raw
  `job_summary` row dump on the remote cluster) is materially the same,
  and the codebase already has the KEK-wrapped-at-rest mechanism built
  and tested for exactly this shape.
- `ClusterConfig.base_url` is lower sensitivity (not a secret) but
  should still come from the same operator-controlled config surface as
  `bearer_token`, not a separately-trusted input — the SSRF guard in
  `fetch_cluster_rows`/`fetch_cluster_json` (#150) assumes `base_url` is
  admin-set, not attacker-influenced.
- Same "resolve before Phase 6 lands" tempo as #172 — not urgent (no
  multi-cluster deployment exists or is planned for this personal
  project), but a design gap worth closing by decision now rather than
  as an afterthought once the wiring is mid-review.

**Out of scope here, tracked separately:** reviewing the actual
enrollment-config implementation (how `ClusterConfig` values reach
`AnalyticsApiState.clusters`) was left to the follow-up issue filed
alongside this doc update; that implementation is described under
"Implementation (#196)" below.

**Implementation (#196).** `crates/helion-api/src/federation_enrollment.rs`
keeps one record per cluster in a redb store at `db_root/federation`
(key `federation/clusters/<name>`). The record holds `name`, `base_url`,
an optional CA certificate, created/updated stamps and the token as a `KeyRing` `EncryptedEnvValue`
sealed under the active KEK; the plaintext token is never written to disk.
There is no plaintext fallback: without `HELION_SECRETSTORE_KEK` the store
is not opened, the enrollment routes are not mounted, and the cluster list
stays empty. Operators manage entries over admin REST (`Action::Admin` on
`Resource::system()` plus the WebAuthn tier check):

- `GET /admin/federation/clusters` — list (no token field exists in the response).
- `POST /admin/federation/clusters` `{name, base_url, bearer_token, ca_cert?}` — enroll; 409 if the name exists.
- `PUT /admin/federation/clusters/{name}` `{bearer_token, base_url?, ca_cert?}` — rotate the token (and optionally the URL). An absent `ca_cert` keeps the stored certificate; `""` clears it.
- `DELETE /admin/federation/clusters/{name}` — remove.

Inputs are validated before anything is sealed: names are 1-64 characters
of `[A-Za-z0-9._-]`, `base_url` must be `https` with a host and an
IP-literal host must pass the same blocked-target check as the outbound
fetch, and the token must be 1-4096 bytes of visible ASCII. Every mutation
re-reads the store and swaps the unsealed list the federation routes read,
so a change is live on the next request without a restart. Each successful
mutation emits `federation.cluster_enrolled`, `federation.cluster_rotated`
or `federation.cluster_removed`, with details carrying `name`,
`base_url` and `custom_ca` (whether a CA certificate is stored, never the
certificate) only. Tokens appear in no response, error message, log line or
audit detail.

With `HELION_AUTH_WEBAUTHN_REQUIRED=on`, a coordinator's `federation-export`
refuses a token that did not come from a WebAuthn login (401). A caller whose
enrolled token is not WebAuthn-minted therefore cannot read a peer that runs
that tier, and `federation-aggregate` on the caller reports that peer under
`cluster_errors`. The `federation/*` panels read the peer's open totals routes
and are not affected. A WebAuthn token lives 15 minutes, so such a peer cannot
be kept federated through `federation-export`; the tier also applies to the
calling coordinator's own federation routes. This has not been run.

The `POST /admin/secretstore/rotate` sweep also rewraps every cluster token
not under the active KEK version, under the store's write lock, then
reloads the live list, and counts each in `rewrapped_envelopes` and
`scanned_records`. A token it cannot rewrap stops the sweep (500) with an
error log naming the cluster and KEK version. A record that cannot be unsealed at load is
skipped with an error log naming the cluster and KEK version, left on
disk, and the coordinator still boots.

## What a peer needs

For the `federation/*` routes to read a peer, the peer needs:

- an `https` URL whose host does not resolve to a private, loopback,
  link-local or CGNAT address (finding F4 below; peers on one LAN still
  cannot federate);
- a certificate from a public CA, or one that chains to the CA given as
  `ca_cert` at enrollment (then ONLY that CA is trusted, for that cluster
  only);
- the URL's host name in that certificate. A Helion coordinator's certificate
  names `HELION_COORDINATOR_IDENTITY` (default `helion-coordinator`),
  `localhost`, `127.0.0.1` and `::1`, so the peer sets that variable to its
  host name, and its nodes use the same value;
- TLS on REST: `HELION_REST_CLIENT_CERT_REQUIRED=warn`. `off`, the default,
  is plain HTTP; `on` refuses a caller that has only a bearer token.
- behind an `https://` system proxy, a cluster with its own CA is read only if
  the proxy's certificate chains to that CA too, because the client uses one
  trust store for both (reqwest 0.12). `http://` proxies are unaffected.

For a Helion peer, the `ca_cert` to give is the content of its
`HELION_CA_FILE`. A peer with no `HELION_SECRETSTORE_KEK` does not persist its
CA and mints a new one at each start, so the new CA must be given after each
restart. Under `HELION_PQC_REQUIRED=1`, a CA with no ML-DSA key is accepted at
enrollment and refused at fetch.

A fetch between two running coordinators has not been run.

## Cluster enrollment review (#176)

Scope: the #196/#197 enrollment wiring (store, admin routes, outbound
fetch). Result: five passes, five findings fixed, one recorded as
a follow-up.

Passes:

- P1 sealed at rest: `federation_enrollment.rs` stores the token only as an
  `EncryptedEnvValue`; no plaintext fallback, and the store and routes mount
  only behind the keyring.
- P2 live changes: every mutation ends in a reload that swaps the shared
  list, and `analytics_handlers.rs` snapshots it per request.
- P3 no token leak: responses, request structs, audit details, error text and
  log lines carry no token; `fetch_cluster_json` puts it in a header only.
- P4 admin routes: every handler runs the `Action::Admin` check and the
  WebAuthn tier check, as do the federation read routes.
- P5 KEK rotation: `rewrap_all` runs under the write lock, stops the sweep on
  failure and is wired into `/admin/secretstore/rotate`.

Fixed:

- F1 (MEDIUM) redirects were followed, so a cluster could bounce the fetch to
  an internal address the SSRF guard never saw. `federation_http_client`
  now uses `redirect::Policy::none()`; a 3xx returns as an HTTP error.
- F2 (LOW) no request timeout. The client now has a 10 s timeout, matching
  the webhook delivery timeout.
- F3 (LOW-MEDIUM) `http` base URLs were accepted, sending the bearer in
  cleartext. `validate_base_url` now requires `https`, and `fetch_cluster_json`
  refuses a stored `http` row ("cluster base_url must use https") after the
  blocked-address check.
- F4 (MEDIUM) hostnames were never resolved, so an internal DNS name,
  `localhost` or a rebinding name reached loopback, private or link-local
  space (the metadata address included) with the admin bearer.
  `federation_http_client` now installs `BlockedTargetFilterResolver`, which
  resolves at connect time, drops every address `is_blocked_target` blocks and
  fails the fetch ("host resolves to a blocked network target", no
  URL, no token) when none remain; checking the dialled address also closes
  the resolve-then-rebind gap. The resolver now lives in `helion-webhooks`
  and the webhook delivery client installs it too, with redirects off (#222).
  The guard assumes no egress proxy: reqwest honours `HTTP(S)_PROXY` and a
  proxied request resolves at the proxy, so the filter does not run there.
- F5 (LOW) a refused enroll or rotate (validation, name already enrolled, or
  rotate of a name not enrolled) now emits `federation.cluster_rejected` with
  `operation`, `name` (truncated to 64 characters) and `reason`, never the
  token or URL; authorization refusals are `authz_deny`. `is_blocked_target`
  now blocks 100.64.0.0/10 (CGNAT) for webhook delivery and the cluster fetch
  alike (#222).

Open follow-ups:

- F6 (INFO) the plaintext token in memory is not zeroized; the KEK is an env
  var by the secretstore's design.
