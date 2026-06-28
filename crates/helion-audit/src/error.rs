#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("audit: storage error: {0}")]
    Storage(#[from] helion_persistence::Error),

    #[error("audit: json encode/decode failed: {0}")]
    Encode(#[from] serde_json::Error),

    #[error("audit: no leaves to build merkle tree from")]
    EmptyLeaves,

    #[error("audit: proof index out of range")]
    ProofIndexRange,

    #[error("audit: event {0} not found on {1}")]
    EventNotFound(String, String),

    #[error("audit: invalid date {0:?}")]
    InvalidDate(String),

    #[error("audit: invalid hex in proof: {0}")]
    InvalidHex(#[from] hex::FromHexError),
}

pub type Result<T> = std::result::Result<T, Error>;
