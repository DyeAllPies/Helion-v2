//! Unified identity (replaces `internal/principal`) and the authorization
//! engine (replaces `internal/authz`). See [`principal`] and [`allow`] for
//! design notes.

mod allow;
mod principal;
mod resource;
mod rules;
mod share;

pub use allow::allow;
pub use principal::{owner_from_legacy, service, Principal, PrincipalKind, LEGACY_OWNER_ID};
pub use resource::{Action, DenyCode, DenyError, Resource, ResourceKind};
pub use share::{validate_share, Share, ShareInvalid, MAX_SHARES_PER_RESOURCE};
