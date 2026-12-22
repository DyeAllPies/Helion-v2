//! Explicit TLS client configuration for outbound reqwest clients.
//!
//! reqwest picks its rustls provider from the process default at build time
//! (else ring, which has no ML-KEM), so clients built before
//! [`crate::ca::ensure_crypto_provider`] runs would lose the hybrid group.
//! These helpers build a `ClientConfig` from an explicit provider instead.

use std::sync::Arc;

use crate::error::Result;

/// The provider for outbound clients. It never reads or installs the
/// process default.
///
/// Non-strict (`false`) is [`crate::ca::hybrid_provider`]: `X25519MLKEM768`
/// first, then X25519, P-256, P-384, so a classical-only server still
/// completes the handshake. Strict (`true`) offers only `X25519MLKEM768`, so
/// a server without it fails the handshake (fail closed).
pub fn outbound_provider(pqc_required: bool) -> rustls::crypto::CryptoProvider {
    if pqc_required {
        rustls::crypto::CryptoProvider {
            kx_groups: vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768],
            ..rustls::crypto::aws_lc_rs::default_provider()
        }
    } else {
        crate::ca::hybrid_provider()
    }
}

/// A client config over [`outbound_provider`] trusting `roots`, with ALPN
/// `http/1.1`. TLS 1.2 and 1.3 stay enabled for third-party servers.
pub fn client_config_with_roots(pqc_required: bool, roots: rustls::RootCertStore) -> Result<rustls::ClientConfig> {
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(outbound_provider(pqc_required)))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// [`client_config_with_roots`] with the webpki root set reqwest uses by
/// default. Non-strict offers the hybrid group first with classical
/// fallback; strict offers only `X25519MLKEM768`.
pub fn client_config(pqc_required: bool) -> Result<rustls::ClientConfig> {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    client_config_with_roots(pqc_required, roots)
}
