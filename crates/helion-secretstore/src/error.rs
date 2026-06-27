//! Errors returned by the secretstore layer.

/// Errors returned by [`crate::KeyRing`] operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The raw KEK material failed validation (wrong length, all-zero,
    /// unparseable encoding).
    #[error("secretstore: invalid KEK material: {0}")]
    InvalidKek(String),

    /// `Decrypt` was given an envelope whose `kek_version` is not loaded in
    /// the keyring. Deployments that rotated must keep the old KEK around
    /// until the rewrap sweep completes.
    #[error("secretstore: KEK version {0} not loaded")]
    KekVersionUnknown(u32),

    /// AES-GCM's authenticated-decryption tag failed to verify — either the
    /// wrong KEK was used or the envelope bytes were tampered with. No
    /// plaintext is ever returned alongside this error.
    #[error("secretstore: envelope authentication failed (wrong KEK or tampered bytes)")]
    EnvelopeCorrupt,
}

pub type Result<T> = std::result::Result<T, Error>;
