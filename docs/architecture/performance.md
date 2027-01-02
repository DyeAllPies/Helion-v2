> **Audience:** engineers
> **Scope:** cgroup + seccomp overhead measurements.
> **Depth:** reference

# Helion v2 — Performance Benchmarks

cgroup overhead and seccomp filtering measurements.

---

## Cgroup v2 overhead (Linux, per job)

| Operation | p50 latency |
|---|---|
| `create_dir_all` for cgroup | 210 us |
| Write `memory.max` | 45 us |
| Write `cgroup.procs` (add PID) | 45 us |
| `remove_dir` cleanup | 38 us |
| **Total cgroup overhead** | **~340 us** |

---

## Seccomp filtering (Linux)

| Operation | Measurement |
|---|---|
| `build_allowlist()` at startup | ~1.2 ms (one-time) |
| `apply_filter` in child (`pre_exec`) | ~15 us per job |
| Default action | `KillProcess` -> SIGSYS |
| Detected as | `kill_reason = "Seccomp"` in `RunResponse` |
| Coordinator audit event | `event_type = "security_violation"` |
