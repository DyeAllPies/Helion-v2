> **Audience:** operators
> **Scope:** Mint, install, rotate, and revoke dashboard-operator client certificates (features 27 + 31).
> **Depth:** runbook

# Operator Certificate Guide (feature 27 — browser mTLS)

This guide walks through minting a dashboard operator client
certificate, importing it into the browser's certificate store, and
validating end-to-end that `HELION_REST_CLIENT_CERT_REQUIRED=on`
blocks cert-less traffic.

See [security/operator-auth.md § 1](../security/operator-auth.md#1-browser-mtls-feature-27)
for the threat model + safety properties this guide backs.

## Prerequisites

- An admin JWT for the coordinator (`HELION_TOKEN`).
- The coordinator's CA certificate PEM (`HELION_CA_FILE`). Export from
  a known-good client, or copy from the coordinator's state volume.
  Optional: without it the CLI uses the system trust store, which does
  not hold the coordinator's own CA.
- The CLI binary: `cargo build --release -p helion-cli` puts
  `helion-issue-op-cert` in `target/release/`. It needs a Rust toolchain
  and a C compiler, not Go.

## 1. Mint a P12 for an operator

```sh
export HELION_COORDINATOR=https://coord.helion.internal:8080
export HELION_TOKEN="<admin-jwt>"
export HELION_CA_FILE=/etc/helion/ca.pem

helion-issue-op-cert \
  --operator-cn  "alice@ops" \
  --ttl-days     90 \
  --p12-password-file ./alice.p12.pass \
  --out          alice.p12
```

Notes:

- **Always use `--p12-password-file`**, not `--p12-password`, in
  shared-host environments. The flag appears in `ps aux` and shell
  history; a file read once is invisible to both.
- `--ttl-days` is capped server-side at the CA's remaining life.
  Without it the coordinator uses `HELION_OPERATOR_CERT_TTL_DAYS`
  (default 90, a sane quarterly rotation); feel free to set it lower
  for high-privilege operators.
- A `HELION_CA_FILE` bundle is trusted whole, and only it. Put the
  coordinator's current CA first: only the first certificate's ML-DSA
  key judges co-signatures, so when it has one, a co-signed server
  certificate from another CA in the file is refused.
- An empty `HELION_CA_FILE` is refused. One PEM block that does not
  decode (bad base64, or BEGIN and END labels that differ) refuses the
  whole file, where the Go program skipped it.
- Redirects are not followed: point `HELION_COORDINATOR` at the
  coordinator itself.
- `--out` is left with mode 0600, an existing file included.
- Each issuance mints a fresh serial; there is no "re-issue" path.
  Lost P12? Mint a new one, and revoke the old serial: it stays
  valid until it expires or is revoked.

Sample output:

```
issued operator cert:
  common_name      alice@ops
  serial_hex       180e0f20ac7b6...
  fingerprint_hex  b4a29e2...
  not_before       2026-04-19T18:42:01.1234Z
  not_after        2026-07-18T18:42:01.1234Z
  p12              alice.p12 (2310 bytes)

This issuance was recorded in the audit log (event type: operator_cert_issued). Serial 180e0f20ac7b6... can be revoked with POST /admin/operator-certs/180e0f20ac7b6.../revoke.
```

The times are RFC 3339 and the serial is lowercase hex.

## 2. Import the P12 into the operator's browser

### Chrome / Edge (Linux, macOS, Windows)

1. Settings → Privacy and security → Security → Manage certificates
2. On the **Your Certificates** tab click *Import*.
3. Select `alice.p12` and enter the P12 password from
   `alice.p12.pass`.

Chrome/Edge will prompt for which site the cert should be used for
automatically when you next hit the coordinator's URL.

### Firefox

1. `about:preferences#privacy` → Certificates → View Certificates
2. **Your Certificates** tab → Import, select `alice.p12`, enter
   password.

Firefox will prompt for the cert on the first TLS handshake with
the coordinator. Check *Remember this decision* to avoid prompting
on every request.

### Safari (macOS)

Double-click `alice.p12` in Finder. macOS imports it into the login
keychain automatically; you'll be asked for the P12 password, then
for your login password to authorise the import.

### curl / command-line tools

```sh
curl --cert-type P12 \
     --cert alice.p12:$(cat alice.p12.pass) \
     --cacert $HELION_CA_FILE \
     -H "Authorization: Bearer $HELION_TOKEN" \
     "$HELION_COORDINATOR/jobs?page=1&size=5"
```

## 3. Validate the three tiers

### Staged rollout

Flip the coordinator to `warn` first:

```sh
HELION_REST_CLIENT_CERT_REQUIRED=warn helion-coordinator ...
```

Every cert-less request now lands an `operator_cert_missing` audit
event (viewable via `GET /audit?type=operator_cert_missing`). Once
the audit log shows only the operators who are still on bearer-only
access, send them this guide, wait for them to import their certs,
then flip to `on`.

### Full enforcement

```sh
HELION_REST_CLIENT_CERT_REQUIRED=on helion-coordinator ...
```

Now cert-less requests return `401 client certificate required (HELION_REST_CLIENT_CERT_REQUIRED=on)`.

### Health exemption

`/healthz` and `/readyz` always serve even in `on` mode, because
k8s-style liveness / readiness probes can't present client certs.
These endpoints expose no operational detail worth protecting.

## 4. What's audited

| Event | When |
|---|---|
| `operator_cert_issued`  | Successful `POST /admin/operator-certs`. Detail: `common_name`, `serial_hex`, `fingerprint_hex`, `not_before`, `not_after`, and (if the issuer was itself cert-mTLS-authenticated) `operator_cn`. |
| `operator_cert_reject`  | Request to the same endpoint that fails validation (bad body, short password, empty CN). Detail: reject `reason`. |
| `operator_cert_missing` | In `warn` mode, fires on every cert-less request. In `on` mode, fires on the cert-less request that gets 401'd. Detail: `path`, `remote_addr`, plus `enforced: true` in `on` mode. |

All other audit events (job_submit, secret_revealed, etc.) now
carry an `operator_cn` detail whenever the request arrived with a
verified cert, so reviewers can attribute actions beyond the JWT
subject.

## 5. Rotation

Operator certs default to a 90-day TTL. There's no auto-rotation
today — mint a new P12 ahead of expiry and have the operator
import it. The old cert keeps working until it expires, unless it
is revoked.

Full revocation (before expiry) shipped in [feature 31](https://github.com/users/DyeAllPies/projects/4 "Helion project board").
Use `POST /admin/operator-certs/{serial}/revoke` with curl or the
dashboard (feature 32); neither CLI program revokes. The body is
`{"reason": "...", "common_name": "..."}`, and `reason` is required:

```sh
curl --cacert "$HELION_CA_FILE" \
     -H "Authorization: Bearer $HELION_TOKEN" \
     -H "Content-Type: application/json" \
     -d '{"reason": "laptop lost", "common_name": "alice@ops"}' \
     "$HELION_COORDINATOR/admin/operator-certs/<serial>/revoke"
```

With `HELION_REST_CLIENT_CERT_REQUIRED=on`, curl also needs an
operator certificate. curl does not prompt for a P12 password (seen
with 8.5.0), so hand it over on stdin, not the command line: pipe this
into the same command with `-K - --cert-type P12` added.

```sh
printf 'cert = "admin.p12:%s"\n' "$(cat admin.p12.pass)"
```

A backslash or double quote in the password must be escaped there with a
backslash (`\\`, `\"`).

A revoked cert is refused with 401 when the tier is `on`, and treated
as no cert at all in `warn`.

## 5a. Dashboard issuance flow (feature 32)

Admins who prefer a browser flow over the CLI can issue operator
certs from the dashboard.

**Prerequisites**

- An admin JWT stored in the dashboard session (not a node/job
  token — the UI hides admin links for non-admin roles, and the
  server refuses non-admin requests at 403 regardless).
- The coordinator must have wired feature-27 issuance
  (`SetOperatorCA(bundle.CA)`) so `POST /admin/operator-certs`
  exists.

**Steps**

1. Sign in to the dashboard as an admin. A new **Operator
   Certs** link appears in the sidebar (purple
   `verified_user` icon). Non-admin users do not see it.
2. Fill the issue form:
   - **Common Name** — the operator's human identifier
     (`alice@ops` is the convention). 1–256 bytes, no NUL,
     no `=`.
   - **TTL (days)** — default 90, hard cap 365.
   - **PKCS#12 Password** — click the **GEN** button for a
     24-char CSPRNG password (uses `crypto.getRandomValues`,
     not `Math.random`), or type your own ≥8 chars.
3. Click **Issue cert**. The server mints the cert + P12,
   audits `operator_cert_issued` before returning, and the
   response renders:
   - **Cert metadata** — CN, serial, fingerprint, validity
     window.
   - **PKCS#12 password** — shown ONCE. A "Copy to clipboard"
     button is provided alongside.
   - **Download P12** button — DISABLED until you tick
     **I have saved the password somewhere safe**.
4. Save the password to your operator's credential manager
   channel (password manager, sealed envelope, whatever your
   org uses). Tick the confirmation. The password field
   clears and goes read-only — you cannot copy it again.
5. Click **Download P12**. The browser downloads
   `<common_name>.p12`; the dashboard immediately revokes the
   blob URL so the browser cache doesn't hang onto it.
6. Hand the P12 + password to the operator through whatever
   channel you already use. Import steps from §2 of this
   guide apply verbatim.

**Defensive guarantees the dashboard provides**

- Neither the password nor the P12 bytes are written to
  `localStorage`, `sessionStorage`, `IndexedDB`, or cookies.
- `ngOnDestroy` zeroes the in-memory password + P12 state when
  the route changes, so navigating away before clicking
  **Clear** still drops the cached bytes.
- The blob URL is revoked immediately after the download
  triggers — the browser's blob cache window is seconds, not
  the rest of the session.
- Browser autofill is discouraged via
  `autocomplete="one-time-code"` on the password input.

**Known limitation — screenshots**

Nothing the UI does stops an admin from screenshotting the
one-time password. Operational procedure is the mitigation:
run dashboard issuance on a locked-screen workstation, not a
shared one.

## 5b. Dashboard revocation flow (feature 32)

From the same **Operator Certs** page:

- **Revoke a cert** — paste the hex serial (accepted with or
  without `0x` prefix, case-insensitive), enter a required
  reason, click **Revoke**. Idempotent — revoking an already-
  revoked serial returns the original record with an
  "was already revoked" note.
- **Revoked certs** table — live list of every revoked cert
  with its CN, reason, timestamp, and the admin Principal who
  revoked it. Refreshes automatically after each revoke and
  via an explicit **Refresh** button.

## 6. Known limitations

- **Without `HELION_SECRETSTORE_KEK` the CA is regenerated on
  coordinator restart**, which invalidates all issued operator AND
  node certs (see [upgrade-rust-images.md](upgrade-rust-images.md)).
  In a production multi-operator deployment this is disruptive; set
  the KEK there.
- **Compromised browser process.** A malicious extension or code
  running inside the operator's browser can use the imported cert
  directly. Hardware-bound keys (WebAuthn / YubiKey) mitigate this;
  see [feature 34](https://github.com/users/DyeAllPies/projects/4 "Helion project board").
- **Flat authority.** Every operator cert grants the same
  coordinator access; `operator_cn` gives attribution but not
  permission scoping. Richer identity → token binding shipped
  in [feature 33](https://github.com/users/DyeAllPies/projects/4 "Helion project board"):
  admins mint a JWT with `bind_to_cert_cn: alice@ops` and the
  coordinator refuses the token anywhere Alice's cert isn't
  presenting. A leaked bound JWT is useless outside the
  operator's browser.

## 7. Binding tokens to operator certs (feature 33)

Once Alice has a cert installed (§2) and the coordinator is
running with `HELION_REST_CLIENT_CERT_REQUIRED` set to `warn`
or `on`, admins should mint Alice's JWT with the
`bind_to_cert_cn` field set:

```bash
curl -X POST https://helion.example.com/admin/tokens \
  -H "Authorization: Bearer $ADMIN_JWT" \
  -H "Content-Type: application/json" \
  -d '{
    "subject": "alice",
    "role": "admin",
    "ttl_hours": 8,
    "bind_to_cert_cn": "alice@ops"
  }'
```

The response echoes `bound_to_cert_cn: "alice@ops"`. Alice
pastes the JWT into the dashboard; her browser already has the
cert imported, so `POST /jobs` succeeds. Bob, with Bob's cert
imported and Alice's stolen JWT, gets 401 — the middleware
sees `required_cn: alice@ops` but the cert CN is `bob@ops`.

**Auditing:** every refusal emits `token_cert_cn_mismatch`
with the subject, required CN, observed CN (or `""` for
cert-less), remote address, path, and JWT JTI. Dashboards
should alert on spikes in this event — it's the strongest
signal a leaked admin token is being probed.

**Rotation playbook:** on the day feature 33 is rolled out,
admins re-mint every known admin token with
`bind_to_cert_cn` set, then revoke the older unbound JTIs
via `DELETE /admin/tokens/{jti}`. The TTL on un-revoked
unbound tokens bounds the exposure window.
