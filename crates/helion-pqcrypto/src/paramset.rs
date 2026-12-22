//! Startup selection of the post-quantum parameter sets (#202).
//!
//! `HELION_PQC_KEM` picks the ML-KEM level (768 or 1024) of the TLS key
//! exchange; `HELION_PQC_DSA` picks the ML-DSA level (65 or 87) of the node-cert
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

    /// The TLS provider for this set. At 768 it is `ca::hybrid_provider()`
    /// (X25519MLKEM768 first); at 1024 it is `tls_kx::hybrid_provider_1024()`
    /// (SecP384r1MLKEM1024 first). Both keep the classical groups after it.
    pub fn tls_provider(&self) -> Result<rustls::crypto::CryptoProvider> {
        match self.kem {
            PqcKem::MlKem768 => Ok(crate::ca::hybrid_provider()),
            PqcKem::MlKem1024 => Ok(crate::tls_kx::hybrid_provider_1024()),
        }
    }

    pub fn require_tls_supported(&self) -> Result<()> {
        self.tls_provider().map(|_| ())
    }

    /// Installs the provider for this level as the process default, before any
    /// TLS config is built. At 768 this is `ca::ensure_crypto_provider()`. At
    /// 1024 it fails closed when a different default is already installed, so
    /// the 768 default is never left in place at the 1024 level.
    pub fn install_default(&self) -> Result<()> {
        match self.kem {
            PqcKem::MlKem768 => {
                crate::ca::ensure_crypto_provider();
                Ok(())
            }
            PqcKem::MlKem1024 => {
                let provider = self.tls_provider()?;
                let want = provider.kx_groups.first().map(|g| g.name());
                match provider.install_default() {
                    Ok(()) => Ok(()),
                    Err(_) => {
                        let have = rustls::crypto::CryptoProvider::get_default()
                            .and_then(|p| p.kx_groups.first().map(|g| g.name()));
                        if want.is_some() && have == want {
                            Ok(())
                        } else {
                            Err(Error::InvalidInput(format!(
                                "{KEM_ENV}=1024: another process-default CryptoProvider is already installed (first group {}), so the SecP384r1MLKEM1024 level cannot be selected",
                                have.map(crate::tls_kx::group_label)
                                    .unwrap_or_else(|| "none".to_string())
                            )))
                        }
                    }
                }
            }
        }
    }
}
