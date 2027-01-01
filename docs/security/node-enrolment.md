> **Audience:** engineers + operators
> **Scope:** How the Rust coordinator admits and identifies a node: join token, client-certificate CN binding, re-registration, upgrade order.
> **Depth:** reference

# Node enrolment and identity

This describes the Rust coordinator.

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
(24 hours by default, set by `HELION_NODE_CERT_TTL_HOURS`). A node whose key may be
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
step. A volume or host folder written by an earlier Rust image belongs to
999:999 and needs `chown -R 100:101`.

**Limit: the key is only as safe as the jobs.** A job runs as the node's
user. The Rust runtime's job sandbox
([runtime.md § 6](runtime.md#6-job-filesystem-sandbox-225)) is what keeps the
identity file and the coordinator's root token from it. With
`HELION_RUNTIME_SANDBOX=off`, or with `HELION_RUNTIME=go` (Go build only), a job can read the
node's key. The tests for the sandbox's filesystem refusals have run in the
Debian 12 container; the signal and socket refusal has not been run.

**Go build.** It has the same gap: `internal/grpcserver/handlers.go` trusts
`req.NodeId`, and `RequireAnyClientCert` in `internal/pqcrypto/ca.go` verifies
no chain (#224). A Go node cannot send the join token, so a coordinator admits
one only with `HELION_ALLOW_OPEN_REGISTRATION=1`; no compose file here sets it.
