> **Audience:** engineers + operators
> **Scope:** Node-side runtime hardening — submit guards, env denylist, service-spec validation, dry-run preflight.
> **Depth:** reference

# Security — runtime hardening

Every submit path is a trust boundary: once the coordinator accepts a job
definition, the node runtime honours its env, `args`, command, and artifact
bindings exactly as submitted. The controls below are what stops a
submit-permission attacker from turning a job description into a node-wide
compromise.

## 1. Submission tab (feature 22)

The `/submit` route group is the dashboard's single place to start a run —
single jobs, workflows, ML-templated workflows, and form-driven DAGs all POST
through the existing submit endpoints (`POST /jobs`, `POST /workflows`). The
UI is not a trusted client; every control has a server-side counterpart:

| Client control | Server-side counterpart |
|---|---|
| Two-click Validate → Preview → Submit | Per-subject rate limit (10 rps default) bounds accidental-click floods |
| Client-side env-key denylist (`LD_*`, `DYLD_*`, `GCONV_PATH`, …) | **Feature 25.** UX-only in the form; load-bearing rejection lands server-side. See [§ 2](#2-dangerous-env-denylist-feature-25). |
| Secret env toggle (`type="password"` on the value input) | **Feature 26.** Form emits a `secret_keys` list; server redacts values to `[REDACTED]` on every GET path. See [data-plane.md § Secret env redaction](data-plane.md#3-secret-env-redaction-feature-26). |
| Validate button runs shape validator in-browser | **Feature 24.** Validate can call `POST /jobs?dry_run=true` / `/workflows?dry_run=true` / `/api/datasets?dry_run=true` / `/api/models?dry_run=true` — server validator is the authority. See [§ 4](#4-dry-run-preflight-feature-24). |
| YAML/JSON editor uses `JSON.parse` (no YAML) | `JSON.parse` has no code-execution path. YAML arrives via Monaco and MUST use `js-yaml` with `JSON_SCHEMA` (no custom tags, no aliases). |

Rule for future submit paths: **no submit path may bypass the auth + rate
limit + body cap + validators stack. The submit tab is a convenience UI; it
does not relax any server-side check.**

## 2. Dangerous-env denylist (feature 25)

Every submit path (`POST /jobs`, `POST /workflows` per child job, under
`?dry_run=true` too) rejects env vars whose keys match the dynamic-loader /
glibc module-loading denylist:

- **Prefix matches:** `LD_*` (glibc loader — `LD_PRELOAD`, `LD_LIBRARY_PATH`,
  `LD_AUDIT`, …), `DYLD_*` (macOS loader — `DYLD_INSERT_LIBRARIES`, …).
- **Exact matches:** `GCONV_PATH`, `GIO_EXTRA_MODULES`, `HOSTALIASES`,
  `NLSPATH`, `RES_OPTIONS`.

Matched verbatim because the Linux loader itself only honours uppercase — a
lowercase `ld_preload` is inert and doesn't need blocking. Admin role is
subject to the same denylist: there's no legitimate admin workflow that
needs these keys through the submit path.

The Go runtime previously passed submit env directly to `exec.Command.Env`,
meaning anyone with submit permission could hijack every exec on the node
with a single `LD_PRELOAD` value. The Rust runtime's `env_clear()` dodges
this by accident; the denylist is load-bearing on the Go path and
defence-in-depth on both.

### Artifact-staging guards

In addition to env keys, `validateArtifactBindingsCtx` rejects two
artifact-staging patterns that could weaponise subprocess loading even
after the env denylist:

- **`file://` URIs rooted at system-library or secret paths** — `/lib`,
  `/lib64`, `/usr/lib`, `/usr/lib64`, `/usr/local/lib`, `/proc`, `/sys`,
  `/dev`, `/etc`, `/boot`, `/root`, `/var/run/secrets`, `/run/secrets`,
  `/run/credentials`. Path is `path.Clean`-normalised first so `//` tricks
  don't slip through.
- **LocalPath basenames matching loader-critical shared libraries** —
  `libc.so*`, `ld-linux*`, `ld-musl*`, `libpthread.so*`, `libdl.so*`,
  `libm.so*`, `librt.so*`, `libnss_*`, `libresolv.so*`, `libcrypt.so*`.
  Narrow on purpose: legitimate ML libs (`libcudart.so.11.0`,
  `libtorch.so`, `libcuda.so.1`) still pass.

Every reject emits `env_denylist_reject` carrying the blocked key + target
job/workflow id so a reviewer can spot probes in the audit log without
regex-matching error strings.

### Per-node overrides

For legitimate needs (e.g. a dedicated GPU node pool that needs
`LD_LIBRARY_PATH` for CUDA dlopen), the coordinator accepts a whitelist
via `HELION_ENV_DENYLIST_EXCEPTIONS` at startup:

```
HELION_ENV_DENYLIST_EXCEPTIONS=role=gpu:LD_LIBRARY_PATH
HELION_ENV_DENYLIST_EXCEPTIONS=role=gpu:LD_LIBRARY_PATH;pool=build:LD_LIBRARY_PATH,GCONV_PATH
```

Format: `<selector_key>=<selector_value>:<env_key>[,<env_key>]*[;<next_rule>]`.

A job's env var is allowed iff its `NodeSelector` contains the exact
`selector_key=selector_value` pair AND the env key appears in the rule's
list. Safety properties:

- **Only set via coordinator env at startup.** Nodes cannot declare their
  own exceptions — a compromised node can't unlock `LD_PRELOAD` for jobs
  it's about to run.
- **Malformed input fails to start.** A typo yields `os.Exit(1)` at boot
  rather than silently running with the denylist disabled or half-parsed
  rules.
- **Exception keys must themselves be on the denylist.** Adding
  `PYTHONPATH` to an exception rule is a parse error — rules with no
  effect are not silently accepted.
- **Overrides are loudly audited.** Every env var let through emits
  `env_denylist_override` with the job id and env key.
- **Requires explicit selector match.** A job with no NodeSelector or a
  NodeSelector value that doesn't match the rule remains denied. No
  "default allow" behaviour.
- **Dry-run doesn't bypass.** `?dry_run=true` applies the same check with
  the same audit events (`"dry_run": true` detail).

Spec: [feature 25 — Env Var Denylist](https://github.com/users/DyeAllPies/projects/4 "Helion project board").

## 3. Service-job surface (feature 17)

Long-running inference jobs (`SubmitRequest.service`) bypass standard
job-timeout enforcement — by design, a service is supposed to keep running —
so they widen the attack surface in three small ways. The controls below
keep each one within the existing doctrine.

| New attack surface | Control |
|--------------------|---------|
| Service bypasses timeout enforcement | A service job runs detached on the node until its process exits or is cancelled. The coordinator's `Cancel` RPC is the supported stop path. A compromised node cannot make a non-service job run forever because the `IsService` flag is forwarded from the coordinator-signed `Job.Service`, not from the node. |
| Service exposes a TCP port on the node | The prober only hits `127.0.0.1:<port><health_path>`. The coordinator records `(node_address, port)` but does NOT act as a proxy — `GET /api/services/{id}` returns the upstream URL, authenticated clients hit it directly. Nodes behind Nginx/ingress must publish the port themselves; Helion does not punch holes in network policy. |
| Node could forge a `service.ready` for another node's job | `grpcserver.ReportServiceEvent` compares `ServiceEvent.NodeId` against the pinned `Job.NodeID` from the dispatcher record and returns `PermissionDenied` on mismatch. Same doctrine as `ReportResult`; same `LogSecurityViolation` path. |

### Submit-time validation

`validateServiceSpec` in `internal/api/handlers_jobs.go`:

- `service.port` must be in `[1024, 65535]`. Privileged ports are rejected
  because the production DaemonSet runs as non-root and would fail to bind
  anyway — catching it at submit surfaces a crisp 400 rather than a
  spawn-time crash.
- `service.health_path` must start with `/`, be non-empty, contain no
  whitespace or NUL, fit in 256 bytes.
- `service.health_initial_ms` caps at 30 min so a misconfigured job cannot
  suppress failure detection indefinitely.

### Rate limiting

The existing `POST /jobs` submit limiter covers service submission —
services are ordinary jobs that happen to carry a `service` block.
`GET /api/services/{id}` reads from an in-memory map; no additional
limiter required, standard JWT middleware authenticates the lookup.

### Audit events

| Event type | Emitter | Actor | Target | Details |
|---|---|---|---|---|
| `service.ready` | gRPC `ReportServiceEvent` | `node:<node_id>` | `job:<job_id>` | `port`, `health_path`, `consecutive_failures` (= 0 on transition into ready) |
| `service.unhealthy` | gRPC `ReportServiceEvent` | `node:<node_id>` | `job:<job_id>` | Same shape; `consecutive_failures` = probe-miss streak |

Both edge-triggered (one row per state flip, not per probe tick) so a
healthy service does not bloat the audit log.

### Runtime coverage

Both the Go runtime (`internal/runtime/go_runtime.go`) and the Rust
runtime (`runtime-rust/src/executor.rs`) implement `RunRequest.IsService`
(`is_service` on the wire, `proto/runtime.proto` field 8): when set, the
runtime skips default-timeout enforcement and the process runs until the
coordinator's `Cancel` RPC stops it.
`TimeoutSeconds` is ignored on both backends for service jobs. Resolved in
[GitHub issue #20](https://github.com/DyeAllPies/Helion-v2/issues/20).

### GPU pinning

| Threat | Mitigation |
|---|---|
| CPU job on a GPU-equipped node escapes per-job GPU pinning by setting its own `CUDA_VISIBLE_DEVICES` | Runtime stamps `CUDA_VISIBLE_DEVICES=""` into the subprocess env MAP (not via OS env precedence) for `req.GPUs == 0` on nodes with `allocator.Capacity() > 0`. Map-based override is unambiguous — no platform-dependent first/last-set-wins. |

## 4. Dry-run preflight (feature 24)

`?dry_run=true` is accepted on every submit/register endpoint
(`POST /jobs`, `POST /workflows`, `POST /api/datasets`,
`POST /api/models`). The request rides the **identical** middleware chain
as a real submit — auth, rate limit, body cap, validators — but the
terminal durable write, dispatch, and bus publish are all skipped. A
distinct audit event type is emitted so reviewers can filter probes from
real submissions. Key security properties:

- Dry-run is **not** a validation-skip probe oracle. Every validator that
  rejects a real submit also rejects the dry-run equivalent.
- Dry-run is **not** a rate-limit bypass. The shared per-subject limiter
  treats dry-run and real submits identically.
- Dry-run is **not** a duplicate-ID probe. Dry-run does not reserve IDs,
  and dry-run does not surface `ErrAlreadyExists` — it would leak
  membership without adding value.
- An invalid `dry_run` value (`?dry_run=maybe`) returns 400; silent
  fallback to the real path would turn a typo into an unintended
  submission.

Spec: [feature 24 — Dry Run Preflight](https://github.com/users/DyeAllPies/projects/4 "Helion project board").

## 5. ML dashboard module surface (feature 18)

Feature 18 added a lazy-loaded Angular module at `/ml/datasets`,
`/ml/models`, and `/ml/services` plus the supporting REST endpoint
`GET /api/services` (list).

| New attack surface | Control |
|--------------------|---------|
| New client routes | All three views are inside the existing shell, behind the same `authGuard` and JWT interceptor as every other authenticated route. The shell's auth guard rejects unauthenticated nav before any ML-API call leaves the browser. |
| `GET /api/services` exposes node addresses | Already exposed by the per-job lookup; the list variant is the same data over the same auth middleware, just batched. Same-origin CORS via Nginx in production. |
| Register dataset modal accepts free-form URI | Server-side validator (`registry.ValidateURI`) is the authoritative check — rejects anything outside `file://` / `s3://`. The dashboard form's hint is informational; the coordinator's 400 is what the user sees on a bad URI. |
| Delete buttons on Datasets and Models | Confirm prompt is UX, not security. The flat "any authenticated user can delete any entry" model from feature 16 still applies (tightening to admin-only / owner-only deletion is tracked in [GitHub issue #17](https://github.com/DyeAllPies/Helion-v2/issues/17)). |

The Services view polls `GET /api/services` every 5 s — the same cadence
as the node-side prober, so the dashboard is never more than one tick
stale. No additional rate limiting is needed because the lookup is a
memory read.

New backend events surfaced to the dashboard:

| Event | When | Surfaced where |
|-------|------|----------------|
| `ml.resolve_failed` | Workflow job's artifact resolver fails (upstream missing, output missing) | Audit log + event bus today; future Pipelines DAG view |
| `job.unschedulable` (extended) | Same as before, plus `reason` field: `no_healthy_node` / `no_matching_label` / `all_matching_unhealthy` | Event-feed view shows the reason verbatim today |

## 6. Job filesystem sandbox (#225)

A job runs as the node's user, so without a sandbox it can read the node's
identity file, the coordinator's root token and the runtime socket. The Rust
runtime now confines each job with Landlock. The runtime's unit tests for the
filesystem refusals have run in the Debian 12 Rust container.

**What is stopped.** A job cannot read or write:

- the node identity file and the runtime socket's directory (`/run/helion` in
  the images);
- `/app/state` (root token, CA material) and `/app/artifacts`, unless a path
  there is listed in the two extra-path variables;
- `/proc/<pid>/environ` and `mem` of the node or the runtime, nor ptrace them.

On Linux 6.12 or later (Landlock ABI 6) a job also cannot signal a process
outside its own sandbox (the node, the runtime, other jobs), or connect to an
abstract unix socket created outside it.

The runtime also drops a connection to its socket from anything but its parent
process (the node), checked on the peer's pid and uid.

**Allow-list.** Complete; nothing else is granted.

- Read and execute: `/usr`, `/bin`, `/sbin`, `/lib`, `/lib32`, `/lib64`,
  `/libx32`, `/opt`, `/etc`, `/proc`, `/sys`, and each path in
  `HELION_RUNTIME_SANDBOX_READ`.
- `/dev`: read, write and list; no execute, no creating files.
- Everything the kernel's ABI handles (read, write, create, remove,
  execute): `/tmp`, `/var/tmp`, `/dev/shm`, the job's `working_dir` when it
  is not empty (the stager mints it under `/tmp/helion-jobs`), and each path
  in `HELION_RUNTIME_SANDBOX_WRITE`.

`HELION_RUNTIME_SANDBOX_READ` and `HELION_RUNTIME_SANDBOX_WRITE` hold
colon-separated paths. A path that does not exist is skipped. The working
directory is opened without following any symlink, so a job cannot swap it
for a link into `/app/state`; a refused one stops the job with
`job sandbox could not be set up, job not started: working directory <dir>
refused (it must exist, be a directory and have no symlink in its path): <os
error>`.

**Switching it off.** `HELION_RUNTIME_SANDBOX=off` (also `0` or `disabled`,
any case) runs jobs with no sandbox and disables the socket peer check and the
non-dumpable setting; the runtime logs a warning for each job. The Rust node
reads the same variable.

**A kernel without Landlock.** Landlock needs Linux 5.13 or later with it
enabled. A container seccomp profile that refuses its syscalls would likely
give the same error; that has not been checked.
The job is then not started, and its error reads `job sandbox could not be set
up, job not started: Landlock unavailable (needs Linux 5.13+ with Landlock
enabled; set HELION_RUNTIME_SANDBOX=off to run jobs without the sandbox): ...`.

A kernel with Landlock below ABI 6 (Linux 5.13 to 6.11) still runs jobs, with
the filesystem sandbox only. There signals and abstract unix sockets stay
open, and a job can kill the node or the runtime. The runtime neither logs nor
refuses for this. The tests for the two scopes check the refusal on a kernel
with ABI 6 or later, check below it that the job runs and the signal or connect
succeeds, and print the ABI they ran on. The refusal itself has not been run,
because the container the tests ran in has Landlock ABI 1.

**Placement rules.** The identity file and the socket must not sit under
`/tmp`, `/var/tmp`, `/dev`, `/dev/shm`, `/proc`, `/sys` or any path listed in
the two extra-path variables, because a job can reach those. A job with an
empty `working_dir` inherits the runtime's cwd (`/app` in the images), which
the sandbox does not let it read, so it loses its working directory.

**Ptrace and `/proc/<pid>/environ`.** Two layers. The Rust node and the
runtime make themselves non-dumpable, which blocks `environ`, `mem` and ptrace
from a same-user process. Separately, by the kernel's Landlock documentation a
sandboxed process cannot ptrace a process outside its own sandbox, which also
covers the Go node and other jobs. The second layer is expected from that
documentation; it has not been run here.

**Output uploads (#228).** The node, which is not sandboxed, uploads a job's
declared outputs after the job ends. On Unix the Rust node refuses an output
if its path below the working directory, or the working directory itself, is a
symlink, if it is not a regular file, or if it has more than one hard link, so
a job cannot make the node upload a file the job could not read. The link count
is read after the file is opened, so the hard-link refusal assumes
`fs.protected_hardlinks=1` on every host that can write the working directory.
The node also records the working directory's device and inode when it makes
it, and refuses uploads if the path no longer leads to that directory, so a
swapped parent folder is refused too. At most the size checked on the opened
file is uploaded. These refusals and the size limit are tested on Linux. The Go node checks only
the last part of the path, so it still follows a symlinked folder.

**Work folder handling (#242).** On Linux the Rust node holds its work root and
each job's working directory open, and its sweep, working-directory removal and
input staging act on those directories, so a job that swaps one for a link does
not send them elsewhere. A default work root that is a symlink is refused. If
the root is moved or removed, the next job makes it again at the same resolved
path, with any missing parent: a real folder already there is used, a link
there is refused. A parent that is now a link refuses new jobs until it is put
back. A `--stage-work-root` that is a symlink is followed when first opened, so
a configured root inside a folder jobs can write could have been replaced by a
job before a node restart; keep it outside those folders. The swaps, the removed
root and parent, the refused default link and the followed configured link are
tested on Linux. Elsewhere the node works by path, and the Go node has none of
this.

**File-system space and extended attributes (#241).** Landlock has no right
for `statfs`, `getxattr`, `lgetxattr`, `listxattr` or `llistxattr`, so they
would answer for paths it refuses to open. A second seccomp filter makes all
five return `EOPNOTSUPP`, so `listxattr` and `llistxattr` give a job no
attribute names. They return an error rather than kill the job because
`ls -l`, `cp` and `mkdir` make them. The cost falls on jobs that call
`statvfs` (`df`, Python's `shutil.disk_usage`), which get that error. The
filter is off under `HELION_RUNTIME_SECCOMP=off`.

**Resource limits of other processes (#271).** The kernel lets a process set
the limits of any process with its uid and gid. A third seccomp filter makes
`prlimit64` with a non-zero pid return `EPERM`, for reads as well as sets.
`getrlimit`, `setrlimit` and `ulimit` pass pid 0 and keep working; a call that
names the job's own pid (`prlimit --pid $$`) is refused too. This filter is
also off under `HELION_RUNTIME_SECCOMP=off`.

**Not covered.**

- Without a cgroup, a job's child that calls `setsid` or `setpgid` (as `set -m`
  and `timeout(1)` do) leaves the job's process group and outlives timeout,
  cancel and job end. The run still answers, about 5 s after the main process
  ends if that child holds its output open. The job's own command is a session
  leader, so a `setsid(2)` call by it fails with `EPERM`, and `setsid cmd`
  (without `-w`) as the command forks and ends the job at once. None of this has
  been run.
- Signals and abstract unix sockets on kernels below Linux 6.12 (Landlock
  ABI 6): see above.
- Sibling jobs' files under `/tmp`, `/var/tmp` and `/dev/shm`, which every job
  may touch.
- `stat`: by the kernel's Landlock documentation it is not governed, so a job
  can still read the size, owner and times of a path it may not open.
- `HELION_RUNTIME=go` (Go build only): the Go runtime runs jobs with no sandbox, so a node's
  key there is only as safe as the jobs it runs.
