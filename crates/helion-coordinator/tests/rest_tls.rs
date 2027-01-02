//! The REST listener's TLS, checked against the built binary.

use std::fs::File;
use std::net::{SocketAddr, TcpListener};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use helion_pqcrypto::ca::tls13_client_config;
use helion_pqcrypto::cosign_tls::CosignPolicy;
use tempfile::{tempdir, TempDir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Both the plaintext and the TLS listener messages start with this.
const LISTENING: &str = "HTTP API listening";

/// Kills the child on every path, a panic included.
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Coordinator {
    // Declared first, so the child is killed before its directory goes.
    _child: Guard,
    dir: TempDir,
    addr: SocketAddr,
}

/// Starts the coordinator with TLS on REST and waits until the port accepts.
fn start() -> Coordinator {
    let dir = tempdir().unwrap();
    let tmp = dir.path();
    let log_path = tmp.join("coordinator.log");
    let log = File::create(&log_path).unwrap();
    // The listen message prints the configured address, not the bound one, so
    // the port has to be chosen before the start.
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_helion-coordinator"));
    cmd.env_clear()
        .env("HELION_DB_PATH", tmp.join("db"))
        .env("HELION_TOKEN_FILE", tmp.join("root-token"))
        .env("HELION_CA_FILE", tmp.join("ca.pem"))
        .env("HELION_ARTIFACTS_PATH", tmp.join("artifacts"))
        .env("HELION_GRPC_ADDR", "127.0.0.1:0")
        .env("HELION_HTTP_ADDR", addr.to_string())
        .env("HELION_ROTATE_TOKEN", "false")
        .env("HELION_REST_CLIENT_CERT_REQUIRED", "warn")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    let mut child = Guard(cmd.spawn().unwrap());

    // The message comes before the bind, so the port is tried too.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let exit = child.0.try_wait().unwrap();
        let log = String::from_utf8_lossy(&std::fs::read(&log_path).unwrap()).into_owned();
        assert!(exit.is_none(), "coordinator exited:\n{log}");
        if log.contains(LISTENING) && std::net::TcpStream::connect(addr).is_ok() {
            return Coordinator {
                _child: child,
                dir,
                addr,
            };
        }
        assert!(
            Instant::now() < deadline,
            "coordinator did not listen:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn healthz(addr: SocketAddr) -> String {
    format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
}

#[tokio::test]
async fn rest_serves_healthz_over_tls13() {
    let coordinator = start();
    let addr = coordinator.addr;
    let ca_pem = std::fs::read_to_string(coordinator.dir.path().join("ca.pem")).unwrap();
    let cfg = tls13_client_config(&ca_pem, None, &CosignPolicy::new(false, |_| {})).unwrap();

    let exchange = async {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
            .connect(name, tcp)
            .await
            .unwrap();
        assert_eq!(
            tls.get_ref().1.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
        tls.write_all(healthz(addr).as_bytes()).await.unwrap();
        let mut response = Vec::new();
        // A close without close_notify is an error; the bytes read still count.
        let _ = tls.read_to_end(&mut response).await;
        String::from_utf8_lossy(&response).into_owned()
    };
    let response = tokio::time::timeout(Duration::from_secs(30), exchange)
        .await
        .expect("no response over TLS");

    assert!(response.starts_with("HTTP/1.1 200"), "{response:?}");
}

#[tokio::test]
async fn plaintext_http_to_the_tls_port_gets_no_2xx() {
    let coordinator = start();
    let addr = coordinator.addr;

    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(healthz(addr).as_bytes()).await.unwrap();
    let mut response = Vec::new();
    // A reset is a refusal too, and a listener that answers nothing and holds
    // the connection has served nothing.
    let _ = tokio::time::timeout(Duration::from_secs(15), tcp.read_to_end(&mut response)).await;

    let response = String::from_utf8_lossy(&response);
    assert!(!response.contains("HTTP/1.1 2"), "{response:?}");
}
