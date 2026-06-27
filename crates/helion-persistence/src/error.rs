//! Errors returned by the persistence layer.
//!
//! Callers match on [`Error`] variants instead of reaching into `redb`
//! directly — that keeps the storage backend swappable without touching
//! callers, mirroring the Go package's sentinel-error contract.

/// Errors returned by [`crate::Store`] operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The requested key does not exist, or has an expired TTL.
    #[error("persistence: key not found")]
    NotFound,

    /// The store has already been closed; no further operations are valid.
    #[error("persistence: store is closed")]
    Closed,

    /// The proto payload failed to decode.
    #[error("persistence: decode failed: {0}")]
    Decode(#[from] prost::DecodeError),

    /// The embedded database returned an error.
    #[error("persistence: database error: {0}")]
    Database(#[from] Box<redb::Error>),

    /// Opening the database file/transaction failed.
    #[error("persistence: database error: {0}")]
    DatabaseOpen(#[from] Box<redb::DatabaseError>),

    /// A transaction could not be started or committed.
    #[error("persistence: transaction error: {0}")]
    Transaction(#[from] Box<redb::TransactionError>),

    /// A table operation failed.
    #[error("persistence: table error: {0}")]
    Table(#[from] Box<redb::TableError>),

    /// A storage operation failed.
    #[error("persistence: storage error: {0}")]
    Storage(#[from] Box<redb::StorageError>),

    /// A commit failed.
    #[error("persistence: commit error: {0}")]
    Commit(#[from] Box<redb::CommitError>),
}

pub type Result<T> = std::result::Result<T, Error>;
