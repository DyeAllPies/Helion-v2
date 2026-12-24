//! Who may call a node, and which node the coordinator accepts, under real TLS
//! 1.3 handshakes (#213). Each refusal case first completes an accepted
//! handshake against the same listener or dialler, and names the side that
//! refused.

use helion_pqcrypto::ca::{ensure_crypto_provider, tls13_client_config, IssuedCert, CA};
use helion_pqcrypto::node_tls::{coordinator_dial_config, node_listener_config};
use helion_pqcrypto::paramset::PqcDsa;
use rustls::pki_types::ServerName;
use rustls::{
    CertificateError, ClientConfig, ClientConnection, Connection, ServerConfig, ServerConnection,
};
use std::sync::Arc;

const COORDINATOR: &str = "helion-coordinator";
const NODE: &str = "node-1";

/// The side whose `process_new_packets` failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Client,
    Server,
}

type Outcome = Result<(), (Side, rustls::Error)>;

/// Moves bytes both ways in memory until neither side is handshaking, then
/// delivers what is still queued, the server's session tickets included.
fn handshake(client: ClientConfig, server: ServerConfig, name: &str) -> Outcome {
    let name = ServerName::try_from(name.to_string()).unwrap();
    let mut client: Connection = ClientConnection::new(Arc::new(client), name)
        .unwrap()
        .into();
    let mut server: Connection = ServerConnection::new(Arc::new(server)).unwrap().into();
    for _ in 0..16 {
        if !client.is_handshaking() && !server.is_handshaking() {
            pump(&mut client, &mut server, Side::Server)?;
            return pump(&mut server, &mut client, Side::Client);
        }
        pump(&mut client, &mut server, Side::Server)?;
        pump(&mut server, &mut client, Side::Client)?;
    }
    panic!("handshake did not complete in 16 rounds");
}

/// Delivers everything `from` has queued to `to`, which is the `to_side` peer.
fn pump(from: &mut Connection, to: &mut Connection, to_side: Side) -> Outcome {
    let mut buf = Vec::new();
    while from.wants_write() {
        from.write_tls(&mut buf).unwrap();
    }
    let mut rd = &buf[..];
    while !rd.is_empty() {
        to.read_tls(&mut rd).unwrap();
        to.process_new_packets().map_err(|e| (to_side, e))?;
    }
    Ok(())
}

/// What the name checks answer when they refuse.
fn refused_by(side: Side) -> Outcome {
    Err((
        side,
        rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure),
    ))
}

fn new_ca() -> CA {
    ensure_crypto_provider();
    CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap()
}

fn issue(ca: &CA, id: &str) -> IssuedCert {
    ca.issue_node_cert(id, &[]).unwrap()
}

fn listener_as(ca: &CA, node: &IssuedCert, identity: &str) -> ServerConfig {
    node_listener_config(
        ca.cert_pem(),
        &node.cert_pem,
        &node.key_pem,
        identity,
        &ca.cosign_policy(),
    )
    .unwrap()
}

fn listener(ca: &CA, node: &IssuedCert) -> ServerConfig {
    listener_as(ca, node, COORDINATOR)
}

/// A dial config trusting `ca` and presenting `client` as its own certificate.
fn dialler(ca: &CA, client: &IssuedCert) -> ClientConfig {
    coordinator_dial_config(
        ca.cert_pem(),
        &client.cert_pem,
        &client.key_pem,
        &ca.cosign_policy(),
    )
    .unwrap()
}

/// Asserts that `node`'s listener accepts the coordinator, then returns what it
/// answers to a caller presenting `caller`.
fn call_after_the_coordinator(ca: &CA, caller: &IssuedCert) -> Outcome {
    let node = listener(ca, &issue(ca, NODE));
    let coordinator = issue(ca, COORDINATOR);
    assert_eq!(
        handshake(dialler(ca, &coordinator), node.clone(), NODE),
        Ok(())
    );
    handshake(dialler(ca, caller), node, NODE)
}

#[test]
fn coordinator_certificate_is_accepted() {
    let ca = new_ca();
    let coordinator = issue(&ca, COORDINATOR);
    let node = listener(&ca, &issue(&ca, NODE));

    assert_eq!(handshake(dialler(&ca, &coordinator), node, NODE), Ok(()));
}

#[test]
fn no_client_certificate_is_refused() {
    let ca = new_ca();
    let coordinator = issue(&ca, COORDINATOR);
    let node = listener(&ca, &issue(&ca, NODE));
    let anonymous = tls13_client_config(ca.cert_pem(), None, &ca.cosign_policy()).unwrap();

    assert_eq!(
        handshake(dialler(&ca, &coordinator), node.clone(), NODE),
        Ok(())
    );
    assert_eq!(
        handshake(anonymous, node, NODE),
        Err((Side::Server, rustls::Error::NoCertificatesPresented))
    );
}

#[test]
fn another_nodes_certificate_is_refused() {
    let ca = new_ca();

    assert_eq!(
        call_after_the_coordinator(&ca, &issue(&ca, "node-2")),
        refused_by(Side::Server)
    );
}

#[test]
fn operator_certificate_is_refused() {
    let ca = new_ca();

    for cn in ["alice", COORDINATOR] {
        let operator = ca.issue_operator_cert(cn, None).unwrap();
        assert_eq!(
            call_after_the_coordinator(&ca, &operator),
            refused_by(Side::Server),
            "operator CN {cn}"
        );
    }
}

#[test]
fn another_cas_coordinator_certificate_is_refused() {
    let ca_a = new_ca();
    let ca_b = new_ca();

    let outcome = call_after_the_coordinator(&ca_a, &issue(&ca_b, COORDINATOR));
    assert!(
        matches!(
            outcome,
            Err((Side::Server, rustls::Error::InvalidCertificate(_)))
        ),
        "{outcome:?}"
    );
}

#[test]
fn node_certificate_with_coordinator_san_is_refused() {
    let ca = new_ca();
    let node = ca
        .issue_node_cert("node-2", &[COORDINATOR.to_string()])
        .unwrap();

    assert_eq!(
        call_after_the_coordinator(&ca, &node),
        refused_by(Side::Server)
    );
}

#[test]
fn coordinator_identity_compare_ignores_case() {
    let ca = new_ca();
    let coordinator = issue(&ca, COORDINATOR);
    let node = listener_as(&ca, &issue(&ca, NODE), "HELION-Coordinator");

    assert_eq!(handshake(dialler(&ca, &coordinator), node, NODE), Ok(()));
}

#[test]
fn dial_to_the_wrong_node_is_refused() {
    let ca = new_ca();
    let dial = dialler(&ca, &issue(&ca, COORDINATOR));
    let other = listener(&ca, &issue(&ca, "node-2"));

    assert_eq!(handshake(dial.clone(), other.clone(), "node-2"), Ok(()));
    let outcome = handshake(dial, other, NODE);
    assert!(
        matches!(
            outcome,
            Err((Side::Client, rustls::Error::InvalidCertificate(_)))
        ),
        "{outcome:?}"
    );
}

#[test]
fn dial_refuses_another_cn_under_the_right_san() {
    let ca = new_ca();
    let dial = dialler(&ca, &issue(&ca, COORDINATOR));
    let cert = ca.issue_node_cert("node-2", &[NODE.to_string()]).unwrap();
    let other = listener(&ca, &cert);

    assert_eq!(handshake(dial.clone(), other.clone(), "node-2"), Ok(()));
    assert_eq!(handshake(dial, other, NODE), refused_by(Side::Client));
}

#[test]
fn dial_refuses_a_case_variant_node_id() {
    let ca = new_ca();
    let coordinator = issue(&ca, COORDINATOR);
    let variant = listener(&ca, &issue(&ca, "NODE-1"));

    assert_eq!(
        handshake(dialler(&ca, &coordinator), variant.clone(), "NODE-1"),
        Ok(())
    );
    // A fresh dial config keeps this case independent of the resumption setting.
    assert_eq!(
        handshake(dialler(&ca, &coordinator), variant, NODE),
        refused_by(Side::Client)
    );
}

#[test]
fn a_reused_dial_config_checks_every_node() {
    let ca = new_ca();
    let dial = dialler(&ca, &issue(&ca, COORDINATOR));
    let variant = listener(&ca, &issue(&ca, "NODE-1"));

    assert_eq!(handshake(dial.clone(), variant.clone(), "NODE-1"), Ok(()));
    assert_eq!(handshake(dial, variant, NODE), refused_by(Side::Client));
}
