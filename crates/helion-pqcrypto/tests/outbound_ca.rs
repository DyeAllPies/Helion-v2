//! A client config over one given CA: it trusts that CA only and keeps the
//! ML-DSA co-signature rule under the CA's own key.

use helion_pqcrypto::ca::CA;
use helion_pqcrypto::cosign_tls::CosignPolicy;
use helion_pqcrypto::mldsa::MlDsaKeyPair;
use helion_pqcrypto::outbound::{canonical_ca_pem, client_config_for_ca};
use helion_pqcrypto::paramset::PqcDsa;
use helion_pqcrypto::Error;
use rustls::pki_types::ServerName;
use rustls::{
    CertificateError, ClientConfig, ClientConnection, Connection, ServerConfig, ServerConnection,
};
use std::sync::Arc;

const PEER: &str = "peer.test";

/// Moves bytes both ways in memory until neither side is handshaking.
fn handshake(client: ClientConfig, server: ServerConfig) -> Result<(), rustls::Error> {
    let name = ServerName::try_from(PEER).unwrap();
    let mut client: Connection = ClientConnection::new(Arc::new(client), name)
        .unwrap()
        .into();
    let mut server: Connection = ServerConnection::new(Arc::new(server)).unwrap().into();
    for _ in 0..16 {
        if !client.is_handshaking() && !server.is_handshaking() {
            return Ok(());
        }
        pump(&mut client, &mut server)?;
        pump(&mut server, &mut client)?;
    }
    panic!("handshake did not complete in 16 rounds");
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

fn server(ca: &CA) -> ServerConfig {
    let leaf = ca.issue_node_cert(PEER, &[]).unwrap();
    ca.server_tls_config_with_client_auth(&leaf.cert_pem, &leaf.key_pem, false)
        .unwrap()
}

fn client(ca: &CA) -> ClientConfig {
    client_config_for_ca(false, ca.cert_pem(), &CosignPolicy::new(false, |_| {})).unwrap()
}

#[test]
fn the_given_ca_completes_a_handshake() {
    let ca = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
    assert_eq!(handshake(client(&ca), server(&ca)), Ok(()));
}

#[test]
fn another_ca_is_refused() {
    let ca = CA::new(None).unwrap();
    let other = CA::new(None).unwrap();
    let err = handshake(client(&other), server(&ca)).unwrap_err();
    assert!(
        matches!(err, rustls::Error::InvalidCertificate(_)),
        "{err:?}"
    );
}

/// Two CAs with one ECDSA key and subject and different ML-DSA keys: the leaf
/// of one passes ECDSA under the other's root and fails ML-DSA.
#[test]
fn a_stale_mldsa_key_in_the_ca_refuses_the_peer() {
    let base = CA::new(None).unwrap();
    let reissue = || {
        let pair = Arc::new(MlDsaKeyPair::generate_for(PqcDsa::MlDsa65).unwrap());
        CA::reissue_with_mldsa(base.cert_pem(), &base.key_pem().unwrap(), pair).unwrap()
    };
    let (current, stale) = (reissue(), reissue());
    assert_eq!(
        handshake(client(&stale), server(&current)),
        Err(rustls::Error::InvalidCertificate(
            CertificateError::ApplicationVerificationFailure
        ))
    );
}

#[test]
fn required_policy_refuses_a_ca_without_an_mldsa_key() {
    let ca = CA::new(None).unwrap();
    let built = client_config_for_ca(true, ca.cert_pem(), &CosignPolicy::new(true, |_| {}));
    assert!(matches!(built, Err(Error::PqcRequired(_))), "{built:?}");
}

#[test]
fn canonical_ca_pem_takes_one_certificate_only() {
    let ca = CA::new(None).unwrap();
    let cert = ca.cert_pem();
    let key = ca.key_pem().unwrap();
    let der = pem::parse(cert).unwrap().into_contents();
    let canonical = canonical_ca_pem(cert).unwrap();
    assert_eq!(pem::parse(&canonical).unwrap().contents(), der.as_slice());

    let surrounded = format!("note-before\n{cert}note-after\n");
    assert_eq!(canonical_ca_pem(&surrounded).unwrap(), canonical);

    let relabelled = pem::encode(&pem::Pem::new("PRIVATE KEY", der));
    let two = format!("{cert}{cert}");
    let oversized = format!("{}{cert}", "x".repeat(16384));
    for refused in [&key, &two, "junk-input", "", &relabelled, &oversized] {
        let err = match canonical_ca_pem(refused) {
            Ok(out) => panic!("accepted {refused:?} as {out:?}"),
            Err(e) => e,
        };
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        assert_eq!(
            err.to_string(),
            canonical_ca_pem("other").unwrap_err().to_string()
        );
    }
}

#[test]
fn canonical_output_is_accepted_again() {
    let ca = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
    let canonical = canonical_ca_pem(ca.cert_pem()).unwrap();
    assert_eq!(canonical_ca_pem(&canonical).unwrap(), canonical);
}

/// A certificate whose PEM with bare newlines fits the limit while its
/// re-encoding does not: taking it would store a CA that every later read
/// refuses.
#[test]
fn a_certificate_too_long_once_re_encoded_is_refused() {
    let key = rcgen::KeyPair::generate().unwrap();
    let lf_pem = |padding: usize| {
        let name = format!("{}.test", "a".repeat(padding));
        let params = rcgen::CertificateParams::new(vec![name]).unwrap();
        params
            .self_signed(&key)
            .unwrap()
            .pem()
            .replace("\r\n", "\n")
    };
    let near = (10_000..13_000)
        .rev()
        .map(lf_pem)
        .find(|p| p.len() <= 16384)
        .unwrap();
    assert!(near.len() > 16300, "{}", near.len());
    assert!(matches!(
        canonical_ca_pem(&near),
        Err(Error::InvalidInput(_))
    ));
}
