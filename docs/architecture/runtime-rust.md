> **Audience:** engineers
> **Scope:** Rust runtime — cgroup v2, seccomp, Unix-socket IPC protocol.
> **Depth:** reference

# Helion Rust Runtime (`runtime-rust/`)

The Rust runtime is the hardened job-execution backend for the Helion node
agent. It runs as its own long-lived process next to the node agent,
listens on a Unix domain socket, and executes jobs inside a cgroup v2 scope
with a seccomp-bpf syscall allowlist applied to the child.

The shipped node images run the Rust node agent (`crates/helion-node`), which
always uses this runtime. The Go node agent, whose source is still in the tree,
defaults to the Go runtime (`internal/runtime/go_runtime.go`) and uses this one
only when asked to.

---

## 1. Where it fits

```
 coordinator ──gRPC──► node agent ──UDS──► helion-runtime (Rust)
                                             └─► cgroup v2
                                              └─► seccomp-bpf
                                              └─► child process
```

The Go node agent chooses a runtime at startup from two env vars:

| Env var                   | Values          | Effect                          |
| ------------------------- | --------------- | ------------------------------- |
| `HELION_RUNTIME`          | `go` \| `rust`  | Selects implementation          |
| `HELION_RUNTIME_SOCKET`   | path            | UDS path when `rust` selected   |

When `rust` is selected, [rust_client.go](../../internal/runtime/rust_client.go)
dials the socket once per job, writes a `RunRequest` frame, and blocks on
the `RunResponse`.

---

## 2. Source layout

```
runtime-rust/
├── Cargo.toml
├── build.rs              # prost_build — compiles ../proto/runtime.proto
└── src/
    ├── main.rs           # socket accept loop, signal handling
    ├── ipc.rs            # frame I/O + message dispatch
    ├── proto.rs          # include! of prost-generated types
    ├── executor.rs       # fork/exec, timeout, cancel, kill-reason
    ├── cgroups.rs        # cgroup v2 scope lifecycle (Linux only)
    └── seccomp_filter.rs # static syscall allowlist
```

Generated proto types land in `$OUT_DIR/helion.rs` and are re-exported via
`proto.rs` — you never commit generated code.

---

## 3. Wire protocol

Defined in [proto/runtime.proto](../../proto/runtime.proto). The Go and Rust
sides both target proto3 wire encoding; the Go side hand-rolls it with
`google.golang.org/protobuf/encoding/protowire` to avoid the protoc codegen
dependency.

Frame:

```
[4 bytes BE msg_type][4 bytes BE payload_length][payload]
```

Message types: `1=RunRequest 2=RunResponse 3=CancelRequest 4=CancelResponse`.

### `RunRequest` fields

| # | Name              | Notes                                              |
|---|-------------------|----------------------------------------------------|
| 1 | `job_id`          | Runtime-opaque identifier; echoed in the response  |
| 2 | `command`         | Absolute path recommended                          |
| 3 | `args`            | Repeated                                           |
| 4 | `env`             | Child env is cleared first, then this map applied  |
| 5 | `timeout_seconds` | Wall-clock; `0` → 30 min default                   |
| 6 | `limits`          | `ResourceLimits` sub-message (cgroup v2)           |
| 7 | `working_dir`     | Child is `chdir`'d here before exec; empty = agent cwd |

Field 7 is populated by the staging layer
([internal/staging](../../internal/staging/staging.go)) with a per-job
directory so the child process cannot see another job's inputs.

### `RunResponse.kill_reason`

Free-form string, one of:

- `""`       — normal exit (code in `exit_code`)
- `Timeout`  — wall-clock timeout fired, child was SIGKILLed
- `OOMKilled` — cgroup memory event observed (`cgroups::was_oom_killed()`)
- `Seccomp`  — child received SIGSYS (filter default-action)

---

## 4. Isolation primitives

### 4.1 cgroup v2 (`cgroups.rs`)

Per-job scope at `/sys/fs/cgroup/helion/<escaped job id>/`, one flat
directory per job: every byte of the id outside `[A-Za-z0-9_-]` is written
`%XX` (`/` is `%2F`), and an id too long for one name is cut and given a hash.
A run of an id that is still running gets a scope of its own, the same name
with `~2`, `~3` and so on.
Sets `memory.max`, `memory.swap.max=0` and `cpu.max`; the child writes itself
into `cgroup.procs` before exec, so no instruction of the job runs outside the
limits. When the job's main process exits, processes it left in the scope are
killed (service jobs too). The scope directory is removed when the
`CgroupHandle` is dropped.

A job **asks for limits** when `memory_bytes > 0` or `cpu_quota_us > 0`. Such a
job is refused (`error` set, exit code -1, not started) when the scope cannot be
created, a limit cannot be written or the child cannot join. That happens on:

- a cgroup v1 host;
- a `/sys/fs/cgroup/helion` the runtime cannot write (read-only, or not
  delegated to its user), as in an unprivileged container, which includes the
  shipped Rust-runtime node images (all `USER helion`);
- a memory or cpu controller that is not enabled for it;
- a host with swap whose scope has no `memory.swap.max`.

A job that asks for no limits still runs: its scope is best-effort and only
feeds the usage report. None of this has been run on a real cgroup v2 host.

An operator can switch the refusal off with `HELION_RUNTIME_LIMITS` on the
runtime's environment, read once at startup:

- unset, empty or `required` (the default): the job is refused as above;
- `best-effort`: the limits are applied when every one the job asks for can be;
  if any one cannot, the job runs with none of them, and only the runtime log
  says so (a warning naming the job);
- any other value refuses like `required` and logs a warning.

Both named values ignore ASCII case and surrounding whitespace.

### 4.2 seccomp-bpf (`seccomp_filter.rs`)

Compiled once per job, installed in the child via `Command::pre_exec` —
after fork, before exec, at a point where only async-signal-safe syscalls
(`prctl`) are allowed.

Allowlist is currently **static** and covers basic I/O, memory management,
and process teardown. Jobs that need unusual syscalls (GPU ioctls, raw
sockets, perf counters) will be killed with `kill_reason="Seccomp"`. Making
the filter configurable per-job is expected to land alongside the ML
pipeline GPU work.

Ordinary shell jobs also need these calls, each added from a trace taken in
the Debian 12 dev container:

- `vfork`: start a command. It grants what `clone` does; the child inherits
  the filter and the Landlock domain.
- `gettid`: the caller's own thread id (`python3`). No new access.
- `sysinfo`: host uptime, load, memory, swap and process count (`python3`).
  The sandbox already lets a job read `/proc`.
- `statfs`: the filter lists it, and a second filter makes it return
  `EOPNOTSUPP`, so the call gives the job no space figures and does not kill
  it. A job that calls `statvfs` (`df`, Python's `shutil.disk_usage`) gets
  that error. `/proc` and `/sys` stay readable, device sizes included.
- `getxattr`, `lgetxattr`: listed, and made to return `EOPNOTSUPP` by the same
  second filter, so the job reads no attribute values and is not killed.
  `listxattr` is not allowed.
- `fadvise64`: an advisory page-cache hint on a file the job already has open
  (`cat`, `cp`). It can also evict that file's cached pages.

Two tests name a missing call or show the kill:
`ordinary_jobs_need_no_unlisted_syscall` (a tracer that prints the numbers)
and `ordinary_jobs_run_under_default_filter` (the same jobs through the
executor). Ubuntu 26.04 userland has not been run; its coreutils differ, so
CI is the first reading.

### 4.3 What the runtime does **not** do

- **Artifact staging**. Input download and output upload live in the node
  agent's staging layer. The runtime receives only the final `working_dir` + env
  and has no awareness of artifact URIs. This keeps the hot path small
  and means artifact backends can change without touching Rust.
- **Command allowlist**. Enforced upstream in GoRuntime
  (`HELION_ALLOWED_COMMANDS`) and is not currently mirrored on the Rust
  path. The Rust binary trusts its caller (the node agent on the same
  host, over a UDS).
- **Output size limits**. stdout/stderr are captured fully into memory
  before being returned — a pathological job can OOM the node agent. Both
  runtimes share this behaviour; capping is a future hardening task.

---

## 5. Building and running

All Makefile targets are Linux-first:

```bash
make build-rust   # cargo build --release -p helion-runtime
make test-rust    # cargo test  -p helion-runtime
make lint-rust    # cargo clippy -p helion-runtime -- -D warnings
```

The release binary lives at `runtime-rust/target/release/helion-runtime`.
`Dockerfile.node-full-rust` and `Dockerfile.node-python` build it into the same
image as the Rust node agent.

Run standalone:

```bash
HELION_RUNTIME_SOCKET=/tmp/helion-runtime.sock \
  ./target/release/helion-runtime
```

Point a node agent at it:

```bash
HELION_RUNTIME=rust \
HELION_RUNTIME_SOCKET=/tmp/helion-runtime.sock \
  ./helion-node ...
```

---

## 6. Non-Linux behaviour

The executor compiles on macOS/Windows so `cargo test` runs in CI on
every platform. cgroup + seccomp paths are gated behind
`#[cfg(target_os = "linux")]`; on other platforms the runtime falls back
to plain subprocess execution (equivalent to GoRuntime): as there, a job
that asks for limits (section 4.1) is refused unless
`HELION_RUNTIME_LIMITS=best-effort`. Do not ship the
Rust runtime to non-Linux production nodes — the isolation guarantees
simply aren't there.

---

## 7. Integration points you need to keep in sync

When changing `proto/runtime.proto` you must update **three** places:

1. The proto file itself.
2. `internal/runtime/ipc.go` — hand-rolled protowire encoder/decoder.
   Field numbers must match 1:1.
3. Rust side regenerates automatically via `build.rs`, but callers
   (`executor.rs`, `ipc.rs`) must consume any new fields.

Matching tests:

- [internal/runtime/ipc_test.go](../../internal/runtime/ipc_test.go) —
  `TestEncodeRunRequest*` asserts the encoder emits each field.
- [runtime-rust/src/executor.rs](../../runtime-rust/src/executor.rs) —
  unit tests under `#[cfg(test)]` cover each observable effect
  (env, timeout, working_dir, cancel, seccomp kill reason).

---

## 8. Open follow-ups

These are known gaps, not bugs — documenting so they aren't rediscovered.

- **Per-job seccomp profiles.** Needed before GPU jobs (Feature 10).
- **Bounded output capture.** A single `sh -c 'yes | head -c 10G'` will
  currently OOM both runtimes.
- **`node_selector` visibility.** Scheduling is upstream; the runtime
  doesn't need it today, but a future self-attestation flow might.
- **Structured job metadata.** Adding workflow/trace IDs to `RunRequest`
  would improve multi-step ML pipeline debugging.
