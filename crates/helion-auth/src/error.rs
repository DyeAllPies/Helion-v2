//! Errors returned by the auth layer.

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A secret is sealed (encrypted) but no keyring is configured to open
    /// it. Distinguished from "not found" so callers don't mistake a
    /// key-compromise/config mistake for an empty store and silently
    /// generate (and persist) a brand new secret over it.
    #[error("auth: secret is sealed but no keyring is configured")]
    SecretLocked,

    #[error("auth: persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),

    #[error("auth: pqcrypto error: {0}")]
    Pqcrypto(#[from] helion_pqcrypto::Error),

    #[error("auth: secretstore error: {0}")]
    Secretstore(#[from] helion_secretstore::Error),

    #[error("auth: re-wrap of sealed record {0} failed: {1}")]
    Rewrap(String, String),

    #[error("auth: token error: {0}")]
    Token(#[from] jsonwebtoken::errors::Error),

    #[error("auth: token expired")]
    TokenExpired,

    #[error("auth: token revoked or invalid jti")]
    TokenRevoked,

    #[error("auth: validated token has no jti")]
    MissingJti,

    #[error("auth: {0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;
