use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("certificate generation: {0}")]
    Cert(#[from] rcgen::Error),
    #[error("rustls: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("rustls client verifier: {0}")]
    RustlsVerifierBuild(#[from] rustls::server::VerifierBuilderError),
    #[error("pem decode: {0}")]
    Pem(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("ML-DSA signature verification failed")]
    MlDsaVerify,
    #[error("ML-DSA: no stored signature for cert serial {0}")]
    MlDsaSignatureMissing(String),
    #[error("ML-DSA: {0}")]
    MlDsa(String),
    #[error("invalid serial hex: {0}")]
    InvalidSerial(String),
    #[error("revocation not found")]
    RevocationNotFound,
    #[error("CA is read-only (no private key)")]
    CaReadOnly,
    #[error("PQC required: {0}")]
    PqcRequired(String),
    #[error("persistence: {0}")]
    Persistence(#[from] helion_persistence::Error),
    #[error("serialize: {0}")]
    Serde(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
