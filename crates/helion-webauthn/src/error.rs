use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("credential not found")]
    CredentialNotFound,

    #[error("session not found or expired")]
    SessionNotFound,

    #[error("sign count replay: stored={stored}, observed={observed}")]
    Replay { stored: u32, observed: u32 },

    #[error("credential already exists: {0}")]
    AlreadyExists(String),

    #[error("invalid credential record: {0}")]
    InvalidRecord(String),

    #[error("invalid tier value: {0}")]
    InvalidTier(String),

    #[error("persistence: {0}")]
    Persistence(#[from] helion_persistence::Error),

    #[error("serde: {0}")]
    Serde(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
