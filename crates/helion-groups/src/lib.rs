//! Feature-38 group-membership store (replaces `internal/groups`). A group
//! is a named, flat set of principal IDs usable as a `group:<name>` [share
//! grantee](helion_authz::Share) — see `helion-authz::share`'s
//! `matches_grantee` for the read side of this contract. See
//! [`store`]'s module doc comment for the one deliberate deviation from the
//! Go original (no reverse index).
//!
//! Not in this port, mirroring the Go original's "Not in v1" list: nested
//! groups (a group naming another group as a member — [`validate::validate_principal_id`]
//! rejects a `group:` prefixed member), per-group roles, and soft-delete.

mod record;
mod store;
mod validate;

pub use store::{Group, GroupError, GroupStore, Result};
pub use validate::{validate_name, validate_principal_id, ValidationError};
