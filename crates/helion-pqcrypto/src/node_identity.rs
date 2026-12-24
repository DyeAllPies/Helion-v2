//! Who a node certificate belongs to, and whether a certificate a node saved to
//! disk may still be used (#218).
//!
//! The coordinator reads a caller's certificate through [`node_cn_from_der`] and a
//! restarting node checks its saved one through [`check_saved_identity`]. The
//! ML-DSA co-signature is checked by the caller's own issued-certificate check.

use std::sync::Arc;

use rustls_pki_types::{CertificateDer, UnixTime};

use crate::error::{Error, Result};

/// The node id a node certificate was issued to: its one Subject CN.
///
/// The certificate must carry an ExtendedKeyUsage with both serverAuth and
/// clientAuth (a node certificate; an operator certificate has clientAuth only).
/// Zero or several CNs, an empty CN, or either usage missing is an error.
pub fn node_cn_from_der(der: &[u8]) -> Result<String> {
    let (_, cert) = x509_parser::parse_x509_certificate(der)
        .map_err(|e| Error::InvalidInput(format!("certificate parse: {e}")))?;
    let mut cns = Vec::new();
    for attr in cert.subject().iter_common_name() {
        let s = attr
            .as_str()
            .map_err(|e| Error::InvalidInput(format!("certificate CN: {e}")))?;
        cns.push(s.to_string());
    }
    if cns.len() != 1 {
        return Err(Error::InvalidInput(format!(
            "certificate must have exactly one Subject CN, found {}",
            cns.len()
        )));
    }
    let cn = cns.remove(0);
    if cn.is_empty() {
        return Err(Error::InvalidInput(
            "certificate Subject CN is empty".to_string(),
        ));
    }
    let eku = cert
        .extended_key_usage()
        .map_err(|e| Error::InvalidInput(format!("certificate ExtendedKeyUsage: {e}")))?
        .ok_or_else(|| Error::InvalidInput("certificate has no ExtendedKeyUsage".to_string()))?;
    if !(eku.value.server_auth && eku.value.client_auth) {
        return Err(Error::InvalidInput(
            "not a node certificate: ExtendedKeyUsage lacks serverAuth or clientAuth".to_string(),
        ));
    }
    Ok(cn)
}

/// Checks a certificate a node saved to disk before it is used again: it names
/// `node_id` exactly, has not expired, and chains to `ca_pem` as a client
/// certificate (ECDSA chain, validity, client-auth).
pub fn check_saved_identity(node_id: &str, cert_pem: &str, ca_pem: &str) -> Result<()> {
    let first = pem::parse_many(cert_pem)
        .map_err(|e| Error::Pem(e.to_string()))?
        .into_iter()
        .find(|p| p.tag() == "CERTIFICATE")
        .ok_or_else(|| Error::InvalidInput("no certificate in PEM".to_string()))?;
    let der = first.contents().to_vec();

    if node_cn_from_der(&der)? != node_id {
        return Err(Error::InvalidInput(
            "saved certificate was issued to a different node id".to_string(),
        ));
    }
    if crate::renewal::is_expired(cert_pem)? {
        return Err(Error::InvalidInput(
            "saved certificate has expired".to_string(),
        ));
    }

    crate::ca::ensure_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    for obj in pem::parse_many(ca_pem).map_err(|e| Error::Pem(e.to_string()))? {
        if obj.tag() == "CERTIFICATE" {
            roots.add(CertificateDer::from(obj.contents().to_vec()))?;
        }
    }
    let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots)).build()?;
    let leaf = CertificateDer::from(der);
    verifier.verify_client_cert(&leaf, &[], UnixTime::now())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rcgen::{CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair};
    use time::{Duration, OffsetDateTime};

    use super::*;
    use crate::ca::CA;

    fn der_of(cert_pem: &str) -> Vec<u8> {
        pem::parse(cert_pem).unwrap().contents().to_vec()
    }

    /// Parameters for a self-signed certificate with CN `node-1` and both
    /// extended key usages.
    fn node_params() -> CertificateParams {
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "node-1");
        params.distinguished_name = dn;
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ClientAuth,
            ExtendedKeyUsagePurpose::ServerAuth,
        ];
        params
    }

    #[test]
    fn node_certificate_gives_its_cn() {
        let ca = CA::new(None).unwrap();
        let issued = ca.issue_node_cert("node-1", &[]).unwrap();
        assert_eq!(
            node_cn_from_der(&der_of(&issued.cert_pem)).unwrap(),
            "node-1"
        );
    }

    #[test]
    fn operator_certificate_is_refused() {
        let ca = CA::new(None).unwrap();
        let issued = ca.issue_operator_cert("alice", None).unwrap();
        assert!(node_cn_from_der(&der_of(&issued.cert_pem)).is_err());
    }

    #[test]
    fn two_cns_are_refused() {
        let mut params = node_params();
        // The same OID as CommonName under another map key, so both are kept.
        params
            .distinguished_name
            .push(DnType::CustomDnType(vec![2, 5, 4, 3]), "node-2");
        let cert = params.self_signed(&KeyPair::generate().unwrap()).unwrap();
        let err = node_cn_from_der(cert.der()).unwrap_err().to_string();
        assert!(err.contains("found 2"), "{err}");
    }

    #[test]
    fn saved_identity_accepts_own() {
        let ca = CA::new(None).unwrap();
        let issued = ca.issue_node_cert("node-1", &[]).unwrap();
        check_saved_identity("node-1", &issued.cert_pem, ca.cert_pem()).unwrap();
    }

    #[test]
    fn saved_identity_refuses_another_id() {
        let ca = CA::new(None).unwrap();
        let issued = ca.issue_node_cert("node-1", &[]).unwrap();
        assert!(check_saved_identity("node-2", &issued.cert_pem, ca.cert_pem()).is_err());
    }

    #[test]
    fn saved_identity_refuses_expired() {
        let ca = CA::new(None).unwrap();
        let mut params = node_params();
        params.not_before = OffsetDateTime::now_utc() - Duration::days(2);
        params.not_after = OffsetDateTime::now_utc() - Duration::days(1);
        let cert = params.self_signed(&KeyPair::generate().unwrap()).unwrap();
        let err = check_saved_identity("node-1", &cert.pem(), ca.cert_pem())
            .unwrap_err()
            .to_string();
        assert!(err.contains("saved certificate has expired"), "{err}");
    }

    #[test]
    fn saved_identity_refuses_another_ca() {
        let ca = CA::new(None).unwrap();
        let other = CA::new(None).unwrap();
        let issued = ca.issue_node_cert("node-1", &[]).unwrap();
        assert!(check_saved_identity("node-1", &issued.cert_pem, other.cert_pem()).is_err());
    }
}
