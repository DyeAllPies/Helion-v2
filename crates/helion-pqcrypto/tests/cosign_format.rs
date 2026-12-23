//! The strictness of the co-signature's certificate format: what
//! `verify_leaf` and `tbs_without_alt_signature` refuse.

use helion_pqcrypto::ca::CA;
use helion_pqcrypto::cosign::{self, LeafCosign};
use helion_pqcrypto::mldsa::{MlDsaKeyPair, MlDsaPublicKey};
use helion_pqcrypto::paramset::PqcDsa;
use helion_pqcrypto::{Error, Result};
use rcgen::{CertificateParams, CustomExtension, KeyPair};
use std::sync::Arc;
use x509_parser::prelude::FromDer;

fn ca() -> CA {
    CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap()
}

fn anchor(ca: &CA) -> MlDsaPublicKey {
    ca.mldsa_public_key().unwrap()
}

/// The DER of a co-signed leaf `ca` issues.
fn leaf(ca: &CA) -> Vec<u8> {
    let issued = ca.issue_node_cert("node-1", &[]).unwrap();
    pem::parse(&issued.cert_pem).unwrap().contents().to_vec()
}

/// A self-signed certificate carrying exactly `extensions`.
fn crafted(extensions: Vec<CustomExtension>) -> Vec<u8> {
    let mut params = CertificateParams::new(vec!["node-1".to_string()]).unwrap();
    params.custom_extensions = extensions;
    let key = KeyPair::generate().unwrap();
    params.self_signed(&key).unwrap().der().to_vec()
}

fn algorithm() -> CustomExtension {
    cosign::alt_signature_algorithm_extension(PqcDsa::MlDsa65)
}

/// A `2.5.29.74` whose bytes are not a signature of anything.
fn placeholder_value() -> CustomExtension {
    cosign::alt_signature_value_extension(&[0u8; 16])
}

fn invalid_input<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result {
        Err(Error::InvalidInput(msg)) => msg,
        other => panic!("expected Error::InvalidInput, got {other:?}"),
    }
}

/// The content of the DER TLV at the front of `buf`, and what follows it.
fn split_tlv(buf: &[u8]) -> (&[u8], &[u8]) {
    let (len, header) = match buf[1] {
        short @ 0..=0x7f => (usize::from(short), 2),
        long => {
            let n = usize::from(long & 0x7f);
            let len = buf[2..2 + n]
                .iter()
                .fold(0, |len, b| (len << 8) | usize::from(*b));
            (len, 2 + n)
        }
    };
    (&buf[header..header + len], &buf[header + len..])
}

/// A TLV with a two-byte length, which every part of a co-signed leaf that is
/// re-encoded here needs.
fn long_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let len = u16::try_from(content.len()).unwrap();
    assert!(len > 0xff);
    let mut out = vec![tag, 0x82];
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(content);
    out
}

/// `cert` with `extra` appended inside its TBS, both lengths re-encoded.
fn append_to_tbs(cert: &[u8], extra: &[u8]) -> Vec<u8> {
    let (outer, _) = split_tlv(cert);
    let (tbs, after_tbs) = split_tlv(outer);
    let mut new_outer = long_tlv(0x30, &[tbs, extra].concat());
    new_outer.extend_from_slice(after_tbs);
    long_tlv(0x30, &new_outer)
}

#[test]
fn a_signature_lifted_from_another_certificate_is_refused() {
    let ca = ca();
    let a = leaf(&ca);
    assert_eq!(
        cosign::verify_leaf(&a, &anchor(&ca)).unwrap(),
        LeafCosign::Verified
    );

    let (_, parsed) = x509_parser::certificate::X509Certificate::from_der(&a).unwrap();
    let value = parsed
        .extensions()
        .iter()
        .find(|e| e.oid.to_id_string() == "2.5.29.74")
        .unwrap()
        .value;
    let (bits, _) = split_tlv(value);
    assert_eq!(bits[0], 0, "no unused bits");

    let b = crafted(vec![
        algorithm(),
        cosign::alt_signature_value_extension(&bits[1..]),
    ]);
    assert!(matches!(
        cosign::verify_leaf(&b, &anchor(&ca)),
        Err(Error::MlDsaVerify)
    ));
}

#[test]
fn two_alt_signature_values_are_refused() {
    let der = crafted(vec![algorithm(), placeholder_value(), placeholder_value()]);
    let oids = der.windows(3).filter(|w| *w == [0x55, 0x1d, 0x4a]).count();
    assert_eq!(oids, 2);

    assert!(cosign::verify_leaf(&der, &anchor(&ca())).is_err());
    let msg = invalid_input(cosign::tbs_without_alt_signature(&der));
    assert!(msg.contains("exactly one"), "{msg}");
}

#[test]
fn one_of_the_two_alt_extensions_alone_is_refused() {
    let anchor = anchor(&ca());
    for extension in [algorithm(), placeholder_value()] {
        let der = crafted(vec![extension]);
        let msg = invalid_input(cosign::verify_leaf(&der, &anchor));
        assert!(msg.contains("exactly one of"), "{msg}");
    }
}

#[test]
fn a_non_minimal_length_is_refused() {
    let der = leaf(&ca());
    cosign::tbs_without_alt_signature(&der).unwrap();
    assert_eq!(der[..2], [0x30, 0x82]);

    let mut padded = vec![0x30, 0x83, 0x00];
    padded.extend_from_slice(&der[2..]);
    let msg = invalid_input(cosign::tbs_without_alt_signature(&padded));
    assert!(msg.contains("non-minimal length"), "{msg}");
}

#[test]
fn an_extensions_field_that_is_not_last_is_refused() {
    let der = leaf(&ca());
    // With nothing appended the re-encoding is the certificate itself.
    assert_eq!(append_to_tbs(&der, &[]), der);

    let moved = append_to_tbs(&der, &[0x05, 0x00]);
    let msg = invalid_input(cosign::tbs_without_alt_signature(&moved));
    assert!(msg.contains("not the last field"), "{msg}");
}

#[test]
fn a_restored_ca_keeps_its_mldsa_key_and_refuses_another() {
    let a = ca();
    let key_pem = a.key_pem().unwrap();
    let restored =
        CA::from_pem_with_mldsa(a.cert_pem(), &key_pem, a.mldsa_keypair().unwrap()).unwrap();
    assert_eq!(restored.cert_pem(), a.cert_pem());
    assert_eq!(
        a.verify_cosign(&leaf(&restored)).unwrap(),
        LeafCosign::Verified
    );

    let other = Arc::new(MlDsaKeyPair::generate_for(PqcDsa::MlDsa65).unwrap());
    match CA::from_pem_with_mldsa(a.cert_pem(), &key_pem, other) {
        Err(Error::InvalidInput(msg)) => assert!(msg.contains("does not match"), "{msg}"),
        Err(e) => panic!("expected Error::InvalidInput, got {e:?}"),
        Ok(_) => panic!("a different ML-DSA key was accepted"),
    }
}
