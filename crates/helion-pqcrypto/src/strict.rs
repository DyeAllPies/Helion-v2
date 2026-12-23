//! `HELION_PQC_REQUIRED` strict mode: refuse to start unless the rustls
//! configuration in use offers an ML-KEM hybrid key-exchange group
//! (X25519MLKEM768 or SecP384r1MLKEM1024).
//!
//! Cargo feature unification can leave a ring or classical-only default
//! `CryptoProvider` installed (see `ca::ensure_crypto_provider`); this module
//! is the guard against that drift. Callers log the returned [`KxPosture`].

use crate::error::{Error, Result};
use rustls::crypto::CryptoProvider;
use rustls::NamedGroup;

/// Environment variable that turns strict mode on.
pub const PQC_REQUIRED_ENV: &str = "HELION_PQC_REQUIRED";

/// Parse the value of `HELION_PQC_REQUIRED`. Unset, empty, `0`, `false` and
/// `off` are false; `1`, `true` and `on` are true (trimmed, ASCII
/// case-insensitive). Anything else is an error so a typo never silently
/// disables strict mode.
pub fn parse_pqc_required(value: Option<&str>) -> Result<bool> {
    let Some(raw) = value else { return Ok(false) };
    let v = raw.trim().to_ascii_lowercase();
    match v.as_str() {
        "" | "0" | "false" | "off" => Ok(false),
        "1" | "true" | "on" => Ok(true),
        _ => Err(Error::InvalidInput(format!(
            "{PQC_REQUIRED_ENV}={raw:?} is not a recognised boolean (use 1/true/on or 0/false/off)"
        ))),
    }
}

/// Read and parse `HELION_PQC_REQUIRED` from the process environment. A set
/// value that is not valid Unicode is an error, never read as unset.
pub fn pqc_required_from_env() -> Result<bool> {
    match std::env::var(PQC_REQUIRED_ENV) {
        Ok(v) => parse_pqc_required(Some(&v)),
        Err(std::env::VarError::NotPresent) => Ok(false),
        Err(std::env::VarError::NotUnicode(_)) => Err(Error::InvalidInput(format!(
            "{PQC_REQUIRED_ENV} is not valid Unicode"
        ))),
    }
}

/// What a provider's key-exchange group list offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KxPosture {
    /// The first offered key-exchange group, or `"none"` for an empty list.
    pub first_group: String,
    /// True iff X25519MLKEM768 or SecP384r1MLKEM1024 is among the offered groups.
    pub offers_hybrid: bool,
}

/// Read the key-exchange posture of a provider.
pub fn provider_posture(p: &CryptoProvider) -> KxPosture {
    let first_group = p
        .kx_groups
        .first()
        .map(|g| crate::tls_kx::group_label(g.name()))
        .unwrap_or_else(|| "none".to_string());
    let offers_hybrid = p.kx_groups.iter().any(|g| {
        g.name() == NamedGroup::X25519MLKEM768 || g.name() == crate::tls_kx::named_group()
    });
    KxPosture {
        first_group,
        offers_hybrid,
    }
}

fn refusal(label: &str, first_group: &str) -> Error {
    Error::PqcRequired(format!(
        "{label}: {PQC_REQUIRED_ENV}=1 but no ML-KEM hybrid group is offered (X25519MLKEM768 or SecP384r1MLKEM1024) \
         (first group: {first_group}); a ring or classical-only CryptoProvider is installed \
         (Cargo feature unification, #146); see helion_pqcrypto::ca::hybrid_provider"
    ))
}

/// Compute the posture of `p`; when `required` and the hybrid group is
/// missing, return `Error::PqcRequired`. `required == false` never errors.
pub fn enforce_provider(label: &str, required: bool, p: &CryptoProvider) -> Result<KxPosture> {
    let posture = provider_posture(p);
    if required && !posture.offers_hybrid {
        return Err(refusal(label, &posture.first_group));
    }
    Ok(posture)
}

/// [`enforce_provider`] on the provider a `ServerConfig` carries.
pub fn enforce_server_config(
    label: &str,
    required: bool,
    cfg: &rustls::ServerConfig,
) -> Result<KxPosture> {
    enforce_provider(label, required, cfg.crypto_provider())
}

/// [`enforce_provider`] on the provider a `ClientConfig` carries.
pub fn enforce_client_config(
    label: &str,
    required: bool,
    cfg: &rustls::ClientConfig,
) -> Result<KxPosture> {
    enforce_provider(label, required, cfg.crypto_provider())
}

/// Check the process-default provider (what tonic's internally built rustls
/// configs read), installing the hybrid one first when none is set.
pub fn enforce_process_default(label: &str, required: bool) -> Result<KxPosture> {
    crate::ca::ensure_crypto_provider();
    match CryptoProvider::get_default() {
        Some(p) => enforce_provider(label, required, p),
        None if required => Err(refusal(label, "none")),
        None => Ok(KxPosture {
            first_group: "none".to_string(),
            offers_hybrid: false,
        }),
    }
}
