//! Checking the ML-DSA co-signature (see [`crate::cosign`]) in every Helion TLS
//! handshake, at Register and on a renewed certificate.
//!
//! The WebPki ECDSA chain check stays rustls's: each wrapper calls the inner
//! verifier first and returns its error unchanged. Only then does [`judge`]
//! look at the co-signature, and it allows a certificate only on positive
//! evidence: a verified co-signature under the verifier's OWN trust anchor,
//! or (when [`CosignPolicy::required`] is off) a certificate that carries none.
//! The anchor never comes from the peer's chain, so a leaf cannot vouch for
//! itself with a key of its own.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};

use crate::cosign::{self, LeafCosign};
use crate::error::{Error, Result};
use crate::mldsa::MlDsaPublicKey;

/// Most distinct keys (`at/serial`, or an anchor digest) a deduplicating
/// policy remembers. Past it a
/// new key is neither stored nor reported, so the set never grows without
/// bound under a flood of fresh serials.
const SEEN_CAP: usize = 4096;

/// Why a certificate without a verified co-signature was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassicalReason {
    /// The certificate carries neither `2.5.29.73` nor `2.5.29.74`.
    NoCoSignature,
    /// The verifier's trust anchor declares no ML-DSA key, so nothing can be checked.
    AnchorWithoutMlDsaKey,
}

/// Something the policy wants logged. The binaries print it with `tracing::warn!`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CosignEvent {
    /// A certificate was accepted although no co-signature was verified.
    ClassicalAccepted {
        at: &'static str,
        serial: String,
        reason: ClassicalReason,
    },
    /// A certificate was refused.
    Rejected {
        at: &'static str,
        serial: String,
        detail: String,
    },
    /// A verifier was built over a trust anchor without an ML-DSA key.
    AnchorWithoutMlDsaKey { at: &'static str },
}

impl fmt::Display for CosignEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CosignEvent::ClassicalAccepted { at, serial, reason } => write!(
                f,
                "certificate accepted without a verified ML-DSA co-signature (HELION_PQC_REQUIRED off): at={at} serial={serial} reason={reason:?}"
            ),
            CosignEvent::Rejected { at, serial, detail } => write!(
                f,
                "certificate refused: ML-DSA co-signature: at={at} serial={serial} {detail}"
            ),
            CosignEvent::AnchorWithoutMlDsaKey { at } => write!(
                f,
                "trust anchor carries no ML-DSA public key (2.5.29.72): co-signatures cannot be checked at {at}"
            ),
        }
    }
}

type Sink = Arc<dyn Fn(&CosignEvent) + Send + Sync>;

/// Whether a certificate without a co-signature is refused, and where events go.
/// Built once per binary from `HELION_PQC_REQUIRED` and shared by every
/// builder; clones share the once-per-serial memory.
#[derive(Clone)]
pub struct CosignPolicy {
    required: bool,
    sink: Sink,
    seen: Option<Arc<Mutex<HashSet<String>>>>,
    /// Digest naming the trust anchor, set by [`CosignPolicy::for_anchor`].
    anchor_id: Option<String>,
}

impl Default for CosignPolicy {
    /// Not required, events dropped: what tests and plaintext development use.
    fn default() -> Self {
        CosignPolicy::new(false, |_| {})
    }
}

impl fmt::Debug for CosignPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CosignPolicy")
            .field("required", &self.required)
            .finish()
    }
}

impl CosignPolicy {
    /// A policy that sends every event to `sink`.
    pub fn new(required: bool, sink: impl Fn(&CosignEvent) + Send + Sync + 'static) -> Self {
        CosignPolicy {
            required,
            sink: Arc::new(sink),
            seen: None,
            anchor_id: None,
        }
    }

    /// Like [`Self::new`], but a `ClassicalAccepted` event is sent only the
    /// first time its `at/serial` is seen: a node reconnecting every few
    /// seconds must not fill the log. An `AnchorWithoutMlDsaKey` event is
    /// limited the same way under [`Self::for_anchor`].
    pub fn deduplicating(
        required: bool,
        log: impl Fn(&CosignEvent) + Send + Sync + 'static,
    ) -> Self {
        CosignPolicy {
            required,
            sink: Arc::new(log),
            seen: Some(Arc::new(Mutex::new(HashSet::new()))),
            anchor_id: None,
        }
    }

    /// This policy for a verifier over the trust anchor `anchor`, so a
    /// deduplicating one reports that anchor's missing key once however often
    /// the verifier is rebuilt. The memory of what was reported is shared.
    pub(crate) fn for_anchor(&self, anchor: &[u8]) -> Self {
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, anchor);
        CosignPolicy {
            anchor_id: Some(digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()),
            ..self.clone()
        }
    }

    /// True when a certificate with no verified co-signature is refused.
    pub fn required(&self) -> bool {
        self.required
    }

    fn emit(&self, event: &CosignEvent) {
        let key = match (event, &self.anchor_id) {
            (CosignEvent::ClassicalAccepted { at, serial, .. }, _) => {
                Some(format!("{at}/{serial}"))
            }
            (CosignEvent::AnchorWithoutMlDsaKey { at }, Some(id)) => {
                Some(format!("{at}/anchor/{id}"))
            }
            _ => None,
        };
        if let (Some(key), Some(seen)) = (key, &self.seen) {
            // A poisoned lock falls through and sends the event rather than hiding it.
            if let Ok(mut set) = seen.lock() {
                if set.contains(&key) || set.len() >= SEEN_CAP {
                    return;
                }
                set.insert(key);
            }
        }
        (self.sink)(event);
    }
}

/// The certificate's serial as lowercase hex, or `"unreadable"` when the DER
/// does not parse; it only labels log lines.
fn leaf_serial_hex(cert_der: &[u8]) -> String {
    match x509_parser::parse_x509_certificate(cert_der) {
        Ok((_, cert)) => cert
            .raw_serial()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        Err(_) => "unreadable".to_string(),
    }
}

fn classical(
    at: &'static str,
    cert_der: &[u8],
    reason: ClassicalReason,
    policy: &CosignPolicy,
) -> Result<()> {
    let serial = leaf_serial_hex(cert_der);
    if policy.required() {
        policy.emit(&CosignEvent::Rejected {
            at,
            serial,
            detail: "absent and HELION_PQC_REQUIRED is set".to_string(),
        });
        return Err(Error::PqcRequired(
            "certificate carries no verified ML-DSA co-signature".to_string(),
        ));
    }
    policy.emit(&CosignEvent::ClassicalAccepted { at, serial, reason });
    Ok(())
}

/// The one decision, used by both verifiers, Register and renewal.
///
/// A certificate passes only on positive evidence. With an anchor, a verified
/// co-signature passes; one that is present and wrong, malformed, partial or
/// at another level is refused whether or not `required`; none at all is
/// classical. Without an anchor nothing can be checked, which is classical
/// too. Classical is refused under `required` and otherwise accepted with an
/// event.
pub fn judge(
    at: &'static str,
    anchor: Option<&MlDsaPublicKey>,
    cert_der: &[u8],
    policy: &CosignPolicy,
) -> Result<()> {
    match anchor {
        Some(a) => match cosign::verify_leaf(cert_der, a) {
            Ok(LeafCosign::Verified) => Ok(()),
            Ok(LeafCosign::Absent) => {
                classical(at, cert_der, ClassicalReason::NoCoSignature, policy)
            }
            Err(e) => {
                policy.emit(&CosignEvent::Rejected {
                    at,
                    serial: leaf_serial_hex(cert_der),
                    detail: e.to_string(),
                });
                Err(e)
            }
        },
        None => classical(at, cert_der, ClassicalReason::AnchorWithoutMlDsaKey, policy),
    }
}

/// [`judge`] for a PEM: only the first `CERTIFICATE` block is judged.
pub fn judge_pem(
    at: &'static str,
    anchor: Option<&MlDsaPublicKey>,
    cert_pem: &str,
    policy: &CosignPolicy,
) -> Result<()> {
    let der = first_certificate_der(cert_pem)?;
    judge(at, anchor, &der, policy)
}

fn first_certificate_der(pem_str: &str) -> Result<Vec<u8>> {
    let blocks = pem::parse_many(pem_str).map_err(|e| Error::Pem(e.to_string()))?;
    blocks
        .iter()
        .find(|b| b.tag() == "CERTIFICATE")
        .map(|b| b.contents().to_vec())
        .ok_or_else(|| Error::InvalidInput("no CERTIFICATE block in PEM".into()))
}

/// The ML-DSA key a CA PEM declares in `2.5.29.72`, read from its first
/// `CERTIFICATE` block (the rule `CA::from_cert_pem` uses). A malformed
/// extension is an error. A PEM holding several roots is judged under the
/// first root's key only: a leaf from another root is refused if it carries a
/// co-signature, or if the policy is `required`.
pub fn anchor_from_ca_pem(ca_pem: &str) -> Result<Option<MlDsaPublicKey>> {
    let der = first_certificate_der(ca_pem)?;
    cosign::parse_anchor_public_key(&der)
}

/// Startup check on the trust anchor: without an ML-DSA key nothing can be
/// verified, which `required` refuses (the process stops) and otherwise is
/// reported once.
fn check_anchor_at_build(
    at: &'static str,
    anchor: &Option<MlDsaPublicKey>,
    policy: &CosignPolicy,
) -> Result<()> {
    if anchor.is_some() {
        return Ok(());
    }
    if policy.required() {
        return Err(Error::PqcRequired(
            "trust anchor carries no ML-DSA public key (2.5.29.72); HELION_PQC_REQUIRED=1 refuses classical-only certificates"
                .to_string(),
        ));
    }
    policy.emit(&CosignEvent::AnchorWithoutMlDsaKey { at });
    Ok(())
}

fn co_sig_failure() -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
}

struct CosignClientVerifier {
    inner: Arc<dyn ClientCertVerifier>,
    anchor: Option<MlDsaPublicKey>,
    policy: CosignPolicy,
}

impl fmt::Debug for CosignClientVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CosignClientVerifier")
            .field("anchor", &self.anchor.is_some())
            .field("required", &self.policy.required())
            .finish()
    }
}

/// Wraps a client-certificate verifier so a client certificate must also pass
/// [`judge`] under `anchor`. Fails at build when `anchor` is `None` and the
/// policy is `required`.
pub fn wrap_client_verifier(
    inner: Arc<dyn ClientCertVerifier>,
    anchor: Option<MlDsaPublicKey>,
    policy: CosignPolicy,
) -> Result<Arc<dyn ClientCertVerifier>> {
    check_anchor_at_build("tls client cert", &anchor, &policy)?;
    Ok(Arc::new(CosignClientVerifier {
        inner,
        anchor,
        policy,
    }))
}

impl ClientCertVerifier for CosignClientVerifier {
    fn offer_client_auth(&self) -> bool {
        self.inner.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.inner.client_auth_mandatory()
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
        judge(
            "tls client cert",
            self.anchor.as_ref(),
            end_entity.as_ref(),
            &self.policy,
        )
        .map_err(|_| co_sig_failure())?;
        Ok(verified)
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

    fn requires_raw_public_keys(&self) -> bool {
        self.inner.requires_raw_public_keys()
    }
}

struct CosignServerVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    anchor: Option<MlDsaPublicKey>,
    policy: CosignPolicy,
}

impl fmt::Debug for CosignServerVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CosignServerVerifier")
            .field("anchor", &self.anchor.is_some())
            .field("required", &self.policy.required())
            .finish()
    }
}

/// Wraps a server-certificate verifier so a server certificate must also pass
/// [`judge`] under `anchor`. Fails at build when `anchor` is `None` and the
/// policy is `required`.
pub fn wrap_server_verifier(
    inner: Arc<dyn ServerCertVerifier>,
    anchor: Option<MlDsaPublicKey>,
    policy: CosignPolicy,
) -> Result<Arc<dyn ServerCertVerifier>> {
    check_anchor_at_build("tls server cert", &anchor, &policy)?;
    Ok(Arc::new(CosignServerVerifier {
        inner,
        anchor,
        policy,
    }))
}

impl ServerCertVerifier for CosignServerVerifier {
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
        judge(
            "tls server cert",
            self.anchor.as_ref(),
            end_entity.as_ref(),
            &self.policy,
        )
        .map_err(|_| co_sig_failure())?;
        Ok(verified)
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

    fn requires_raw_public_keys(&self) -> bool {
        self.inner.requires_raw_public_keys()
    }

    fn root_hint_subjects(&self) -> Option<&[DistinguishedName]> {
        self.inner.root_hint_subjects()
    }
}
