> **Audience:** engineers + operators
> **Scope:** TLS, PQC, cert lifecycle, node + operator-cert revocation, envelope encryption of secrets at rest.
> **Depth:** reference

# Security — crypto and certificates

Everything that cryptographically protects traffic or data at rest:
coordinator↔node mTLS, hybrid post-quantum key exchange, the internal CA, node
and operator certificate lifecycles, revocation (nodes + operator certs), and
envelope encryption of secret env values in BadgerDB.

## 1. mTLS and certificate architecture

All coordinator↔node communication is mutually authenticated via mTLS.

### Certificate issuance flow

1. Node starts, finds no certificate on disk.
2. Node calls `Register` RPC with its node ID.
3. Coordinator's internal CA generates an ECDSA P-256 + ML-DSA-65 key pair,
   signs a certificate for the node, and returns it in `RegisterResponse`.
4. Node persists the certificate and uses it for all subsequent
   connections. In the Rust build the node serves TLS 1.3 on its listener
   with the certificate issued at Register and accepts no dispatch before it
   holds one. The coordinator dials with its own certificate, verifies the
   chain against the cluster CA, and verifies that the certificate's CN is
   the node it meant to reach (the TLS name is the node's id, not the
   address host).

### Storage

- Coordinator stores DER bytes under `certs/{nodeID}` in BadgerDB (no expiry).
- Node stores its certificate on the local filesystem.

### TLS configuration

The two gRPC listeners treat client certificates differently:

- **Coordinator:** `ClientAuth: tls.RequireAnyClientCert`. A certificate is
  required but is not checked against the internal CA in the handshake, because
  a joining node has only a self-signed one. Revoked node IDs are checked in a
  unary interceptor before any RPC handler runs.
- **Node agent (Go):** `ClientAuth: tls.RequireAndVerifyClientCert`, plus a
  check that the certificate is the coordinator's (`helion-coordinator`). A
  self-signed certificate, another node's or an operator's fails the handshake,
  so only the coordinator can dispatch jobs. Registration refuses
  `helion-coordinator` as a node ID, in any letter case.
- **Node agent (Rust):** client certificate required and checked in the
  handshake against the cluster CA, and the coordinator's CN and SAN
  (`HELION_COORDINATOR_IDENTITY`) required, so another node's or an
  operator's certificate fails the handshake. Registration refuses the
  configured identity in any letter case. `HELION_PQC_REQUIRED` applies to
  both ends. A plaintext `http://` node address, and a node that never
  received a certificate, are refused unless `HELION_ALLOW_PLAINTEXT_DISPATCH=1`
  (development only, logs a warning; strict mode wins over it). The Go node
  is described by its own bullet above and was not changed here. The Rust
  registry also refuses a node ID that ends in `-` or is all digits, because
  the ID is the node's TLS name and neither is a valid DNS name.

Limits of the Rust node path: a coordinator restart without
`HELION_SECRETSTORE_KEK` mints a new CA, which a running node does not
trust, so the node refuses dispatch until it is restarted (fail closed, the
same outcome as its heartbeat channel; #193 is deferred). Coordinator and
node certificates live 24 h; each side replaces its own at half of the
remaining life, for new connections in both directions, with no restart and
no open connection dropped. A node renews by registering again, so a revoked
node cannot. A failed renewal retries every 60 s on the old certificate. The
renewal code is not compiled or run yet.

Status: this path is uncompiled and unrun. No handshake over it has been
executed until a sitting that builds runs the owed tests.

### Node enrolment and identity

This describes the Rust coordinator. Nothing in it has been built or run.

**Who may join.** A new node id is admitted only with
`HELION_NODE_JOIN_TOKEN`, or with `HELION_ALLOW_OPEN_REGISTRATION=1`
(development only). Setting both is a coordinator startup error. Setting
neither refuses new nodes; nodes already enrolled keep their access. The token
travels in the gRPC metadata key `helion-join-token`, only over TLS, and is
compared in constant time. Surrounding whitespace is trimmed, it must be at
least 32 visible ASCII characters, it is never logged, and an empty value
counts as not set. Generate one with `openssl rand -hex 32`
(`crates/helion-pqcrypto/src/join_token.rs`,
`crates/helion-scheduler/src/join_policy.rs`).

**After the first Register.** Every coordinator RPC needs a client
certificate whose CN equals the node id in the message. A known id registers
again only with its own certificate. `HELION_NODE_PINS` still pins a
certificate that a Register carries.

**Restarts.** Enrolment and revocation are saved and survive a coordinator
restart. Without `HELION_SECRETSTORE_KEK` the CA is new at every start, so
enrolment is cleared then, and a holder of the join token can claim an id
after such a restart.

**Node identity file.** `HELION_NODE_IDENTITY_FILE` names one file (mode
0600, checked before use) where the node saves its issued key and
certificate. Without it the identity stays in memory, and a restarted node
can enrol again only after an operator forgets its id.

**Forgetting a node.** `POST /admin/nodes/{id}/forget` is admin only and is
audited as `node_forget`. It answers 404 for an unknown id, 409 for a revoked
id, and 500 if the store failed (the id stays known). It removes the
enrolment, the node record and the certificate pin, and closes a live
heartbeat stream; the node then enrols again with the join token. It does
not invalidate an earlier certificate: that certificate is accepted again
once the id is enrolled again, until it expires
(`HELION_NODE_CERT_TTL_HOURS`, 24 by default). A node whose key may be
stolen is revoked, never forgotten; a revoked id cannot be reused.

**Revocation that cannot be saved.** If the revocation cannot be saved,
`POST /admin/nodes/{id}/revoke` answers 500, saying the node is revoked now
but the revocation was not saved and will be lost at the next coordinator
restart. The revocation stays in force until then, the stream is closed and
the audit row is written. The admin retries the revoke.

**Upgrade order.** Set `HELION_NODE_IDENTITY_FILE` and restart every node on
the new build first, so each saves its identity; then upgrade the
coordinator. A node that restarts without a saved identity after that, or
whose first Register succeeded but whose reply was lost, needs the forget
step.

**Limit: the key is only as safe as the jobs.** A job runs with the node
agent's privileges, so a job can read the node's key. No job isolation or
file protection is described here.

**Go build.** It has the same gap: `internal/grpcserver/handlers.go` trusts
`req.NodeId`, and `RequireAnyClientCert` in `internal/pqcrypto/ca.go` verifies
no chain (#224). A Go node cannot send the join token, so
`docker-compose.iris.yml` sets `HELION_ALLOW_OPEN_REGISTRATION=1`.

## 2. Post-quantum cryptography

### Hybrid key exchange (ML-KEM / Kyber-768)

TLS key exchange uses a hybrid mode: X25519 (classical) **and** ML-KEM-768
(post-quantum) are both negotiated in the same ClientHello. The session key
is derived from both; breaking the session requires breaking both
simultaneously.

- Curve ID: `x25519_mlkem768` (`0x6399`)
- Enabled by default in Go 1.26+
- Implemented in `internal/pqcrypto/hybrid.go` using the Cloudflare `circl`
  library (ML-KEM primitives from NIST FIPS 203)
- Rust build: the key exchange comes from rustls's aws-lc-rs provider (`hybrid_provider()` in `crates/helion-pqcrypto/src/ca.rs`); there is no separate out-of-band ML-KEM module (removed, #209)

**Surfaces covered.** Hybrid-KEM applies to BOTH coordinator-facing
listeners:

1. **coordinator ↔ node (gRPC, :9090)** — wired since the initial PQC pass
   via `ServerCredentials()` + `ClientCredentials()` on `auth.Bundle`.
2. **coordinator ↔ dashboard / in-workflow scripts (REST + WebSocket, :8080)**
   — added in feature 23. `api.Server.ServeTLS(addr, cfg)` expects a
   `*tls.Config` built via `bundle.CA.EnhancedTLSConfig(certPEM, keyPEM)`,
   the exact same path the gRPC listener uses. Default-on since feature 39
   retired the `HELION_REST_TLS=off` opt-out.

**Strict-mode enforcement.** Set `HELION_PQC_REQUIRED=1` on the
coordinator to fail startup if `ApplyHybridKEM` silently produced a config
without the Kyber curve (e.g. on a Go runtime with `GODEBUG=tlskyber=0`).
Without this flag the coordinator falls back to classical-only curves when
the runtime does not support Kyber; with the flag it refuses to start,
guaranteeing the production posture never silently downgrades.

**Strict-mode enforcement (Rust coordinator and node agent).** The Rust
coordinator (gRPC and REST listeners) and the node agent honour the same
`HELION_PQC_REQUIRED` flag. With it set they refuse to start unless the
rustls configuration in use offers an ML-KEM hybrid group (`X25519MLKEM768`, or `SecP384r1MLKEM1024` when `HELION_PQC_KEM=1024`): the
check reads the `CryptoProvider`'s key-exchange group list. The gRPC paths
(tonic builds its own rustls config) check the process-default provider; the
REST listener checks the `rustls::ServerConfig` it is about to serve with.
Accepted values are `1`/`true`/`on` and `0`/`false`/`off` (case-insensitive;
unset or empty is off); any other value fails startup so a typo never
disables the check. A plaintext REST listener (client-cert tier off) has no
key exchange to enforce and logs a warning instead of refusing; a node with a
coordinator address but no CA certificate refuses, since its channel would be
plaintext. Every start logs the first offered group in a `TLS key-exchange
posture` line (`listener`, `first_kx_group`, `hybrid`, `pqc_required`).

Strict mode stays opt-in (default `0`). No production-profile switch exists
in the crates, the Go default is `0`, and `hybrid_provider()` is installed
unconditionally, so the flag guards against drift (a ring or classical
default winning through Cargo feature unification), not a setting. Flipping
the default is left to production-profile work; this is an inference from the
repo's consistently opt-in strict knobs.

**Why hybrid PQC at all?** The primary answer is "better safe than sorry."
Helion is a student learning project, not a production system — but wiring
hybrid PQC at design time costs relatively little (mostly Go + Chromium's
existing support; no new servers, no key-management overhead), and building
the habit on a non-production codebase means the same patterns land
correctly if the project ever is taken to production. The posture is
safety-by-default.

**Why not classical-only?** The secondary argument is
harvest-now-decrypt-later: an adversary could record encrypted
coordinator↔node traffic today and decrypt it once a sufficiently powerful
quantum computer exists. This matters most for systems that are actually
deployed and see real traffic — Helion is neither, so HNDL is a longevity
concern here rather than a live threat.

**Verification with Wireshark:**

```bash
tcpdump -i any -w helion.pcap port 50051
# Open in Wireshark → filter: tls.handshake.type == 1
# ClientHello → Extension: supported_groups
# Should contain: x25519_mlkem768 (0x6399)
```

### ML-DSA node certificate signing

Helion certificates carry two signatures: ECDSA P-256 (classical) **and**
ML-DSA (NIST FIPS 204; ML-DSA-65 by default). The two builds differ in where
the ML-DSA signature lives and where it is checked, so each is described
separately.

#### Rust build

The ML-DSA half is embedded in the certificate, so the same handshake that
checks ECDSA can check it. The root carries the CA's ML-DSA public key
(extension `2.5.29.72`, an SPKI); every leaf carries the algorithm
(`2.5.29.73`) and the signature (`2.5.29.74`). All three are non-critical, so
browsers ignore them. The signature is pure ML-DSA with an empty context,
over the TBSCertificate with the `2.5.29.74` extension removed (it cannot sign
itself). The ECDSA signature covers the whole TBS. The level comes from
`HELION_PQC_DSA`. The format is in `crates/helion-pqcrypto/src/cosign.rs`.

**Where each signature is checked.** ECDSA is checked by rustls's WebPki
verifier. ML-DSA is checked by a wrapper around that verifier
(`crates/helion-pqcrypto/src/cosign_tls.rs`), in the same handshake and on
both ends, so a certificate cannot pass one check without the other. The
wrapper sits on six configurations:

- the coordinator's gRPC listener and its REST listener (client certificate;
  REST verifies a client certificate only if one is given, so a connection
  with none never reaches the check);
- the node's channel to the coordinator (server certificate);
- the node's dispatch listener and the coordinator's dispatch dial (both
  directions, TLS 1.3);
- `Register` (`CA::verify_node_cert_mldsa_der`), only when the request
  carries a certificate. It checks the request's certificate field, not the
  peer certificate of the connection; the peer-certificate identity is #218.

Every certificate renewal (coordinator, node) is checked before it replaces
the old one.

**What each side trusts.** The ML-DSA key of its own trust anchor: the CA
certificate the coordinator holds, or the node's `HELION_CA_CERT` / CA file
(first certificate of the file). Never a key named by the peer's certificate
chain, which an attacker who can present a chain controls.

**Outcomes:**

| Peer certificate | `HELION_PQC_REQUIRED=1` | `HELION_PQC_REQUIRED=0` |
|---|---|---|
| Valid ECDSA and valid ML-DSA | accepted | accepted |
| ML-DSA half present and wrong, malformed, partial, duplicated or at another level | refused | refused |
| No ML-DSA half | refused | accepted; a warning is logged once per certificate serial |
| Trust anchor without `2.5.29.72` | startup refused | startup continues with a warning |

With `HELION_PQC_REQUIRED=0`, the missing-half case is no barrier against
someone who can forge ECDSA: they simply omit the extension. A node pointed
at a Go coordinator's CA file, or at a CA file written before the migration,
has a trust anchor without `2.5.29.72`.

**CA migration.** An existing CA gains an ML-DSA key by re-issuing the root
with the same ECDSA key, subject and validity plus `2.5.29.72`
(`CaMigration`, `crates/helion-auth/src/bundle.rs`). Nodes must reload
`HELION_CA_CERT` / `HELION_CA_FILE`: a node reads it at startup and does not
reload it while running. Certificates issued before the migration need
re-issue and pass only while `HELION_PQC_REQUIRED` is off. A changed
`HELION_PQC_DSA` refuses startup.

**Not covered.** Plaintext dispatch (`HELION_ALLOW_PLAINTEXT_DISPATCH=1`,
development only) and a plaintext REST listener (client-certificate tier off)
check nothing; `HELION_PQC_REQUIRED=1` refuses plaintext dispatch.

The end-to-end handshake behaviour, including a certificate whose ML-DSA half
is wrong while ECDSA is valid, is covered by
`crates/helion-pqcrypto/tests/cosign_handshake.rs` (to be added). A raw byte
flip is not a test of this: it breaks the ECDSA signature first and says
nothing about ML-DSA.

#### Go build

The co-signature is verified only at `Register`, out of band, against an
in-memory map keyed by certificate serial, and only when the request carries a
certificate (`internal/cluster/registry_register.go`,
`internal/pqcrypto/mldsa.go`). No TLS handshake checks it. Go puts no ML-DSA
signature in the certificate, and a restart loses the map.

## 3. Node revocation

```bash
curl -X POST \
  -H "Authorization: Bearer $ROOT_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"reason": "security incident"}' \
  https://coordinator:8443/admin/nodes/{nodeID}/revoke

# Expected: {"success": true, "message": "node revoked"}
```

After revocation:

1. The node ID is added to the coordinator's revocation set, and the
   revocation is also saved. It is lost at a restart only if the save fails,
   and then the admin gets a 500 (see
   [Node enrolment and identity](#node-enrolment-and-identity)).
2. Any subsequent gRPC call from that node is rejected with
   `Unauthenticated` by the revocation interceptor (checked before any
   RPC handler runs).
3. The node must re-register with a new certificate to participate again.
4. A `node_revoke` audit event is written.
5. An active gRPC heartbeat stream closes immediately on revocation via
   a done channel — not just on the next RPC.

## 4. Operator-cert revocation (feature 31)

Feature 27 (see [operator-auth.md § 1](operator-auth.md#1-browser-mtls-feature-27))
ships TTL-based operator certs (default 90 days). Without revocation, a
leaked PKCS#12 file is usable until expiry. Feature 31 closes that gap
with an append-only revocation set + admin endpoint + signed CRL.

### Endpoints

```
POST /admin/operator-certs/{serial}/revoke
  body: {"reason": "<required>", "common_name": "<optional>"}
  → 201 Created (new) | 200 OK (idempotent repeat)

GET  /admin/operator-certs/revocations
  → {"revocations": [...], "total": N}

GET  /admin/ca/crl
  → PEM-encoded X.509 CRL, signed by the CA
```

All three are admin-only (feature 37 `ActionAdmin`). The CRL export sets
`Content-Type: application/x-pem-file` so browser fetches save it
verbatim.

### Verification hook

After TLS handshake verifies the chain, `clientCertMiddleware` extracts
the peer's serial and queries the revocation set (O(1) in-memory lookup).
A revoked cert:

- **`on` tier:** rejected 401 with body `"client certificate is
  revoked"`. `EventOperatorCertRevokedUsed` records the serial, CN,
  remote addr, `"enforced": true`.
- **`warn` tier:** request proceeds WITHOUT a stamped Operator principal
  — treated as cert-less, so feature 37 authz refuses any operator-scoped
  action. The event is still recorded (no `enforced` flag) plus
  `EventOperatorCertMissing` with
  `reason: "revoked_cert_treated_as_certless"`.

### Safety properties

- **Append-only.** The store exposes no Delete primitive. An "unrevoke" is
  a NEW cert issuance, not a deletion of the revocation record.
  Revocations persist forever (TTL 0) — part of audit history.
- **Idempotent revoke.** Re-posting the same serial returns the ORIGINAL
  record (with whatever reason the first call supplied) + `"idempotent":
  true`. Double-clicking doesn't produce duplicate audit entries.
- **Audit-before-response.** Admin endpoint writes the audit event BEFORE
  sending response. Downed audit sink → 500 and no leak — fail-closed on
  accountability.
- **O(1) hot-path lookup.** `IsRevoked` is called on every authenticated
  request in `warn`/`on` tiers; in-memory cache guarantees a map lookup
  under RWMutex.
- **Persistent truth.** Every revoke writes through Badger first; cache
  rebuilt from Badger at startup. No revocation is RAM-only.
- **Defensive serial normalisation.** `abcd`, `ABCD`, `0xabcd`, and
  `  AbCd\n` all address the same record. Case / prefix / whitespace
  mismatches between issuance audit lines and admin revoke requests
  don't cause missed enforcement.
- **Nginx-terminated deployments.** CRL export designed for Nginx's
  `ssl_crl` directive. Nginx rejects revoked certs at the TLS handshake
  — requests never reach the coordinator. Belt-and-braces: the
  coordinator also accepts `X-SSL-Client-Serial` from loopback peers and
  applies the same check when the header is present.

### Operator playbook

```bash
# Revoke a leaked cert.
curl -X POST https://helion.example.com/admin/operator-certs/deadbeef/revoke \
  -H "Authorization: Bearer $ADMIN_JWT" \
  -H "Content-Type: application/json" \
  -d '{"reason": "laptop stolen 2026-04-20", "common_name": "alice@ops"}'

# Export CRL for Nginx.
curl -H "Authorization: Bearer $ADMIN_JWT" \
     https://helion.example.com/admin/ca/crl \
     -o /etc/nginx/helion-ca.crl
nginx -s reload

# List current revocations.
curl -H "Authorization: Bearer $ADMIN_JWT" \
     https://helion.example.com/admin/operator-certs/revocations | jq
```

See also [operators/cert-rotation.md](../operators/cert-rotation.md) for the
full rotation runbook.

### Known limitations

- **Accidental self-revoke lockout.** An admin who revokes their OWN
  current cert in `on` tier cannot then reach the admin endpoint to fix
  it. Recovery: JWT-only admin auth via a coordinator-console container
  that doesn't present a client cert.
- **Nginx CRL staleness.** Nginx reloads `ssl_crl` on file change.
  Cron-fetched revocations lag by `cron_interval`. Coordinator-side check
  (direct TLS or loopback header) closes the gap for requests that reach
  the coordinator.
- **No OCSP.** RFC 6960 responder is explicitly out of scope; CRL covers
  95% of operator needs.
- **No cross-coordinator sync.** Helion is single-coordinator today; a
  multi-coordinator deployment would need a shared revocation store (out
  of scope until Helion gains HA).

Spec: [feature 31 — Cert Revocation CRL OCSP](https://github.com/users/DyeAllPies/projects/4 "Helion project board").

## 5. Encrypted env storage (feature 30)

Feature 26 redacts secret env values on every response path. Feature 29
scrubs them from log output. Feature 30 closes the last gap: before
feature 30, the `cpb.Job.Env` map still reached BadgerDB as JSON plaintext,
so an attacker with filesystem / backup access to the coordinator grepped
the Badger store for every HF token, AWS key, or API secret.

Feature 30 applies **envelope encryption at the persistence boundary**:

```
plaintext  ── AES-256-GCM(DEK, nonce_v) ─▶ ciphertext
DEK        ── AES-256-GCM(KEK, nonce_d) ─▶ wrapped_DEK
```

The DEK ("data encryption key") is a fresh 32-byte value per encrypt. The
KEK ("key encryption key") is a single 32-byte secret read from
`HELION_SECRETSTORE_KEK` at coordinator boot. Both layers use AES-256-GCM
with 12-byte random nonces.

### Safety properties

- **Authenticated encryption.** AES-GCM's 16-byte tag detects any bit flip
  in ciphertext, nonce, wrapped-DEK, or wrapped-DEK nonce. A tampered
  envelope fails Decrypt with no plaintext byte output.
- **Fresh DEK per encrypt.** Two encrypts of the same plaintext produce
  distinct ciphertext.
- **Nonces from crypto/rand.** 12 random bytes per encrypt; at realistic
  per-value volumes the collision probability is negligible, and the DEK
  is single-use anyway.
- **Persistence-boundary only.** Encryption in `SaveJob` /
  `SaveWorkflow`; decryption in `LoadAllJobs` / `LoadAllWorkflows`. Every
  in-memory reader (dispatch, reveal-secret, log-scrub, response-redaction)
  keeps working unchanged.
- **Fail-closed on wrong KEK / tampered bytes.** A Job whose envelope
  cannot be decrypted blocks load: coordinator refuses to start rather
  than silently dropping records.
- **Legacy records still load.** Pre-feature-30 records with plaintext
  Env and no `EncryptedEnv` continue to load. The next SaveJob (any state
  transition) rewrites them under envelope encryption.
- **No-keyring fallback.** Deployments that don't configure
  `HELION_SECRETSTORE_KEK` still run — secret values persist in plaintext
  exactly as pre-feature-30. Coordinator logs a `WARN` at boot so
  operators see the gap. Production should always configure the KEK.
- **KEK wipe on drop.** `KeyRing.RemoveKEK` zeros the key bytes before
  removing them from the map. Best-effort — Go has no guaranteed
  non-elided erase — but shortens the window a core dump can capture.

### KEK configuration

32 bytes of key material via env var. Encodings: 64-char hex or standard
/ URL-safe base64 (with or without padding). Both decode to exactly 32
bytes; shorter / longer inputs rejected at boot.

```bash
# Hex.
export HELION_SECRETSTORE_KEK=$(openssl rand -hex 32)

# Or base64.
export HELION_SECRETSTORE_KEK=$(openssl rand -base64 32)

# Optional — explicit version. Defaults to 1.
export HELION_SECRETSTORE_KEK_VERSION=2

# Older versions during a rotation window:
export HELION_SECRETSTORE_KEK_V1=<prior hex KEK>
```

Versions are 1–16 (realistically a rotation uses 2–3 at a time). All-zero
keys and keys of wrong length are rejected.

### Rotation

1. Generate a new KEK, assign version N+1.
2. Keep old KEK loaded as `HELION_SECRETSTORE_KEK_V<old>` and set the new
   one as `HELION_SECRETSTORE_KEK` with
   `HELION_SECRETSTORE_KEK_VERSION=<N+1>`.
3. Restart. New encrypts use N+1; existing records still decrypt under
   their recorded version.
4. `curl -X POST /admin/secretstore/rotate` (admin-auth). Sweeps every
   persisted Job + WorkflowJob, every enrolled federation cluster token
   and the coordinator's own sealed records (CA key, CA ML-DSA seed, JWT
   secret, root token and audit signing key), rewrapping every non-active
   envelope under N+1. Idempotent — safe to retry. Any failure returns 500.
5. Drop `HELION_SECRETSTORE_KEK_V<old>` and restart only after a sweep
   that returned 200; until then the old KEK is still in use.

A start with the new KEK active also re-wraps the coordinator's own
records by itself, before they are read; a record sealed under a KEK that
is not loaded stops the start.

`secretstore_rotate` audit event records every sweep (success AND
failure) with active + loaded versions and rewrap counts.

### Known limitations

- **In-memory plaintext.** Once a Job is loaded, its `Env[secretKey]`
  holds plaintext (dispatch needs it). A process memory dump while the
  coordinator is live leaks every live secret AND the KEK itself.
  "Coordinator core dump" is explicitly in the key-compromise bucket.
- **Single coordinator-wide KEK.** Per-tenant KEKs deferred.
- **No passphrase derivation.** Operators supply a 32-byte key directly.
  KDF-from-passphrase adds complexity without improving the surface — the
  env var IS the secret.
- **No auto-expiry / forward secrecy.** KEKs live as long as the operator
  leaves them configured.

Spec: [feature 30 — Encrypted Env Storage](https://github.com/users/DyeAllPies/projects/4 "Helion project board").
