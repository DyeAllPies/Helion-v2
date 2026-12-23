//! Explicit TLS client configuration for outbound reqwest clients.
//!
//! reqwest picks its rustls provider from the process default at build time
//! (else ring, which has no ML-KEM), so clients built before
//! [`crate::ca::ensure_crypto_provider`] runs would lose the hybrid group.
//! These helpers build a `ClientConfig` from an explicit provider instead.

use std::sync::Arc;

use crate::error::Result;
use crate::paramset::PqcKem;

/// The provider for outbound clients at the given ML-KEM level. It reads and
/// installs no process default.
///
/// At 768, non-strict (`false`) is [`crate::ca::hybrid_provider`]:
/// `X25519MLKEM768` first, then X25519, P-256, P-384, so a classical-only
/// server still completes the handshake. Strict (`true`) offers only
/// `X25519MLKEM768`, so a server without it fails the handshake.
///
/// At 1024, non-strict offers `SecP384r1MLKEM1024`, `X25519MLKEM768`, then
/// X25519, P-256, P-384. Strict offers only the two hybrid groups. A peer that
/// has only `X25519MLKEM768` still connects (rustls sends a 1024 key share,
/// the peer answers HelloRetryRequest and the client retries with 768) and a
/// classical-only peer fails under strict. This differs on purpose from the
/// listeners, where `hybrid_provider_1024` omits 768: outbound peers are third
/// parties that mostly lack the 1024 group.
pub fn outbound_provider_for(kem: PqcKem, pqc_required: bool) -> rustls::crypto::CryptoProvider {
    use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
    match (kem, pqc_required) {
        (PqcKem::MlKem768, false) => crate::ca::hybrid_provider(),
        (PqcKem::MlKem768, true) => rustls::crypto::CryptoProvider {
            kx_groups: vec![kx_group::X25519MLKEM768],
            ..default_provider()
        },
        (PqcKem::MlKem1024, false) => {
            let mut provider = crate::tls_kx::hybrid_provider_1024();
            provider.kx_groups.insert(1, kx_group::X25519MLKEM768);
            provider
        }
        (PqcKem::MlKem1024, true) => rustls::crypto::CryptoProvider {
            kx_groups: vec![crate::tls_kx::SECP384R1MLKEM1024, kx_group::X25519MLKEM768],
            ..default_provider()
        },
    }
}

/// The ML-KEM level named by the process default's first group:
/// `MlKem1024` when it is `SecP384r1MLKEM1024`, else `MlKem768` (also when no
/// default is installed).
fn kem_from_process_default() -> PqcKem {
    let is_1024 = rustls::crypto::CryptoProvider::get_default()
        .and_then(|p| p.kx_groups.first().map(|g| g.name()))
        .is_some_and(|name| name == crate::tls_kx::named_group());
    if is_1024 {
        PqcKem::MlKem1024
    } else {
        PqcKem::MlKem768
    }
}

/// The provider for outbound clients, at the level the process default names
/// (`PqcParams::install_default` sets it at startup), 768 when none is
/// installed. See [`outbound_provider_for`] for the group lists.
pub fn outbound_provider(pqc_required: bool) -> rustls::crypto::CryptoProvider {
    outbound_provider_for(kem_from_process_default(), pqc_required)
}

/// A client config over [`outbound_provider`] trusting `roots`, with ALPN
/// `http/1.1`. TLS 1.2 and 1.3 stay enabled for third-party servers.
pub fn client_config_with_roots(
    pqc_required: bool,
    roots: rustls::RootCertStore,
) -> Result<rustls::ClientConfig> {
    let mut config =
        rustls::ClientConfig::builder_with_provider(Arc::new(outbound_provider(pqc_required)))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// [`client_config_with_roots`] with the webpki root set reqwest uses by
/// default. Non-strict offers the hybrid groups first with classical
/// fallback; strict offers only the hybrid groups of the level (see
/// [`outbound_provider_for`]).
pub fn client_config(pqc_required: bool) -> Result<rustls::ClientConfig> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    client_config_with_roots(pqc_required, roots)
}
