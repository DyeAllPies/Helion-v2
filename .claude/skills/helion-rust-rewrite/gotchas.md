# Confirmed gotchas (read on demand, not every session)

Specific traps hit in past sessions. Check here if you're about to do one
of the things below; otherwise skip this file.

**Extracting `/tmp` files for a subagent on Windows** (#72, 2026-06): Git
Bash's `/tmp` is a Git-for-Windows mount, not `C:\tmp`, and `Read`/`Glob`
don't resolve it the way Bash does. Write extracted files to the session
scratchpad (always an absolute Windows path) instead, or run `cygpath -w
/tmp` and hand the agent the resulting `C:\Users\...` path.

**Pre-1.0 crate APIs (PQC/crypto especially)**: don't guess signatures
from a half-remembered example — read the vendored source under
`~/.cargo/registry/src/index.crates.io-*/<crate>-<version>/src/`
(`Bash`/`Grep`, no docs.rs round trip needed). Confirmed in #80: `ml-dsa`'s
`Generate` trait needs `features = ["rand_core"]` not on by default;
`rcgen` 0.14's `CertificateParams::from_ca_cert_pem` is `pub(crate)`-only
despite appearing in the crate's own doc examples.

**`helion-proto` generated code has no `helion::` submodule**, despite the
proto's `package helion;` declaration — `tonic::include_proto!` expands at
the crate root, so it's `helion_proto::DispatchRequest`, not
`helion_proto::helion::DispatchRequest`. Confirmed in #83 (guessed nested
form, got `E0432`). Verify with `cargo doc -p helion-proto --no-deps` or by
grepping `target/debug/build/helion-proto-*/out/helion.rs` before importing
from any tonic/prost crate in this workspace.

**No `wrapperspb.StringValue` equivalent in Rust**: `prost_types` doesn't
ship a generic wrapper-message type (`prost_types::StringValue` isn't
real as of prost 0.13). Define a small local `#[derive(prost::Message)]`
struct in the test file instead — same role the Go suite's
`wrapperspb.StringValue` stand-in plays. Confirmed in `helion-persistence`/#68.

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
