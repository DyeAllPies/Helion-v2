//! What the built node binary does at start-up when it has no certificate
//! (#213): it refuses a plaintext listener unless the development setting
//! allows one. Every wait is bounded, so a node that serves cannot hang a run.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(30);

/// Kills the node on every way out of a test.
struct Node(Child);

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts a node with no coordinator address and only `env` of the settings
/// that bear on the listener.
fn start(env: &[(&str, &str)]) -> Node {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_helion-node"));
    cmd.args(["--node-id", "n1", "--listen", "127.0.0.1:0", "--no-staging"]);
    for name in [
        "HELION_CA_CERT",
        "HELION_COORDINATOR_IDENTITY",
        "HELION_NODE_IDENTITY_FILE",
        "HELION_ALLOW_PLAINTEXT_DISPATCH",
        "HELION_PQC_REQUIRED",
        "HELION_PQC_KEM",
        "HELION_PQC_DSA",
    ] {
        cmd.env_remove(name);
    }
    cmd.env("RUST_LOG", "info")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Node(cmd.spawn().expect("start helion-node"))
}

/// Waits for the node to exit on its own and returns its status and stderr.
fn run_to_exit(env: &[(&str, &str)]) -> (ExitStatus, String) {
    let mut node = start(env);
    let deadline = Instant::now() + LIMIT;
    let status = loop {
        if let Some(status) = node.0.try_wait().expect("poll helion-node") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "helion-node was still running after {LIMIT:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    node.0
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    (status, stderr)
}

#[test]
fn refuses_to_start_without_a_certificate() {
    let (status, stderr) = run_to_exit(&[]);

    assert!(!status.success(), "{stderr}");
    assert!(
        stderr.contains("would be plaintext and accept dispatch"),
        "{stderr}"
    );
}

#[test]
fn pqc_required_refuses_even_with_the_development_setting() {
    let (status, stderr) = run_to_exit(&[
        ("HELION_PQC_REQUIRED", "1"),
        ("HELION_ALLOW_PLAINTEXT_DISPATCH", "1"),
    ]);

    assert!(!status.success(), "{stderr}");
    assert!(
        stderr.contains("HELION_PQC_REQUIRED=1: the node listener would be plaintext"),
        "{stderr}"
    );
}

#[test]
fn development_setting_starts_a_plaintext_listener() {
    let mut node = start(&[("HELION_ALLOW_PLAINTEXT_DISPATCH", "1")]);
    let stdout = node.0.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + LIMIT;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) if line.contains("node listener is plaintext") => break,
            Ok(line) => seen.push(line),
            Err(err) => panic!("no plaintext listener line ({err}); stdout: {seen:#?}"),
        }
    }
}
