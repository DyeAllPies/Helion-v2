/// Errors returned by [`crate::LogStore`] operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("logstore: underlying persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),

    #[error("logstore: encode entry: {0}")]
    Encode(#[from] serde_json::Error),

    #[error("logstore: {0}")]
    Confirm(String),
}

pub type Result<T> = std::result::Result<T, Error>;
