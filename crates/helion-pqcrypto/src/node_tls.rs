//! TLS configurations for the coordinator-to-node dispatch channel.
//!
//! The node side ([`node_listener_config`]) demands a client certificate that
//! chains to the cluster CA *and* names the coordinator: its Subject CN and one
//! of its DNS SANs both equal the configured coordinator identity. A node
//! certificate or an operator certificate from the same CA is therefore not
//! enough to call a node. The coordinator side ([`coordinator_dial_config`])
//! checks that the certificate it is shown was issued to the node it dialled,
//! so a certificate issued to another node fails even where its SANs match.
//!
//! Both sides check both signatures: the WebPki ECDSA chain and the ML-DSA
//! co-signature under the key the CA PEM declares (see [`crate::cosign_tls`]).

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use x509_parser::extensions::GeneralName;

use crate::cosign_tls::{self, CosignPolicy};
use crate::error::{Error, Result};

/// Environment variable that lets dispatch fall back to plaintext.
pub const ALLOW_PLAINTEXT_DISPATCH_ENV: &str = "HELION_ALLOW_PLAINTEXT_DISPATCH";

/// Read `HELION_ALLOW_PLAINTEXT_DISPATCH`. Unset, empty, `0`, `false` and `off`
/// are false; `1`, `true` and `on` are true (trimmed, ASCII case-insensitive).
/// Anything else, or a value that is not valid Unicode, is an error so a typo
/// never silently changes the posture.
pub fn allow_plaintext_dispatch_from_env() -> Result<bool> {
    let raw = match std::env::var(ALLOW_PLAINTEXT_DISPATCH_ENV) {
        Ok(v) => v,
        Err(std::env::VarError::NotPresent) => return Ok(false),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(Error::InvalidInput(format!(
                "{ALLOW_PLAINTEXT_DISPATCH_ENV} is not valid Unicode"
            )))
        }
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "off" => Ok(false),
        "1" | "true" | "on" => Ok(true),
        _ => Err(Error::InvalidInput(format!(
            "{ALLOW_PLAINTEXT_DISPATCH_ENV}={raw:?} is not a recognised boolean (use 1/true/on or 0/false/off)"
        ))),
    }
}

fn parse_chain(pem_str: &str) -> Result<Vec<CertificateDer<'static>>> {
    let mut out = Vec::new();
    for pem_obj in pem::parse_many(pem_str).map_err(|e| Error::Pem(e.to_string()))? {
        out.push(CertificateDer::from(pem_obj.contents().to_vec()));
    }
    Ok(out)
}

fn parse_key(pem_str: &str) -> Result<PrivateKeyDer<'static>> {
    let pem_obj = pem::parse(pem_str).map_err(|e| Error::Pem(e.to_string()))?;
    Ok(PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
        pem_obj.contents().to_vec(),
    )))
}

fn roots_from(ca_pem: &str) -> Result<Arc<rustls::RootCertStore>> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in parse_chain(ca_pem)? {
        roots.add(cert)?;
    }
    Ok(Arc::new(roots))
}

/// The Subject common names and the DNS SANs of a certificate.
fn leaf_names(der: &[u8]) -> Result<(Vec<String>, Vec<String>)> {
    let (_, cert) = x509_parser::parse_x509_certificate(der)
        .map_err(|e| Error::InvalidInput(format!("certificate parse: {e}")))?;
    let mut cns = Vec::new();
    for attr in cert.subject().iter_common_name() {
        let s = attr
            .as_str()
            .map_err(|e| Error::InvalidInput(format!("certificate CN: {e}")))?;
        cns.push(s.to_string());
    }
    let mut sans = Vec::new();
    if let Some(ext) = cert
        .subject_alternative_name()
        .map_err(|e| Error::InvalidInput(format!("certificate SAN: {e}")))?
    {
        for gn in &ext.value.general_names {
            if let GeneralName::DNSName(d) = gn {
                sans.push((*d).to_string());
            }
        }
    }
    Ok((cns, sans))
}

fn app_failure() -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
}

/// True iff `der` has exactly one CN equal to `identity` and a DNS SAN equal to
/// it (ASCII case-insensitive). A parse failure is false.
fn names_coordinator(der: &[u8], identity: &str) -> bool {
    match leaf_names(der) {
        Ok((cns, sans)) => {
            cns.len() == 1
                && cns[0].eq_ignore_ascii_case(identity)
                && sans.iter().any(|s| s.eq_ignore_ascii_case(identity))
        }
        Err(_) => false,
    }
}

#[derive(Debug)]
struct CoordinatorOnlyVerifier {
    inner: Arc<dyn ClientCertVerifier>,
    identity: String,
}

impl ClientCertVerifier for CoordinatorOnlyVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        let verified = self
            .inner
            .verify_client_cert(end_entity, intermediates, now)?;
        if names_coordinator(end_entity.as_ref(), &self.identity) {
            Ok(verified)
        } else {
            Err(app_failure())
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// A TLS 1.3-only server config for a node's dispatch listener. A client
/// certificate is mandatory; it must chain to `ca_pem`, carry the client-auth
/// usage, and name `coordinator_identity` as its single Subject CN and as a DNS
/// SAN, and its ML-DSA co-signature must satisfy `policy` under the key `ca_pem`
/// declares. `cert_pem`/`key_pem` are the node's own identity. ALPN is left to
/// the caller.
pub fn node_listener_config(
    ca_pem: &str,
    cert_pem: &str,
    key_pem: &str,
    coordinator_identity: &str,
    policy: &CosignPolicy,
) -> Result<rustls::ServerConfig> {
    crate::ca::ensure_crypto_provider();
    let anchor = cosign_tls::anchor_from_ca_pem(ca_pem)?;
    let inner = rustls::server::WebPkiClientVerifier::builder(roots_from(ca_pem)?).build()?;
    let inner = cosign_tls::wrap_client_verifier(inner, anchor, policy.clone())?;
    let verifier = Arc::new(CoordinatorOnlyVerifier {
        inner,
        identity: coordinator_identity.to_string(),
    });
    let cfg = rustls::ServerConfig::builder_with_protocol_versions(crate::ca::TLS13_ONLY)
        .with_client_cert_verifier(verifier)
        .with_single_cert(parse_chain(cert_pem)?, parse_key(key_pem)?)?;
    Ok(cfg)
}

#[derive(Debug)]
struct NodeServerVerifier {
    inner: Arc<dyn ServerCertVerifier>,
}

impl ServerCertVerifier for NodeServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        let ServerName::DnsName(dns) = server_name else {
            return Err(app_failure());
        };
        match leaf_names(end_entity.as_ref()) {
            Ok((cns, _)) if cns.len() == 1 && cns[0] == dns.as_ref() => Ok(verified),
            _ => Err(app_failure()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// A TLS 1.3-only client config for the coordinator dialling a node. The
/// server certificate must chain to `ca_pem`, match the dialled name, and have
/// that name, exactly, case included, as its single Subject CN; the caller
/// passes the node's id as the server name. Its ML-DSA co-signature must
/// satisfy `policy` under the key `ca_pem` declares. `cert_pem`/`key_pem` are
/// the coordinator's own identity. Sessions are never resumed, so every dial
/// checks the node's certificate. ALPN is left to the caller.
pub fn coordinator_dial_config(
    ca_pem: &str,
    cert_pem: &str,
    key_pem: &str,
    policy: &CosignPolicy,
) -> Result<rustls::ClientConfig> {
    crate::ca::ensure_crypto_provider();
    let anchor = cosign_tls::anchor_from_ca_pem(ca_pem)?;
    let inner: Arc<dyn ServerCertVerifier> =
        rustls::client::WebPkiServerVerifier::builder(roots_from(ca_pem)?).build()?;
    let inner = cosign_tls::wrap_server_verifier(inner, anchor, policy.clone())?;
    let mut cfg = rustls::ClientConfig::builder_with_protocol_versions(crate::ca::TLS13_ONLY)
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NodeServerVerifier { inner }))
        .with_client_auth_cert(parse_chain(cert_pem)?, parse_key(key_pem)?)?;
    // A resumed session skips the certificate check, and the session store
    // ignores the server name's case.
    cfg.resumption = rustls::client::Resumption::disabled();
    Ok(cfg)
}
