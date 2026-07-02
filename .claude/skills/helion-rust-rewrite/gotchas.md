# Confirmed gotchas (read on demand, not every session)

Specific traps hit in past sessions. Check here if you're about to do one
of the things below; otherwise skip this file.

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

**`scripts/test-rust-docker.sh` / CI's `test-rust` job, Debian's
`protobuf-compiler` apt package** (#121, 2026-07): doesn't pull in
`/usr/include/google/protobuf/*.proto` (the well-known types —
`timestamp.proto` etc.) — those ship in the separate `libprotobuf-dev`
package. Without it, any crate whose `.proto` imports a well-known type
fails `tonic_build`/`prost_build` with "Import ... was not found", even
though the same `.proto` compiles fine on a dev machine with a
full protoc release-zip install (which bundles `include/google/protobuf`
next to the binary). Install both packages together. Also: `rust:1-*`
Docker images ship no `clippy` component by default (unlike CI's
`dtolnay/rust-toolchain@stable` step, which requests it explicitly) —
`rustup component add clippy` before the first `cargo clippy` call in any
Dockerfile/script that talks to the image's toolchain directly.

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
only way to verify on a Windows session is a real Linux build: `docker
run --rm -v "$(pwd)":/app -v <a-named-volume>:/usr/local/cargo/registry
-w /app rust:1-bookworm bash -c "apt-get update -qq && apt-get install
-y -qq protobuf-compiler && cargo build/clippy/test -p helion-node -p
helion-coordinator ..."` (install `protobuf-compiler` via apt in the
*same* `bash -c`, separately from `rustup component add clippy` — mixing
an invalid apt package name like `clippy` into the same `apt-get install`
call fails the whole apt invocation silently past `-qq`, which then
surfaces later as a confusing "Could not find protoc" from
`helion-proto`'s build script rather than an apt error). This is a real
Linux compile, not the docker-compose E2E gate `make test-rust-docker`
covers — running it per-issue for `helion-node`/`helion-coordinator`
changes doesn't violate the "gate sequencing is end-loaded" rule, it's
the Windows-session substitute for the native `cargo build/clippy/test`
every other crate gets for free. Budget ~10 minutes per cold `cargo
build`/`clippy`/`test` invocation the first time in a session (a named
volume caches `~/.cargo/registry` across runs, but `target/` lives in
the bind-mounted repo, so `cargo clean` after verifying — required by
this skill's own build-hygiene step — means the *next* session pays the
same ~10 minutes again). This also means Docker must actually be running
(not just installed) before you commit to this path — confirm with
`docker info` first.

**This Windows-session Docker-Linux build isn't only for `helion-node`/
`helion-coordinator`'s Unix-only-code problem** (#127, 2026-07-01): any
crate pulling in a dependency that shells out to `openssl-sys` (seen via
`webauthn-rs`/`sqlx`'s transitive graph) fails native Windows builds with
"Could not find directory of OpenSSL installation" even with no Unix-only
code of its own — confirmed by `git stash`-ing to unmodified `oxidation`
and reproducing the same failure, same verification method as the
`helion-node` gotcha above. `helion-api` hit this despite having nothing
to do with `UnixStream`. Same fix (Docker Linux build), different
trigger — if `cargo build -p <any-crate>` fails with an `openssl-sys`
build-script error on Windows, don't chase an OpenSSL install; go
straight to the Docker path. Also: use a named volume for
`/usr/local/cargo/registry` (`-v <name>:/usr/local/cargo/registry`)
across repeated `docker run --rm` invocations in the same session — a
2026-07-01 session skipped this and re-downloaded the entire dependency
graph (~7 minutes) on every single `docker run`, multiplied by ~5 runs
(build, test, clippy fix-and-rerun, coordinator build, coordinator
clippy) for one issue.

**Piping a Docker-Linux `cargo clippy`/`cargo test` through `| tail -N`
before `&& echo DONE` hides a real failure** (#143, 2026-07-01): `&&`
checks the exit code of the last command in the pipe (`tail`, always 0),
not `cargo`'s. A session ran `cargo clippy ... | tail -200 && echo
CLIPPY_DONE && cargo test ...` in one `docker run`; clippy actually failed
(5 `clippy::doc_lazy_continuation` errors from a doc comment edit), but
`CLIPPY_DONE` printed anyway and `cargo test` ran next, passing against
whatever was already built — the failure was only caught by habit
(`grep`-ing the log for `error:` afterward), not by the pipeline's own
signal. Redirect to a file and echo `$?` explicitly instead:
`cargo clippy ... > /tmp/clippy.log 2>&1; echo CLIPPY_EXIT=$?; tail -N
/tmp/clippy.log` — then grep the output file for the `CLIPPY_EXIT=`/
`TEST_EXIT=` line as the actual pass/fail signal, not the log's tail.

**Launch this Docker-Linux build with the harness's `run_in_background`,
never a shell `&`** (#141, 2026-07-01): backgrounding the `docker run`
with a bare `&` orphans a container the harness doesn't track — if the
command then gets retried (with `run_in_background: true` this time, as
the corrected path), the earlier orphan is still running and both
containers bind-mount the same repo directory to `/app`, racing writes
to the same `target/`. Confirm with `docker ps` before assuming only one
build is in flight; if an orphan turns up, ask before `docker stop`-ing
it rather than doing it unprompted — stopping a container the user didn't
ask you to stop is a risky-action call, not a routine cleanup step, even
when you caused the orphan yourself.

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
`tokio::net::UnixStream` imports (see the entries above) -- this isn't
specific to WebAuthn's own code, so don't waste time trying to feature-
flag it away.

**`docker run -v <path>:/app -w /app` from Git Bash on Windows mangles
`/app`** (#125, 2026-07): Git Bash's automatic Unix-path-to-Windows-path
conversion rewrites the container-side `/app` argument (in both `-v`
and `-w`) into a host path like `C:/Program Files/Git/app` before Docker
ever sees it, producing "the working directory '...' is invalid, it
needs to be an absolute path" -- even though the command looks correct.
Prefix the whole `docker run` invocation with `MSYS_NO_PATHCONV=1` to
disable that conversion; also pass the host-side mount path in
Windows-drive form (`pwd -W`, e.g. `C:/Users/.../helion-v2`, not the
Git-Bash `/c/Users/...` form) since Docker Desktop on Windows expects
that form for the host side of a bind mount.
The same mangling hits **any** leading-`/` argument passed through to the
containerized process, not just `-v`/`-w` (#140, 2026-07-01): a plain
`docker run ... image --ca-cert /app/state/ca.pem` had `/app/state/ca.pem`
silently rewritten to `C:/Program Files/Git/app/state/ca.pem` even though
that flag never touches Docker's own path handling at all — it's Git
Bash's shell-level rewrite firing on every `/`-leading token in the
command line, applied before `docker` even sees argv. `MSYS_NO_PATHCONV=1`
fixes this case too; when a containerized binary reports a "file not
found" for a path that's clearly correct, check `echo` of the exact
argument under Git Bash before assuming the binary or its file I/O is at
fault. Also hits `docker exec` the same way (#121, 2026-07-01):
`docker exec <container> cat /app/state/root-token` silently became `cat
'C:/Program Files/Git/app/state/root-token'` and failed with "No such
file or directory" against the *host* filesystem, not the container's —
`MSYS_NO_PATHCONV=1 docker exec ...` fixed it. Default to prefixing every
`docker` invocation (not just `run`) with `MSYS_NO_PATHCONV=1` on Windows
whenever an argument has a leading `/` meant for the container's
filesystem.

**Ad-hoc `docker run -v <name>:/path` against a Compose-managed named
volume needs the Compose project-name prefix, or it silently creates a
second, empty volume with the same short name** (#140, 2026-07-01): a
top-level `volumes: { rust-e2e-state: {} }` in a compose file with `name:
helion-v2-rust-e2e` is actually created as
`helion-v2-rust-e2e_rust-e2e-state` — running `docker run -v
rust-e2e-state:/app/state ...` for a manual debug/inspection container
doesn't attach to that volume, it auto-creates a brand-new empty one
matching the short name (Docker never errors on this; it's valid
behavior for "volume doesn't exist yet"). This produced a confusing
"file not found" for a file that demonstrably existed (confirmed via
`docker exec` into the real container) — the tell is `docker volume ls`
showing two similarly-named volumes. Always copy the exact prefixed name
from `docker volume ls` (or `docker compose config --volumes`) before an
ad-hoc `docker run` that needs a compose stack's persisted data.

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

**A Dockerfile-referenced shell script checked out on Windows can pick up
CRLF line endings and crashloop the container with `exec: no such file or
directory`** (#140, 2026-07-01): `scripts/entrypoint-node-full-rust.sh`'s
shebang line became `#!/bin/sh\r`, which the container's `/bin/sh`
doesn't recognize as `/bin/sh` at all — the resulting error names the
*script itself* as missing, not "bad interpreter", which reads like a
`COPY`/path bug in the Dockerfile rather than a line-ending problem.
`file <script>` (reports "with CRLF line terminators") confirms it in
seconds; fix by normalizing the file and adding `*.sh text eol=lf` to a
repo-root `.gitattributes` so Windows' `core.autocrlf` can't reintroduce
it on a future checkout. Check any `*.sh` a Dockerfile `COPY`s/`ENTRYPOINT`s
first with `file` when a Windows-session Docker build crashloops on an
"exec"/"not found" error for a file that visibly exists in the image.
