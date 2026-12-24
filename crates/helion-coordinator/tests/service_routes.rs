//! The service routes, checked against the built binary: only the assembled
//! router shows the full paths the dashboard and the end-to-end script request.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::tempdir;

/// Both the plaintext and the TLS listener messages start with this.
const LISTENING: &str = "HTTP API listening";

const NO_SERVICE: &str = "no live service for this job";

/// Kills the child on every path, a panic included.
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Returns the status code and the whole response to an authenticated GET.
fn get(addr: &str, token: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\
         Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {response:?}"));
    (status, response)
}

#[test]
fn service_lookup_is_served_under_api() {
    let dir = tempdir().unwrap();
    let tmp = dir.path();
    let log_path = tmp.join("coordinator.log");
    let log = File::create(&log_path).unwrap();
    // The listen message prints the configured address, not the bound one, so
    // the port has to be chosen before the start.
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let child = Command::new(env!("CARGO_BIN_EXE_helion-coordinator"))
        .env_clear()
        .env("HELION_DB_PATH", tmp.join("db"))
        .env("HELION_TOKEN_FILE", tmp.join("root-token"))
        .env("HELION_CA_FILE", tmp.join("ca.pem"))
        .env("HELION_ARTIFACTS_PATH", tmp.join("artifacts"))
        .env("HELION_GRPC_ADDR", "127.0.0.1:0")
        .env("HELION_HTTP_ADDR", &addr)
        .env("HELION_ROTATE_TOKEN", "false")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let mut child = Guard(child);

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        // Exit is read before the log, so an exited child's log is complete.
        let exit = child.0.try_wait().unwrap();
        let log = String::from_utf8_lossy(&std::fs::read(&log_path).unwrap()).into_owned();
        assert!(exit.is_none(), "coordinator exited:\n{log}");
        if log.contains(LISTENING) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "coordinator did not listen:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let token = std::fs::read_to_string(tmp.join("root-token")).unwrap();
    let token = token.trim();

    let (status, response) = get(&addr, token, "/api/services");
    assert_eq!(status, 200, "{response}");
    assert!(
        response.contains(r#"{"services":[],"total":0}"#),
        "{response}"
    );

    for path in ["/api/services/nope", "/api/services/wf-1/leaf"] {
        let (status, response) = get(&addr, token, path);
        assert_eq!(status, 404, "{path}: {response}");
        assert!(response.contains(NO_SERVICE), "{path}: {response}");
    }

    let (status, response) = get(&addr, token, "/services/nope");
    assert_eq!(status, 404, "{response}");
    assert!(!response.contains(NO_SERVICE), "{response}");
}
