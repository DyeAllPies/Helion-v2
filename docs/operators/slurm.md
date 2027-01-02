> **Audience:** operators
> **Scope:** the Slurm compute backend: env vars, token renewal, what is mapped, limits
> **Depth:** runbook

# Slurm compute backend (#61)

The coordinator can hand a job to a Slurm cluster instead of a Helion node.
It talks to `slurmrestd` over HTTP and JSON. The backend exists only when
`HELION_SLURM_URL` is set; otherwise nothing changes.

**Status: not run against a real Slurm yet.** The JSON key names, state words
and URL shapes were read in the Slurm source (23.11 and 26.05), never
exercised against a running `slurmrestd`. Tests cover job names, cancel replies
and the proxy rule against an in-process fake; nothing has run against a real
`slurmd` or `slurmrestd`. Owed: a container test with both.

## Selecting it

A job names the backend in its spec: `"backend": "slurm"` (or the name set in
`HELION_SLURM_BACKEND_NAME`). A job with no backend runs on a Helion node as
before. Without the setting the coordinator has no backend of that name, and
the API refuses a job naming it with a 400 that lists the configured names. A
job accepted earlier stays pending, marked `backend_unavailable`, if the
coordinator restarts without the setting.

## Environment variables

Setting `HELION_SLURM_URL` makes every required value below mandatory; a bad
value stops the coordinator at startup.

| Variable | Default | Meaning |
|---|---|---|
| `HELION_SLURM_URL` | _(unset: no backend)_ | slurmrestd origin: `https://host[:port]`. No user information, path, query or fragment. |
| `HELION_SLURM_API_VERSION` | required | Pinned data-parser version, `v0.0.40` or later (for example `v0.0.42`). |
| `HELION_SLURM_USER` | required | Slurm user the jobs run as; `[A-Za-z0-9._-]`, 1 to 64 bytes. |
| `HELION_SLURM_TOKEN_FILE` | one of the two | File holding the JWT, re-read on every request. Preferred. |
| `HELION_SLURM_TOKEN` | one of the two | The JWT itself. Set exactly one of the two. |
| `HELION_SLURM_WORK_DIR` | required | Absolute directory for a job that sets no `working_dir`. |
| `HELION_SLURM_STAGE_DIR` | _(unset)_ | Absolute directory both the coordinator and the compute nodes mount. Unset: jobs with inputs or outputs are refused. |
| `HELION_SLURM_STAGE_DIR_REMOTE` | stage dir | The same directory's path on the compute nodes, when it differs. Needs the stage dir. |
| `HELION_SLURM_BACKEND_NAME` | `slurm` | Name a job's `backend` field uses. |
| `HELION_SLURM_PARTITION` | _(unset)_ | Partition for every job; `[A-Za-z0-9._-]`, 1 to 64 bytes. |
| `HELION_SLURM_ACCOUNTING` | `0` | `1` lets a poll ask `slurmdbd` about a job `slurmctld` no longer lists. |
| `HELION_SLURM_MAX_IN_FLIGHT` | `0` | Most jobs in flight at once; `0` is no cap. |
| `HELION_SLURM_CA_FILE` | _(unset)_ | PEM file of extra trust anchors, added to the built-in roots, for an https endpoint. |
| `HELION_SLURM_ALLOW_HTTP` | `0` | `1` accepts a plain `http://` endpoint that is not loopback. |

The pinned API version must match what the cluster's `slurmrestd` serves:
23.11 serves `v0.0.39` and `v0.0.40`; 26.05 serves `v0.0.42` to `v0.0.45`.
A wrong version gives HTTP 404 on every call, which the backend treats as an
error, never as "job not found".

## Connection and TLS

- `https` uses the repo's outbound TLS client (hybrid key exchange first,
  `HELION_PQC_REQUIRED` honoured); see
  [security/pqc-inventory.md](../security/pqc-inventory.md). No handshake has
  been run against a real `slurmrestd`.
- Plain `http` is accepted only for `localhost` or a loopback IP literal, or
  with `HELION_SLURM_ALLOW_HTTP=1`. Otherwise the coordinator refuses to start.
- A loopback `http://` endpoint ignores `HTTP_PROXY` and `ALL_PROXY`. Other
  endpoints honour the proxy variables, and over plain http
  (`HELION_SLURM_ALLOW_HTTP=1`) the proxy sees the token.
- Redirects are never followed; each request times out after 20 seconds.
- The endpoint is not run through the webhook egress filter, which blocks
  private ranges: a cluster endpoint is operator-configured and usually private.

## Token renewal

Slurm JWTs expire. With `HELION_SLURM_TOKEN_FILE` the file is read on every
request, so renewing the token means rewriting the file, for example from the
output of `scontrol token` run on the cluster. Check the exact command and the
lifetime options against your Slurm version. An empty or unreadable file makes
that call fail with `slurm token unavailable`; the coordinator keeps running
and retries. With `HELION_SLURM_TOKEN` the value is fixed until restart.

The token is sent as `X-SLURM-USER-TOKEN` (the user as `X-SLURM-USER-NAME`),
marked sensitive, and never written to an error, a log line or a debug print.

## What a Slurm job gets

| Helion field | Slurm |
|---|---|
| `command`, `args` | One `exec` line in the batch script, each word in single quotes. |
| `env` | `job.environment` only, never the script. A key must be `[A-Za-z_][A-Za-z0-9_]*`; a value must not hold NUL. `PATH=/usr/local/bin:/usr/bin:/bin` is added when none is set, because slurmctld refuses an empty environment. |
| `working_dir` | `current_working_directory`; else `HELION_SLURM_WORK_DIR`. Slurm writes `slurm-<jobid>.out` there. A job with inputs or outputs gets its stage directory instead (see below) and cannot set `working_dir`. |
| `resources.cpu_millicores` | `cpus_per_task` and `minimum_cpus`, rounded up to whole CPUs (at most 65535). |
| `resources.memory_bytes` | `memory_per_node` in MB, rounded up. |
| `resources.gpus` | `tres_per_node` = `gres/gpu:<n>`. |
| job id and attempt | Job name `helion-<id>`, or `helion+<sha-256 of the id>` for an id outside `[A-Za-z0-9._-]` (1 to 64 bytes), such as a workflow job's. Comment `helion:<attempt key>`. |

The script has no `#SBATCH` line: `slurmrestd` ignores them, so resources go in
the JSON. `requeue` is off, because Helion owns retries and a run Slurm
restarted by itself would run beside Helion's own retry. `slots`, `priority`
and `retry_policy` are not mapped.

`HELION_SLURM_WORK_DIR` (and any `working_dir`) must exist on the compute
nodes.

## What is refused

The API refuses `inputs` and `outputs` on a job with a backend only when the
backend has no stage dir configured. It always refuses `secret_keys`,
`service`, `limits`, `node_selector` and `timeout_seconds`. The
backend refuses `secret_keys` as well, so a secret value never leaves the
coordinator.

## Staging inputs and outputs

With `HELION_SLURM_STAGE_DIR` set, a job that names the backend may carry
`inputs` and `outputs`. Inputs may come from an artifact URI. Not run against
a real shared filesystem or cluster.

- The coordinator makes `<stage dir>/<job id>-<dispatch time in
  nanoseconds>` (mode 0o770), so a retry gets a new one. The
  operator arranges that the Slurm job's Unix user can write it, for example a
  shared group with setgid on the stage dir; this is not established against a
  real cluster.
- Before submit it copies each input in. The checksum is checked when the
  binding has a `sha256`; each input is capped at 2 GiB.
- The job runs with that directory as its working directory, and
  `HELION_INPUT_<NAME>` / `HELION_OUTPUT_<NAME>` hold the paths (environment
  only, never the script).
- After Slurm reports Succeeded the coordinator uploads each declared output
  from the directory to the artifact store under `jobs/<job id>/<local_path>`,
  the key a node uses, and records it on the job as `resolved_outputs`. Only
  then is the job Completed.
- A restart in between retries the upload and does not ask Slurm again. A
  missing or unsafe output (symlink, link count over one, not a regular file,
  over 2 GiB) fails the job at once. A store error is retried on
  every poll (10 s) until errors have gone on for ten minutes, then the job
  fails. A coordinator restarted without
  `HELION_SLURM_STAGE_DIR` retries for the same ten minutes, whether the job
  had finished before the restart or finishes after it, then fails it.
- No credential, URL or presigned value is put in the script, the job comment
  or the environment; every check runs in the coordinator.
- Every `local_path` must stay inside the job directory (no `..`, no absolute
  path), and a symlink the job leaves behind is never followed.
- `working_dir` cannot be combined with bindings.
- On Unix the coordinator records the job directory's device and inode before
  submit, and refuses to upload from a different directory at that path, so a
  swapped parent folder is refused. At most the size checked on the opened
  file is uploaded.
- The link count is read after the file is opened, so the hard-link refusal
  assumes `fs.protected_hardlinks=1` on every host that can write the stage
  directory.
- A job waiting for upload also fails if the shared filesystem's device number
  changes (possible after a remount), or if it was dispatched before this
  record existed.
- A directory is removed at once after its outputs are uploaded or its submit
  fails. That removal leaves a directory that is not the recorded one. A sweep
  takes the rest, such as those of failed jobs and of jobs with inputs only: it
  touches only directories that carry the coordinator's marker file and are
  older than an hour. The stage dir should hold nothing else.
- On Linux, staging in, removal and the sweep each open the stage dir once and
  work below that open directory, and staging writes through the open job
  folder, refusing a link at a folder below it. Elsewhere they work by path.
  So the coordinator needs read, write and search access to the stage dir.
- The stage dir's own path is followed each time it is opened, so a swap made
  before that is not detected: it is assumed that only the coordinator's user
  and root can rename or replace the stage dir or any folder above it. Jobs
  need write access to their own job folder, not to the stage dir; a job that
  can write the stage dir can move or delete other jobs' folders in it. None of
  this was run on a real shared filesystem.

Why a shared directory and not presigned URLs: the store offers `presign_put`
only, a URL in a script shows to other cluster users, and the checks would
run inside the job.

## Status mapping

Slurm reports one base state and optional flags. Words are matched whole and
case-insensitively. A word not listed, an empty list or two base states is an
error, which the dispatch loop retries as a failed poll.

| Slurm | Helion |
|---|---|
| `PENDING` | Pending |
| `RUNNING`, `SUSPENDED` | Running |
| `COMPLETED` | Succeeded |
| `CANCELLED` | Cancelled |
| `FAILED`, `TIMEOUT`, `NODE_FAIL`, `PREEMPTED`, `BOOT_FAIL`, `DEADLINE`, `OUT_OF_MEMORY` | Failed (`slurm state <X>`) |
| any base state with `REQUEUED`, `REQUEUE_HOLD`, `REQUEUE_FED`, `SPECIAL_EXIT` or `EXPEDITING` | Pending |
| any base state with `REVOKED` | Cancelled |
| flags with no effect | `LAUNCH_FAILED`, `UPDATE_DB`, `RESIZING`, `CONFIGURING`, `COMPLETING`, `STOPPED`, `RECONFIG_FAIL`, `POWER_UP_NODE`, `RESV_DEL_HOLD`, `SIGNALING`, `STAGE_OUT` |

## Purged jobs

`slurmctld` forgets a finished job after a while. A poll for a job it does not
list fails with `slurm job not found; may have been purged`; a purged job is
never read as Succeeded. With `HELION_SLURM_ACCOUNTING=1` the poll then asks
`slurmdbd` (`/slurmdb/<version>/job/<id>`), which needs accounting enabled on
the cluster. If neither lists it, the job ends as lost after the dispatch
loop's retries.

## Idempotent submit

Before each submit the backend lists the queue (`GET /slurm/<version>/jobs/`)
and looks for a job of the configured user with this job's name (`helion-<id>`,
or `helion+<sha-256 of the id>` as above). It reuses that
job, without submitting, when its comment names this attempt (any state), or
when it is still pending or running. A finished job of an earlier attempt does
not block a new one. If the listing fails, nothing is submitted.

Limit: only jobs `slurmctld` still lists are found, and the whole queue is
listed on every submit.

## Cancel

`DELETE /slurm/<version>/job/<id>`. An unknown job counts as cancelled. A delete
answered with `errors` is a failed delete. If the delete fails but the job is no
longer listed or has finished, the cancel still succeeds; otherwise it returns
the error. A job lookup with `errors` or without a `jobs` list is a failure, not
"gone".

## In-flight cap

`HELION_SLURM_MAX_IN_FLIGHT` is passed to the dispatch loop (#60), which
enforces it. It counts this backend's jobs that are scheduled, dispatching or
running.

A job marked lost after it was sent to Slurm keeps counting until one of these:

- a poll shows its run finished, failed or cancelled;
- the cancel of a run left over from submit succeeds;
- the submit ends without sending anything (a stage-in cut short);
- 24 hours pass since it was marked lost.

After the 24 hours Slurm may hold more runs than the cap. A job with no stored
handle cannot be polled, so unless one of the two submit cases frees it, it
waits out the 24 hours. A purged job whose end cannot be confirmed waits them
out too. Re-running the workflow step drops the hold before the old run is
known to have ended: the submit lookup reuses a live run of that job, but
another job can take the slot first.

None of this hold has been compiled or tested.

## Not run

Tests cover job names, cancel replies, the proxy rule and the TLS key exchange
against in-process fakes. Nothing has run against a real `slurmd` or
`slurmrestd`. Owed: a container test with both, for the key names and state
strings.
