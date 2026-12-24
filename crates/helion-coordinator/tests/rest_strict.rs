//! Strict mode and the REST listener, checked against the built binary: only a
//! real start shows that the refusal runs, and runs before any store opens.

use std::fs::File;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use tempfile::tempdir;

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

struct Start {
    /// `Some` when the child exited by itself, `None` when it was killed
    /// after reaching [`LISTENING`].
    exit: Option<ExitStatus>,
    log: String,
}

/// Runs the coordinator in strict mode until it listens on REST or exits.
fn start(tmp: &Path, tier: Option<&str>) -> Start {
    let log_path = tmp.join("coordinator.log");
    let log = File::create(&log_path).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_helion-coordinator"));
    cmd.env_clear()
        .env("HELION_DB_PATH", tmp.join("db"))
        .env("HELION_TOKEN_FILE", tmp.join("root-token"))
        .env("HELION_CA_FILE", tmp.join("ca.pem"))
        .env("HELION_ARTIFACTS_PATH", tmp.join("artifacts"))
        .env("HELION_GRPC_ADDR", "127.0.0.1:0")
        .env("HELION_HTTP_ADDR", "127.0.0.1:0")
        .env("HELION_ROTATE_TOKEN", "false")
        .env("HELION_PQC_REQUIRED", "1")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    if let Some(tier) = tier {
        cmd.env("HELION_REST_CLIENT_CERT_REQUIRED", tier);
    }
    let mut child = Guard(cmd.spawn().unwrap());

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        // Exit is read before the log, so an exited child's log is complete.
        let exit = child.0.try_wait().unwrap();
        let log = String::from_utf8_lossy(&std::fs::read(&log_path).unwrap()).into_owned();
        if exit.is_some() || log.contains(LISTENING) {
            return Start { exit, log };
        }
        assert!(
            Instant::now() < deadline,
            "coordinator neither listened nor exited:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn strict_start_with_plaintext_rest_is_refused() {
    let dir = tempdir().unwrap();
    let run = start(dir.path(), None);
    let exit = run
        .exit
        .unwrap_or_else(|| panic!("started on plain HTTP:\n{}", run.log));
    assert!(!exit.success(), "exited successfully:\n{}", run.log);
    assert!(
        run.log.contains("REST listener would serve plain HTTP"),
        "{}",
        run.log
    );
    assert!(
        !dir.path().join("db").exists(),
        "a store opened before the refusal:\n{}",
        run.log
    );
}

#[test]
fn strict_start_with_tls_rest_listens() {
    let dir = tempdir().unwrap();
    let run = start(dir.path(), Some("warn"));
    assert!(run.exit.is_none(), "exited:\n{}", run.log);
    assert!(run.log.contains("HTTP API listening (TLS"), "{}", run.log);
}
