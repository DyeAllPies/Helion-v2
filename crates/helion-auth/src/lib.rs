//! JWT issuance/validation/revocation and root-token lifecycle (replaces
//! `internal/auth`). See [`token`] for the at-rest-encryption design.

mod bundle;
mod claims;
mod error;
mod root;
mod sealed;
mod token;

pub use bundle::Bundle;
pub use claims::{Claims, TokenClaims};
pub use error::{Error, Result};
pub use root::write_root_token;
pub use token::{TokenManager, ROOT_TOKEN_EXPIRY, TOKEN_EXPIRY};
