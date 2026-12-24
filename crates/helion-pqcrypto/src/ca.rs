use std::net::IpAddr;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use time::{Duration as TimeDuration, OffsetDateTime};

use crate::cosign;
use crate::cosign_tls::{self, CosignPolicy};
use crate::error::{Error, Result};
use crate::mldsa::{MlDsaKeyPair, MlDsaPublicKey};
use crate::paramset::PqcDsa;

/// The rustls provider this product runs on: aws-lc-rs with the
/// `X25519MLKEM768` post-quantum hybrid key exchange offered first, then
/// X25519, P-256 and P-384.
///
/// The list is explicit because aws-lc-rs's own default list puts the hybrid
/// last, and the ring provider has no ML-KEM group at all.
pub fn hybrid_provider() -> rustls::crypto::CryptoProvider {
    use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
    rustls::crypto::CryptoProvider {
        kx_groups: vec![
            kx_group::X25519MLKEM768,
            kx_group::X25519,
            kx_group::SECP256R1,
            kx_group::SECP384R1,
        ],
        ..default_provider()
    }
}

/// Installs [`hybrid_provider`] as the process default, once: the aws-lc-rs
/// provider with `X25519MLKEM768` offered first (then X25519, P-256, P-384).
///
/// The group list is explicit because aws-lc-rs's own default list puts the
/// hybrid last and ring has no ML-KEM group. An explicit install is needed
/// because other workspace members (sqlx, aws-sdk-s3, hyper-rustls...) pull
/// in rustls with a different provider feature — Cargo unifies features
/// across the dependency graph, so a `helion-coordinator`/`helion-node`
/// binary link can end up with *two* providers compiled in. rustls 0.23 then
/// refuses to auto-select one and panics ("Could not automatically determine
/// the process-level CryptoProvider") the first time any `ServerConfig`/
/// `ClientConfig` builder runs (#105, #146). A process that installed another
/// default first keeps it (the `Err` is ignored); the process-default test in
/// `tests/tls_kx_group.rs` catches that.
pub fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = hybrid_provider().install_default();
    });
}

/// Default root CA lifetime (2 years), mirroring `HELION_CA_CERT_TTL_DAYS`'s Go default.
pub const DEFAULT_CA_TTL_DAYS: i64 = 730;
/// Default node certificate lifetime, mirroring `HELION_NODE_CERT_TTL_HOURS`'s Go default.
pub const DEFAULT_NODE_TTL_HOURS: i64 = 24;
/// Default operator certificate lifetime, mirroring `HELION_OPERATOR_CERT_TTL_DAYS`'s Go default.
pub const DEFAULT_OPERATOR_TTL_DAYS: i64 = 90;

/// The starting value of [`CA`]'s node certificate lifetime.
fn default_node_ttl() -> RwLock<std::time::Duration> {
    RwLock::new(std::time::Duration::from_secs(
        DEFAULT_NODE_TTL_HOURS as u64 * 3600,
    ))
}

/// A freshly issued certificate and its private key, PEM-encoded.
pub struct IssuedCert {
    pub cert_pem: String,
    pub key_pem: String,
    pub serial: u64,
}

/// The cluster's root certificate authority: an ECDSA P-256 self-signed root,
/// optionally augmented with an ML-DSA-65 signing key for dual-signed node
/// certs (see [`crate::mldsa`]).
pub struct CA {
    params: CertificateParams,
    cert_der: CertificateDer<'static>,
    cert_pem: String,
    key: Option<KeyPair>,
    mldsa: RwLock<Option<Arc<MlDsaKeyPair>>>,
    /// The ML-DSA key the CA cert itself declares in `2.5.29.72`, if any.
    anchor_mldsa: Option<MlDsaPublicKey>,
    /// Whether a certificate without a verified co-signature is refused, set
    /// once by the binary from `HELION_PQC_REQUIRED`; every TLS config this CA
    /// builds and Register read it.
    cosign_policy: RwLock<CosignPolicy>,
    /// Lifetime of the node and coordinator certificates this CA issues. A
    /// field so tests can watch renewal and expiry without waiting a day.
    node_ttl: RwLock<std::time::Duration>,
}

/// What [`CA::from_pem`]'s checks recover from a persisted CA cert and key.
struct Restored {
    params: CertificateParams,
    key: KeyPair,
    cert_der: Vec<u8>,
    anchor: Option<MlDsaPublicKey>,
}

impl CA {
    /// Generates a new self-signed ECDSA P-256 root CA, valid for `ttl` (defaults to
    /// [`DEFAULT_CA_TTL_DAYS`] when `None`).
    pub fn new(ttl: Option<TimeDuration>) -> Result<Self> {
        let key = KeyPair::generate()?;
        let not_before = OffsetDateTime::now_utc();
        let params = root_params(
            not_before,
            not_before + ttl.unwrap_or(TimeDuration::days(DEFAULT_CA_TTL_DAYS)),
        )?;

        let cert = params.self_signed(&key)?;
        let cert_pem = cert.pem();
        Ok(CA {
            params,
            cert_der: cert.der().clone(),
            cert_pem,
            key: Some(key),
            mldsa: RwLock::new(None),
            anchor_mldsa: None,
            cosign_policy: RwLock::new(CosignPolicy::default()),
            node_ttl: default_node_ttl(),
        })
    }

    /// Like [`Self::new`], but the root cert declares a fresh ML-DSA key (at
    /// level `dsa`) in extension `2.5.29.72` and every cert this CA issues
    /// carries an ML-DSA co-signature (see [`crate::cosign`]).
    pub fn new_with_mldsa(ttl: Option<TimeDuration>, dsa: PqcDsa) -> Result<Self> {
        let kp = MlDsaKeyPair::generate_for(dsa)?;
        let public = kp.public_key();
        let key = KeyPair::generate()?;
        let not_before = OffsetDateTime::now_utc();
        let mut params = root_params(
            not_before,
            not_before + ttl.unwrap_or(TimeDuration::days(DEFAULT_CA_TTL_DAYS)),
        )?;
        params
            .custom_extensions
            .push(cosign::alt_public_key_extension(&public));

        let cert = params.self_signed(&key)?;
        let cert_pem = cert.pem();
        Ok(CA {
            params,
            cert_der: cert.der().clone(),
            cert_pem,
            key: Some(key),
            mldsa: RwLock::new(Some(Arc::new(kp))),
            anchor_mldsa: Some(public),
            cosign_policy: RwLock::new(CosignPolicy::default()),
            node_ttl: default_node_ttl(),
        })
    }

    /// Reconstructs a read-only CA (no private key) from a PEM-encoded certificate.
    /// Usable as a trust anchor for TLS verification but cannot sign new certificates
    /// ([`Self::issue_node_cert`] etc. return [`Error::CaReadOnly`]).
    pub fn from_cert_pem(cert_pem: &str) -> Result<Self> {
        let pem_obj = pem::parse(cert_pem).map_err(|e| Error::Pem(e.to_string()))?;
        let anchor_mldsa = cosign::parse_anchor_public_key(pem_obj.contents())?;
        let cert_der = CertificateDer::from(pem_obj.contents().to_vec());
        Ok(CA {
            params: CertificateParams::default(),
            cert_der,
            cert_pem: cert_pem.to_string(),
            key: None,
            mldsa: RwLock::new(None),
            anchor_mldsa,
            cosign_policy: RwLock::new(CosignPolicy::default()),
            node_ttl: default_node_ttl(),
        })
    }

    /// Restores a signing CA from a persisted certificate and private key
    /// (both PEM), so a coordinator restart keeps the same CA and nodes that
    /// loaded the earlier CA cert still verify certs it issues.
    ///
    /// Fails with [`Error::InvalidInput`] when the key's public half does not
    /// match the certificate's. ML-DSA stays disabled, as on a fresh CA.
    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self> {
        let r = Self::restore(cert_pem, key_pem)?;
        Ok(CA {
            params: r.params,
            cert_der: CertificateDer::from(r.cert_der),
            cert_pem: cert_pem.to_string(),
            key: Some(r.key),
            mldsa: RwLock::new(None),
            anchor_mldsa: r.anchor,
            cosign_policy: RwLock::new(CosignPolicy::default()),
            node_ttl: default_node_ttl(),
        })
    }

    /// Restores a signing CA whose cert declares `mldsa`'s public key in
    /// `2.5.29.72`. Fails with [`Error::InvalidInput`] when the cert carries no
    /// such extension or it names a different key or level. Re-signs nothing.
    pub fn from_pem_with_mldsa(
        cert_pem: &str,
        key_pem: &str,
        mldsa: Arc<MlDsaKeyPair>,
    ) -> Result<Self> {
        let mut r = Self::restore(cert_pem, key_pem)?;
        let public = mldsa.public_key();
        match &r.anchor {
            Some(declared)
                if declared.dsa() == public.dsa() && declared.to_bytes() == public.to_bytes() => {}
            Some(_) => {
                return Err(Error::InvalidInput(
                    "CA cert's ML-DSA key (2.5.29.72) does not match the supplied key".into(),
                ))
            }
            None => {
                return Err(Error::InvalidInput(
                    "CA cert carries no ML-DSA key (2.5.29.72)".into(),
                ))
            }
        }
        r.params
            .custom_extensions
            .push(cosign::alt_public_key_extension(&public));
        Ok(CA {
            params: r.params,
            cert_der: CertificateDer::from(r.cert_der),
            cert_pem: cert_pem.to_string(),
            key: Some(r.key),
            mldsa: RwLock::new(Some(mldsa)),
            anchor_mldsa: Some(public),
            cosign_policy: RwLock::new(CosignPolicy::default()),
            node_ttl: default_node_ttl(),
        })
    }

    /// Migration constructor: re-issues a root cert that has no `2.5.29.72`
    /// with the same ECDSA key, subject and validity plus `mldsa`'s public key,
    /// so every cert the old root chained still chains. A cert that already
    /// declares an ML-DSA key is an error (a declared key is never replaced).
    pub fn reissue_with_mldsa(
        cert_pem: &str,
        key_pem: &str,
        mldsa: Arc<MlDsaKeyPair>,
    ) -> Result<Self> {
        let mut r = Self::restore(cert_pem, key_pem)?;
        if r.anchor.is_some() {
            return Err(Error::InvalidInput(
                "CA cert already declares an ML-DSA key (2.5.29.72)".into(),
            ));
        }
        let public = mldsa.public_key();
        r.params.custom_extensions = vec![cosign::alt_public_key_extension(&public)];
        let cert = r.params.self_signed(&r.key)?;
        Ok(CA {
            params: r.params,
            cert_der: cert.der().clone(),
            cert_pem: cert.pem(),
            key: Some(r.key),
            mldsa: RwLock::new(Some(mldsa)),
            anchor_mldsa: Some(public),
            cosign_policy: RwLock::new(CosignPolicy::default()),
            node_ttl: default_node_ttl(),
        })
    }

    /// The checks and rebuilt params shared by the `from_pem*` constructors.
    fn restore(cert_pem: &str, key_pem: &str) -> Result<Restored> {
        use x509_parser::prelude::FromDer;

        let key = KeyPair::from_pem(key_pem)?;
        let pem_obj = pem::parse(cert_pem).map_err(|e| Error::Pem(e.to_string()))?;
        let (_, cert) = x509_parser::certificate::X509Certificate::from_der(pem_obj.contents())
            .map_err(|e| Error::InvalidInput(format!("parse CA cert DER: {e}")))?;

        let validity = cert.validity();
        let not_before = OffsetDateTime::from_unix_timestamp(validity.not_before.timestamp())
            .map_err(|e| Error::InvalidInput(format!("CA cert not_before: {e}")))?;
        let not_after = OffsetDateTime::from_unix_timestamp(validity.not_after.timestamp())
            .map_err(|e| Error::InvalidInput(format!("CA cert not_after: {e}")))?;
        let mut params = root_params(not_before, not_after)?;
        // Leaf and CRL Authority Key Identifiers must name the SKI of the cert
        // actually served, however it was derived, so take it from that cert.
        let ski = cert
            .iter_extensions()
            .find_map(|ext| match ext.parsed_extension() {
                x509_parser::extensions::ParsedExtension::SubjectKeyIdentifier(id) => {
                    Some(id.0.to_vec())
                }
                _ => None,
            });
        if let Some(ski) = ski {
            params.key_identifier_method = rcgen::KeyIdMethod::PreSpecified(ski);
        }

        // Compare SubjectPublicKeyInfo DER on both sides: re-sign a probe with
        // the key and compare its SPKI to the persisted cert's, independent of
        // how rcgen exports a key.
        let probe = params.self_signed(&key)?;
        let (_, probe_cert) = x509_parser::certificate::X509Certificate::from_der(probe.der())
            .map_err(|e| Error::InvalidInput(format!("parse CA probe DER: {e}")))?;
        if probe_cert.public_key().raw != cert.public_key().raw {
            return Err(Error::InvalidInput(
                "persisted CA key does not match CA cert".into(),
            ));
        }
        // The probe's subject is the DN `root_params` rebuilds, which `Issuer`
        // uses as the issuer of every cert this CA signs; if it drifted from
        // the persisted cert's, issued certs would not chain to it.
        if probe_cert.subject().as_raw() != cert.subject().as_raw() {
            return Err(Error::InvalidInput(
                "persisted CA cert subject does not match the CA's root DN".into(),
            ));
        }

        let anchor = cosign::parse_anchor_public_key(pem_obj.contents())?;
        Ok(Restored {
            params,
            key,
            cert_der: pem_obj.contents().to_vec(),
            anchor,
        })
    }

    /// The CA private key as PEM, or `None` for a [`Self::from_cert_pem`] CA.
    /// The caller must store it sealed, never in a world-readable file.
    pub fn key_pem(&self) -> Option<String> {
        self.key.as_ref().map(|k| k.serialize_pem())
    }

    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    pub fn cert_der(&self) -> &CertificateDer<'static> {
        &self.cert_der
    }

    /// Sets the lifetime of the node and coordinator certificates issued from now on.
    /// The default is [`DEFAULT_NODE_TTL_HOURS`]; tests shorten it to see renewal and expiry.
    pub fn set_node_cert_ttl(&self, ttl: std::time::Duration) {
        *self.node_ttl.write().expect("node ttl lock") = ttl;
    }

    fn issuer(&self) -> Result<Issuer<'_, &KeyPair>> {
        let key = self.key.as_ref().ok_or(Error::CaReadOnly)?;
        Ok(Issuer::new(self.params.clone(), key))
    }

    /// Signs a new ECDSA P-256 certificate for a node. `node_id` becomes both the
    /// Subject CommonName and a DNS SAN; `localhost`/loopback IPs are included for
    /// local development, mirroring the Go `IssueNodeCert` defaults.
    pub fn issue_node_cert(&self, node_id: &str, extra_sans: &[String]) -> Result<IssuedCert> {
        let issuer = self.issuer()?;
        let node_key = KeyPair::generate()?;

        let mut san_strings = vec![node_id.to_string(), "localhost".to_string()];
        san_strings.extend_from_slice(extra_sans);

        let mut params = CertificateParams::new(san_strings)?;
        params.subject_alt_names.push(SanType::IpAddress(
            "127.0.0.1".parse::<IpAddr>().expect("valid loopback IPv4"),
        ));
        params.subject_alt_names.push(SanType::IpAddress(
            "::1".parse::<IpAddr>().expect("valid loopback IPv6"),
        ));
        let mut dn = DistinguishedName::new();
        dn.push(DnType::OrganizationName, "Helion Cluster");
        dn.push(DnType::CommonName, node_id);
        params.distinguished_name = dn;

        let serial = fresh_serial();
        params.serial_number = Some(serial.into());
        params.not_before = OffsetDateTime::now_utc();
        params.not_after = params.not_before + *self.node_ttl.read().expect("node ttl lock");
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ClientAuth,
            ExtendedKeyUsagePurpose::ServerAuth,
        ];

        let cert = self.sign_with_cosign(params, &node_key, &issuer)?;

        Ok(IssuedCert {
            cert_pem: cert.pem(),
            key_pem: node_key.serialize_pem(),
            serial,
        })
    }

    /// Signs a client-auth-only ECDSA P-256 certificate for a dashboard operator
    /// (no DNS/IP SANs; `cn` is the operator's identity, used verbatim as the
    /// Subject CommonName). Mirrors the Go `IssueOperatorCert` TTL-capping rule:
    /// the cert is never issued to outlive the CA itself.
    pub fn issue_operator_cert(&self, cn: &str, ttl: Option<TimeDuration>) -> Result<IssuedCert> {
        if cn.is_empty() || cn.contains('\0') {
            return Err(Error::InvalidInput(
                "operator CommonName must be non-empty and NUL-free".into(),
            ));
        }
        let issuer = self.issuer()?;
        let op_key = KeyPair::generate()?;

        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::OrganizationName, "Helion Cluster");
        dn.push(DnType::OrganizationalUnitName, "Operators");
        dn.push(DnType::CommonName, cn);
        params.distinguished_name = dn;

        let serial = fresh_serial();
        params.serial_number = Some(serial.into());

        let not_before = OffsetDateTime::now_utc();
        let mut ttl = ttl.unwrap_or(TimeDuration::days(DEFAULT_OPERATOR_TTL_DAYS));
        let ca_remaining = self.params.not_after - not_before;
        if ttl > ca_remaining {
            ttl = ca_remaining;
        }
        if ttl <= TimeDuration::ZERO {
            return Err(Error::InvalidInput(
                "CA cert is expired; re-issue CA before minting operator certs".into(),
            ));
        }
        params.not_before = not_before;
        params.not_after = not_before + ttl;
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];

        let cert = self.sign_with_cosign(params, &op_key, &issuer)?;
        Ok(IssuedCert {
            cert_pem: cert.pem(),
            key_pem: op_key.serialize_pem(),
            serial,
        })
    }

    /// Signs `params` for `key` with the CA's ECDSA key. When the CA holds an
    /// ML-DSA pair the leaf also carries the co-signature extensions
    /// (`2.5.29.73` / `2.5.29.74`, see [`crate::cosign`]): pass 1 signs with
    /// `2.5.29.73` to fix the TBS, the ML-DSA signature is taken over that TBS,
    /// and pass 2 adds `2.5.29.74` last. A cert whose co-signature would not
    /// verify is never returned.
    fn sign_with_cosign(
        &self,
        mut params: CertificateParams,
        key: &KeyPair,
        issuer: &Issuer<'_, &KeyPair>,
    ) -> Result<rcgen::Certificate> {
        use x509_parser::prelude::FromDer;

        // Strict verifiers (Python 3.13's default) refuse a leaf without one.
        params.use_authority_key_identifier_extension = true;
        let held = self.mldsa.read().expect("mldsa lock").as_ref().cloned();
        let Some(kp) = held else {
            return Ok(params.signed_by(key, issuer)?);
        };

        let mut pass1 = params;
        pass1
            .custom_extensions
            .push(cosign::alt_signature_algorithm_extension(kp.dsa()));
        let cert1 = pass1.signed_by(key, issuer)?;
        let (_, parsed1) = x509_parser::certificate::X509Certificate::from_der(cert1.der())
            .map_err(|e| Error::InvalidInput(format!("parse co-signed cert DER: {e}")))?;
        let tbs1: &[u8] = AsRef::<[u8]>::as_ref(&parsed1.tbs_certificate);

        let sig = kp.sign(tbs1)?;

        let mut pass2 = pass1;
        pass2
            .custom_extensions
            .push(cosign::alt_signature_value_extension(&sig));
        let cert2 = pass2.signed_by(key, issuer)?;

        let spliced = cosign::tbs_without_alt_signature(cert2.der())?;
        if spliced.as_slice() != tbs1 || kp.public_key().verify(tbs1, &sig).is_err() {
            return Err(Error::InvalidInput("co-signature self-check failed".into()));
        }
        Ok(cert2)
    }

    /// Checks a leaf cert's ML-DSA co-signature against this CA's ML-DSA key:
    /// the held pair's public key, else the key the CA cert declares. Errors
    /// when the CA has neither.
    pub fn verify_cosign(&self, cert_der: &[u8]) -> Result<cosign::LeafCosign> {
        let anchor = self
            .mldsa_public_key()
            .ok_or_else(|| Error::InvalidInput("CA has no ML-DSA key".into()))?;
        cosign::verify_leaf(cert_der, &anchor)
    }

    /// The ML-DSA keypair this CA holds, if any.
    pub fn mldsa_keypair(&self) -> Option<Arc<MlDsaKeyPair>> {
        self.mldsa.read().expect("mldsa lock").as_ref().cloned()
    }

    /// Sets the co-signature policy every TLS config this CA builds afterwards,
    /// and Register, read. Call it before the first config is built.
    pub fn set_cosign_policy(&self, policy: CosignPolicy) {
        *self.cosign_policy.write().expect("cosign policy lock") = policy;
    }

    /// The current co-signature policy (a clone sharing its once-per-serial memory).
    pub fn cosign_policy(&self) -> CosignPolicy {
        self.cosign_policy
            .read()
            .expect("cosign policy lock")
            .clone()
    }

    /// The CA's ML-DSA public key: the held pair's, else the one the CA cert
    /// declares in `2.5.29.72`.
    pub fn mldsa_public_key(&self) -> Option<crate::mldsa::MlDsaPublicKey> {
        self.mldsa
            .read()
            .expect("mldsa lock")
            .as_ref()
            .map(|kp| kp.public_key())
            .or_else(|| self.anchor_mldsa.clone())
    }

    /// Checks the ML-DSA co-signature embedded in a presented node cert
    /// (`2.5.29.73` / `.74`) under this CA's own key, at Register-RPC time. A
    /// co-signature that is present and wrong is refused; one that is absent
    /// is refused only when the policy is `required`
    /// (see [`cosign_tls::judge`]).
    pub fn verify_node_cert_mldsa_der(&self, cert_der: &[u8]) -> Result<()> {
        cosign_tls::judge(
            "register",
            self.mldsa_public_key().as_ref(),
            cert_der,
            &self.cosign_policy(),
        )
    }

    /// Checks a certificate this CA just issued, read from its PEM, before it
    /// replaces a working one (renewal): the same decision as at Register.
    pub fn check_issued_pem(&self, cert_pem: &str) -> Result<()> {
        cosign_tls::judge_pem(
            "renewal",
            self.mldsa_public_key().as_ref(),
            cert_pem,
            &self.cosign_policy(),
        )
    }

    /// Returns a rustls `ServerConfig` for the coordinator, presenting `cert_pem`/`key_pem`
    /// and requiring (and verifying) a client certificate signed by this CA.
    pub fn server_tls_config(&self, cert_pem: &str, key_pem: &str) -> Result<rustls::ServerConfig> {
        self.server_tls_config_with_client_auth(cert_pem, key_pem, true)
    }

    /// Like [`Self::server_tls_config`], but `require_client_cert` controls
    /// whether a cert-less handshake is refused at the TLS layer
    /// (`true`, the gRPC node-listener shape) or merely verifies-if-given
    /// (`false`) — the shape feature 27's REST client-cert tiers need: both
    /// `warn` and `on` set `ClientAuth::optional` at this layer so
    /// `/healthz`/`/readyz` and cert-less bearer-token callers keep
    /// working, and the enforcement decision (401 in `on`, audit-only in
    /// `warn`) happens above, at the HTTP layer, mirroring Go's
    /// `clientCertMiddleware` doc comment on why TLS-level `ClientAuth` and
    /// app-level tier enforcement are deliberately two different gates.
    pub fn server_tls_config_with_client_auth(
        &self,
        cert_pem: &str,
        key_pem: &str,
        require_client_cert: bool,
    ) -> Result<rustls::ServerConfig> {
        ensure_crypto_provider();
        let cert_chain = parse_cert_chain(cert_pem)?;
        let key = parse_private_key(key_pem)?;

        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.cert_der.clone())?;
        let mut builder = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots));
        if !require_client_cert {
            builder = builder.allow_unauthenticated();
        }
        let verifier = builder.build()?;
        // The ECDSA chain stays rustls's; the wrapper adds the ML-DSA
        // co-signature check under this CA's own key.
        let verifier = cosign_tls::wrap_client_verifier(
            verifier,
            self.mldsa_public_key(),
            self.cosign_policy(),
        )?;

        let cfg = rustls::ServerConfig::builder_with_protocol_versions(TLS13_ONLY)
            .with_client_cert_verifier(verifier)
            .with_single_cert(cert_chain, key)?;
        Ok(cfg)
    }

    /// Returns a rustls `ClientConfig` for a node agent, presenting `cert_pem`/`key_pem`
    /// and verifying the coordinator's server certificate against this CA.
    pub fn node_tls_config(&self, cert_pem: &str, key_pem: &str) -> Result<rustls::ClientConfig> {
        ensure_crypto_provider();
        let cert_chain = parse_cert_chain(cert_pem)?;
        let key = parse_private_key(key_pem)?;

        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.cert_der.clone())?;
        let inner: Arc<dyn rustls::client::danger::ServerCertVerifier> =
            rustls::client::WebPkiServerVerifier::builder(Arc::new(roots)).build()?;
        let verifier =
            cosign_tls::wrap_server_verifier(inner, self.mldsa_public_key(), self.cosign_policy())?;

        let cfg = rustls::ClientConfig::builder_with_protocol_versions(TLS13_ONLY)
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(cert_chain, key)?;
        Ok(cfg)
    }

    /// Emits a PEM-encoded X.509 CRL signed by this CA's key, revoking the
    /// given serials. `next_update` is the advertised validity window —
    /// callers typically pass `OffsetDateTime::now_utc() + Duration::hours(24)`.
    pub fn create_crl_pem(
        &self,
        revoked: &[(u64, OffsetDateTime)],
        next_update: OffsetDateTime,
    ) -> Result<String> {
        let issuer = self.issuer()?;
        let now = OffsetDateTime::now_utc();
        if next_update <= now {
            return Err(Error::InvalidInput(
                "create_crl_pem: next_update is in the past".into(),
            ));
        }

        let revoked_certs = revoked
            .iter()
            .map(|(serial, revoked_at)| rcgen::RevokedCertParams {
                serial_number: (*serial).into(),
                revocation_time: *revoked_at,
                reason_code: None,
                invalidity_date: None,
            })
            .collect();

        let crl_params = rcgen::CertificateRevocationListParams {
            this_update: now,
            next_update,
            crl_number: fresh_serial().into(),
            issuing_distribution_point: None,
            revoked_certs,
            key_identifier_method: self.params.key_identifier_method.clone(),
        };
        let crl = crl_params.signed_by(&issuer)?;
        Ok(crl.pem()?)
    }
}

/// Params of the root CA cert, shared by [`CA::new`] and [`CA::from_pem`].
/// rcgen's `Issuer::new(params, key)` takes the issuer DN from these params,
/// so a restored CA must rebuild the same DN or the certs it issues will not
/// chain to the persisted cert.
fn root_params(not_before: OffsetDateTime, not_after: OffsetDateTime) -> Result<CertificateParams> {
    let mut params = CertificateParams::new(vec!["helion-ca".to_string()])?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "Helion Cluster");
    dn.push(DnType::CommonName, "Helion Root CA");
    params.distinguished_name = dn;
    params.not_before = not_before;
    params.not_after = not_after;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    Ok(params)
}

fn fresh_serial() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos() as u64
}

/// Protocol versions every Helion rustls config offers: TLS 1.3 only, because
/// hybrid ML-KEM exists only in TLS 1.3 and tonic cannot restrict versions (#204).
pub static TLS13_ONLY: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// A TLS 1.3-only client config trusting `ca_pem`, presenting `identity`
/// (`(cert_pem, key_pem)`) when given and no client certificate otherwise.
/// ALPN is left to the caller. The server certificate must also carry a
/// co-signature that verifies under the ML-DSA key `ca_pem` declares, or
/// satisfy `policy` where it has none (see [`cosign_tls::judge`]).
pub fn tls13_client_config(
    ca_pem: &str,
    identity: Option<(&str, &str)>,
    policy: &CosignPolicy,
) -> Result<rustls::ClientConfig> {
    ensure_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    for cert in parse_cert_chain(ca_pem)? {
        roots.add(cert)?;
    }
    let anchor = cosign_tls::anchor_from_ca_pem(ca_pem)?;
    let inner: Arc<dyn rustls::client::danger::ServerCertVerifier> =
        rustls::client::WebPkiServerVerifier::builder(Arc::new(roots)).build()?;
    let verifier = cosign_tls::wrap_server_verifier(inner, anchor, policy.clone())?;
    let builder = rustls::ClientConfig::builder_with_protocol_versions(TLS13_ONLY)
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let cfg = match identity {
        Some((cert_pem, key_pem)) => builder
            .with_client_auth_cert(parse_cert_chain(cert_pem)?, parse_private_key(key_pem)?)?,
        None => builder.with_no_client_auth(),
    };
    Ok(cfg)
}

fn parse_cert_chain(pem_str: &str) -> Result<Vec<CertificateDer<'static>>> {
    let mut out = Vec::new();
    for pem_obj in pem::parse_many(pem_str).map_err(|e| Error::Pem(e.to_string()))? {
        out.push(CertificateDer::from(pem_obj.contents().to_vec()));
    }
    Ok(out)
}

fn parse_private_key(pem_str: &str) -> Result<PrivateKeyDer<'static>> {
    let pem_obj = pem::parse(pem_str).map_err(|e| Error::Pem(e.to_string()))?;
    Ok(PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
        pem_obj.contents().to_vec(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ca_has_cert_and_pem() {
        let ca = CA::new(None).unwrap();
        assert!(!ca.cert_pem().is_empty());
        assert!(!ca.cert_der().is_empty());
    }

    #[test]
    fn issue_node_cert_returns_pem_pair() {
        let ca = CA::new(None).unwrap();
        let issued = ca.issue_node_cert("node-1", &[]).unwrap();
        assert!(!issued.cert_pem.is_empty());
        assert!(!issued.key_pem.is_empty());
    }

    #[test]
    fn issue_node_cert_different_nodes_different_certs() {
        let ca = CA::new(None).unwrap();
        let a = ca.issue_node_cert("node-a", &[]).unwrap();
        let b = ca.issue_node_cert("node-b", &[]).unwrap();
        assert_ne!(a.cert_pem, b.cert_pem);
    }

    #[test]
    fn server_and_node_tls_configs_build() {
        let ca = CA::new(None).unwrap();
        let node = ca.issue_node_cert("coord", &[]).unwrap();
        ca.server_tls_config(&node.cert_pem, &node.key_pem).unwrap();
        ca.node_tls_config(&node.cert_pem, &node.key_pem).unwrap();
    }

    #[test]
    fn server_tls_config_optional_client_auth_builds() {
        let ca = CA::new(None).unwrap();
        let node = ca.issue_node_cert("coord", &[]).unwrap();
        ca.server_tls_config_with_client_auth(&node.cert_pem, &node.key_pem, false)
            .unwrap();
    }

    #[test]
    fn from_cert_pem_is_read_only() {
        let ca = CA::new(None).unwrap();
        let readonly = CA::from_cert_pem(ca.cert_pem()).unwrap();
        assert_eq!(readonly.cert_der(), ca.cert_der());
        assert!(matches!(
            readonly.issue_node_cert("node-1", &[]),
            Err(Error::CaReadOnly)
        ));
    }

    #[test]
    fn issue_operator_cert_rejects_empty_or_nul_cn() {
        let ca = CA::new(None).unwrap();
        assert!(matches!(
            ca.issue_operator_cert("", None),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            ca.issue_operator_cert("a\0b", None),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn issue_operator_cert_caps_ttl_to_ca_remaining() {
        let ca = CA::new(Some(TimeDuration::days(1))).unwrap();
        // Requesting a longer TTL than the CA has left should silently cap,
        // not error or outlive the CA — mirrors the Go `IssueOperatorCert` rule.
        let issued = ca
            .issue_operator_cert("alice@ops", Some(TimeDuration::days(90)))
            .unwrap();
        assert!(!issued.cert_pem.is_empty());
    }

    #[test]
    fn mldsa_dual_signing_round_trips() {
        let ca = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
        assert!(ca.mldsa_public_key().is_some());

        let issued = ca.issue_node_cert("node-mldsa", &[]).unwrap();
        let pem_obj = pem::parse(&issued.cert_pem).unwrap();
        ca.verify_node_cert_mldsa_der(pem_obj.contents()).unwrap();
    }

    #[test]
    fn mldsa_verify_fails_for_tampered_cert() {
        let ca = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
        let issued = ca.issue_node_cert("node-mldsa", &[]).unwrap();
        let mut tampered = pem::parse(&issued.cert_pem).unwrap().contents().to_vec();
        tampered[0] ^= 0xFF;
        assert!(ca.verify_node_cert_mldsa_der(&tampered).is_err());
    }

    #[test]
    fn mldsa_verify_is_noop_when_disabled() {
        let ca = CA::new(None).unwrap();
        let issued = ca.issue_node_cert("node-1", &[]).unwrap();
        let pem_obj = pem::parse(&issued.cert_pem).unwrap();
        ca.verify_node_cert_mldsa_der(pem_obj.contents()).unwrap();
    }

    #[test]
    fn mldsa_verify_der_rejects_malformed_der() {
        let ca = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
        assert!(ca.verify_node_cert_mldsa_der(b"not a certificate").is_err());
    }

    #[test]
    fn create_crl_pem_lists_revoked_serial() {
        let ca = CA::new(None).unwrap();
        let issued = ca.issue_node_cert("node-1", &[]).unwrap();
        let crl_pem = ca
            .create_crl_pem(
                &[(issued.serial, OffsetDateTime::now_utc())],
                OffsetDateTime::now_utc() + TimeDuration::hours(24),
            )
            .unwrap();
        assert!(crl_pem.contains("X509 CRL"));
    }

    #[test]
    fn create_crl_pem_rejects_past_next_update() {
        let ca = CA::new(None).unwrap();
        let err = ca
            .create_crl_pem(&[], OffsetDateTime::now_utc() - TimeDuration::hours(1))
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    fn handshake(
        client_cfg: rustls::ClientConfig,
        server_cfg: rustls::ServerConfig,
        server_name: &str,
    ) -> std::result::Result<(), rustls::Error> {
        let mut client: rustls::Connection = rustls::ClientConnection::new(
            Arc::new(client_cfg),
            rustls::pki_types::ServerName::try_from(server_name.to_string()).unwrap(),
        )?
        .into();
        let mut server: rustls::Connection =
            rustls::ServerConnection::new(Arc::new(server_cfg))?.into();

        fn pump(
            from: &mut rustls::Connection,
            to: &mut rustls::Connection,
        ) -> std::result::Result<(), rustls::Error> {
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

        for _ in 0..16 {
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok(());
            }
            pump(&mut client, &mut server)?;
            pump(&mut server, &mut client)?;
        }
        Err(rustls::Error::General("handshake did not complete".into()))
    }

    #[test]
    fn from_pem_restores_a_ca_that_chains_to_the_original() {
        ensure_crypto_provider();
        let a = CA::new(None).unwrap();
        let b = CA::from_pem(a.cert_pem(), &a.key_pem().unwrap()).unwrap();
        assert_eq!(b.cert_pem(), a.cert_pem());
        assert_eq!(b.cert_der(), a.cert_der());

        let srv = b.issue_node_cert("coordinator-test", &[]).unwrap();
        let cli = a.issue_node_cert("node-x", &[]).unwrap();
        handshake(
            a.node_tls_config(&cli.cert_pem, &cli.key_pem).unwrap(),
            b.server_tls_config(&srv.cert_pem, &srv.key_pem).unwrap(),
            "coordinator-test",
        )
        .unwrap();

        let srv = a.issue_node_cert("coordinator-test", &[]).unwrap();
        let cli = b.issue_node_cert("node-x", &[]).unwrap();
        handshake(
            b.node_tls_config(&cli.cert_pem, &cli.key_pem).unwrap(),
            a.server_tls_config(&srv.cert_pem, &srv.key_pem).unwrap(),
            "coordinator-test",
        )
        .unwrap();

        // Baseline: a server cert from an unrelated CA must be rejected.
        let other = CA::new(None).unwrap();
        let srv = other.issue_node_cert("coordinator-test", &[]).unwrap();
        let cli = a.issue_node_cert("node-x", &[]).unwrap();
        assert!(handshake(
            a.node_tls_config(&cli.cert_pem, &cli.key_pem).unwrap(),
            other
                .server_tls_config(&srv.cert_pem, &srv.key_pem)
                .unwrap(),
            "coordinator-test",
        )
        .is_err());
    }

    #[test]
    fn from_pem_rejects_a_key_that_does_not_match_the_cert() {
        let a = CA::new(None).unwrap();
        let b = CA::new(None).unwrap();
        match CA::from_pem(a.cert_pem(), &b.key_pem().unwrap()) {
            Err(Error::InvalidInput(m)) => assert!(m.contains("key does not match"), "{m}"),
            _ => panic!("expected InvalidInput for a mismatched key"),
        }
    }

    #[test]
    fn from_pem_rejects_a_cert_with_a_foreign_subject() {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec!["helion-ca".to_string()]).unwrap();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "Some Other CA");
        p.distinguished_name = dn;
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let cert = p.self_signed(&key).unwrap();
        match CA::from_pem(&cert.pem(), &key.serialize_pem()) {
            Err(Error::InvalidInput(m)) => assert!(m.contains("subject"), "{m}"),
            _ => panic!("expected InvalidInput for a foreign subject"),
        }
    }

    #[test]
    fn from_pem_rejects_a_malformed_key_pem() {
        let a = CA::new(None).unwrap();
        assert!(matches!(
            CA::from_pem(a.cert_pem(), "not a pem"),
            Err(Error::Cert(_))
        ));
    }

    #[test]
    fn from_pem_rejects_a_malformed_cert_pem() {
        let a = CA::new(None).unwrap();
        assert!(matches!(
            CA::from_pem("not a pem", &a.key_pem().unwrap()),
            Err(Error::Pem(_))
        ));
    }

    #[test]
    fn key_pem_is_none_for_a_read_only_ca() {
        let a = CA::new(None).unwrap();
        assert!(CA::from_cert_pem(a.cert_pem()).unwrap().key_pem().is_none());
        assert!(a.key_pem().unwrap().contains("PRIVATE KEY"));
    }

    /// (Subject Key Identifier, Authority Key Identifier keyIdentifier) of a cert.
    fn key_ids(der: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        use x509_parser::extensions::ParsedExtension;
        use x509_parser::prelude::FromDer;

        let (_, cert) = x509_parser::certificate::X509Certificate::from_der(der).unwrap();
        let (mut ski, mut aki) = (None, None);
        for ext in cert.iter_extensions() {
            match ext.parsed_extension() {
                ParsedExtension::SubjectKeyIdentifier(id) => ski = Some(id.0.to_vec()),
                ParsedExtension::AuthorityKeyIdentifier(id) => {
                    aki = id.key_identifier.as_ref().map(|k| k.0.to_vec())
                }
                _ => {}
            }
        }
        (ski, aki)
    }

    fn pem_der(pem_str: &str) -> Vec<u8> {
        pem::parse(pem_str).unwrap().contents().to_vec()
    }

    #[test]
    fn issued_certs_carry_the_cas_key_identifier() {
        let kp = || Arc::new(MlDsaKeyPair::generate_for(PqcDsa::MlDsa65).unwrap());
        let plain = CA::new(None).unwrap();
        let pq = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
        let (plain_key, pq_key) = (plain.key_pem().unwrap(), pq.key_pem().unwrap());
        let restored = CA::from_pem(plain.cert_pem(), &plain_key).unwrap();
        let restored_pq =
            CA::from_pem_with_mldsa(pq.cert_pem(), &pq_key, pq.mldsa_keypair().unwrap()).unwrap();
        let reissued = CA::reissue_with_mldsa(plain.cert_pem(), &plain_key, kp()).unwrap();

        let plain_ski = key_ids(plain.cert_der()).0;
        let pq_ski = key_ids(pq.cert_der()).0;
        for (name, ca, original_ski) in [
            ("new", &plain, &plain_ski),
            ("new_with_mldsa", &pq, &pq_ski),
            ("from_pem", &restored, &plain_ski),
            ("from_pem_with_mldsa", &restored_pq, &pq_ski),
            ("reissue_with_mldsa", &reissued, &plain_ski),
        ] {
            let ski = key_ids(ca.cert_der()).0;
            assert!(ski.is_some(), "{name}: CA has no SKI");
            assert_eq!(&ski, original_ski, "{name}: CA SKI changed");
            let node = ca.issue_node_cert("node-1", &[]).unwrap();
            let op = ca.issue_operator_cert("alice", None).unwrap();
            for issued in [node, op] {
                assert_eq!(key_ids(&pem_der(&issued.cert_pem)).1, ski, "{name}");
                ca.check_issued_pem(&issued.cert_pem).unwrap();
            }
        }
    }

    #[test]
    fn restored_ca_keeps_its_own_key_identifier() {
        use x509_parser::prelude::FromDer;

        let own = vec![7u8; 20];
        let key = KeyPair::generate().unwrap();
        let now = OffsetDateTime::now_utc();
        let mut params = root_params(now, now + TimeDuration::days(1)).unwrap();
        params.key_identifier_method = rcgen::KeyIdMethod::PreSpecified(own.clone());
        let root = params.self_signed(&key).unwrap();

        let ca = CA::from_pem(&root.pem(), &key.serialize_pem()).unwrap();
        let node = ca.issue_node_cert("node-1", &[]).unwrap();
        assert_eq!(key_ids(&pem_der(&node.cert_pem)).1, Some(own.clone()));

        let crl_pem = ca
            .create_crl_pem(&[], OffsetDateTime::now_utc() + TimeDuration::hours(1))
            .unwrap();
        let crl_der = pem_der(&crl_pem);
        let (_, crl) =
            x509_parser::revocation_list::CertificateRevocationList::from_der(&crl_der).unwrap();
        let crl_aki = crl
            .extensions()
            .iter()
            .find_map(|ext| match ext.parsed_extension() {
                x509_parser::extensions::ParsedExtension::AuthorityKeyIdentifier(id) => {
                    id.key_identifier.as_ref().map(|k| k.0.to_vec())
                }
                _ => None,
            });
        assert_eq!(crl_aki, Some(own.clone()));

        let kp = Arc::new(MlDsaKeyPair::generate_for(PqcDsa::MlDsa65).unwrap());
        let reissued = CA::reissue_with_mldsa(&root.pem(), &key.serialize_pem(), kp).unwrap();
        assert_eq!(key_ids(reissued.cert_der()).0, Some(own.clone()));
        let leaf = reissued.issue_node_cert("node-1", &[]).unwrap();
        assert_eq!(key_ids(&pem_der(&leaf.cert_pem)).1, Some(own));
    }
}
