# Confirmed gotchas (read on demand, not every session)

Specific traps hit in past sessions. Check here if you're about to do one
of the things below; otherwise skip this file.

**`helion_persistence::Store::open` (redb-backed) panics with
`Persistence(DatabaseOpen(DatabaseAlreadyOpen))` if you open a second
handle at the same path while the first is still alive** (#149, 2026-07):
common in "simulate a restart" tests (`restore_repopulates_index_from_disk`-
style) where the pattern is open → write → drop → reopen → restore. If the
first `Store`/`JobStore`/`WorkflowStore` isn't dropped (e.g. it's still
borrowed across the reopen because both live in the same `let` binding
scope), the second `open()` fails at runtime, not compile time. Fix: wrap
the first store's usage in its own `{ }` block so it drops before the
second `open()` call — see `store.rs`'s/`workflow_store.rs`'s
`rewrap_all_advances_stale_envelopes_to_the_active_kek` tests.

**rustls `ServerConfig`/`ClientConfig::builder()` panics with "Could not
automatically determine the process-level CryptoProvider"** (#121,
2026-07, first real `test-rust-docker.sh` run): a crate can request
`rustls = { features = ["ring"] }` and still end up in a binary that also
links `aws-lc-rs` — Cargo unifies rustls's provider features across the
whole workspace, and something like `aws-sdk-s3`/`sqlx`'s rustls feature
defaults to `aws-lc-rs`. With both providers compiled in, rustls refuses
to auto-pick and panics the first time any `ServerConfig`/`ClientConfig`
builder actually runs — this hits the *real* coordinator/node binaries at
TLS-config build time, not just `cargo test`. Fix at the call site (not
Cargo.toml): explicitly `rustls::crypto::ring::default_provider()
.install_default()` once, behind a `std::sync::Once`, before building any
rustls config (see `crates/helion-pqcrypto/src/ca.rs`'s
`ensure_crypto_provider`). Don't assume disabling default-features
elsewhere fixes it — feature unification means one crate anywhere in the
graph enabling `aws-lc-rs` is enough.
This is a **per-call-site** fix, not a per-binary one: `helion-pqcrypto`'s
`ensure_crypto_provider` only runs when code goes through its own
`server_tls_config`/`node_tls_config`. #121's Docker E2E smoke test
(2026-07) hit the identical panic a second time in `helion-node::main`,
which builds a `tonic::ClientTlsConfig` directly (bypassing
`helion-pqcrypto` entirely) — needed its own `Once`-guarded install
right before that build. Also note tonic's `Endpoint::tls_config()`
builds its rustls `ClientConfig` **eagerly** (unlike the server side,
which appears to defer until first accept) — the install must happen
before that call, not just before `connect_lazy()`/first use. Grep for
existing `rustls::crypto::ring::default_provider().install_default()`
call sites before assuming a new binary/crate needs a fresh one, but
don't assume one memory means every binary is covered, either.

**Extracting a verified TLS peer certificate per-connection with
`axum-server` + rustls** (#154, 2026-07): `axum::serve` has no TLS variant
and gives no access to `rustls::ServerConnection` at all. The working
pattern is `axum-server`'s `Accept` trait, not a tower layer or axum
extractor: wrap `axum_server::tls_rustls::RustlsAcceptor` in a custom
`Accept<I, S>` impl whose `accept()` calls the inner acceptor first (to
get the `TlsStream<I>`), then reads `stream.get_ref().1.peer_certificates()`
(the `rustls::ServerConnection` half of `tokio_rustls`'s `TlsStream::get_ref()`
pair) and stamps the result into the request via `axum::Extension(value)
.layer(service)` (`tower::Layer`, needs a direct `tower` dependency to
`use` the trait even though it's transitively present). Handlers/extractors
then read it with the ordinary `Extension<T>` `FromRequestParts` impl. This
happens once per TCP connection, not per request — fine for REST (one
peer identity per connection), would be wrong for anything multiplexing
distinct peer identities over one connection. `rustls::server::
WebPkiClientVerifier::builder(roots).allow_unauthenticated().build()` is
the "verify-if-given" `ServerConfig` (Go's `tls.VerifyClientCertIfGiven`
equivalent) — omit `.allow_unauthenticated()` for "required".
`x509_parser::certificate::X509Certificate::from_der` + `.subject()
.iter_common_name()` extracts the CN from the raw peer-cert DER; `CA`
already depends on `x509-parser` for this (`parse_cert_serial`), reuse
that pattern rather than re-deriving it.

**A shared, widely-constructed state struct (e.g. `helion-api`'s
`AuthState`) is the wrong place to add a field for one narrow feature**
(#154, 2026-07): `AuthState { tokens, groups }` is constructed at 50+
call sites across the crate (every `*ApiState`'s test fixtures included).
Adding a field there for a single feature (e.g. a client-cert tier or an
audit logger) means touching every one of those sites just to compile,
which is a large, risky, hard-to-review diff for a feature most of those
call sites don't care about. Prefer a separate, independently-constructed
type (its own module, its own extractor) that only the routes/call sites
that actually need the feature wire in — see `helion_api::mtls`'s
`MaybeVerifiedPeerCert`, added alongside `AuthState` rather than folded
into it. Revisit only once enough features actually need the same shared
field that the fan-out cost is worth paying once.

**Docker/Windows-Git-Bash gotchas (protobuf-compiler apt trap,
`rust-docker-check.sh` usage/caching, MSYS path mangling, backgrounded-
build visibility, CRLF entrypoint scripts, etc.) now live in
`helion-docker`'s `gotchas.md`** — check there before hand-rolling any
`docker`/`Dockerfile` work, not here.

**Extracting `/tmp` files for a subagent on Windows** (#72, 2026-06): Git
Bash's `/tmp` is a Git-for-Windows mount, not `C:\tmp`, and `Read`/`Glob`
don't resolve it the way Bash does. Write extracted files to the session
scratchpad (always an absolute Windows path) instead, or run `cygpath -w
/tmp` and hand the agent the resulting `C:\Users\...` path.

**Pre-1.0 crate APIs — any crate, not just PQC/crypto**: don't guess
signatures from a half-remembered example — read the vendored source under
`~/.cargo/registry/src/index.crates.io-*/<crate>-<version>/src/`
(`Bash`/`Grep`, no docs.rs round trip needed). Confirmed in #80: `ml-dsa`'s
`Generate` trait needs `features = ["rand_core"]` not on by default;
`rcgen` 0.14's `CertificateParams::from_ca_cert_pem` is `pub(crate)`-only
despite appearing in the crate's own doc examples. Confirmed again in #95
on `prometheus` 0.14 (no crypto involved — this trap isn't PQC-specific):
`prometheus::core::Collector: Sync + Send`, which `Registry::register`
needs as `'static`. A first draft held `&'a dyn JobCounter`-style borrowed
trait-object fields on the `Collector` impl, which compiles fine on its
own but fails at the `register()` call site with an opaque "cannot be
shared between threads safely" error pointing at `Send`, not `'static` —
easy to chase as a thread-safety bug instead of recognizing it as a
lifetime mismatch. Any type that's going to implement `Collector` (or
similarly be handed to a `Box<dyn Trait>`-erasing constructor) needs
`Arc<dyn Trait>` fields from the start, not `&'a dyn Trait` — check the
trait bounds on the constructor you're registering with *before* choosing
borrowed-vs-owned for the struct's fields, not after the first build
error.

**`aws-sdk-s3`'s streaming `PutObject` body needs a `Send + Sync + 'static`
source — a borrowed `&mut dyn AsyncRead` can't supply one.** Confirmed in
#98: `aws_smithy_types::body::SdkBody::from_body_1_x` (the path to wrap a
`tokio_util::io::ReaderStream` + `http_body_util::StreamBody` into a
`ByteStream` for true zero-buffer streaming) requires `T: http_body::Body
+ Send + Sync + 'static`. `&mut dyn AsyncRead` references aren't `Sync`
(trait objects over `&mut` aren't, regardless of the underlying type) and
aren't `'static` when borrowed from a caller's stack frame — both fail at
the `from_body_1_x` call site, not at the `ReaderStream`/`StreamBody`
construction, so the error surfaces several types removed from the actual
cause. If the `Store::put`-style trait signature you're working with takes
a borrowed reader (this crate's does, deliberately, to avoid forcing
callers to box/own their input), don't chase the `Send`/`Sync` bound by
wrapping in `Arc<Mutex<_>>` or an `unsafe impl Sync` — instead bound peak
memory with manual chunked reads (`read` in a loop up to a fixed chunk
size) and issue either a single bounded `PutObject` (payload fits in one
chunk) or a server-side multipart upload (`create_multipart_upload` /
`upload_part` / `complete_multipart_upload`, one part per chunk). See
`crates/helion-artifacts/src/s3.rs`'s `read_chunk`/`AwsS3Client::put_object`
for the pattern.

**`helion-proto` generated code has no `helion::` submodule**, despite the
proto's `package helion;` declaration — `tonic::include_proto!` expands at
the crate root, so it's `helion_proto::DispatchRequest`, not
`helion_proto::helion::DispatchRequest`. Confirmed in #83 (guessed nested
form, got `E0432`). Verify with `cargo doc -p helion-proto --no-deps` or by
grepping `target/debug/build/helion-proto-*/out/helion.rs` before importing
from any tonic/prost crate in this workspace.

**`helion-node`'s binary target doesn't build on Windows either, not just
`helion-runtime`** (#84, 2026-06-30): `runtime_client.rs` imports
`tokio::net::UnixStream` unconditionally (no `cfg(unix)` gate), so
`cargo build/check/test/clippy -p helion-node` fails on native Windows
with `E0432` regardless of what else in the crate changed — confirmed
this was already true before #84's changes (checked via `git stash`).
If you need to verify Rust you're adding to this crate actually compiles
on a Windows session, isolate it: temporarily add a `[lib]` target whose
`src/lib.rs` only does `pub mod <your_module>;` (skip `server`/
`runtime_client`), `cargo check/test -p helion-node --lib`, then delete
the lib scaffold before committing — the crate itself stays bin-only.
Don't add a permanent `[lib]` target just to route around this; it
changes the crate's public shape for a one-session verification need.

**The `[lib]`-scaffold workaround above doesn't help when the change is
in `main.rs`/`server.rs` themselves** (#136, 2026-07-01): those modules
pull in `runtime_client`/`gpu` (the actually Unix-gated code) through the
normal module tree, so there's no isolated subset to `--lib` check. The
only way to verify on a Windows session is a real Linux build via
`helion-docker`'s `scripts/rust-docker-check.sh` — see that skill (and
its `gotchas.md`) for usage, caching behavior, and the Docker-specific
traps (exit-code-through-`tail`, backgrounded-build orphans/visibility,
etc.) around it. Don't hand-roll a fresh `docker run` for this; use the
script.

**Setting a directory's mtime for a "stale entry" test fails on Windows**
(#84): `std::fs::File::open(dir).unwrap().set_modified(t)` works on Unix
but returns `PermissionDenied` opening a directory as a file on Windows.
Use the `filetime` crate's `filetime::set_file_mtime` instead — it's
cross-platform and doesn't require opening the path as a file handle.

**No `wrapperspb.StringValue` equivalent in Rust**: `prost_types` doesn't
ship a generic wrapper-message type (`prost_types::StringValue` isn't
real as of prost 0.13). Define a small local `#[derive(prost::Message)]`
struct in the test file instead — same role the Go suite's
`wrapperspb.StringValue` stand-in plays. Confirmed in `helion-persistence`/#68.

**Spawning a `'static` background task off a `&self` tonic RPC handler**
(#102, 2026-06-30): tonic's generated server wraps your service in an
`Arc` internally, but trait methods still only get `&self` — there's no
`Arc<Self>` available inside the method to clone into a `tokio::spawn`.
Any field you need inside the spawned task has to be individually
`Clone`-able and owned, not borrowed. This bit two fields porting
service-job dispatch (the Dispatch RPC ACKs immediately and continues
the job in the background): `gpu::Lease<'a>` borrowed `&'a GpuAllocator`
(fine for the old synchronous-only path, broken once a lease needs to
outlive the RPC) — fixed by having `Lease` own an `Arc<GpuAllocator>`
instead, with `allocate` taking `self: &Arc<Self>`. Same issue for
`Server`'s atomic counters, which a spawned task needs to decrement on
completion — fixed by wrapping them `Arc<AtomicI32>` instead of bare
`AtomicI32`. Check every field a background task touches for `Clone +
'static` *before* writing the `tokio::spawn` call, not after the borrow
checker rejects it.

**When a phase issue is too big for one session** (#70, then recursed at
#75 out of #72/#73): deliver the slice the issue body calls
load-bearing, file separate follow-ups with explicit `Depends on:` lines
for the rest, board them, then close the original against its narrowed
deliverable — state in the close comment which follow-ups carry the rest
and confirm they don't block the next phase. Don't merge a partial slice
and leave the issue open with no record of what's left. This can recurse:
a follow-up issue can itself be scoped from a Go file list that doesn't
match the Rust data model's actual current fields (#75: `JobRecord` had
none of the fields `dispatch.go`/`usage.go`/`shares.go` needed) — that's
only discoverable by reading the crate, not the issue body. Apply the same
split playbook again rather than forcing the full scope through because
"it's already a follow-up."

**`axum::extract::ws::WebSocketUpgrade` rejects before your handler body
runs if the request isn't a real WS upgrade — pre-upgrade checks (job
existence, feature-flag gates) still work in production but can't be
exercised with a plain `reqwest::get`** (#90, 2026-06). All function-
parameter extractors run in declared order and short-circuit on the first
rejection, but `WebSocketUpgrade` validates `Connection: Upgrade`/
`Upgrade: websocket` headers regardless of where it sits in the parameter
list — a plain GET (no upgrade headers) fails extraction with a 400
*before* any in-body `if state.jobs.get(&id).is_err() { return 404 }`
logic runs, even though that check is written ahead of `ws.on_upgrade(...)`
in the handler. This only breaks when testing with a non-WS HTTP client;
a real WebSocket client (handshake headers present) reaches the body
fine and gets the correct 404/501. Test pre-upgrade rejections with a
real WS client instead (`tokio-tungstenite::connect_async` as a dev-dep,
not in this crate's runtime deps) and match on
`tungstenite::Error::Http(response)` for the status code — `axum = "0.8"`
also needs `features = ["ws"]` explicitly, it's not in the default
feature set.

**`tokio`'s `"full"` feature does not include `"test-util"`** (#116,
2026-06-30): `#[tokio::test(start_paused = true)]` (needed to assert a
periodic-ticker push — e.g. a WS handler with a `tokio::time::interval` —
fires without the test actually sleeping wall-clock seconds) fails with
`no method named start_paused found for struct Builder` even when
`[dev-dependencies] tokio = { features = ["full"] }` is already set.
`"full"` deliberately excludes `test-util` (it's dev/test-only surface,
not something a "give me everything" production feature should pull in).
Add `"test-util"` explicitly alongside `"full"` in the crate's
dev-dependency line.

**Extracting a certificate's serial number from presented DER bytes needs
`x509-parser`, not the `rcgen`/`rustls-pki-types` types already in
`helion-pqcrypto`** (#134, 2026-07): `CA::issue_node_cert` returns the
serial it generated (`IssuedCert.serial: u64`), but a caller that only has
a *presented* cert (e.g. Register-RPC DER bytes from a node, mirroring
Go's `VerifyNodeCertMLDSA(derBytes []byte)`) has no way to recover that
serial from `rcgen::CertificateParams` or `rustls_pki_types::CertificateDer`
— neither exposes parsed TBS fields. Pulled in `x509-parser` (already a
transitive dep in `Cargo.lock` via `rcgen`, just not a direct one) and used
`X509Certificate::from_der(..).raw_serial()` to get the DER INTEGER's raw
bytes. Two traps: (1) `tbs_certificate.serial` is `num_bigint::BigUint`
only when asn1-rs's `bigint` feature is enabled (not guaranteed on) — use
`raw_serial()` (`&[u8]`) instead and reconstruct the `u64` manually; (2)
DER INTEGERs prepend a `0x00` pad byte when the raw value's high bit is
set (to keep it non-negative) — since `fresh_serial()` here is nanosecond
timestamps that easily set the high bit, strip a `raw.len() > 8 && raw[0]
== 0` leading byte before right-aligning into an 8-byte buffer, or the u64
reconstruction is silently wrong (extra byte overflows the 8-byte buffer
instead of parsing). See `crates/helion-pqcrypto/src/ca.rs`'s
`parse_cert_serial`/`verify_node_cert_mldsa_der`.

**`sqlx::Transaction` passed as `&mut Transaction<'_, Postgres>` into a
helper function needs a double deref (`&mut **tx`), not `&mut *tx`, to
satisfy `Executor`** (#100, 2026-06). `Transaction<DB>` implements
`DerefMut<Target = DB::Connection>`, and `&mut DB::Connection` (e.g.
`&mut PgConnection`) is what implements `Executor` — not `&mut
Transaction` itself. When a function *owns* the transaction
(`tx: Transaction<'_, Postgres>`, as in this crate's `migrations.rs`),
`&mut *tx` already reaches the connection and compiles. When a function
instead takes the transaction *by reference* (`tx: &mut Transaction<'_,
Postgres>`, needed to thread one transaction through several upsert
helper calls in sequence), `*tx` only strips the outer `&mut` and lands
back on `Transaction` — one more `*` is required to reach the
connection. The compiler error (`the trait bound &mut Transaction<'_,
Postgres>: Executor<'_> is not satisfied`) doesn't say "add another
deref"; it lists unrelated `Executor` impls (`&mut PgConnection`, `&mut
PgListener`, `&Pool`) which makes the fix non-obvious on first read.

**Any crate that transitively depends on `webauthn-rs-core` breaks native
Windows builds, even with `default-features = false`** (#125, 2026-07):
`webauthn-rs-core` unconditionally depends on `webauthn-attestation-ca`,
which depends on the `openssl` crate (not `rustls`) regardless of
`webauthn-rs`'s own feature flags -- `cargo tree -p <crate> -i
openssl-sys` confirms the chain. `openssl-sys`'s build script fails on
Windows without a manually-installed OpenSSL + `OPENSSL_DIR` env var, so
`cargo build/check/clippy/test` for any crate pulling in `webauthn-rs`
(directly or transitively) needs the same Docker-Linux-build workaround
`helion-node`/`helion-coordinator` already need for their Unix-only
`tokio::net::UnixStream` imports (see `helion-docker`'s
`rust-docker-check.sh`) -- this isn't specific to WebAuthn's own code,
so don't waste time trying to feature-flag it away.

**`tonic::transport::Channel::tls_config(...)` does not actually enable
TLS unless the endpoint URI scheme is `https://`** (#140, 2026-07-01):
`tonic`'s client `Connector::call` only invokes the TLS connector when
`uri.scheme_str() == Some("https")` — calling `.tls_config(cfg)` builds
and stores the rustls `ClientConfig`, but an `http://` endpoint silently
skips the handshake entirely and the channel carries plaintext HTTP/2. Against
a coordinator whose gRPC listener is TLS-only, this doesn't error at
`tls_config()` or `connect_lazy()` time — it fails on the first real RPC
with `hyper::Error(Io, BrokenPipe)` / "connection closed because of a
broken pipe", which looks identical to a TLS *handshake* failure (wrong
CA, rejected client cert, etc.) and sent one session chasing the wrong
root cause (#140 was originally scoped as a client-cert-chain problem;
the actual first-order bug was this scheme mismatch — `helion-node`'s
`normalize_endpoint` always prepended `http://` even with `--ca-cert`
set). Any endpoint string headed into a `ClientTlsConfig`-configured
channel must be built as `https://` explicitly — don't rely on
`tls_config()` alone, and don't assume a "broken pipe" transport error
during mTLS bring-up is necessarily about certificates.
