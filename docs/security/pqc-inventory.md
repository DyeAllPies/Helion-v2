> **Audience:** engineers + operators
> **Scope:** Every asymmetric and symmetric primitive (Rust and the legacy Go tree), its key size, quantum exposure and replacement path; the ML-KEM / ML-DSA parameter-set decision; the deprecation policy.
> **Depth:** reference

# Security — post-quantum inventory

This is the one inventory the post-quantum issues (#199 to #211) cite. State
is graded as read from the tree at write time; an open issue beside a row
says who changes that row. Rows are edited by name, so the first cell of each
row is fixed. Code cites that moved are given by function name. The Go cites
are for the legacy tree and share a row with the Rust ones.

## 1. Grades

| Grade | Meaning |
|---|---|
| Hybrid | Classical and post-quantum primitives are combined; breaking one is not enough. |
| Quantum-safe | Symmetric or hash primitive whose key or output size keeps adequate margin against Grover's algorithm. |
| Quantum-vulnerable | Public-key primitive that Shor's algorithm breaks. |
| Inert | A post-quantum primitive with no production caller. |
| Unverified | Not yet checked; the row names the issue that checks it. |

## 2. Inventory

| Row | Surface | Primitive and size | Where | Grade | Replacement path or owner |
|---|---|---|---|---|---|
| `TLS key exchange` | coordinator and node mTLS | Rust offers X25519MLKEM768 first, then X25519, P-256, P-384; at `HELION_PQC_KEM=1024` it offers SecP384r1MLKEM1024 first, then X25519, P-256, P-384. Go uses the crypto/tls hybrid. | `helion_pqcrypto::ca::hybrid_provider` (`crates/helion-pqcrypto/src/ca.rs`, #198), and `helion_pqcrypto::tls_kx::hybrid_provider_1024` (`crates/helion-pqcrypto/src/tls_kx.rs`, #205); Go per [crypto.md](crypto.md) lines 43-48 | Hybrid | Strict mode `HELION_PQC_REQUIRED` (#199, landed, `crates/helion-pqcrypto/src/strict.rs`) checks that a hybrid group is offered; it does not remove the classical groups. The 1024 group completes a mutual-TLS handshake between two Helion ends in memory (`crates/helion-pqcrypto/tests/tls_kx_group_1024.rs`); a second implementation (Go 1.27 crypto/tls) and a live coordinator and node are still owed (#205). |
| `Protocol versions` | every rustls config Helion builds for its own mTLS | TLS 1.3 only on the REST listener, the gRPC listener and the node's coordinator channel. Clients to third parties (federation, webhooks, Postgres, S3) also offer TLS 1.2, which has no ML-KEM group. | `TLS13_ONLY` and `tls13_client_config` in `crates/helion-pqcrypto/src/ca.rs` (#204) | Hybrid on Helion's own mTLS; hybrid only where 1.3 is negotiated elsewhere | Coordinator-to-node dispatch and the node's Rust listener are TLS 1.3 (row below); plaintext only with `HELION_ALLOW_PLAINTEXT_DISPATCH=1`, development only. |
| `Job dispatch (coordinator to node)` | coordinator-to-node `Dispatch` RPC | TLS 1.3 mTLS, same provider and groups as the other Helion mTLS; certificates ECDSA P-256 | `GrpcNodeDispatcher` in `crates/helion-api/src/lib.rs`; `node_listener_config` and `coordinator_dial_config` in `crates/helion-pqcrypto/src/node_tls.rs`; the listener in `crates/helion-node/src/main.rs` | Hybrid on this path with `HELION_PQC_REQUIRED`; certificates quantum-vulnerable as in the `Node and CA certificates` row | `crates/helion-pqcrypto/tests/tls13_only.rs` handshakes the two dispatch configs in memory, and `strict_mode.rs` checks that strict mode refuses them on a classical provider. A dispatch between a running coordinator and node is still owed. |
| `Node and CA certificates` | node identity, CA | ECDSA P-256 (rcgen `KeyPair::generate` default; Go `internal/pqcrypto/ca.go:61, 118`). CA TTL 730 days, node cert 24 h by default, set by `HELION_NODE_CERT_TTL_HOURS`. | `crates/helion-pqcrypto/src/ca.rs` (`DEFAULT_CA_TTL_DAYS`, `DEFAULT_NODE_TTL_HOURS`) | Quantum-vulnerable (Shor breaks the signature; a forged cert authenticates a peer) | PQ or composite certificates once rustls / webpki accept them. That support is not established; it is not assumed here. |
| `Operator certificates` | browser mTLS | ECDSA P-256, 90-day default | `ca.rs` `DEFAULT_OPERATOR_TTL_DAYS`; Go `internal/pqcrypto/ca.go:235` | Quantum-vulnerable | Per-layer text: [operator-auth.md](operator-auth.md) section 4 (#210, landed); not restated here. Owner: none open. |
| `ML-DSA co-signature` | certificate checks in the TLS handshake and at node registration | ML-DSA-65 (ML-DSA-87 selectable with `HELION_PQC_DSA=87`) over the TBSCertificate without its `2.5.29.74` extension, signed with aws-lc-rs (`PqdsaKeyPair`, key held as a 32-byte seed), embedded in the certificate (2.5.29.72/.73/.74), verified in the handshake on both ends and at Register; level from `HELION_PQC_DSA`; the CA's key is persisted sealed (#200). Go: verified only at Register against an in-memory map by serial; no ML-DSA signature is in the certificate. | `crates/helion-pqcrypto/src/ca.rs`, `mldsa.rs`; Go `internal/pqcrypto/mldsa.go` (circl `mldsa65` hard-coded, no switch) | Hybrid when `HELION_PQC_REQUIRED=1` (both signatures verified); classical-only certificates accepted with a warning when off | None needed for the Rust build. |
| `JWT` | API tokens | HS256 (HMAC-SHA256); secret is 32 random bytes | `crates/helion-auth/src/token.rs` (`validate_token`; secret generation near `vec![0u8; 32]` filled by `rand::thread_rng()`); Go `internal/auth/jwt.go:339` | Quantum-safe (a 256-bit key keeps 128 bits against Grover) | None needed. |
| `WebAuthn` | hardware-authenticator login | ES256 and RS256 only (webauthn-rs-proto 0.5.5 `cose.rs` `secure_algs`, as read in #210) | `crates/helion-api/src/webauthn_handlers.rs` | Quantum-vulnerable | See [operator-auth.md](operator-auth.md) section 4 (#210, landed). Owner: none open. Web facts, each with its grade: Mozilla bug 2064183 reports no certified ML-DSA authenticator in the FIDO Metadata Service at filing and is still open (search excerpt); COSE ML-DSA values -49 (ML-DSA-65) and -50 (ML-DSA-87) come from a W3C list post (search excerpt); RFC 9964 is reported by a secondary source only; nothing was found on browser ML-DSA client certificates (absence of a result, not proof). |
| `Secret envelope` | secrets at rest | AES-256-GCM; 32-byte KEK, per-encrypt 32-byte DEK, random 12-byte nonces | `crates/helion-secretstore/src/keyring.rs` (`KEK_SIZE = 32`); Go `internal/secretstore/secretstore.go:433-460` (`cipher.NewGCM`) | Quantum-safe | None needed. |
| `Content hashes` | artifact digests, cert pins, WebAuthn user handle, analytics actor | SHA-256 | `crates/helion-artifacts/src/store.rs`, `local.rs`, `s3.rs`; `crates/helion-scheduler/src/certpin.rs` (`cert_fingerprint`); `crates/helion-webauthn/src/credential.rs`; `crates/helion-analytics/src/pg_sink.rs`; Go `internal/artifacts/*.go` | Quantum-safe | None needed. |
| `Audit tamper evidence` | daily audit log | SHA-256 Merkle root per day, signed with Ed25519 (a dedicated audit key) and ML-DSA at `HELION_PQC_DSA`; both must verify. Roots stored before signing, and every root when no `HELION_SECRETSTORE_KEK` is set, are unsigned. | `crates/helion-audit/src/merkle.rs`, `signing.rs`, `daily_root.rs` | Hybrid signature (Ed25519 + ML-DSA); the Merkle hash is quantum-safe | Landed (#207). The coordinator starts the daily-root loop, which computes one root per UTC day. Open: key rotation is not built. |
| `Webhook signatures` | outbound webhooks | HMAC-SHA256 | `crates/helion-webhooks/src/dispatch.rs` (`sign`); Go `internal/webhooks/delivery.go:164` | Quantum-safe for new webhooks. Caveat: `validate_secret` rejects secrets under `MIN_SECRET_BYTES = 32` (`validate.rs`), but `sign()` accepts any length and stored short secrets keep signing; the store only lists them (`weak_secret_ids` in `store.rs`). | Owner: none open (#208, landed). |
| `Outbound TLS clients` | reqwest in `helion-api` (federation) and `helion-webhooks` | At the default level X25519MLKEM768 first, classical groups as fallback, since a receiver may lack the hybrid one; with `HELION_PQC_REQUIRED` only X25519MLKEM768 is offered and a classical-only receiver fails. At `HELION_PQC_KEM=1024` SecP384r1MLKEM1024 first, then X25519MLKEM768, then the classical groups; with `HELION_PQC_REQUIRED` the two hybrid groups only, so a 768-only receiver still connects and a classical-only one fails. | `client_config` in `crates/helion-pqcrypto/src/outbound.rs` (#206) | Hybrid where the peer supports it | The outbound client negotiates the 1024 group with a test server offering only Helion's 1024 group, in memory (`crates/helion-pqcrypto/tests/outbound_kx_1024.rs`); a second implementation (Go 1.27 crypto/tls) is still owed (#205). The service probe in `helion-node` uses plain HTTP to 127.0.0.1. |
| `Postgres` | sqlx in `helion-analytics`, `helion-api`, `helion-coordinator` | sqlx's `tls-rustls-aws-lc-rs` provider, X25519MLKEM768 first, classical groups as fallback | the `sqlx` lines in those crates' `Cargo.toml`; `prefer-post-quantum` in `crates/helion-pqcrypto/Cargo.toml` (#206) | Hybrid where the server supports it | `HELION_PQC_REQUIRED` cannot be enforced here: sqlx has no provider hook. sqlx's default `sslmode=prefer` falls back to plaintext, so set `sslmode=verify-full`. The `HELION_PQC_KEM=1024` level does not reach sqlx; it keeps X25519MLKEM768 first. `crates/helion-analytics/tests/pg_tls_kx.rs` asserts the group offered first and negotiated, against a fake server. |
| `S3` | `aws-sdk-s3` | The SDK's aws-lc-rs client, X25519MLKEM768 first, classical groups as fallback | `S3Store::new` in `crates/helion-artifacts/src/s3.rs` (#206) | Hybrid where the endpoint supports it | `HELION_PQC_REQUIRED` cannot be enforced here: the SDK accepts a custom provider only behind an unstable build flag. An older SDK behavior version would select a client with no hybrid group. `crates/helion-artifacts/tests/s3_tls_kx.rs` asserts the group offered first and negotiated, against a fake server. |
| `Slurm client` | reqwest in `helion-slurm` | At the default level X25519MLKEM768 first, classical groups as fallback; with `HELION_PQC_REQUIRED` only X25519MLKEM768 is offered and a classical-only slurmrestd fails. At `HELION_PQC_KEM=1024` SecP384r1MLKEM1024 first, then X25519MLKEM768, then the classical groups; with `HELION_PQC_REQUIRED` the two hybrid groups only. | `client_config` and `client_config_with_roots` in `crates/helion-pqcrypto/src/outbound.rs` (#206) | Hybrid where the peer supports it | Plain http only on loopback or with `HELION_SLURM_ALLOW_HTTP`; no handshake run against a real slurmrestd. |

## 3. Parameter-set decision

Decision: keep ML-KEM-768 / ML-DSA-65 as the default. ML-KEM-1024 and
ML-DSA-87 are selectable with `HELION_PQC_KEM` / `HELION_PQC_DSA`
(#202). At the 1024 level TLS offers the SecP384r1MLKEM1024 hybrid group
first (#205). The Go build is not switched (circl
`mldsa65` is hard-coded).

Reasons:

1. NSA CSI "CNSA Suite 2.0 and Quantum Computing FAQ" v2.1 (December 2024,
   media.defense.gov/2022/Sep/07/2003071836/-1/-1/0/CSI_CNSA_2.0_FAQ_.PDF;
   search excerpt) names ML-KEM-1024 and ML-DSA-87 for all classification
   levels, so 768/65 is below CNSA 2.0. It binds national-security systems,
   which Helion is not.
2. The only hybrid TLS group in the lockfile's rustls is X25519MLKEM768, so
   #205 builds the 1024 group from aws-lc-rs P-384 and ML-KEM-1024. SecP384r1MLKEM1024 is code point
   4589 (0x11ED); it shares ECDH first then ML-KEM, with a client share of
   97 + 1568 = 1665 bytes (draft-ietf-tls-ecdhe-mlkem-00/-03; draft -05
   exists, May 2026; search excerpt).
3. ML-DSA-87 is selectable and is checked like 65 wherever the co-signature
   is checked (row `ML-DSA co-signature`).

Inference, not a stated requirement: this follows from the project's aim of
complete post-quantum hybrid cryptography and the repo's pattern of shipping
the stricter level as an opt-in switch. The default moves to 1024/87 when
#205 and #200 have landed and the owner chooses.

Backend decision (#209): ML-DSA runs on aws-lc-rs 1.18.1, the one
post-quantum implementation already linked (by rustls). `ml-dsa 0.1.1` says
it was never independently audited, and two stacks meant two sets of code to
track. The out-of-band ML-KEM had no caller and was deleted in 2c4c350. The
aws-lc-rs ML-DSA API is stable (no `unstable` feature). The key is held as
its 32-byte seed (`MlDsaKeyPair::seed`, `from_seed`), which is what #200
persists. Both stacks use the raw FIPS 204 public-key bytes (1952 at level
65, 2592 at 87) and the empty signing context (signature sizes 3309 / 4627).
Signatures are never persisted (in-memory map), so no stored signature has to
interoperate. `crates/helion-pqcrypto/tests/mldsa_sizes.rs` asserts these key
and signature sizes at both levels for aws-lc-rs; for the removed `ml-dsa`
crate, and for the empty signing context, they were read from source, not run.

Audit root signing (#207): the classical half is Ed25519 (aws-lc-rs), chosen
seed-only and deterministic like the ML-DSA key, not the TLS CA key. The
ML-DSA half runs at `HELION_PQC_DSA`. Both sign the same bytes: domain
`helion-audit-daily-root-v1`, then date, root, previous root hash and key id,
each length-prefixed, then chain index and event count. A late root also signs
the label `late`, length-prefixed, and the write time. Custody: both seeds
are sealed as one blob under the secretstore KEK in the auth store, never in
the audit store; no `HELION_SECRETSTORE_KEK` means no key and unsigned roots,
as for the CA. Public keys: the `AuditPublicKeys` JSON is stored in the auth
store and logged at coordinator start, and a verifier is handed them and
never reads them from the audit store. Old unsigned roots verify only before
the first signed root, and `require_signed` rejects them all. A persisted key
keeps its level until rotated. Sizes (Ed25519 public key 32 bytes, signature
64, sealed blob 67) are asserted in
`crates/helion-audit/tests/signed_roots.rs`.

## 4. Deprecation policy

Inference from the repo's fail-closed startup knobs, not an enforced rule.

- **Who rotates:** the operator, by restarting the coordinator with the new
  setting. Nothing rotates itself.
- **Nodes with old certs:** node certs live 24 h by default
  (`DEFAULT_NODE_TTL_HOURS`), set by `HELION_NODE_CERT_TTL_HOURS`,
  and are re-issued on each Register, so a level or algorithm change reaches
  every node within one TTL. The ML-DSA signature map is in memory and is lost
  at a coordinator restart (#200).
  Operator certs (90 days) and the CA (730 days) are re-minted by the
  operator: [operators/cert-rotation.md](../operators/cert-rotation.md).
- **Pinning a minimum:** `HELION_PQC_REQUIRED` pins "a hybrid group is
  offered", not a level. The level is pinned by `HELION_PQC_KEM` and
  `HELION_PQC_DSA`, which accept only 768/1024 and 65/87 and fail startup on
  anything else, so 512 and 44 can never be selected.
- **Order for a deprecated primitive:** record it here with a date; add a
  switch value or a new row; make the old value fail closed at startup; drop
  it after one cert TTL.

## 5. Open work

- #199 (landed): strict mode; edited `crypto.md` and the operators README, not this file.
- #200: gives the ML-DSA co-signature a caller; edits `ML-DSA co-signature`.
- #201: Go OID labels; edits `ML-DSA co-signature`.
- #202: this file and the `HELION_PQC_KEM` / `HELION_PQC_DSA` switches.
- #204 (landed): TLS 1.3 only on Helion's own mTLS; `Protocol versions` is written as landed.
- #205: SecP384r1MLKEM1024 group; edits `TLS key exchange` and section 3.
- #206 (landed): `Outbound TLS clients`, `Postgres` and `S3` are written as landed.
- #207 (landed): signed the audit Merkle root; edited row `Audit tamper evidence` and section 3.
- #208 (landed): webhook minimum secret; `Webhook signatures` is written as landed.
- #209 (landed): moved ML-DSA to aws-lc-rs; the out-of-band KEM was deleted earlier; edited row `ML-DSA co-signature` and section 3.
- #210 (landed): per-layer operator text in [operator-auth.md](operator-auth.md) section 4.
- #211 (landed): build tooling only; no row here.
- #213: TLS and caller checks on coordinator-to-node dispatch; edits `Protocol versions`.
