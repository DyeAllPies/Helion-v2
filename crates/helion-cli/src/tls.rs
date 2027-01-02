//! The TLS client both programs use, composed from `helion-pqcrypto`'s public
//! pieces: hybrid key exchange and the ML-DSA co-signature rule, as on the
//! other Rust TLS paths. `outbound::client_config_for_ca` is not used because
//! it takes exactly one CA certificate and always enables TLS 1.2.

use std::sync::Arc;
use std::time::Duration;

use helion_pqcrypto::cosign_tls::{self, CosignPolicy};
use helion_pqcrypto::outbound::outbound_provider_for;
use helion_pqcrypto::paramset::{PqcKem, PqcParams};
use helion_pqcrypto::strict::parse_pqc_required;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme, SupportedProtocolVersion};

const NO_CERTS: &str = "no certs parsed from CA PEM";
const MALFORMED: &str = "malformed PEM block in CA PEM";

/// The `HELION_PQC_KEM` and `HELION_PQC_REQUIRED` settings.
#[derive(Debug, Clone, Copy)]
pub struct Pqc {
    pub kem: PqcKem,
    pub required: bool,
}

impl Pqc {
    /// Reads both settings; a value that is not recognised is an error.
    pub fn from_env(env: &dyn Fn(&str) -> String) -> Result<Self, String> {
        let kem = env("HELION_PQC_KEM");
        let required = env("HELION_PQC_REQUIRED");
        Ok(Pqc {
            kem: PqcParams::parse(Some(&kem), None)
                .map_err(|e| e.to_string())?
                .kem,
            required: parse_pqc_required(Some(&required)).map_err(|e| e.to_string())?,
        })
    }

    /// Under `HELION_PQC_REQUIRED` the request is sent only over TLS that is
    /// verified against a named CA: plaintext has no key exchange, and the
    /// system roots or no verification give no ML-DSA key to check.
    pub fn check_strict(
        &self,
        url_is_https: bool,
        insecure_skip_verify: bool,
        ca_file_set: bool,
    ) -> Result<(), String> {
        if !self.required {
            return Ok(());
        }
        if !url_is_https {
            return Err("HELION_PQC_REQUIRED=1: the coordinator URL is not https".into());
        }
        if insecure_skip_verify {
            return Err("HELION_PQC_REQUIRED=1: --insecure-skip-verify is not allowed".into());
        }
        if !ca_file_set {
            return Err("HELION_PQC_REQUIRED=1: HELION_CA_FILE is not set".into());
        }
        Ok(())
    }
}

/// What [`new_client`] builds.
#[derive(Debug, Clone)]
pub struct ClientSpec {
    /// The `HELION_CA_FILE` contents: when `Some`, these roots ONLY are
    /// trusted, so an empty file is refused. `None` trusts the system store.
    pub ca_pem: Option<Vec<u8>>,
    pub insecure_skip_verify: bool,
    pub pqc: Pqc,
    pub versions: &'static [&'static SupportedProtocolVersion],
    /// The one proxy to use; `None` connects directly.
    pub proxy: Option<EnvProxy>,
    /// Limit on connecting, the TLS handshake included.
    pub connect_timeout: Option<Duration>,
    pub user_agent: String,
}

/// A proxy named by the environment, for one URL scheme.
#[derive(Debug, Clone)]
pub struct EnvProxy {
    /// Proxies `https` URLs when set, `http` URLs otherwise.
    pub https: bool,
    pub url: reqwest::Url,
}

/// `helion-<tool>/<version>`; the coordinator records a `helion-` agent as
/// the CLI.
pub fn user_agent(tool: &str) -> String {
    format!("helion-{tool}/{}", env!("CARGO_PKG_VERSION"))
}

/// The HTTP client for `spec`. Redirects are never followed: a 307 or 308
/// would send the request body, which can hold a password, to another host.
pub fn new_client(spec: &ClientSpec) -> Result<reqwest::Client, String> {
    // `no_proxy` first: reqwest's own default also reads `ALL_PROXY` and
    // system settings.
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .use_preconfigured_tls(tls_config(spec)?)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(spec.user_agent.clone());
    if let Some(env) = &spec.proxy {
        let proxy = match env.https {
            true => reqwest::Proxy::https(env.url.clone()),
            false => reqwest::Proxy::http(env.url.clone()),
        }
        .map_err(|e| crate::error_chain(&e))?;
        builder = builder.proxy(proxy);
    }
    if let Some(limit) = spec.connect_timeout {
        builder = builder.connect_timeout(limit);
    }
    builder.build().map_err(|e| crate::error_chain(&e))
}

fn tls_config(spec: &ClientSpec) -> Result<rustls::ClientConfig, String> {
    let provider = Arc::new(outbound_provider_for(spec.pqc.kem, spec.pqc.required));
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(spec.versions)
        .map_err(|e| e.to_string())?;
    let mut config = if spec.insecure_skip_verify {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyServerCert(provider)))
            .with_no_client_auth()
    } else if let Some(ca_pem) = &spec.ca_pem {
        builder
            .dangerous()
            .with_custom_certificate_verifier(ca_verifier(ca_pem, provider, spec.pqc.required)?)
            .with_no_client_auth()
    } else {
        builder
            .with_root_certificates(system_roots())
            .with_no_client_auth()
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// The system trust store, or what `SSL_CERT_FILE` / `SSL_CERT_DIR` name. A
/// store that cannot be read leaves no roots, so every handshake fails.
fn system_roots() -> RootCertStore {
    let native = rustls_native_certs::load_native_certs();
    for err in &native.errors {
        eprintln!("[warn] load system trust store: {err}");
    }
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(native.certs);
    roots
}

/// Verifies against the certificates of `ca_pem` only, then applies the
/// co-signature rule under the ML-DSA key of the FIRST accepted certificate.
fn ca_verifier(
    ca_pem: &[u8],
    provider: Arc<CryptoProvider>,
    required: bool,
) -> Result<Arc<dyn ServerCertVerifier>, String> {
    // One block that does not decode refuses the file: which roots the operator
    // meant to trust is then unknown.
    let blocks = pem::parse_many(ca_pem).map_err(|_| MALFORMED.to_string())?;
    let mut roots = RootCertStore::empty();
    let mut accepted = String::new();
    for block in blocks.into_iter().filter(|b| b.tag() == "CERTIFICATE") {
        let der = block.into_contents();
        // A certificate rustls rejects is skipped, as Go's pool does.
        if roots.add(CertificateDer::from(der.as_slice())).is_ok() {
            accepted.push_str(&pem::encode(&pem::Pem::new("CERTIFICATE", der)));
        }
    }
    if accepted.is_empty() {
        return Err(NO_CERTS.to_string());
    }
    let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
        .build()
        .map_err(|e| e.to_string())?;
    let anchor = cosign_tls::anchor_from_ca_pem(&accepted).map_err(|e| e.to_string())?;
    let policy = CosignPolicy::new(required, |event| eprintln!("[warn] {event}"));
    cosign_tls::wrap_server_verifier(inner, anchor, policy).map_err(|e| e.to_string())
}

/// `--insecure-skip-verify`: accepts any chain, but the handshake signature
/// must still match the certificate presented.
#[derive(Debug)]
struct AnyServerCert(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
