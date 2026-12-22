//! Startup selection of the post-quantum parameter sets (#202).
//!
//! `HELION_PQC_KEM` picks the ML-KEM level (768 or 1024) of the out-of-band
//! KEM; `HELION_PQC_DSA` picks the ML-DSA level (65 or 87) of the node-cert
//! co-signature. Defaults are 768 / 65. An unknown value is an error, never a
//! silent fallback.

use crate::error::{Error, Result};

pub const KEM_ENV: &str = "HELION_PQC_KEM";
pub const DSA_ENV: &str = "HELION_PQC_DSA";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PqcKem {
    MlKem768,
    MlKem1024,
}

impl PqcKem {
    pub fn level(self) -> u16 {
        match self {
            PqcKem::MlKem768 => 768,
            PqcKem::MlKem1024 => 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PqcDsa {
    MlDsa65,
    MlDsa87,
}

impl PqcDsa {
    pub fn level(self) -> u16 {
        match self {
            PqcDsa::MlDsa65 => 65,
            PqcDsa::MlDsa87 => 87,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PqcParams {
    pub kem: PqcKem,
    pub dsa: PqcDsa,
}

impl Default for PqcParams {
    fn default() -> Self {
        PqcParams {
            kem: PqcKem::MlKem768,
            dsa: PqcDsa::MlDsa65,
        }
    }
}

fn read_var(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(Error::InvalidInput(format!("{name} is not valid Unicode")))
        }
    }
}

impl PqcParams {
    /// Parses the two settings; `None` or blank selects the default.
    pub fn parse(kem: Option<&str>, dsa: Option<&str>) -> Result<Self> {
        let mut out = PqcParams::default();
        if let Some(v) = kem.map(str::trim).filter(|v| !v.is_empty()) {
            out.kem = match v {
                "768" => PqcKem::MlKem768,
                "1024" => PqcKem::MlKem1024,
                other => {
                    return Err(Error::InvalidInput(format!(
                        "{KEM_ENV}={other:?} is not recognised; accepted values: 768, 1024"
                    )))
                }
            };
        }
        if let Some(v) = dsa.map(str::trim).filter(|v| !v.is_empty()) {
            out.dsa = match v {
                "65" => PqcDsa::MlDsa65,
                "87" => PqcDsa::MlDsa87,
                other => {
                    return Err(Error::InvalidInput(format!(
                        "{DSA_ENV}={other:?} is not recognised; accepted values: 65, 87"
                    )))
                }
            };
        }
        Ok(out)
    }

    pub fn from_env() -> Result<Self> {
        let kem = read_var(KEM_ENV)?;
        let dsa = read_var(DSA_ENV)?;
        Self::parse(kem.as_deref(), dsa.as_deref())
    }

    /// The TLS provider for this set. Fails closed at ML-KEM-1024: no hybrid
    /// group exists at that level yet (#205).
    pub fn tls_provider(&self) -> Result<rustls::crypto::CryptoProvider> {
        match self.kem {
            PqcKem::MlKem768 => Ok(crate::ca::hybrid_provider()),
            PqcKem::MlKem1024 => Err(Error::InvalidInput(
                "HELION_PQC_KEM=1024: no hybrid TLS key-exchange group exists at the ML-KEM-1024 level yet (SecP384r1MLKEM1024, #205); the pure MLKEM1024 group drops the classical half and is refused; set HELION_PQC_KEM=768 or wait for #205".into(),
            )),
        }
    }

    pub fn require_tls_supported(&self) -> Result<()> {
        self.tls_provider().map(|_| ())
    }
}
