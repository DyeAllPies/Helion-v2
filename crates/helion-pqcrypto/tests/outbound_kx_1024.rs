//! Key exchange of the outbound client config when the process default names
//! the 1024 level.
//!
//! Its own test binary: the default provider is process-global.

use helion_pqcrypto::ca::CA;
use helion_pqcrypto::outbound::client_config_with_roots;
use helion_pqcrypto::tls_kx;
use rustls::crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{
    ClientConnection, Connection, NamedGroup, PeerIncompatible, RootCertStore, ServerConfig,
    ServerConnection,
};
use std::sync::Arc;

fn hybrid_only() -> Vec<&'static dyn SupportedKxGroup> {
    vec![aws_lc_rs::kx_group::X25519MLKEM768]
}

fn classical_only() -> Vec<&'static dyn SupportedKxGroup> {
    use aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519};
    vec![X25519, SECP256R1, SECP384R1]
}

fn server_config(ca: &CA, kx_groups: Vec<&'static dyn SupportedKxGroup>) -> ServerConfig {
    let cert = ca.issue_node_cert("localhost-server", &[]).unwrap();
    ServerConfig::builder_with_provider(Arc::new(CryptoProvider {
        kx_groups,
        ..aws_lc_rs::default_provider()
    }))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from_pem_slice(cert.cert_pem.as_bytes()).unwrap()],
        PrivateKeyDer::from_pem_slice(cert.key_pem.as_bytes()).unwrap(),
    )
    .unwrap()
}

/// Delivers everything `from` has queued to `to`.
fn pump(from: &mut Connection, to: &mut Connection) -> Result<(), rustls::Error> {
    let mut buf = Vec::new();
    while from.wants_write() {
        from.write_tls(&mut buf).unwrap();
    }
    let mut rd = &buf[..];
    while !rd.is_empty() {
        to.read_tls(&mut rd).unwrap();
        to.process_new_packets()?;
    }
    Ok(())
}

/// Handshakes the outbound client with a server limited to `kx_groups`. `Ok`
/// is the group both sides hold; `Err` is the first error either side raised.
fn handshake(
    strict: bool,
    kx_groups: Vec<&'static dyn SupportedKxGroup>,
) -> Result<NamedGroup, rustls::Error> {
    let ca = CA::new(None).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(ca.cert_der().clone()).unwrap();
    let client_cfg = client_config_with_roots(strict, roots).unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let mut client: Connection = ClientConnection::new(Arc::new(client_cfg), name)
        .unwrap()
        .into();
    let mut server: Connection = ServerConnection::new(Arc::new(server_config(&ca, kx_groups)))
        .unwrap()
        .into();
    for _ in 0..16 {
        if !client.is_handshaking() && !server.is_handshaking() {
            let group = client.negotiated_key_exchange_group().unwrap().name();
            assert_eq!(
                server.negotiated_key_exchange_group().unwrap().name(),
                group
            );
            return Ok(group);
        }
        pump(&mut client, &mut server)?;
        pump(&mut server, &mut client)?;
    }
    panic!("handshake did not complete in 16 rounds");
}

#[test]
fn level_1024_client_config_negotiates_per_server() {
    tls_kx::hybrid_provider_1024().install_default().unwrap();
    for strict in [false, true] {
        assert_eq!(
            handshake(strict, vec![tls_kx::SECP384R1MLKEM1024]),
            Ok(tls_kx::named_group()),
            "1024-only server, strict={strict}"
        );
        assert_eq!(
            handshake(strict, hybrid_only()),
            Ok(NamedGroup::X25519MLKEM768),
            "hybrid-only 768 server, strict={strict}"
        );
    }
    assert_eq!(
        handshake(false, classical_only()),
        Ok(NamedGroup::X25519),
        "classical-only server, non-strict"
    );
    assert_eq!(
        handshake(true, classical_only()),
        Err(rustls::Error::PeerIncompatible(
            PeerIncompatible::NoKxGroupsInCommon
        )),
        "classical-only server, strict"
    );
}
