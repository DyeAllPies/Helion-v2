//! Explicit TLS client configuration for outbound reqwest clients.
//!
//! reqwest picks its rustls provider from the process default at build time
//! (else ring, which has no ML-KEM), so clients built before
//! [`crate::ca::ensure_crypto_provider`] runs would lose the hybrid group.
//! These helpers build a `ClientConfig` from an explicit provider instead.

use std::sync::Arc;

use rustls::pki_types::CertificateDer;

use crate::cosign_tls::{self, CosignPolicy};
use crate::error::{Error, Result};
use crate::paramset::PqcKem;

/// Longest PEM accepted as a given CA certificate, in bytes. Room for a CA
/// carrying an ML-DSA-87 key, while a stored record stays small.
const MAX_CA_PEM_BYTES: usize = 16384;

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

/// A client config builder over `provider` that offers TLS 1.3 only. Unlike
/// the rest of this file, it is for Helion's own links, not third parties. The
/// caller adds the server verification, client auth and ALPN.
pub fn own_link_client_builder(
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>> {
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(crate::ca::TLS13_ONLY)?)
}

/// The one CA certificate in `raw`, re-encoded from its DER alone, so text
/// around or inside the block (a pasted key among it) is never stored. `raw`
/// must hold exactly one `CERTIFICATE` block, within [`MAX_CA_PEM_BYTES`],
/// that rustls accepts as a trust anchor. The re-encoded form must fit the
/// same limit, so what is returned is always accepted again. The errors are
/// fixed text: the input may be a secret pasted by mistake.
pub fn canonical_ca_pem(raw: &str) -> Result<String> {
    let refused = || Error::InvalidInput("not one PEM CA certificate".into());
    if raw.len() > MAX_CA_PEM_BYTES {
        return Err(refused());
    }
    let mut blocks = pem::parse_many(raw).map_err(|_| refused())?;
    let block = match (blocks.pop(), blocks.is_empty()) {
        (Some(block), true) if block.tag() == "CERTIFICATE" => block,
        _ => return Err(refused()),
    };
    let der = block.into_contents();
    rustls::RootCertStore::empty()
        .add(CertificateDer::from(der.as_slice()))
        .map_err(|_| refused())?;
    let canonical = pem::encode(&pem::Pem::new("CERTIFICATE", der));
    if canonical.len() > MAX_CA_PEM_BYTES {
        return Err(refused());
    }
    Ok(canonical)
}

/// A client config that trusts `ca_pem` ONLY (no webpki roots), for a peer
/// whose certificate chains to a private CA. Groups, strictness and ALPN are
/// [`client_config_with_roots`]'s. The server certificate must also satisfy
/// the ML-DSA co-signature rule under the CA's own key (see
/// [`cosign_tls::judge`]): a `required` policy refuses a CA with no ML-DSA
/// key here, as on every other Rust TLS path.
pub fn client_config_for_ca(
    pqc_required: bool,
    ca_pem: &str,
    policy: &CosignPolicy,
) -> Result<rustls::ClientConfig> {
    let ca_pem = canonical_ca_pem(ca_pem)?;
    let block = pem::parse(&ca_pem).map_err(|e| Error::Pem(e.to_string()))?;
    // A caller rebuilds this config per connection; the CA names itself so
    // its missing ML-DSA key is not logged each time.
    let policy = policy.for_anchor(ca_pem.as_bytes());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(block.into_contents()))?;
    let mut config = client_config_with_roots(pqc_required, roots.clone())?;
    let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::new(outbound_provider(pqc_required)),
    )
    .build()?;
    config
        .dangerous()
        .set_certificate_verifier(cosign_tls::wrap_server_verifier(
            inner,
            cosign_tls::anchor_from_ca_pem(&ca_pem)?,
            policy.clone(),
        )?);
    Ok(config)
}
