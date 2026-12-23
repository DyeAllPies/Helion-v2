//! JWT issuance/validation/revocation and root-token lifecycle (replaces
//! `internal/auth`). See [`token`] for the at-rest-encryption design.

mod bootstrap;
mod bundle;
mod claims;
mod error;
mod root;
mod sealed;
mod token;

pub use bootstrap::{new_node_bundle_from_ca_file, write_ca_file};
pub use bundle::{Bundle, CaMigration, DEFAULT_COORDINATOR_IDENTITY};
pub use claims::{Claims, TokenClaims};
pub use error::{Error, Result};
pub use root::write_root_token;
pub use sealed::rewrap_auth_secrets;
pub use token::{TokenManager, ROOT_TOKEN_EXPIRY, TOKEN_EXPIRY};
