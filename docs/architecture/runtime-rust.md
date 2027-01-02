> **Audience:** engineers
> **Scope:** Rust runtime — cgroup v2, seccomp, Unix-socket IPC protocol.
> **Depth:** reference

# Helion Rust Runtime (`crates/helion-runtime/`)

The Rust runtime is the hardened job-execution backend for the Helion node
agent. It runs as its own long-lived process next to the node agent,
listens on a Unix domain socket, and executes jobs inside a cgroup v2 scope
where one can be made, with a seccomp-bpf syscall allowlist applied to the
child.

The shipped node images run the Rust node agent (`crates/helion-node`), which
always uses this runtime.

---

## 1. Where it fits

```
 coordinator ──gRPC──► node agent ──UDS──► helion-runtime (Rust)
                                             └─► cgroup v2
                                              └─► seccomp-bpf
                                              └─► child process
```

`helion-node` takes `--runtime-socket` (default `/run/helion/runtime.sock`; the
runtime's `--socket` has the same default). The node image's entrypoint
([entrypoint-node-full-rust.sh](../../scripts/entrypoint-node-full-rust.sh))
reads `HELION_RUNTIME_SOCKET` and passes it to both. Neither binary reads
`HELION_RUNTIME_SOCKET` itself.

The node agent's client
([runtime_client.rs](../../crates/helion-node/src/runtime_client.rs)) opens one
connection per request, writes a `RunRequest` or `CancelRequest` frame and
reads the one response.

---

## 2. Source layout

```
crates/helion-runtime/
├── Cargo.toml
├── build.rs              # prost_build — compiles ../../proto/runtime.proto
└── src/
    ├── main.rs           # socket accept loop and peer check
    ├── ipc.rs            # frame I/O + message dispatch
    ├── proto.rs          # include! of prost-generated types
    ├── executor.rs       # spawn, timeout, cancel, kill reason
    ├── cgroups.rs        # cgroup v2 scope lifecycle (Linux only)
    ├── sandbox.rs        # Landlock, non-dumpable, peer check (Linux only)
    └── seccomp_filter.rs # syscall allowlist and refusal filters (Linux only)
```

Generated proto types land in `$OUT_DIR/helion.rs` and are re-exported via
`proto.rs` — you never commit generated code.

---

## 3. Wire protocol

Defined in [proto/runtime.proto](../../proto/runtime.proto). The runtime and
the node agent each generate the types from it with prost-build
([runtime build.rs](../../crates/helion-runtime/build.rs),
[node build.rs](../../crates/helion-node/build.rs)).

Frame:

```
[4 bytes BE msg_type][4 bytes BE payload_length][payload]
```

Message types: `1=RunRequest 2=RunResponse 3=CancelRequest 4=CancelResponse`.
A connection carries one request and one response. A reader refuses a payload
over 64 MiB.

### `RunRequest` fields

| # | Name              | Notes                                              |
|---|-------------------|----------------------------------------------------|
| 1 | `job_id`          | Runtime-opaque identifier; echoed in the response; also names the cancel target and the cgroup |
| 2 | `command`         | A bare name (no `/`) is looked up on the runtime's own `PATH` unless the job's `env` sets `PATH` (`resolve_program`) |
| 3 | `args`            | Repeated                                           |
| 4 | `env`             | Child env is cleared first, then this map applied  |
| 5 | `timeout_seconds` | Wall-clock; `0` or less → 30 min default; ignored when `is_service` is set |
| 6 | `limits`          | `ResourceLimits` sub-message (cgroup v2)           |
| 7 | `working_dir`     | Child is `chdir`'d here before exec; empty = the child inherits the runtime's working directory |
| 8 | `is_service`      | Long-running service job: no timeout; it ends by itself or by cancel |

The node's staging layer
([staging.rs](../../crates/helion-node/src/staging.rs)) fills field 7 with a
per-job directory for a job that declares inputs, outputs or a `working_dir`.
Under the default work root (`helion-jobs` under the OS temp directory) the
directory does **not** hide one job's files from another: every job may read
and write `/tmp`, `/var/tmp` and `/dev/shm`. See
[security/runtime.md](../security/runtime.md).

### `RunResponse.kill_reason`

Free-form string, one of:

- `""`       — normal exit (code in `exit_code`), or a cancelled job, or a job
  ended by a signal that the values below do not cover (`exit_code` is then -1)
- `Timeout`  — wall-clock timeout fired, the job's process group was
  SIGKILLed; wins over the other two
- `OOMKilled` — cgroup memory event observed (`cgroups::was_oom_killed()`)
- `Seccomp`  — the job's main process got SIGSYS (filter default-action); a
  child it started that is killed this way does not set it

`error` is set, with exit code -1, when the job was not started or the wait
failed.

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

With a cgroup or without, every job starts in its own session and process
group, with stdin `/dev/null`. Timeout and cancel SIGKILL that group. A signal
to the runtime's own process group (Ctrl-C in a terminal) does not reach jobs:
if it ends the runtime, they keep running, with no timeout. What the job
leaves in the group is killed when its main process exits (service jobs too).
A process that left the group survives when there is no cgroup; the run stops
reading its output 5 s after the main process exits, and that process then
gets a broken pipe on its next write. Such a cut is logged, and a line starting
`[helion:` is appended to each stream whose pipe was still open. A cancel reaches
every live run of a job id. None of the behaviour in this paragraph has been run.

The runtime keeps the first 4 MiB - 64 KiB of each of stdout and stderr. It
reads and drops the rest, so the job does not block, and appends a line starting
`[helion:` that says so. The cap keeps each stream within one gRPC message and
the response within the 64 MiB frame. The coordinator scrubs secrets by exact
match, so a secret value split by the cut can leave its first part unredacted.

### 4.2 seccomp-bpf (`seccomp_filter.rs`)

Compiled once per job, installed in the child via `Command::pre_exec` —
after fork, before exec, at a point where only async-signal-safe syscalls
(`prctl`) are allowed.

There are three filters:

- the allowlist, which kills the process on an unlisted call;
- one that makes `statfs`, `getxattr`, `lgetxattr`, `listxattr` and
  `llistxattr` return `EOPNOTSUPP`;
- one that makes `prlimit64` with a non-zero pid return `EPERM`.

The allowlist is **static** and covers file I/O, memory, threads, signals,
process control and basic sockets. An unlisted call such as `ptrace`,
`perf_event_open`, `bpf` or `mount` kills the process. `ioctl` and `socket`
are allowed with no argument check, so this filter does not kill a job for GPU
ioctls or raw sockets. There is no per-job profile.

`HELION_RUNTIME_SECCOMP=off` (also `0` or `disabled`, any case) on the
runtime's environment drops all three filters for every job. A filter that
fails to build refuses the job.

Ordinary shell jobs also need these calls, each added from a trace.
`listxattr` was traced from `ls -l` on Ubuntu 24.04 and in an ubuntu:26.04
container, `llistxattr` from `ls -l` in a debian:13 container, and the others
in the Debian 12 dev container:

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
- `listxattr`, `llistxattr`: listed, and made to return `EOPNOTSUPP` by the
  same second filter, so the job reads no attribute names and is not killed.
  `flistxattr` is not allowed.
- `fadvise64`: an advisory page-cache hint on a file the job already has open
  (`cat`, `cp`). It can also evict that file's cached pages.

Two tests name a missing call or show the kill:
`ordinary_jobs_need_no_unlisted_syscall` (a tracer that prints the numbers)
and `ordinary_jobs_run_under_default_filter` (the same jobs through the
executor). Traces without the two list calls, in ubuntu:26.04 and debian:13
containers, found `ls -l` the only ordinary job failing; neither image has
`python3`, so the two Python jobs ran no Python there. With the two calls
listed and refused, both tests pass on Ubuntu 24.04, in those two containers,
and with Python 3.14 in a python:3.14-slim-trixie container. Python on Ubuntu
26.04 and CI there have not been run yet.

### 4.3 What the runtime does **not** do

- **Artifact staging**. Input download and output upload live in the node
  agent's staging layer. The runtime receives only the final `working_dir` + env
  and has no awareness of artifact URIs. This keeps the hot path small
  and means artifact backends can change without touching Rust.
- **Command allowlist**. The runtime has none, and the node image refuses to
  start with `HELION_ALLOWED_COMMANDS` set. On Linux the runtime drops any
  connection that is not from its parent process under the same uid (unless
  `HELION_RUNTIME_SANDBOX=off`), and runs whatever command that caller sends.
- **Network isolation**. The Landlock ruleset has no TCP or UDP rule. What the
  sandbox does cover is in [security/runtime.md](../security/runtime.md)
  section 6.

---

## 5. Building and running

All Makefile targets are Linux-first:

```bash
make build-rust   # cargo build --release --workspace
make test-rust    # cargo test --workspace
make lint-rust    # cargo clippy --workspace --all-targets -- -D warnings
```

The release binary lives at `target/release/helion-runtime`.
`Dockerfile.node-full-rust` and `Dockerfile.node-python` build it into the same
image as the Rust node agent.

Run the runtime with a node agent, for development only:

```bash
sh -c './target/release/helion-runtime --socket "$HOME/.helion/runtime.sock" &
  exec env HELION_ALLOW_PLAINTEXT_DISPATCH=1 ./target/release/helion-node \
    --node-id node-1 --listen 127.0.0.1:9100 --runtime-socket "$HOME/.helion/runtime.sock"'
```

Keep the socket out of `/tmp`, `/var/tmp` and `/dev`: a job can reach those
(placement rules in [security/runtime.md](../security/runtime.md) section 6).
`exec` leaves the node as the runtime's parent, which the peer check requires.
With no coordinator the node refuses to start unless
`HELION_ALLOW_PLAINTEXT_DISPATCH=1`, and its listener is then unauthenticated,
hence the loopback `--listen`. The runtime keeps running after the node stops,
because the shell started it in the background. This command block has not
been run.

To run the runtime on its own for another client, set
`HELION_RUNTIME_SANDBOX=off`, which lifts the peer check and also runs jobs
with no filesystem sandbox; for development only.

---

## 6. Non-Linux behaviour

The runtime is Unix only. cgroup, Landlock, seccomp and the peer check are
gated behind `#[cfg(target_os = "linux")]`; elsewhere the code falls back
to plain subprocess execution, and a job that asks for limits (section 4.1)
is refused unless `HELION_RUNTIME_LIMITS=best-effort`. No CI job builds it off
Linux. Do not ship the Rust runtime to non-Linux production nodes — the
isolation guarantees simply aren't there.

---

## 7. Integration points you need to keep in sync

When changing `proto/runtime.proto` you must check **three** places:

1. The proto file itself.
2. The two Rust builds regenerate the types through their `build.rs`, but the
   users must consume any new fields: in the runtime `executor.rs` and
   `ipc.rs`; in the node `server.rs` and `runtime_client.rs`.
3. The runtime's `ipc.rs` states that its frame format and message types must
   match [internal/runtime/ipc.go](../../internal/runtime/ipc.go), the Go node
   agent's side, whose source is still in the tree. That file encodes the
   messages by hand, so a field the Go agent sends or reads also needs its
   encoder or decoder there, with the same field number.

Matching tests:

- [crates/helion-runtime/src/executor.rs](../../crates/helion-runtime/src/executor.rs) —
  unit tests under `#[cfg(test)]` for env, timeout, working_dir, cancel,
  sandbox and limits.

---

## 8. Open follow-ups

These are known gaps, not bugs — documenting so they aren't rediscovered.

- **Per-job seccomp profiles.** The only switch today is runtime-wide.
- **`node_selector` visibility.** Scheduling is upstream; the runtime
  doesn't need it today, but a future self-attestation flow might.
- **Structured job metadata.** Adding workflow/trace IDs to `RunRequest`
  would improve multi-step ML pipeline debugging.
