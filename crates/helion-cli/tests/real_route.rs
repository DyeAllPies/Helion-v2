//! `helion-issue-op-cert` against the coordinator's own route, over its own
//! TLS configuration, in strict mode.

mod common;

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use common::{coordinator_tls, serve_tls, Fake};
use helion_api::{operator_cert_router, AuthState, OperatorCertApiState, RateLimiter};
use helion_pqcrypto::paramset::PqcDsa;
use helion_pqcrypto::CA;

const PASSWORD: &str = "s3cret-p12-password";

/// Runs `openssl` with `input` on stdin, so the password is never in argv.
fn openssl(args: &[&str], input: &[u8]) -> std::process::Output {
    use std::io::Write as _;
    let mut child = Command::new("openssl")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run openssl");
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

/// Whether the certificate in `p12` is still valid `days` from now.
fn valid_in_days(p12: &Path, days: u32) -> bool {
    let opened = openssl(
        &[
            "pkcs12",
            "-nokeys",
            "-clcerts",
            "-passin",
            "stdin",
            "-in",
            p12.to_str().unwrap(),
        ],
        format!("{PASSWORD}\n").as_bytes(),
    );
    assert!(
        opened.status.success(),
        "openssl: {}",
        String::from_utf8_lossy(&opened.stderr)
    );
    let seconds = (days * 86_400).to_string();
    openssl(&["x509", "-noout", "-checkend", &seconds], &opened.stdout)
        .status
        .success()
}

#[tokio::test]
async fn strict_issue_against_the_real_route() {
    helion_pqcrypto::ca::ensure_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(helion_persistence::Store::open(dir.path().join("auth")).unwrap());
    let tokens = Arc::new(helion_auth::TokenManager::new(store, None).unwrap());
    let token = tokens
        .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
        .unwrap();
    let ca = Arc::new(CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap());
    let router = operator_cert_router(OperatorCertApiState {
        ca: ca.clone(),
        auth: AuthState {
            tokens,
            groups: None,
        },
        audit: None,
        webauthn_tier: helion_webauthn::Tier::Off,
        limiter: Arc::new(RateLimiter::new(1000.0, 1000.0)),
        default_ttl_days: 7,
    });
    let url = serve_tls(router, coordinator_tls(&ca)).await;

    let mut fake = Fake::new(&[
        ("HELION_COORDINATOR", &url),
        ("HELION_TOKEN", &token),
        ("HELION_CA_FILE", "/ca.pem"),
        ("HELION_PQC_REQUIRED", "1"),
    ]);
    fake.real_writes = true;
    fake.file("/ca.pem", ca.cert_pem().as_bytes());
    let p12 = dir.path().join("alice.p12");
    let out = fake
        .issue(&[
            "--operator-cn",
            "alice@ops",
            "--p12-password",
            PASSWORD,
            "--out",
            p12.to_str().unwrap(),
        ])
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("operator_cert_issued"),
        "{}",
        out.stderr
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&p12).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(valid_in_days(&p12, 6));
    assert!(!valid_in_days(&p12, 8));
}
