# Confirmed Docker gotchas (read on demand, not every session)

Specific traps hit in past sessions using Docker in this repo. Check here
if you're about to do one of the things below; otherwise skip this file.
Rust-language traps that happened to surface via a Docker build (not
about Docker/the container itself) live in `helion-rust-rewrite/
gotchas.md` instead — see that skill's own file for those.

**WSL2's `docker_data.vhdx` physically bloats far past what
`docker system df`/`docker volume ls` reports, and routine hygiene
(SKILL.md's steps 1-4) does not shrink it** (2026-07-12): a session
emptied `helion-rust-target` to 0B and ran `docker builder prune -af`
twice — `docker system df -v` correctly showed everything at or near 0B —
yet `%LOCALAPPDATA%\Docker\wsl\disk\docker_data.vhdx` on the actual C:
drive stayed at **38.54GB**. Inside the `docker-desktop` WSL distro,
`df -h` on the device backing `/var/lib` (`/dev/sdd`, mounted at
`/mnt/docker-desktop-disk`) showed `1006.9G size / 4.0G used` — i.e. the
"1TB" is a *nominal* ext4 formatted-capacity ceiling that costs nothing
until written to (don't panic at that number, and don't try to shrink it
— there's no exposed control for it on this Docker Desktop version, and
it isn't physical usage anyway). The real problem was the ~34GB gap
between 4GB of real content and the vhdx's actual 38.54GB physical file
size — historical growth that plain deletion inside the VM had marked
free but never returned to Windows.

What did **not** work, in the order tried:
- `docker builder prune -af`, emptying named volumes: fixes Docker's own
  accounting, doesn't touch the physical vhdx at all — different storage
  layer entirely.
- `wsl --manage docker-desktop --set-sparse true` then `fstrim -av`
  inside the distro: reclaimed only ~1.2GB of the 34GB gap. The `fstrim`
  report ("1002.1 GiB trimmed") is misleadingly huge — it's discarding a
  mostly-already-sparse range, not proof of real reclaim. Sparse mode is
  a prerequisite for eventual reclaim, not a fix by itself.
- `wsl --unregister docker-desktop` while Docker Desktop's app/backend
  processes were still running: appears to succeed, but Docker Desktop's
  own watchdog silently re-registers a distro of the same name (and same
  size) within seconds — `wsl -l -v` shows it back as `Running` almost
  immediately. You have to fully quit the app first.
- `Optimize-VHD` (Hyper-V's compaction cmdlet): unavailable on Windows
  **Home** editions — the Hyper-V feature can't be enabled at all, so
  `Get-Module -ListAvailable Hyper-V` comes back empty and
  `Get-WindowsOptionalFeature` needs elevation this environment doesn't
  have. Don't waste time trying this path on a Home-edition box; check
  `(Get-WindowsEditionInfo` or just ask) before attempting it.
- Plain `diskpart /s <script with select vdisk/attach/compact vdisk>`:
  works in principle but needs an elevated shell; this environment's
  PowerShell tool isn't elevated and the user pushed back on running it
  blind anyway (fair — it's a much blunter instrument than what actually
  worked below).

**What actually worked — full reset of the distro, not a trim:**
```
taskkill /F /IM "Docker Desktop.exe"
taskkill /F /IM "com.docker.backend.exe"
taskkill /F /IM "com.docker.build.exe"
wsl --shutdown
wsl --unregister docker-desktop
```
Even after a clean unregister with the app fully dead, the vhdx file
itself was left orphaned on disk (`wsl -l -v` no longer lists
`docker-desktop`, but the file still exists) — confirm with
`Test-Path`/`Get-ChildItem` and delete it manually if so:
```powershell
Remove-Item "$env:LOCALAPPDATA\Docker\wsl\disk\docker_data.vhdx" -Force
```
Then relaunch `Docker Desktop.exe`; it reinitializes a fresh distro and
vhdx automatically (confirmed: **38.54GB → 1.29GB**). Cost: this wipes
the base image (`helion-rust-dev-base`, rebuilds automatically next
`rust-docker-check.sh` run) and the named cache volumes (rebuild
incrementally from scratch — expect the next build to be a full cold
build, several minutes, not the usual few seconds). Only worth it when
the physical/logical gap is actually large (this case: 34GB) — don't run
this as routine per-session hygiene, since the cache-rebuild cost is real
and the whole point of the named volumes is to avoid paying it
repeatedly. If you want a cadence: check the vhdx size (SKILL.md step 5)
at the end of a session that did heavy Docker work, and only run this
reset if the gap has become large again — there's no evidence yet of
how fast it re-accumulates, so don't assume every-session is either
necessary or sufficient; recording actual gap sizes in future sessions
here would help calibrate that.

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
`Dockerfile.rust-dev-base` (used by `scripts/rust-docker-check.sh`)
already bakes both packages plus clippy in, so this only bites if you're
hand-rolling a fresh Docker invocation instead of using that script.

**The only way to verify Windows-incompatible Rust changes
(`helion-node`/`helion-coordinator`'s Unix-only `tokio::net::UnixStream`
imports, or any crate pulling in `webauthn-rs`/`sqlx`'s `openssl-sys`
chain) is a real Linux build** (#136, #127, 2026-07-01) — use
`./scripts/rust-docker-check.sh build -p helion-node -p
helion-coordinator` (swap `build` for `clippy -p ... -- -D warnings` or
`test -p ...` as needed; no args runs build+clippy+test for the whole
workspace). This is a real Linux compile, not the docker-compose E2E gate
`make test-rust-docker` covers — running it per-issue for affected
crates doesn't violate the "gate sequencing is end-loaded" rule, it's the
Windows-session substitute for the native `cargo build/clippy/test`
every other crate gets for free. This also means Docker must actually be
running (not just installed) before you commit to this path — the script
checks `docker info` itself and fails fast with a clear message if not.

**`rust-docker-check.sh` caches both the cargo registry *and* `target/`
in Docker-managed named volumes** (`helion-cargo-registry`,
`helion-cargo-git`, `helion-rust-target`), not the bind-mounted repo —
fixed 2026-07-01 after two compounding cost sources were found in the
ad-hoc `docker run` commands sessions had been improvising before this
script existed:
1. Sessions regularly forgot the registry volume, re-downloading the
   full dependency graph (~7 minutes) on every single `docker run`,
   multiplied by ~5 runs per issue (build, test, clippy fix-and-rerun,
   coordinator build, coordinator clippy) — #127.
2. Even with the registry cached, `target/` lived in the bind-mounted
   repo, so the end-of-issue `cargo clean` (required to keep it from
   bloating the Windows host disk, per `helion-rust-rewrite`'s build-
   hygiene step) meant the *next* issue's session paid a full
   ~10-minute cold compile again. Moving `target/` into a Docker-side
   named volume removes that trade-off entirely: Docker's own storage
   isn't subject to the host-disk-bloat rule (confirmed Docker's
   Helion-attributable footprint is small and covered by
   `docker builder prune -f` at session end), so builds now stay
   incrementally cached *across* issues instead of starting cold on
   every one.
The script also bakes `protobuf-compiler`/`libprotobuf-dev`/clippy into a
local `helion-rust-dev-base` image (`Dockerfile.rust-dev-base`) instead
of `apt-get`/`rustup component add` on every invocation, and captures
each stage's exit code to a log file explicitly rather than piping
through `tail` (see the `tail`/exit-code trap below) — don't hand-roll
the old ad-hoc `docker run` pattern; use the script.

**Piping a Docker-Linux `cargo clippy`/`cargo test` through `| tail -N`
before `&& echo DONE` hides a real failure** (#143, 2026-07-01): `&&`
checks the exit code of the last command in the pipe (`tail`, always 0),
not `cargo`'s. A session ran `cargo clippy ... | tail -200 && echo
CLIPPY_DONE && cargo test ...` in one `docker run`; clippy actually failed
(5 `clippy::doc_lazy_continuation` errors from a doc comment edit), but
`CLIPPY_DONE` printed anyway and `cargo test` ran next, passing against
whatever was already built — the failure was only caught by habit
(`grep`-ing the log for `error:` afterward), not by the pipeline's own
signal. `rust-docker-check.sh` already does this correctly (redirects to
a log file, echoes `BUILD_EXIT=`/`CLIPPY_EXIT=`/`TEST_EXIT=` explicitly)
— this trap only bites hand-rolled `docker run` commands.

**Launch a Docker-Linux build with the harness's `run_in_background`,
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

**A `docker build` launched with the harness's `run_in_background` shows
nothing in `docker images`/Docker Desktop while it's still running, and
that's not a silent failure** (2026-07-01, `Dockerfile.coordinator-rust`
cargo-chef conversion): the image tag is only created when the build
finishes, so an in-progress build is genuinely invisible to `docker
images`/`docker ps` — check `TaskOutput <task_id> block=false` for the
task's actual status first, and `docker buildx du` for active
(`RECLAIMABLE: false`) cache entries as corroborating evidence of real
progress, before concluding the build died. Same principle as the
`run_in_background`-vs-shell-`&` entry above, but the failure mode here
is "looks stalled," not "orphaned" — don't retry the build on the
assumption it silently failed.

**Editing a Dockerfile while an earlier `docker build` of that same file
is still running in the background creates the exact orphaned/racing
build described above, without a shell `&` in sight**: a stale build
(started before the edit, using the pre-edit Dockerfile content Docker
already had at invocation time) keeps running after you kick off a
second, corrected build, and both builds serialize against each other's
BuildKit cache-mount locks (`/usr/local/cargo/registry`, cache
`target/`) — wasted time, not actual corruption, since BuildKit itself
guards concurrent cache-mount access, but still worth killing. Confirm
with `TaskOutput <task_id> block=false` (not just `docker ps`, which
won't show a `docker build` invocation as a container) before assuming
only one build is in flight, and — same as the orphaned-container case —
ask before `TaskStop`-ing the stale one rather than doing it unprompted.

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
Also hits **environment variable values** passed via `-e`, not just
path-style flags (2026-07-01, `Dockerfile.coordinator-rust` smoke test):
`-e HELION_DB_PATH=/app/state/db` had its value rewritten to
`C:/Program Files/Git/app/state/db` the same way — the app then failed
with `Permission denied` trying to create a db root at a nonexistent
Windows-style path inside the container. Same fix, `MSYS_NO_PATHCONV=1`.
`docker build` context paths behave differently: passing
`MSYS_NO_PATHCONV=1` to a `docker build <context-dir>` invocation broke
it (`unable to prepare context: path ... not found`) because the context
argument needs Git Bash's normal path handling to resolve correctly —
only prefix `MSYS_NO_PATHCONV=1` on `run`/`exec`/other invocations that
pass container-side paths, not on `build`'s context argument.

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
ad-hoc `docker run` that needs a compose stack's persisted data. When you
just need to smoke-test an app image standalone, prefer running it via
its real compose file/service (`docker compose -f
docker-compose.rust-e2e.yml up -d coordinator`) over hand-rolling
`-e`/`-v` flags — the compose file is the documented contract for what
env vars/volumes the image expects, and guessing at them by hand wastes
several iterations (confirmed 2026-07-02: `helion-coordinator-rust`
needed `HELION_DB_PATH`, `HELION_ROTATE_TOKEN`, `HELION_TOKEN_FILE`, and
`HELION_CA_FILE` all set correctly before it would boot standalone).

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

**A working `docker build`/`docker compose up` doesn't mean the app is
actually functional — check runtime logs, not just build exit code**
(2026-07-02, issue #145): `Dockerfile.coordinator-rust`'s cargo-chef
conversion built and started the coordinator correctly (db restored,
root token written), but it then crashed on an unrelated pre-existing
bug (local artifact-store default path `./artifacts` resolves under
`/app`, which isn't writable by the non-root `helion` user — only
`/app/state` is `chown`'d). Confirmed pre-existing, not caused by the
build-caching change, by reproducing the identical failure via the
documented `docker-compose.rust-e2e.yml up coordinator` path too. When
validating a Docker workflow/caching change, always run the container
and read its logs, not just confirm the image builds and exports.
