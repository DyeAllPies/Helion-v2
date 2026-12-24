//! The ML-DSA co-signature under real TLS handshakes (#221): every peer here
//! presents an ECDSA chain that verifies, so a refusal is the co-signature's.

use helion_pqcrypto::ca::{ensure_crypto_provider, tls13_client_config, IssuedCert, CA};
use helion_pqcrypto::cosign::{self, LeafCosign};
use helion_pqcrypto::cosign_tls::{
    anchor_from_ca_pem, judge_pem, wrap_client_verifier, wrap_server_verifier, ClassicalReason,
    CosignEvent, CosignPolicy,
};
use helion_pqcrypto::mldsa::MlDsaKeyPair;
use helion_pqcrypto::node_tls::{coordinator_dial_config, node_listener_config};
use helion_pqcrypto::outbound::client_config_for_ca;
use helion_pqcrypto::paramset::PqcDsa;
use helion_pqcrypto::Error;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::ServerName;
use rustls::server::danger::ClientCertVerifier;
use rustls::{
    CertificateError, ClientConfig, ClientConnection, Connection, ServerConfig, ServerConnection,
};
use std::sync::{Arc, Mutex};
use time::{Duration, OffsetDateTime};
use x509_parser::prelude::FromDer;

const COORDINATOR: &str = "helion-coordinator";
const NODE: &str = "node-1";

/// The side whose `process_new_packets` failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Client,
    Server,
}

type Outcome = Result<(), (Side, rustls::Error)>;

/// Moves bytes both ways in memory until neither side is handshaking.
fn handshake(client: ClientConfig, server: ServerConfig, name: &str) -> Outcome {
    let name = ServerName::try_from(name.to_string()).unwrap();
    let mut client: Connection = ClientConnection::new(Arc::new(client), name)
        .unwrap()
        .into();
    let mut server: Connection = ServerConnection::new(Arc::new(server)).unwrap().into();
    for _ in 0..16 {
        if !client.is_handshaking() && !server.is_handshaking() {
            return Ok(());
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

/// What the co-signature wrappers answer when [`judge`] refuses.
fn refused_by(side: Side) -> Outcome {
    Err((
        side,
        rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure),
    ))
}

type Events = Arc<Mutex<Vec<CosignEvent>>>;

fn recording(required: bool) -> (CosignPolicy, Events) {
    let events: Events = Arc::default();
    let sink = Arc::clone(&events);
    let policy = CosignPolicy::deduplicating(required, move |e: &CosignEvent| {
        sink.lock().unwrap().push(e.clone())
    });
    (policy, events)
}

fn required() -> CosignPolicy {
    CosignPolicy::new(true, |_| {})
}

fn issue(ca: &CA, id: &str) -> IssuedCert {
    ca.issue_node_cert(id, &[]).unwrap()
}

fn der_of(cert_pem: &str) -> Vec<u8> {
    pem::parse(cert_pem).unwrap().contents().to_vec()
}

/// Two CAs with one ECDSA key and subject and different ML-DSA keys: a cert the
/// second issues passes ECDSA under the first's root and fails ML-DSA.
fn twin_cas() -> (CA, CA) {
    let base = CA::new(None).unwrap();
    let reissue = || {
        let pair = Arc::new(MlDsaKeyPair::generate_for(PqcDsa::MlDsa65).unwrap());
        CA::reissue_with_mldsa(base.cert_pem(), &base.key_pem().unwrap(), pair).unwrap()
    };
    (reissue(), reissue())
}

/// A CA with `ca`'s ECDSA key and no ML-DSA pair: its leaves are classical.
fn classical_issuer(ca: &CA) -> CA {
    CA::from_pem(ca.cert_pem(), &ca.key_pem().unwrap()).unwrap()
}

fn listener(ca: &CA, node: &IssuedCert) -> ServerConfig {
    node_listener_config(
        ca.cert_pem(),
        &node.cert_pem,
        &node.key_pem,
        COORDINATOR,
        &ca.cosign_policy(),
    )
    .unwrap()
}

fn dialler(ca: &CA, coordinator: &IssuedCert) -> ClientConfig {
    coordinator_dial_config(
        ca.cert_pem(),
        &coordinator.cert_pem,
        &coordinator.key_pem,
        &ca.cosign_policy(),
    )
    .unwrap()
}

fn server(ca: &CA, cert: &IssuedCert) -> ServerConfig {
    ca.server_tls_config(&cert.cert_pem, &cert.key_pem).unwrap()
}

fn node_client(ca: &CA, cert: &IssuedCert) -> ClientConfig {
    ca.node_tls_config(&cert.cert_pem, &cert.key_pem).unwrap()
}

fn channel_client(ca: &CA, cert: &IssuedCert) -> ClientConfig {
    tls13_client_config(
        ca.cert_pem(),
        Some((&cert.cert_pem, &cert.key_pem)),
        &ca.cosign_policy(),
    )
    .unwrap()
}

#[test]
fn valid_cosigned_peers_handshake_both_directions() {
    ensure_crypto_provider();
    let ca = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
    ca.set_cosign_policy(required());
    let coordinator = issue(&ca, COORDINATOR);
    let node = issue(&ca, NODE);

    assert_eq!(
        handshake(
            node_client(&ca, &node),
            server(&ca, &coordinator),
            "localhost"
        ),
        Ok(())
    );
    assert_eq!(
        handshake(dialler(&ca, &coordinator), listener(&ca, &node), NODE),
        Ok(())
    );
}

#[test]
fn ecdsa_valid_mldsa_tampered_client_cert_fails() {
    ensure_crypto_provider();
    let (a1, a2) = twin_cas();
    let coordinator = issue(&a1, COORDINATOR);

    assert_eq!(
        handshake(
            node_client(&a1, &issue(&a1, NODE)),
            server(&a1, &coordinator),
            "localhost"
        ),
        Ok(())
    );
    assert_eq!(
        handshake(
            node_client(&a1, &issue(&a2, NODE)),
            server(&a1, &coordinator),
            "localhost"
        ),
        refused_by(Side::Server)
    );
}

#[test]
fn ecdsa_valid_mldsa_tampered_server_cert_fails() {
    ensure_crypto_provider();
    let (a1, a2) = twin_cas();
    let node = issue(&a1, NODE);

    assert_eq!(
        handshake(
            channel_client(&a1, &node),
            server(&a1, &issue(&a1, COORDINATOR)),
            "localhost"
        ),
        Ok(())
    );
    assert_eq!(
        handshake(
            channel_client(&a1, &node),
            server(&a1, &issue(&a2, COORDINATOR)),
            "localhost"
        ),
        refused_by(Side::Client)
    );
}

#[test]
fn classical_leaf_rejected_when_required_accepted_when_off() {
    ensure_crypto_provider();
    let a = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
    let classical = classical_issuer(&a);
    let coordinator = issue(&a, COORDINATOR);
    let cosigned_node = issue(&a, NODE);
    let classical_node = issue(&classical, NODE);

    a.set_cosign_policy(required());
    assert_eq!(
        handshake(
            node_client(&a, &cosigned_node),
            server(&a, &coordinator),
            "localhost"
        ),
        Ok(())
    );
    assert_eq!(
        handshake(
            node_client(&a, &classical_node),
            server(&a, &coordinator),
            "localhost"
        ),
        refused_by(Side::Server)
    );

    let (optional, events) = recording(false);
    a.set_cosign_policy(optional);
    // A fresh client config each time, so no session is resumed and the server
    // judges the certificate again.
    for _ in 0..2 {
        assert_eq!(
            handshake(
                node_client(&a, &classical_node),
                server(&a, &coordinator),
                "localhost"
            ),
            Ok(())
        );
        let seen = events.lock().unwrap();
        assert!(
            matches!(
                seen.as_slice(),
                [CosignEvent::ClassicalAccepted {
                    at: "tls client cert",
                    reason: ClassicalReason::NoCoSignature,
                    ..
                }]
            ),
            "{seen:?}"
        );
    }

    a.set_cosign_policy(required());
    assert_eq!(
        handshake(
            channel_client(&a, &cosigned_node),
            server(&a, &coordinator),
            "localhost"
        ),
        Ok(())
    );
    assert_eq!(
        handshake(
            channel_client(&a, &cosigned_node),
            server(&a, &issue(&classical, COORDINATOR)),
            "localhost"
        ),
        refused_by(Side::Client)
    );
}

#[test]
fn anchor_without_key_required_refuses_build() {
    ensure_crypto_provider();
    let ca = CA::new(None).unwrap();
    let cert = issue(&ca, NODE);
    let ca_pem = ca.cert_pem();
    let anchor_only = CA::from_cert_pem(ca_pem).unwrap();
    let identity = Some((cert.cert_pem.as_str(), cert.key_pem.as_str()));

    let strict = required();
    anchor_only.set_cosign_policy(strict.clone());
    assert!(matches!(
        tls13_client_config(ca_pem, identity, &strict),
        Err(Error::PqcRequired(_))
    ));
    assert!(matches!(
        anchor_only.node_tls_config(&cert.cert_pem, &cert.key_pem),
        Err(Error::PqcRequired(_))
    ));
    assert!(matches!(
        node_listener_config(ca_pem, &cert.cert_pem, &cert.key_pem, COORDINATOR, &strict),
        Err(Error::PqcRequired(_))
    ));
    assert!(matches!(
        coordinator_dial_config(ca_pem, &cert.cert_pem, &cert.key_pem, &strict),
        Err(Error::PqcRequired(_))
    ));

    let (optional, events) = recording(false);
    anchor_only.set_cosign_policy(optional.clone());
    let reported = |at: &'static str| {
        let seen = std::mem::take(&mut *events.lock().unwrap());
        assert_eq!(seen, vec![CosignEvent::AnchorWithoutMlDsaKey { at }]);
    };
    tls13_client_config(ca_pem, identity, &optional).unwrap();
    reported("tls server cert");
    anchor_only
        .node_tls_config(&cert.cert_pem, &cert.key_pem)
        .unwrap();
    reported("tls server cert");
    node_listener_config(
        ca_pem,
        &cert.cert_pem,
        &cert.key_pem,
        COORDINATOR,
        &optional,
    )
    .unwrap();
    reported("tls client cert");
    coordinator_dial_config(ca_pem, &cert.cert_pem, &cert.key_pem, &optional).unwrap();
    reported("tls server cert");
}

/// The client of a CA given by PEM is rebuilt per connection, so its missing
/// ML-DSA key is reported once for each CA and not once for each build.
#[test]
fn a_rebuilt_client_reports_each_keyless_anchor_once() {
    let first = CA::new(None).unwrap();
    let second = CA::new(None).unwrap();
    let (policy, events) = recording(false);
    for ca in [&first, &first, &second, &first, &second] {
        client_config_for_ca(false, ca.cert_pem(), &policy).unwrap();
    }
    let at = "tls server cert";
    assert_eq!(
        *events.lock().unwrap(),
        vec![CosignEvent::AnchorWithoutMlDsaKey { at }; 2]
    );
}

#[test]
fn no_client_cert_on_rest_shape_unchanged() {
    ensure_crypto_provider();
    let (a1, a2) = twin_cas();
    let coordinator = issue(&a1, COORDINATOR);
    let rest = |require_client_cert: bool| {
        a1.server_tls_config_with_client_auth(
            &coordinator.cert_pem,
            &coordinator.key_pem,
            require_client_cert,
        )
        .unwrap()
    };
    let anonymous = || tls13_client_config(a1.cert_pem(), None, &a1.cosign_policy()).unwrap();

    assert_eq!(handshake(anonymous(), rest(false), "localhost"), Ok(()));
    assert_eq!(
        handshake(anonymous(), rest(true), "localhost"),
        Err((Side::Server, rustls::Error::NoCertificatesPresented))
    );
    assert_eq!(
        handshake(
            channel_client(&a1, &issue(&a1, NODE)),
            rest(false),
            "localhost"
        ),
        Ok(())
    );
    assert_eq!(
        handshake(
            channel_client(&a1, &issue(&a2, NODE)),
            rest(false),
            "localhost"
        ),
        refused_by(Side::Server)
    );
}

fn subjects(names: &[rustls::DistinguishedName]) -> Vec<Vec<u8>> {
    names.iter().map(|n| n.as_ref().to_vec()).collect()
}

#[test]
fn verifier_delegation_matches_inner() {
    ensure_crypto_provider();
    let ca = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
    let anchor = ca.mldsa_public_key();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.cert_der().clone()).unwrap();
    let roots = Arc::new(roots);

    let inner: Arc<dyn ClientCertVerifier> =
        rustls::server::WebPkiClientVerifier::builder(Arc::clone(&roots))
            .allow_unauthenticated()
            .build()
            .unwrap();
    let wrapped =
        wrap_client_verifier(Arc::clone(&inner), anchor.clone(), CosignPolicy::default()).unwrap();
    assert_eq!(wrapped.offer_client_auth(), inner.offer_client_auth());
    assert_eq!(
        wrapped.client_auth_mandatory(),
        inner.client_auth_mandatory()
    );
    assert_eq!(
        wrapped.supported_verify_schemes(),
        inner.supported_verify_schemes()
    );
    assert!(!inner.root_hint_subjects().is_empty());
    assert_eq!(
        subjects(wrapped.root_hint_subjects()),
        subjects(inner.root_hint_subjects())
    );

    let inner: Arc<dyn ServerCertVerifier> = rustls::client::WebPkiServerVerifier::builder(roots)
        .build()
        .unwrap();
    let wrapped =
        wrap_server_verifier(Arc::clone(&inner), anchor, CosignPolicy::default()).unwrap();
    assert_eq!(
        wrapped.supported_verify_schemes(),
        inner.supported_verify_schemes()
    );
    assert_eq!(
        wrapped.root_hint_subjects().map(subjects),
        inner.root_hint_subjects().map(subjects)
    );
}

#[test]
fn dispatch_listener_refuses_a_tampered_coordinator_cert() {
    ensure_crypto_provider();
    let (a1, a2) = twin_cas();
    let node = issue(&a1, NODE);

    assert_eq!(
        handshake(
            dialler(&a1, &issue(&a1, COORDINATOR)),
            listener(&a1, &node),
            NODE
        ),
        Ok(())
    );
    assert_eq!(
        handshake(
            dialler(&a1, &issue(&a2, COORDINATOR)),
            listener(&a1, &node),
            NODE
        ),
        refused_by(Side::Server)
    );
}

#[test]
fn dispatch_dial_refuses_a_tampered_node_cert() {
    ensure_crypto_provider();
    let (a1, a2) = twin_cas();
    let coordinator = issue(&a1, COORDINATOR);

    assert_eq!(
        handshake(
            dialler(&a1, &coordinator),
            listener(&a1, &issue(&a1, NODE)),
            NODE
        ),
        Ok(())
    );
    assert_eq!(
        handshake(
            dialler(&a1, &coordinator),
            listener(&a1, &issue(&a2, NODE)),
            NODE
        ),
        refused_by(Side::Client)
    );
}

#[test]
fn register_and_renewal_read_the_embedded_signature() {
    ensure_crypto_provider();
    let ca = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
    ca.set_cosign_policy(required());
    let id = "node-register";
    let issued = issue(&ca, id);
    let der = der_of(&issued.cert_pem);
    ca.verify_node_cert_mldsa_der(&der).unwrap();

    // The first occurrence of the id is the subject CN.
    let at = der
        .windows(id.len())
        .position(|w| w == id.as_bytes())
        .unwrap();
    let mut renamed = der.clone();
    renamed[at] = b'm';
    assert!(matches!(
        ca.verify_node_cert_mldsa_der(&renamed),
        Err(Error::MlDsaVerify)
    ));

    ca.check_issued_pem(&issued.cert_pem).unwrap();
    let classical = issue(&classical_issuer(&ca), id);
    assert!(matches!(
        ca.check_issued_pem(&classical.cert_pem),
        Err(Error::PqcRequired(_))
    ));

    let (a1, a2) = twin_cas();
    assert!(matches!(
        a1.check_issued_pem(&issue(&a2, id).cert_pem),
        Err(Error::MlDsaVerify)
    ));
}

#[test]
fn leaf_with_peer_supplied_anchor_not_trusted() {
    ensure_crypto_provider();
    let a = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
    let attacker = MlDsaKeyPair::generate_for(PqcDsa::MlDsa65).unwrap();

    let mut issuer_params = CertificateParams::new(vec!["helion-ca".to_string()]).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "Helion Cluster");
    dn.push(DnType::CommonName, "Helion Root CA");
    issuer_params.distinguished_name = dn;
    let issuer = Issuer::new(
        issuer_params,
        KeyPair::from_pem(&a.key_pem().unwrap()).unwrap(),
    );

    let mut params =
        CertificateParams::new(vec![NODE.to_string(), "localhost".to_string()]).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "Helion Cluster");
    dn.push(DnType::CommonName, NODE);
    params.distinguished_name = dn;
    params.serial_number = Some(0x0221u64.into());
    params.not_before = OffsetDateTime::now_utc();
    params.not_after = params.not_before + Duration::hours(1);
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ClientAuth,
        ExtendedKeyUsagePurpose::ServerAuth,
    ];
    params.custom_extensions = vec![
        cosign::alt_public_key_extension(&attacker.public_key()),
        cosign::alt_signature_algorithm_extension(attacker.dsa()),
    ];

    let key = KeyPair::generate().unwrap();
    let pass1 = params.signed_by(&key, &issuer).unwrap();
    let (_, parsed) =
        x509_parser::certificate::X509Certificate::from_der(pass1.der().as_ref()).unwrap();
    let tbs: &[u8] = parsed.tbs_certificate.as_ref();
    params
        .custom_extensions
        .push(cosign::alt_signature_value_extension(
            &attacker.sign(tbs).unwrap(),
        ));
    let forged = params.signed_by(&key, &issuer).unwrap();
    let der = forged.der().as_ref();
    assert_eq!(cosign::tbs_without_alt_signature(der).unwrap(), tbs);

    // Well formed under the key it carries, wrong under the CA's.
    assert_eq!(
        cosign::verify_leaf(der, &attacker.public_key()).unwrap(),
        LeafCosign::Verified
    );
    assert!(cosign::verify_leaf(der, &a.mldsa_public_key().unwrap()).is_err());

    let coordinator = issue(&a, COORDINATOR);
    assert_eq!(
        handshake(
            node_client(&a, &issue(&a, NODE)),
            server(&a, &coordinator),
            "localhost"
        ),
        Ok(())
    );
    let forged = IssuedCert {
        cert_pem: forged.pem(),
        key_pem: key.serialize_pem(),
        serial: 0x0221,
    };
    assert_eq!(
        handshake(
            node_client(&a, &forged),
            server(&a, &coordinator),
            "localhost"
        ),
        refused_by(Side::Server)
    );
}

#[test]
fn renewed_certificate_keeps_its_cosignature() {
    ensure_crypto_provider();
    let ca = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
    ca.set_cosign_policy(required());
    let first = issue(&ca, NODE);
    let second = issue(&ca, NODE);
    assert_ne!(first.cert_pem, second.cert_pem);
    ca.check_issued_pem(&first.cert_pem).unwrap();
    ca.check_issued_pem(&second.cert_pem).unwrap();

    let anchor = anchor_from_ca_pem(ca.cert_pem()).unwrap();
    assert!(anchor.is_some());
    judge_pem("renewal", anchor.as_ref(), &second.cert_pem, &required()).unwrap();
}
