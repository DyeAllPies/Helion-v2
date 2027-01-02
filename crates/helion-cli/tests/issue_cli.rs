//! `helion-issue-op-cert`: the cases of
//! `cmd/helion-issue-op-cert/main_test.go`, then what this program adds.

mod common;

use common::{
    coordinator_tls, issued_reply, new_ca, recording_router, serve_tls, server, tls12_only, Fake,
    Outcome,
};
use helion_cli::tls::{new_client, ClientSpec, Pqc};
use helion_pqcrypto::paramset::PqcKem;

/// The three flags every issuance needs.
const ARGS: [&str; 6] = [
    "--operator-cn",
    "alice@ops",
    "--p12-password",
    "topsecret",
    "--out",
    "/out.p12",
];

fn with(extra: &[&'static str]) -> Vec<&'static str> {
    ARGS.iter().chain(extra).copied().collect()
}

async fn good() -> (String, common::Seen) {
    server(200, &issued_reply(b"PKCS12-BYTES")).await
}

fn assert_exit(out: &Outcome, code: i32, message: &str) {
    assert_eq!(out.code, code, "{}", out.stderr);
    assert!(out.stderr.contains(message), "{}", out.stderr);
}

/// An `https` server under `ca` that would answer a good reply, and a fake
/// that names `ca_pem` as its CA file.
async fn tls_fake(config: rustls::ServerConfig, ca_pem: &str) -> Fake {
    let (router, _) = recording_router(200, &[], &issued_reply(b"p12"));
    let url = serve_tls(router, config).await;
    let mut fake = Fake::admin(&url);
    fake.env.insert("HELION_CA_FILE", "/ca.pem".into());
    fake.file("/ca.pem", ca_pem.as_bytes());
    fake
}

// Success path.

#[tokio::test]
async fn happy_path_p12_written() {
    let (url, seen) = good().await;
    let fake = Fake::admin(&url);
    let out = fake.issue(&ARGS).await;
    assert_exit(
        &out,
        0,
        "issued operator cert:\n  common_name      alice@ops\n",
    );
    assert!(out
        .stderr
        .contains("\n  p12              /out.p12 (12 bytes)\n"));
    assert!(out.stderr.ends_with("\n\n(audit: operator_cert_issued)\n"));
    assert_eq!(fake.written("/out.p12").unwrap(), b"PKCS12-BYTES");
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].path, "/admin/operator-certs");
    assert_eq!(seen[0].header("authorization"), "Bearer admin-tok");
    assert_eq!(
        seen[0].json(),
        serde_json::json!({ "common_name": "alice@ops", "p12_password": "topsecret" })
    );
}

#[tokio::test]
async fn password_from_file_preferred() {
    let (url, seen) = good().await;
    let fake = Fake::admin(&url);
    fake.file("/secrets/alice.pw", b"from-file\r\n");
    let out = fake
        .issue(&with(&["--p12-password-file", "/secrets/alice.pw"]))
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(seen.lock().unwrap()[0].json()["p12_password"], "from-file");
}

#[tokio::test]
async fn ca_file_supplied_read_into_new_client() {
    let (url, _) = good().await;
    let mut fake = Fake::admin(&url);
    fake.plain_client = true;
    fake.env.insert("HELION_CA_FILE", "/etc/ca.pem".into());
    let pem = b"-----BEGIN CERTIFICATE-----\nfake\n-----END CERTIFICATE-----\n";
    fake.file("/etc/ca.pem", pem);
    let out = fake.issue(&ARGS).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let clients = fake.clients.borrow();
    assert!(!clients[0].insecure_skip_verify);
    assert_eq!(clients[0].ca_pem.as_deref(), Some(&pem[..]));
}

#[tokio::test]
async fn insecure_skip_verify_wired() {
    let (url, _) = good().await;
    let mut fake = Fake::admin(&url);
    fake.plain_client = true;
    // Not read when verification is off.
    fake.env.insert("HELION_CA_FILE", "/does/not/exist".into());
    let out = fake.issue(&with(&["--insecure-skip-verify"])).await;
    assert_exit(
        &out,
        0,
        "[warn] --insecure-skip-verify: coordinator server cert NOT verified\n",
    );
    assert!(fake.clients.borrow()[0].insecure_skip_verify);
}

// Usage errors (exit 1).

#[tokio::test]
async fn missing_coordinator_exit_1() {
    let fake = Fake::new(&[("HELION_TOKEN", "admin-tok")]);
    assert_exit(
        &fake.issue(&ARGS).await,
        1,
        "helion-issue-op-cert: HELION_COORDINATOR is required (e.g. https://127.0.0.1:8080)\n",
    );
}

#[tokio::test]
async fn missing_token_exit_1() {
    let fake = Fake::new(&[("HELION_COORDINATOR", "https://c")]);
    assert_exit(
        &fake.issue(&ARGS).await,
        1,
        "HELION_TOKEN is required (admin JWT)",
    );
}

#[tokio::test]
async fn missing_cn_exit_1() {
    let out = Fake::admin("https://c")
        .issue(&["--p12-password", "pw", "--out", "/x"])
        .await;
    assert_exit(&out, 1, "--operator-cn is required");
}

#[tokio::test]
async fn missing_out_exit_1() {
    let out = Fake::admin("https://c")
        .issue(&["--operator-cn", "x", "--p12-password", "pw"])
        .await;
    assert_exit(&out, 1, "--out is required (path to write .p12 file)");
}

#[tokio::test]
async fn missing_password_exit_1() {
    let out = Fake::admin("https://c")
        .issue(&["--operator-cn", "x", "--out", "/x"])
        .await;
    assert_exit(
        &out,
        1,
        "either --p12-password or --p12-password-file is required",
    );
}

#[tokio::test]
async fn bad_password_file_exit_1() {
    let out = Fake::admin("https://c")
        .issue(&[
            "--operator-cn",
            "x",
            "--p12-password-file",
            "/does/not/exist",
            "--out",
            "/x",
        ])
        .await;
    assert_exit(&out, 1, "read p12 password file: ");
}

#[tokio::test]
async fn bad_ca_file_exit_1() {
    let mut fake = Fake::admin("https://c");
    fake.env.insert("HELION_CA_FILE", "/nope.pem".into());
    assert_exit(&fake.issue(&ARGS).await, 1, "read HELION_CA_FILE: ");
}

// Coordinator errors (exit 2).

#[tokio::test]
async fn coordinator_returns_401_exit_2() {
    let (url, _) = server(401, r#"{"error":"bearer token invalid"}"#).await;
    assert_exit(
        &Fake::admin(&url).issue(&ARGS).await,
        2,
        "helion-issue-op-cert: coordinator 401: bearer token invalid\n",
    );
}

#[tokio::test]
async fn coordinator_returns_500_no_json_error_exit_2() {
    let (url, _) = server(500, "catastrophic failure \u{2014} not JSON").await;
    assert_exit(
        &Fake::admin(&url).issue(&ARGS).await,
        2,
        "coordinator 500: catastrophic failure \u{2014} not JSON\n",
    );
}

#[tokio::test]
async fn coordinator_unreachable_exit_2() {
    let out = Fake::admin("http://127.0.0.1:1/unreachable")
        .issue(&ARGS)
        .await;
    assert_exit(&out, 2, "POST /admin/operator-certs: ");
}

#[tokio::test]
async fn malformed_base64_p12_exit_2() {
    let (url, _) = server(200, r#"{"p12_base64":"!!not-base64!!"}"#).await;
    assert_exit(
        &Fake::admin(&url).issue(&ARGS).await,
        2,
        "decode p12_base64: ",
    );
}

#[tokio::test]
async fn malformed_json_exit_2() {
    for body in ["not json at all", "[]", ""] {
        let (url, _) = server(200, body).await;
        let fake = Fake::admin(&url);
        assert_exit(&fake.issue(&ARGS).await, 2, "decode response: ");
        assert!(fake.written("/out.p12").is_none());
    }
}

// Filesystem error (exit 3).

#[tokio::test]
async fn write_file_fails_exit_3() {
    let (url, _) = good().await;
    let mut fake = Fake::admin(&url);
    fake.write_fails = true;
    assert_exit(&fake.issue(&ARGS).await, 3, "write /out.p12: ");
}

// The client factory.

fn spec(ca_pem: Option<&[u8]>, insecure_skip_verify: bool) -> ClientSpec {
    ClientSpec {
        ca_pem: ca_pem.map(<[u8]>::to_vec),
        insecure_skip_verify,
        pqc: Pqc {
            kem: PqcKem::MlKem768,
            required: false,
        },
        versions: rustls::DEFAULT_VERSIONS,
        proxy: None,
        connect_timeout: None,
        user_agent: "test".into(),
    }
}

#[test]
fn default_new_client_accepts_valid_pem() {
    let ca = new_ca();
    new_client(&spec(Some(ca.cert_pem().as_bytes()), false)).unwrap();
}

#[test]
fn default_new_client_insecure_skip_verify() {
    new_client(&spec(None, true)).unwrap();
}

#[test]
fn default_new_client_without_ca_pem_builds_on_system_roots() {
    new_client(&spec(None, false)).unwrap();
}

#[test]
fn default_new_client_no_certs_in_pem_errors() {
    let not_a_cert = pem::encode(&pem::Pem::new("CERTIFICATE", vec![0u8; 8]));
    for text in ["garbage nonsense", "", not_a_cert.as_str()] {
        let err = new_client(&spec(Some(text.as_bytes()), false)).unwrap_err();
        assert!(err.contains("no certs"), "{err}");
    }
}

// TLS.

#[tokio::test]
async fn set_but_empty_helion_ca_file_is_refused() {
    let mut fake = Fake::admin("https://127.0.0.1:1");
    fake.env.insert("HELION_CA_FILE", "/ca.pem".into());
    fake.file("/ca.pem", b"");
    assert_exit(
        &fake.issue(&ARGS).await,
        1,
        "HELION_CA_FILE: no certs parsed from CA PEM",
    );
}

#[tokio::test]
async fn multi_certificate_bundle_is_accepted() {
    let (unrelated, signing) = (new_ca(), new_ca());
    let bundle = format!("{}{}", unrelated.cert_pem(), signing.cert_pem());
    let fake = tls_fake(coordinator_tls(&signing), &bundle).await;
    let out = fake.issue(&ARGS).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
}

#[tokio::test]
async fn untrusted_server_is_refused_unless_verification_is_off() {
    let (server_ca, other) = (new_ca(), new_ca());
    let fake = tls_fake(coordinator_tls(&server_ca), other.cert_pem()).await;
    assert_exit(&fake.issue(&ARGS).await, 2, "certificate");
    let out = fake.issue(&with(&["--insecure-skip-verify"])).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
}

#[tokio::test]
async fn issue_op_cert_refuses_a_tls12_server() {
    let ca = new_ca();
    let fake = tls_fake(tls12_only(&ca), ca.cert_pem()).await;
    assert_exit(&fake.issue(&ARGS).await, 2, "POST /admin/operator-certs: ");
}

#[tokio::test]
async fn strict_mode_needs_https_and_ca_file() {
    let cases: [(&str, &str, bool, &str); 3] = [
        (
            "http://127.0.0.1:1",
            "/ca.pem",
            false,
            "the coordinator URL is not https",
        ),
        (
            "https://127.0.0.1:1",
            "",
            false,
            "HELION_CA_FILE is not set",
        ),
        (
            "https://127.0.0.1:1",
            "/ca.pem",
            true,
            "--insecure-skip-verify is not allowed",
        ),
    ];
    for (url, ca_file, insecure, why) in cases {
        let mut fake = Fake::admin(url);
        fake.env.insert("HELION_PQC_REQUIRED", "1".into());
        fake.env.insert("HELION_CA_FILE", ca_file.into());
        let args = if insecure {
            with(&["--insecure-skip-verify"])
        } else {
            ARGS.to_vec()
        };
        let message = format!("helion-issue-op-cert: HELION_PQC_REQUIRED=1: {why}\n");
        assert_exit(&fake.issue(&args).await, 1, &message);
        assert!(fake.clients.borrow().is_empty());
        if !insecure {
            let out = fake.run(&["echo"]).await;
            assert_exit(
                &out,
                1,
                &format!("helion-run: HELION_PQC_REQUIRED=1: {why}\n"),
            );
            assert!(fake.clients.borrow().is_empty());
        }
    }
}

#[tokio::test]
async fn strict_mode_refuses_an_anchor_without_mldsa() {
    let ca = new_ca();
    let mut fake = tls_fake(coordinator_tls(&ca), ca.cert_pem()).await;
    let out = fake.issue(&ARGS).await;
    assert_eq!(out.code, 0, "not strict: {}", out.stderr);
    fake.env.insert("HELION_PQC_REQUIRED", "1".into());
    assert_exit(&fake.issue(&ARGS).await, 1, "ML-DSA");
}

// The P12 file and what is printed.

#[cfg(unix)]
#[tokio::test]
async fn p12_is_written_0600_and_an_existing_wider_file_is_tightened() {
    use std::os::unix::fs::PermissionsExt as _;
    let (url, _) = good().await;
    let mut fake = Fake::admin(&url);
    fake.real_writes = true;
    let dir = tempfile::tempdir().unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

    let fresh = dir.path().join("fresh.p12");
    let existing = dir.path().join("existing.p12");
    std::fs::write(&existing, b"an older and much longer bundle").unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
    for path in [&fresh, &existing] {
        let mut args = ARGS.to_vec();
        args[5] = path.to_str().unwrap();
        let out = fake.issue(&args).await;
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert_eq!(std::fs::read(path).unwrap(), b"PKCS12-BYTES");
        assert_eq!(mode(path), 0o600, "{}", path.display());
    }
}

#[tokio::test]
async fn server_body_echoing_the_password_is_redacted() {
    // A quote and a backslash, so the JSON-escaped form differs.
    let password = r#"pa"ss\word-123"#;
    let escaped = r#"pa\"ss\\word-123"#;
    let args = [
        "--operator-cn",
        "x",
        "--p12-password",
        password,
        "--out",
        "/x",
    ];
    let as_error =
        serde_json::json!({ "error": format!("bad password {password} token admin-tok") })
            .to_string();
    let raw = format!("cannot read {{\"p12_password\":\"{escaped}\"}} Bearer admin-tok");
    let notice =
        serde_json::json!({ "audit_notice": password, "common_name": password }).to_string();
    for (status, body, code) in [(400, as_error, 2), (500, raw, 2), (200, notice, 0)] {
        let (url, _) = server(status, &body).await;
        let out = Fake::admin(&url).issue(&args).await;
        assert_eq!(out.code, code, "{}", out.stderr);
        assert!(out.stderr.contains("***"), "{}", out.stderr);
        for secret in [password, escaped, "admin-tok"] {
            assert!(!out.stderr.contains(secret), "{}", out.stderr);
        }
    }
}

// Flags, parsed as Go's `flag` does.

#[tokio::test]
async fn single_and_double_dash_and_equals_forms_are_accepted() {
    let (url, seen) = good().await;
    let fake = Fake::admin(&url);
    let out = fake
        .issue(&[
            "-operator-cn=alice@ops",
            "--p12-password=a=b",
            "-out=/x",
            "--out",
            "/last",
            "-insecure-skip-verify=false",
            "stop",
            "--not-a-flag",
        ])
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(fake.written("/last").is_some());
    assert!(fake.written("/x").is_none());
    assert!(!fake.clients.borrow()[0].insecure_skip_verify);
    assert_eq!(seen.lock().unwrap()[0].json()["p12_password"], "a=b");
}

#[tokio::test]
async fn value_starting_with_a_dash_is_the_value() {
    let (url, seen) = good().await;
    let out = Fake::admin(&url)
        .issue(&[
            "--operator-cn",
            "-dash",
            "--p12-password",
            "--",
            "--out",
            "-x",
        ])
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let body = seen.lock().unwrap()[0].json();
    assert_eq!(body["common_name"], "-dash");
    assert_eq!(body["p12_password"], "--");
}

#[tokio::test]
async fn ttl_days_takes_go_integer_spellings() {
    for (text, sent) in [("0x1e", Some(30)), ("-1", Some(-1)), ("0", None)] {
        let (url, seen) = good().await;
        let out = Fake::admin(&url).issue(&with(&["--ttl-days", text])).await;
        assert_eq!(out.code, 0, "{text}: {}", out.stderr);
        let body = seen.lock().unwrap()[0].json();
        assert_eq!(
            body.get("ttl_days").and_then(|v| v.as_i64()),
            sent,
            "{text}"
        );
    }
}

#[tokio::test]
async fn help_prints_usage_and_exits_1() {
    for flag in ["-h", "--help"] {
        let out = Fake::new(&[]).issue(&[flag]).await;
        assert_eq!(out.code, 1);
        assert_eq!(out.stderr, helion_cli::flags::usage());
    }
}

#[tokio::test]
async fn bad_flags_are_reported_with_the_usage() {
    let cases: [(&[&str], &str); 7] = [
        (&["--nope"], "flag provided but not defined: -nope"),
        (
            &["--p12-pasword=hunter22"],
            "flag provided but not defined: -p12-pasword",
        ),
        (
            &["---p12-password=hunter22"],
            "bad flag syntax: ---p12-password",
        ),
        (&["--out"], "flag needs an argument: -out"),
        (
            &["--ttl-days", "ten"],
            "invalid value \"ten\" for flag -ttl-days: parse error",
        ),
        (
            &["--ttl-days=99999999999999999999"],
            "invalid value \"99999999999999999999\" for flag -ttl-days: value out of range",
        ),
        (
            &["--insecure-skip-verify=yes"],
            "invalid boolean value \"yes\" for -insecure-skip-verify: parse error",
        ),
    ];
    for (args, message) in cases {
        let out = Fake::new(&[]).issue(args).await;
        assert_eq!(out.code, 1);
        let expected = format!("{message}\n{}", helion_cli::flags::usage());
        assert_eq!(out.stderr, expected);
        assert!(!out.stderr.contains("hunter22"));
    }
}

#[tokio::test]
async fn ca_file_with_a_malformed_block_is_refused() {
    let ca = new_ca();
    for broken in [
        "-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n",
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END PRIVATE KEY-----\n",
    ] {
        let (router, seen) = recording_router(200, &[], &issued_reply(b"p12"));
        let url = serve_tls(router, coordinator_tls(&ca)).await;
        let mut fake = Fake::admin(&url);
        fake.env.insert("HELION_CA_FILE", "/ca.pem".into());
        fake.file("/ca.pem", format!("{}{broken}", ca.cert_pem()).as_bytes());
        assert_exit(
            &fake.issue(&ARGS).await,
            1,
            "helion-issue-op-cert: HELION_CA_FILE: malformed PEM block in CA PEM\n",
        );
        assert!(seen.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn coordinator_without_a_scheme_exits_2() {
    assert_exit(
        &Fake::admin("myhost").issue(&ARGS).await,
        2,
        "HELION_COORDINATOR has no scheme; start it with http:// or https://",
    );
    assert_exit(
        &Fake::admin("http:// bad").issue(&ARGS).await,
        1,
        "build request: ",
    );
}

#[tokio::test]
async fn coordinator_with_a_port_and_no_scheme_exits_1() {
    for address in ["127.0.0.1:8080", ":8080"] {
        assert_exit(
            &Fake::admin(address).issue(&ARGS).await,
            1,
            "build request: ",
        );
    }
}
