---
name: helion-docker
description: Helion v2's Docker workflow — when to run Docker at all, the cached Windows-session Rust verification path, cargo-chef/BuildKit caching for the Rust app images, and Docker/Windows-Git-Bash gotchas. Use whenever a session is about to run `docker build`/`docker run`/`docker compose`, edit a `Dockerfile*`/`docker-compose*.yml`, or verify Rust code that can't compile natively on Windows.
---

# Helion Docker workflow

This skill is the single source of truth for how Docker is used in this
repo — pulled together from `helion-conventions`, `testing-conventions`,
and `helion-rust-rewrite`, which used to each carry their own partial,
drifting copy of this guidance. Read this before running Docker for any
reason; those three skills now just point here for anything Docker-
specific.

## When to run Docker at all

Docker/CI runs are expensive and slow — don't reach for them per-
iteration. The fixed rule from `helion-conventions`: do **not** run CI
workflows or Docker locally until everything you intend to land in the
session is otherwise done. Two exceptions:

1. **Windows-session Rust verification** (see below) — a crate that
   can't compile natively on Windows (Unix-gated code, or an
   `openssl-sys` transitive dep) needs Docker as the *substitute* for
   `cargo build/clippy/test`, not an extra gate on top of it. Running it
   per-issue for an affected crate is normal, not a violation of the
   "gate sequencing is end-loaded" rule.
2. **Infra changes** (`docker-compose*.yml`, `Dockerfile*`, `.github/
   workflows/**`) — `make check-full` (`check` + `test-e2e`) before
   pushing; see `testing-conventions`.

Everything else — `make test-rust-docker`, the Rust E2E composes, Snyk —
is an end-of-rewrite gate (`ship-oxidation`), run once after every
phase/crate issue merges to `oxidation`, not per-issue.

## Windows-session Rust verification: `scripts/rust-docker-check.sh`

Some crates (`helion-node`, `helion-coordinator`, anything pulling in
`webauthn-rs`/`sqlx`'s `openssl-sys` chain) fail native `cargo build` on
Windows even with no bug in the code itself — see this skill's
`gotchas.md` for the exact triggers. `scripts/rust-docker-check.sh` is
the standard way to get a real Linux compile on a Windows session:

```
./scripts/rust-docker-check.sh                                    # build+clippy+test, whole workspace
./scripts/rust-docker-check.sh build -p helion-node -p helion-coordinator
./scripts/rust-docker-check.sh clippy -p helion-api -- -D warnings
./scripts/rust-docker-check.sh test -p helion-persistence
```

It replaces any hand-rolled `docker run -v ... rust:1-bookworm bash -c
"apt-get install ... && cargo ..."` — don't hand-roll that pattern, it
silently reintroduces every cost this script fixes:

- Caches the cargo registry, git deps, **and `target/`** in Docker-
  managed named volumes (`helion-cargo-registry`, `helion-cargo-git`,
  `helion-rust-target`), not the bind-mounted repo. This means `target/`
  never needs `cargo clean`-ing between issues to protect the Windows
  host disk (Docker's own storage isn't subject to that rule — it's
  covered by the end-of-session `docker builder prune -f` instead), so
  builds stay incrementally cached *across* issues, not just within one.
- Uses a pre-baked local image (`Dockerfile.rust-dev-base`, protoc +
  clippy already installed) instead of `apt-get`/`rustup component add`
  on every invocation.
- Captures each stage's exit code explicitly to a log file
  (`BUILD_EXIT=`/`CLIPPY_EXIT=`/`TEST_EXIT=`) rather than piping through
  `tail` — see `gotchas.md` for why that trap hides real failures.

Requires Docker actually running (not just installed); the script checks
`docker info` itself and fails fast with a clear message if not.

Launch it with the harness's `run_in_background`, **never** a shell `&`
— see `gotchas.md`'s orphaned-container entry for what goes wrong.

## Building the Rust app images: cargo-chef + BuildKit cache mounts

`Dockerfile.coordinator-rust` (and, going forward, the other
`Dockerfile.*-rust` images as they get the same treatment) uses two
stacked caching layers, not one:

1. **cargo-chef** — splits dependency compilation into its own Docker
   layer keyed on a `recipe.json` (derived from `Cargo.lock` +
   manifests), not the crate source. A plain `docker build` — including
   on a fresh CI runner with zero local state — reuses that layer
   whenever dependencies haven't changed, even though `crates/` itself
   changes on nearly every rewrite commit. This is what actually fixes
   CI build times, not just local ones.
2. **BuildKit `--mount=type=cache`** on `/usr/local/cargo/registry`,
   `/usr/local/cargo/git`, and the build's `target/` — speeds up
   repeated *local* builds on the same machine on top of what
   cargo-chef already caches.

Pattern (see `Dockerfile.coordinator-rust` for the full version):

```dockerfile
# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS chef
RUN apt-get update -y && apt-get install -y --no-install-recommends protobuf-compiler libprotobuf-dev \
    && rm -rf /var/lib/apt/lists/*
RUN cargo install cargo-chef --locked
WORKDIR /build

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY proto/ ./proto/
COPY crates/ ./crates/
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /build/recipe.json recipe.json
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    cargo chef cook --release -p <crate> --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY proto/ ./proto/
COPY crates/ ./crates/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    cargo build --release -p <crate> \
    && cp target/release/<crate> /build/<crate>-bin
```

**The binary must be copied out of the cache-mounted `target/` into a
plain layer path (`/build/<crate>-bin`) before the `RUN` ends** — cache
mount contents don't survive into the final image or a later
`COPY --from=builder`. Copying straight from `/build/target/release/...`
in the final stage silently breaks once `target/` becomes a cache mount.

Confirmed 2026-07-01 on `Dockerfile.coordinator-rust`: cold build (first
ever run, includes compiling `cargo-chef` itself) **3m47s**; a no-op
rebuild after that, every layer `CACHED`, **3.2s**.

Verify a Dockerfile change actually runs, not just builds — build twice
(confirm the second run hits `CACHED` layers), then start the container
and check logs, e.g. via the app's real compose file
(`docker-compose.rust-e2e.yml up -d coordinator`) rather than hand-rolled
`docker run` env vars, which are easy to get wrong (see `gotchas.md`'s
`MSYS_NO_PATHCONV` entries) and don't match the documented contract for
what env vars/volumes an image expects.

## Docker hygiene

At the end of any session that ran `docker build`/`docker compose
build`/`test-rust-docker.sh`/`rust-docker-check.sh`:

1. `docker images` — remove any `helion-v2-*`/manually-tagged test images
   by name (`docker rmi`); they rebuild automatically next time.
2. `docker builder prune -f` — safe, Helion-agnostic build-cache cleanup.
3. Leave `docker image prune -a`/`docker system prune`/`docker volume
   prune` alone unless you've confirmed by name which images/volumes are
   safe to remove — these are machine-wide, not scoped to this repo, and
   will affect other projects' images/volumes on the same Docker daemon.
   Confirmed 2026-07-01: a Helion-heavy Docker session showed ~19GB in
   images total, but only ~450MB was Helion's own ephemeral test images
   plus ~526MB build cache — the rest belonged to unrelated projects on
   the same machine.
4. The named volumes this skill's tooling creates
   (`helion-cargo-registry`, `helion-cargo-git`, `helion-rust-target`,
   `helion-rust-dev-base` image) are meant to persist *across* sessions —
   don't clean these up as part of routine hygiene; they're the whole
   point of the caching fix. Only remove one if you've confirmed by name
   it's a stray duplicate (e.g. from an old hand-rolled `docker run`
   before this script existed).

## Windows / Git Bash gotchas

See `gotchas.md` for the full detail on each of these — skim the
one-line versions here to know when to go check it:

- `docker run`/`build`/`exec` from Git Bash mangles any leading-`/`
  argument (not just `-v`/`-w`) into a Windows path. Prefix with
  `MSYS_NO_PATHCONV=1`.
- A backgrounded `docker build`/`docker run` shows nothing in `docker
  images`/`docker ps`/Docker Desktop while still running — that's normal,
  not a silent failure. Check `TaskOutput <task_id> block=false` and
  `docker buildx du` before concluding it died.
- Editing a Dockerfile while an earlier build of it is still running in
  the background creates a stale, wasteful build racing the corrected
  one's cache-mount locks — confirm via `TaskOutput`, ask before
  `TaskStop`-ing it.
- An ad-hoc `docker run -v <short-name>:/path` against a Compose-managed
  named volume silently creates a second, empty volume unless you use
  the Compose-prefixed name from `docker volume ls`.
- A `*.sh` a Dockerfile `COPY`s/`ENTRYPOINT`s can pick up CRLF line
  endings on a Windows checkout and crashloop the container with a
  confusing "exec: no such file or directory" — `file <script>` to
  confirm, fix via `.gitattributes` (`*.sh text eol=lf`).

## Maintaining this skill

Docker-specific lessons (caching, Windows/Git-Bash path handling,
Dockerfile patterns) belong here, not duplicated back into
`helion-conventions`/`testing-conventions`/`helion-rust-rewrite`. Rust-
language lessons that happen to have been *discovered* via a Docker
build (e.g. a `rustls` crypto-provider panic) stay in
`helion-rust-rewrite/gotchas.md` — the dividing line is "is the lesson
about Docker/the container/the build, or about the Rust code that ran
inside it."
