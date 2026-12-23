//! Key exchange the AWS SDK client behind `S3Store` offers, seen by a fake
//! endpoint that only handshakes.
//!
//! The server certificate is made with rcgen rather than `helion-pqcrypto`,
//! whose rustls features would change the client's group list in this build.

use helion_artifacts::{S3Config, S3Store, Store, Uri};
use rustls::crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{NamedGroup, ServerConfig, ServerConnection};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

fn hybrid_only() -> Vec<&'static dyn SupportedKxGroup> {
    vec![aws_lc_rs::kx_group::X25519MLKEM768]
}

fn classical_only() -> Vec<&'static dyn SupportedKxGroup> {
    use aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519};
    vec![X25519, SECP256R1, SECP384R1]
}

/// What the server saw of one client handshake.
struct Seen {
    offered: Vec<NamedGroup>,
    negotiated: Option<NamedGroup>,
    error: Option<rustls::Error>,
}

/// Records the groups the ClientHello offers, then answers with `key`.
#[derive(Debug)]
struct RecordGroups {
    offered: Arc<Mutex<Vec<NamedGroup>>>,
    key: Arc<CertifiedKey>,
}

impl ResolvesServerCert for RecordGroups {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        *self.offered.lock().unwrap() = hello.named_groups().unwrap_or_default().to_vec();
        Some(self.key.clone())
    }
}

/// Drives one server handshake over `sock` with only `kx_groups`.
fn observe(
    sock: &mut TcpStream,
    kx_groups: Vec<&'static dyn SupportedKxGroup>,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Seen {
    let provider = Arc::new(CryptoProvider {
        kx_groups,
        ..aws_lc_rs::default_provider()
    });
    let offered = Arc::new(Mutex::new(Vec::new()));
    let resolver = RecordGroups {
        offered: offered.clone(),
        key: Arc::new(CertifiedKey::from_der(vec![cert], key, &provider).unwrap()),
    };
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    let mut conn = ServerConnection::new(Arc::new(config)).unwrap();
    let mut error = None;
    while conn.is_handshaking() {
        if let Err(e) = conn.complete_io(sock) {
            error = Some(
                *e.into_inner()
                    .expect("a TLS error, not a socket error")
                    .downcast::<rustls::Error>()
                    .expect("a rustls error"),
            );
            break;
        }
    }
    let offered = offered.lock().unwrap().clone();
    Seen {
        offered,
        negotiated: conn.negotiated_key_exchange_group().map(|g| g.name()),
        error,
    }
}

struct Identity {
    cert: CertificateDer<'static>,
    key: Vec<u8>,
    /// Holds the PEM that `SSL_CERT_FILE` points at.
    _roots: tempfile::NamedTempFile,
}

/// The server identity, trusted through `SSL_CERT_FILE` so the handshake can
/// complete. One per process, as the variable is.
fn identity() -> &'static Identity {
    static IDENTITY: OnceLock<Identity> = OnceLock::new();
    IDENTITY.get_or_init(|| {
        let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let mut roots = tempfile::NamedTempFile::new().unwrap();
        roots.write_all(made.cert.pem().as_bytes()).unwrap();
        std::env::set_var("SSL_CERT_FILE", roots.path());
        Identity {
            cert: made.cert.der().clone(),
            key: made.signing_key.serialize_der(),
            _roots: roots,
        }
    })
}

/// Sends one `stat` from `S3Store` to a fake endpoint limited to `kx_groups`.
async fn handshake(kx_groups: Vec<&'static dyn SupportedKxGroup>) -> Seen {
    let identity = identity();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let mut sock = sock.unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let seen = observe(
                &mut sock,
                kx_groups.clone(),
                identity.cert.clone(),
                PrivatePkcs8KeyDer::from(identity.key.clone()).into(),
            );
            // The SDK retries, so keep accepting after the receiver is gone.
            let _ = tx.send(seen);
        }
    });
    let store = S3Store::new(S3Config {
        endpoint: format!("localhost:{port}"),
        bucket: "b".into(),
        region: String::new(),
        access_key: "k".into(),
        secret_key: "s".into(),
        use_ssl: true,
    })
    .await
    .unwrap();
    // Fails either way: the server closes once it has seen the handshake.
    assert!(store.stat(&Uri("s3://b/k".into())).await.is_err());
    rx.recv_timeout(Duration::from_secs(10)).unwrap()
}

#[tokio::test]
async fn s3_offers_x25519mlkem768_first_and_negotiates_it_with_hybrid_only_endpoint() {
    let seen = handshake(hybrid_only()).await;
    assert_eq!(seen.offered.first(), Some(&NamedGroup::X25519MLKEM768));
    assert_eq!(seen.negotiated, Some(NamedGroup::X25519MLKEM768));
    assert_eq!(seen.error, None);
}

#[tokio::test]
async fn s3_falls_back_to_x25519_with_classical_only_endpoint() {
    let seen = handshake(classical_only()).await;
    assert_eq!(seen.negotiated, Some(NamedGroup::X25519));
    assert_eq!(seen.error, None);
}
