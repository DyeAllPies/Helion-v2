//! The two built programs: exit codes, and the process wiring the library
//! tests replace (environment, files, system trust store).

mod common;

use std::process::{Command, Output};

use common::{
    coordinator_tls, issued_reply, new_ca, recording_router, serve_tls, server, JOB_REPLY,
};

const RUN: &str = env!("CARGO_BIN_EXE_helion-run");
const ISSUE: &str = env!("CARGO_BIN_EXE_helion-issue-op-cert");

/// Runs `program` with `env` as its whole environment.
async fn exec(program: &'static str, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(program);
    command.args(args).env_clear().envs(env.iter().copied());
    tokio::task::spawn_blocking(move || command.output().expect("run the program"))
        .await
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn helion_run_exit_codes() {
    let out = exec(RUN, &[], &[]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).starts_with("helion-run: usage: "));

    let (url, _) = server(201, JOB_REPLY).await;
    let out = exec(RUN, &["echo"], &[("HELION_COORDINATOR", &url)]).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "job_id=id status=pending\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn helion_run_trusts_the_system_store() {
    let ca = new_ca();
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("ca.pem");
    std::fs::write(&ca_file, ca.cert_pem()).unwrap();
    let (router, _) = recording_router(201, &[], JOB_REPLY);
    let url = serve_tls(router, coordinator_tls(&ca)).await;

    let env = [
        ("HELION_COORDINATOR", url.as_str()),
        ("SSL_CERT_FILE", ca_file.to_str().unwrap()),
    ];
    let out = exec(RUN, &["echo"], &env).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));

    let out = exec(RUN, &["echo"], &env[..1]).await;
    assert_eq!(
        out.status.code(),
        Some(1),
        "the test CA is not a system root"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn helion_issue_op_cert_exit_codes() {
    let out = exec(ISSUE, &["-h"], &[]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).starts_with("Usage of helion-issue-op-cert:\n"));

    let dir = tempfile::tempdir().unwrap();
    let password_file = dir.path().join("pw");
    std::fs::write(&password_file, "topsecret\n").unwrap();
    let p12 = dir.path().join("op.p12");
    let missing = dir.path().join("no-such-dir/op.p12");
    let (good, _) = server(200, &issued_reply(b"PKCS12-BYTES")).await;
    let (failing, _) = server(500, "boom").await;

    for (url, out_path, code) in [(&good, &p12, 0), (&failing, &p12, 2), (&good, &missing, 3)] {
        let args = [
            "--operator-cn",
            "alice@ops",
            "--p12-password-file",
            password_file.to_str().unwrap(),
            "--out",
            out_path.to_str().unwrap(),
        ];
        let env = [
            ("HELION_COORDINATOR", url.as_str()),
            ("HELION_TOKEN", "admin-tok"),
        ];
        let out = exec(ISSUE, &args, &env).await;
        assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
    }
    assert_eq!(std::fs::read(&p12).unwrap(), b"PKCS12-BYTES");
}

// `.invalid` names never resolve, so a request either reaches the local
// listener standing in for a proxy or goes nowhere.
const AWAY: &str = "http://coordinator.invalid:8080";

#[tokio::test(flavor = "multi_thread")]
async fn helion_run_ignores_all_proxy() {
    let (proxy, seen) = server(201, JOB_REPLY).await;
    for name in ["ALL_PROXY", "all_proxy"] {
        let env = [("HELION_COORDINATOR", AWAY), (name, proxy.as_str())];
        let out = exec(RUN, &["echo"], &env).await;
        assert_eq!(out.status.code(), Some(1), "{name}");
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn helion_run_uses_the_proxy_of_the_scheme() {
    for name in ["HTTP_PROXY", "http_proxy"] {
        let (proxy, seen) = server(201, JOB_REPLY).await;
        let env = [
            ("HELION_COORDINATOR", AWAY),
            ("HELION_TOKEN", "tok"),
            (name, proxy.as_str()),
        ];
        let out = exec(RUN, &["echo"], &env).await;
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].path, "/jobs");
        assert_eq!(seen[0].header("host"), "coordinator.invalid:8080");
    }

    let (proxy, seen) = server(201, JOB_REPLY).await;
    let away = "https://coordinator.invalid:8443";
    let env = [("HELION_COORDINATOR", away), ("HTTP_PROXY", &proxy)];
    assert_eq!(exec(RUN, &["echo"], &env).await.status.code(), Some(1));
    assert!(seen.lock().unwrap().is_empty());
    let env = [("HELION_COORDINATOR", away), ("HTTPS_PROXY", &proxy)];
    assert_eq!(exec(RUN, &["echo"], &env).await.status.code(), Some(1));
    assert_eq!(seen.lock().unwrap()[0].method, "CONNECT");
}

#[tokio::test(flavor = "multi_thread")]
async fn helion_run_honours_no_proxy() {
    let (proxy, seen) = server(201, JOB_REPLY).await;
    for name in ["NO_PROXY", "no_proxy"] {
        let env = [
            ("HELION_COORDINATOR", AWAY),
            ("HTTP_PROXY", proxy.as_str()),
            (name, "coordinator.invalid"),
        ];
        let out = exec(RUN, &["echo"], &env).await;
        assert_eq!(out.status.code(), Some(1), "{name}");
    }
    assert!(seen.lock().unwrap().is_empty());
}
