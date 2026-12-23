//! Key exchange the sqlx Postgres client offers, seen by a fake server that
//! speaks only the SSLRequest preamble and the TLS handshake.

use helion_pqcrypto::ca::CA;
use rustls::crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{NamedGroup, PeerIncompatible, ServerConfig, ServerConnection};
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use sqlx::ConnectOptions;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc, Mutex};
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

/// Connects the sqlx client to a fake Postgres limited to `kx_groups`.
async fn handshake(kx_groups: Vec<&'static dyn SupportedKxGroup>) -> Seen {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let cert = CA::new(None)
        .unwrap()
        .issue_node_cert("localhost-server", &[])
        .unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let mut sock = sock.unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut ssl_request = [0u8; 8];
            sock.read_exact(&mut ssl_request).unwrap();
            sock.write_all(b"S").unwrap();
            let seen = observe(
                &mut sock,
                kx_groups.clone(),
                CertificateDer::from_pem_slice(cert.cert_pem.as_bytes()).unwrap(),
                PrivateKeyDer::from_pem_slice(cert.key_pem.as_bytes()).unwrap(),
            );
            if tx.send(seen).is_err() {
                break;
            }
        }
    });
    // Fails either way: the server closes once it has seen the handshake.
    let connected = PgConnectOptions::new()
        .host("localhost")
        .port(port)
        .username("u")
        .ssl_mode(PgSslMode::Require)
        .connect()
        .await;
    assert!(connected.is_err());
    rx.recv_timeout(Duration::from_secs(10)).unwrap()
}

#[tokio::test]
async fn postgres_prefers_and_negotiates_x25519mlkem768_with_hybrid_only_server() {
    let seen = handshake(hybrid_only()).await;
    assert_eq!(seen.offered.first(), Some(&NamedGroup::X25519MLKEM768));
    assert_eq!(seen.negotiated, Some(NamedGroup::X25519MLKEM768));
    assert_eq!(seen.error, None);
}

#[tokio::test]
async fn postgres_falls_back_to_x25519_with_classical_only_server() {
    let seen = handshake(classical_only()).await;
    assert_eq!(seen.negotiated, Some(NamedGroup::X25519));
    assert_eq!(seen.error, None);
}

#[tokio::test]
async fn postgres_fails_against_a_1024_only_server() {
    let seen = handshake(vec![helion_pqcrypto::tls_kx::SECP384R1MLKEM1024]).await;
    assert_eq!(seen.negotiated, None);
    assert_eq!(
        seen.error,
        Some(rustls::Error::PeerIncompatible(
            PeerIncompatible::NoKxGroupsInCommon
        ))
    );
}
