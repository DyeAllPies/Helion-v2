//! Regression guard: the TLS key exchange the product negotiates is the
//! `X25519MLKEM768` hybrid. Covers the coordinator/node mTLS shape, the REST
//! listener shape, and the process-default provider that tonic's builders read.
//!
//! Its own test binary, so no other test installs a default provider first.

use helion_pqcrypto::ca::{ensure_crypto_provider, CA};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, Connection, NamedGroup, ServerConnection};
use std::sync::Arc;

/// Moves bytes both ways in memory until neither side is handshaking.
fn handshake(mut client: Connection, mut server: Connection) -> (Connection, Connection) {
    for _ in 0..16 {
        if !client.is_handshaking() && !server.is_handshaking() {
            return (client, server);
        }
        pump(&mut client, &mut server);
        pump(&mut server, &mut client);
    }
    panic!("handshake did not complete in 16 rounds");
}

/// Delivers everything `from` has queued to `to`.
fn pump(from: &mut Connection, to: &mut Connection) {
    let mut buf = Vec::new();
    while from.wants_write() {
        from.write_tls(&mut buf).unwrap();
    }
    let mut rd = &buf[..];
    while !rd.is_empty() {
        to.read_tls(&mut rd).unwrap();
        to.process_new_packets().unwrap();
    }
}

fn assert_hybrid(client: &Connection, server: &Connection) {
    for conn in [client, server] {
        assert_eq!(
            conn.negotiated_key_exchange_group().unwrap().name(),
            NamedGroup::X25519MLKEM768
        );
    }
}

#[test]
fn coordinator_node_handshake_negotiates_x25519mlkem768() {
    ensure_crypto_provider();
    let ca = CA::new(None).unwrap();
    let s = ca.issue_node_cert("coordinator-test", &[]).unwrap();
    let c = ca.issue_node_cert("node-test", &[]).unwrap();
    let server_cfg = ca.server_tls_config(&s.cert_pem, &s.key_pem).unwrap();
    let client_cfg = ca.node_tls_config(&c.cert_pem, &c.key_pem).unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let client = ClientConnection::new(Arc::new(client_cfg), name).unwrap();
    let server = ServerConnection::new(Arc::new(server_cfg)).unwrap();
    let (c, s) = handshake(client.into(), server.into());
    assert_hybrid(&c, &s);
}

#[test]
fn rest_client_handshake_negotiates_x25519mlkem768() {
    ensure_crypto_provider();
    let ca = CA::new(None).unwrap();
    let s = ca.issue_node_cert("coordinator-test", &[]).unwrap();
    let server_cfg = ca
        .server_tls_config_with_client_auth(&s.cert_pem, &s.key_pem, false)
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.cert_der().clone()).unwrap();
    let client_cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from("localhost").unwrap();
    let client = ClientConnection::new(Arc::new(client_cfg), name).unwrap();
    let server = ServerConnection::new(Arc::new(server_cfg)).unwrap();
    let (c, s) = handshake(client.into(), server.into());
    assert_hybrid(&c, &s);
}

#[test]
fn process_default_provider_prefers_x25519mlkem768() {
    ensure_crypto_provider();
    let provider = rustls::crypto::CryptoProvider::get_default().unwrap();
    assert_eq!(provider.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
}
