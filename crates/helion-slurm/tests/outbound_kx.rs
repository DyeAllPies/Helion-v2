//! Key exchange of the Slurm backend's HTTP client, over a full handshake and
//! request against a stand-in slurmrestd.

use helion_pqcrypto::ca::CA;
use helion_scheduler::backend::ComputeBackend;
use helion_slurm::{SlurmBackend, SlurmConfig, TokenSource};
use rustls::crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{NamedGroup, PeerIncompatible, ServerConfig, ServerConnection};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

fn hybrid_only() -> Vec<&'static dyn SupportedKxGroup> {
    vec![aws_lc_rs::kx_group::X25519MLKEM768]
}

fn classical_only() -> Vec<&'static dyn SupportedKxGroup> {
    use aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519};
    vec![X25519, SECP256R1, SECP384R1]
}

/// What the server saw of one TLS connection.
struct Seen {
    group: Option<NamedGroup>,
    error: Option<rustls::Error>,
}

/// Handshakes, reports, then answers one request with an empty JSON object.
fn serve(config: Arc<ServerConfig>, mut sock: TcpStream, tx: &mpsc::Sender<Seen>) {
    sock.set_read_timeout(Some(WAIT)).unwrap();
    let mut conn = ServerConnection::new(config).unwrap();
    let mut error = None;
    while conn.is_handshaking() {
        if let Err(e) = conn.complete_io(&mut sock) {
            error = e
                .get_ref()
                .and_then(|e| e.downcast_ref::<rustls::Error>())
                .cloned();
            break;
        }
    }
    let group = conn.negotiated_key_exchange_group().map(|g| g.name());
    let failed = conn.is_handshaking();
    let _ = tx.send(Seen { group, error });
    if failed {
        return;
    }
    let mut tls = rustls::Stream::new(&mut conn, &mut sock);
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match tls.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&chunk[..n]),
        }
    }
    let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
    conn.send_close_notify();
    let _ = conn.complete_io(&mut sock);
}

/// A stand-in slurmrestd on loopback limited to `kx_groups`.
fn spawn_server(
    ca: &CA,
    kx_groups: Vec<&'static dyn SupportedKxGroup>,
) -> (u16, mpsc::Receiver<Seen>) {
    let cert = ca.issue_node_cert("localhost-server", &[]).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(CryptoProvider {
        kx_groups,
        ..aws_lc_rs::default_provider()
    }))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from_pem_slice(cert.cert_pem.as_bytes()).unwrap()],
        PrivateKeyDer::from_pem_slice(cert.key_pem.as_bytes()).unwrap(),
    )
    .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            serve(config.clone(), sock.unwrap(), &tx);
        }
    });
    (port, rx)
}

/// Cancels a job on a server limited to `kx_groups`: the client's result and
/// what the server saw of the first connection. With `trust_server` the client
/// gets the server's CA as `ca_file`; without it, `ca_file` is unset.
fn cancel_against(
    strict: bool,
    trust_server: bool,
    kx_groups: Vec<&'static dyn SupportedKxGroup>,
) -> (Result<(), String>, Seen) {
    let ca = CA::new(None).unwrap();
    let (port, seen) = spawn_server(&ca, kx_groups);
    let ca_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(ca_file.path(), ca.cert_pem()).unwrap();
    let cfg = SlurmConfig {
        url: format!("https://localhost:{port}"),
        api_version: "v0.0.40".to_string(),
        user: "helion".to_string(),
        token: TokenSource::Inline("test-token".to_string()),
        backend_name: "slurm".to_string(),
        partition: None,
        accounting: false,
        work_dir: "/tmp".to_string(),
        max_in_flight: 0,
        ca_file: trust_server.then(|| ca_file.path().to_path_buf()),
        stage_dir: None,
        stage_dir_remote: None,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let backend = SlurmBackend::new(cfg, rt.handle().clone(), strict).unwrap();
    let result = backend.cancel("1");
    (result, seen.recv_timeout(WAIT).unwrap())
}

#[test]
fn hybrid_only_slurmrestd_is_reached_in_both_modes() {
    for strict in [false, true] {
        let (result, seen) = cancel_against(strict, true, hybrid_only());
        assert_eq!(result, Ok(()), "strict={strict}");
        assert_eq!(
            seen.group,
            Some(NamedGroup::X25519MLKEM768),
            "strict={strict}"
        );
    }
}

#[test]
fn default_mode_reaches_classical_only_slurmrestd() {
    let (result, seen) = cancel_against(false, true, classical_only());
    assert_eq!(result, Ok(()));
    assert_eq!(seen.group, Some(NamedGroup::X25519));
}

#[test]
fn strict_mode_refuses_classical_only_slurmrestd() {
    let (result, seen) = cancel_against(true, true, classical_only());
    assert!(result.is_err());
    assert_eq!(seen.group, None);
    assert_eq!(
        seen.error,
        Some(rustls::Error::PeerIncompatible(
            PeerIncompatible::NoKxGroupsInCommon
        ))
    );
}

// Without `ca_file` the client trusts only the webpki roots, so it rejects the
// test certificate: these two assert what the server saw.

#[test]
fn default_mode_without_ca_file_offers_x25519_to_classical_only_slurmrestd() {
    let (result, seen) = cancel_against(false, false, classical_only());
    assert!(result.is_err());
    assert_eq!(seen.group, Some(NamedGroup::X25519));
}

#[test]
fn strict_mode_without_ca_file_refuses_classical_only_slurmrestd() {
    let (result, seen) = cancel_against(true, false, classical_only());
    assert!(result.is_err());
    assert_eq!(seen.group, None);
    assert_eq!(
        seen.error,
        Some(rustls::Error::PeerIncompatible(
            PeerIncompatible::NoKxGroupsInCommon
        ))
    );
}
