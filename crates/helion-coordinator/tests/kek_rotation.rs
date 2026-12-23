//! A KEK rotation of the coordinator's own sealed records, checked against the
//! built binary: the rewrap runs at start-up, before the CA, the audit key and
//! the token manager load, and only a real start shows that order holds.

use std::fs::File;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use helion_audit::AuditSigner;
use helion_auth::TokenManager;
use helion_persistence::Store;
use helion_pqcrypto::paramset::PqcDsa;
use helion_secretstore::{EncryptedEnvValue, KeyRing};
use tempfile::{tempdir, TempDir};

const K1: [u8; 32] = [7u8; 32];
const K2: [u8; 32] = [9u8; 32];

/// Logged once the CA, the audit key and the root token have all loaded.
const STARTED: &str = "audit root signing keys";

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
    /// after reaching [`STARTED`].
    exit: Option<ExitStatus>,
    log: String,
}

fn hex(kek: &[u8; 32]) -> String {
    kek.iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs the coordinator until it has started or exited. The child is gone on
/// return, so the test can open the auth store.
fn start(tmp: &Path, kek: &[u8; 32], version: u32, kek_v1: Option<&[u8; 32]>) -> Start {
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
        .env("HELION_SECRETSTORE_KEK", hex(kek))
        .env("HELION_SECRETSTORE_KEK_VERSION", version.to_string())
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    if let Some(old) = kek_v1 {
        cmd.env("HELION_SECRETSTORE_KEK_V1", hex(old));
    }
    let mut child = Guard(cmd.spawn().unwrap());

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        // Exit is read before the log, so an exited child's log is complete.
        let exit = child.0.try_wait().unwrap();
        let log = String::from_utf8_lossy(&std::fs::read(&log_path).unwrap()).into_owned();
        if exit.is_some() || log.contains(STARTED) {
            return Start { exit, log };
        }
        assert!(
            Instant::now() < deadline,
            "coordinator neither started nor exited:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn start_ok(tmp: &Path, kek: &[u8; 32], version: u32, kek_v1: Option<&[u8; 32]>) {
    let run = start(tmp, kek, version, kek_v1);
    assert!(run.log.contains(STARTED), "did not start:\n{}", run.log);
}

fn ring(version: u32, kek: &[u8; 32]) -> KeyRing {
    KeyRing::new(version.try_into().unwrap(), kek).unwrap()
}

fn auth_store(tmp: &Path) -> Store {
    Store::open(tmp.join("db").join("auth")).unwrap()
}

fn audit_key_id(store: &Store, ring: &KeyRing) -> String {
    AuditSigner::load_or_create(store, Some(ring), PqcDsa::MlDsa65)
        .unwrap()
        .expect("a keyring gives a signer")
        .public_keys()
        .key_id
        .clone()
}

fn first_start() -> TempDir {
    let dir = tempdir().unwrap();
    start_ok(dir.path(), &K1, 1, None);
    dir
}

#[test]
fn rotation_then_old_kek_dropped_keeps_ca_token_and_audit_key() {
    let dir = first_start();
    let tmp = dir.path();
    let ca = std::fs::read(tmp.join("ca.pem")).unwrap();
    let token = std::fs::read_to_string(tmp.join("root-token")).unwrap();
    let key_id = audit_key_id(&auth_store(tmp), &ring(1, &K1));

    std::fs::remove_file(tmp.join("root-token")).unwrap();
    start_ok(tmp, &K2, 2, Some(&K1));
    {
        let store = auth_store(tmp);
        for key in [
            helion_persistence::ca_key_enc_key(),
            helion_persistence::ca_mldsa_seed_enc_key(),
            helion_persistence::jwt_secret_enc_key(),
            helion_persistence::root_token_enc_key(),
            helion_persistence::audit_sign_seed_enc_key(),
        ] {
            let env: EncryptedEnvValue = store.get(&key).unwrap();
            assert_eq!(env.kek_version, 2, "{}", String::from_utf8_lossy(&key));
        }
    }

    std::fs::remove_file(tmp.join("root-token")).unwrap();
    start_ok(tmp, &K2, 2, None);
    assert_eq!(std::fs::read(tmp.join("ca.pem")).unwrap(), ca);
    let store = auth_store(tmp);
    let ring_k2 = ring(2, &K2);
    assert_eq!(audit_key_id(&store, &ring_k2), key_id);
    // The check that matters: `TokenManager::new` mints a fresh secret over one
    // it cannot decrypt, so only the old token shows the secret survived.
    TokenManager::new(Arc::new(store), Some(Arc::new(ring_k2)))
        .unwrap()
        .validate_token(token.trim())
        .unwrap();
}

#[test]
fn start_without_the_old_kek_before_any_rewrap_fails_and_keeps_the_records() {
    let dir = first_start();
    let tmp = dir.path();
    let jwt_key = helion_persistence::jwt_secret_enc_key();
    let before = auth_store(tmp).get_raw(&jwt_key).unwrap();

    let run = start(tmp, &K2, 2, None);
    let exit = run.exit.unwrap_or_else(|| panic!("started:\n{}", run.log));
    assert!(!exit.success(), "{}", run.log);
    assert!(
        run.log
            .contains("re-wrap auth secrets under the active KEK"),
        "{}",
        run.log
    );
    assert_eq!(auth_store(tmp).get_raw(&jwt_key).unwrap(), before);
}
