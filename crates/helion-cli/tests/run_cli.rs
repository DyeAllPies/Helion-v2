//! `helion-run`: the cases of `cmd/helion-run/main_test.go`, then what this
//! program adds.

mod common;

use std::collections::HashSet;

use common::{
    coordinator_tls, new_ca, recording_router, serve_http, serve_tls, server, tls12_only, Fake,
};
use common::{issued_reply, JOB_REPLY};
use helion_cli::run::generate_id;

fn at(url: &str) -> Fake {
    Fake::new(&[("HELION_COORDINATOR", url)])
}

#[tokio::test]
async fn no_args_returns_usage_error() {
    let out = at("http://example.invalid").run(&[]).await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.starts_with("helion-run: usage: helion-run"),
        "{}",
        out.stderr
    );
}

#[tokio::test]
async fn missing_coordinator_returns_error() {
    let out = at("").run(&["echo", "hello"]).await;
    assert_eq!(out.code, 1);
    assert_eq!(
        out.stderr,
        "helion-run: HELION_COORDINATOR environment variable is not set\n"
    );
}

#[tokio::test]
async fn invalid_coordinator_url_returns_error() {
    let out = at("http:// bad").run(&["echo", "hi"]).await;
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("build request: "), "{}", out.stderr);
}

#[tokio::test]
async fn network_error_returns_error() {
    let out = at("http://127.0.0.1:1").run(&["echo", "hi"]).await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("helion-run: POST http://127.0.0.1:1/jobs: "),
        "{}",
        out.stderr
    );
}

#[tokio::test]
async fn success_prints_job_id_and_status() {
    let (url, seen) = server(201, r#"{"id":"fixed-job-id-for-test","status":"pending"}"#).await;
    let mut fake = at(&url);
    fake.env
        .insert("HELION_JOB_ID", "fixed-job-id-for-test".into());
    fake.env.insert("HELION_TOKEN", "test-bearer-token".into());

    let out = fake.run(&["echo", "hello", "world"]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout, "job_id=fixed-job-id-for-test status=pending\n");

    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].header("authorization"), "Bearer test-bearer-token");
    assert_eq!(seen[0].header("content-type"), "application/json");
    assert_eq!(
        seen[0].json(),
        serde_json::json!({
            "id": "fixed-job-id-for-test",
            "command": "echo",
            "args": ["hello", "world"],
        })
    );
}

#[tokio::test]
async fn server_4xx_returns_error() {
    let (url, _) = server(400, r#"{"error":"bad request"}"#).await;
    let out = at(&url).run(&["echo", "x"]).await;
    assert_eq!(out.code, 1);
    assert_eq!(
        out.stderr,
        "helion-run: coordinator returned HTTP 400: bad request\n"
    );
}

#[tokio::test]
async fn server_returns_unparseable_body_returns_error() {
    let (url, _) = server(201, "not-json").await;
    let out = at(&url).run(&["echo"]).await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("decode response (HTTP 201): "),
        "{}",
        out.stderr
    );
}

#[tokio::test]
async fn strips_trailing_slash_from_coordinator() {
    let (url, seen) = server(201, JOB_REPLY).await;
    let out = at(&format!("{url}//")).run(&["echo"]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(seen.lock().unwrap()[0].path, "/jobs");
}

#[test]
fn generate_id_format_and_uniqueness() {
    let mut warnings = Vec::new();
    let mut ids = HashSet::new();
    for _ in 0..8 {
        let id = generate_id(&mut warnings);
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.len(), 3, "{id}");
        assert_eq!(parts[0], "job", "{id}");
        assert_eq!(parts[2].len(), 4, "{id}");
        assert!(parts[2].chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        ids.insert(id);
    }
    assert!(ids.len() >= 2, "{ids:?}");
    assert!(warnings.is_empty());
}

#[tokio::test]
async fn flags_belong_to_the_job_and_extra_reply_text_is_ignored() {
    let (url, seen) = server(201, r#"{"id":"a"} trailing"#).await;
    let out = at(&url).run(&["-h"]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout, "job_id=a status=\n");
    let body = seen.lock().unwrap()[0].json();
    assert_eq!(body["command"], "-h");
    assert_eq!(body["args"], serde_json::json!([]));
    assert!(body["id"].as_str().unwrap().starts_with("job-"));
}

#[tokio::test]
async fn redirect_is_not_followed() {
    // The target would answer each program with success.
    let (run_target, run_hits) = server(201, JOB_REPLY).await;
    let (issue_target, issue_hits) = server(200, &issued_reply(b"p12")).await;

    let location = format!("{run_target}/jobs");
    let (router, _) = recording_router(307, &[("location", &location)], "");
    let url = serve_http(router).await;
    let out = at(&url).run(&["echo"]).await;
    assert_eq!(out.code, 1);
    assert_eq!(
        out.stderr,
        "helion-run: coordinator returned HTTP 307: redirects are not followed\n"
    );

    let location = format!("{issue_target}/admin/operator-certs");
    let (router, _) = recording_router(307, &[("location", &location)], "");
    let url = serve_http(router).await;
    let out = Fake::admin(&url)
        .issue(&[
            "--operator-cn",
            "x",
            "--p12-password",
            "password",
            "--out",
            "/x",
        ])
        .await;
    assert_eq!(out.code, 2, "{}", out.stderr);
    assert!(out.stderr.contains("coordinator 307"), "{}", out.stderr);

    assert_eq!(run_hits.lock().unwrap().len(), 0);
    assert_eq!(issue_hits.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn user_agent_names_the_program() {
    let version = env!("CARGO_PKG_VERSION");
    let (url, seen) = server(201, JOB_REPLY).await;
    assert_eq!(at(&url).run(&["echo"]).await.code, 0);
    assert_eq!(
        seen.lock().unwrap()[0].header("user-agent"),
        format!("helion-run/{version}")
    );

    let (url, seen) = server(200, &issued_reply(b"p12")).await;
    let out = Fake::admin(&url)
        .issue(&[
            "--operator-cn",
            "x",
            "--p12-password",
            "password",
            "--out",
            "/x",
        ])
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        seen.lock().unwrap()[0].header("user-agent"),
        format!("helion-issue-op-cert/{version}")
    );
}

#[tokio::test]
async fn helion_ca_file_is_read_for_https_only() {
    let (url, _) = server(201, JOB_REPLY).await;
    let mut fake = at(&url);
    fake.env.insert("HELION_CA_FILE", "/missing.pem".into());
    assert_eq!(fake.run(&["echo"]).await.code, 0);

    fake.env
        .insert("HELION_COORDINATOR", "https://127.0.0.1:1".into());
    let out = fake.run(&["echo"]).await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.starts_with("helion-run: read HELION_CA_FILE: "),
        "{}",
        out.stderr
    );

    fake.file("/missing.pem", b"");
    let out = fake.run(&["echo"]).await;
    assert_eq!(
        out.stderr,
        "helion-run: HELION_CA_FILE: no certs parsed from CA PEM\n"
    );
}

#[tokio::test]
async fn https_with_helion_ca_file_submits() {
    let ca = new_ca();
    let (router, _) = recording_router(201, &[], JOB_REPLY);
    let url = serve_tls(router, coordinator_tls(&ca)).await;
    let mut fake = at(&url);
    fake.env.insert("HELION_CA_FILE", "/ca.pem".into());
    fake.file("/ca.pem", ca.cert_pem().as_bytes());
    let out = fake.run(&["echo"]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
}

#[tokio::test]
async fn helion_run_refuses_a_tls12_server() {
    let ca = new_ca();
    let (router, seen) = recording_router(201, &[], JOB_REPLY);
    let url = serve_tls(router, tls12_only(&ca)).await;
    let mut fake = at(&url);
    fake.env.insert("HELION_CA_FILE", "/ca.pem".into());
    fake.file("/ca.pem", ca.cert_pem().as_bytes());
    let out = fake.run(&["echo"]).await;
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(out.stderr.contains("ProtocolVersion"), "{}", out.stderr);
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bad_pqc_settings_are_refused() {
    for name in ["HELION_PQC_KEM", "HELION_PQC_REQUIRED"] {
        let mut fake = at("http://127.0.0.1:1");
        fake.env.insert(name, "maybe".into());
        let out = fake.run(&["echo"]).await;
        assert_eq!(out.code, 1);
        assert!(out.stderr.contains(name), "{}", out.stderr);
        assert!(fake.clients.borrow().is_empty());
    }
}

/// Runs with a plain client and returns what the program asked of the factory.
async fn asked(env: &[(&'static str, &str)]) -> Fake {
    let mut fake = Fake::new(env);
    fake.plain_client = true;
    fake.run(&["echo"]).await;
    fake
}

#[tokio::test]
async fn proxy_follows_the_url_scheme() {
    let proxies = [
        ("HTTP_PROXY", "plain.invalid:3128"),
        ("https_proxy", "http://secure.invalid:3128"),
        ("ALL_PROXY", "http://all.invalid:3128"),
        ("no_proxy", "other.invalid"),
    ];
    for (url, https, host) in [
        ("http://coordinator.invalid", false, "plain.invalid"),
        ("https://coordinator.invalid", true, "secure.invalid"),
    ] {
        let env = [&[("HELION_COORDINATOR", url)][..], &proxies[..]].concat();
        let fake = asked(&env).await;
        let clients = fake.clients.borrow();
        let proxy = clients[0].proxy.as_ref().expect("a proxy");
        assert_eq!(proxy.https, https);
        assert_eq!(proxy.url.host_str(), Some(host));
        assert_eq!(
            clients[0].connect_timeout,
            Some(std::time::Duration::from_secs(30))
        );
    }
    for url in ["http://localhost:1", "http://127.0.0.1:1", "http://[::1]:1"] {
        let env = [&[("HELION_COORDINATOR", url)][..], &proxies[..]].concat();
        assert!(
            asked(&env).await.clients.borrow()[0].proxy.is_none(),
            "{url}"
        );
    }
}

#[tokio::test]
async fn unusable_proxy_value_is_an_error() {
    for value in [
        "socks5://user:hunter22@proxy.invalid",
        "ftp://proxy.invalid",
        "http://[bad",
        "bad host",
        "http://",
    ] {
        let mut fake = at("http://coordinator.invalid");
        fake.env.insert("HTTP_PROXY", value.into());
        let out = fake.run(&["echo"]).await;
        assert_eq!(out.code, 1, "{value}");
        assert_eq!(
            out.stderr, "helion-run: HTTP_PROXY is not an http or https proxy URL\n",
            "{value}"
        );
        assert!(fake.clients.borrow().is_empty(), "{value}");
    }
}

#[tokio::test]
async fn http_proxy_is_refused_under_cgi() {
    let mut fake = at("http://coordinator.invalid");
    fake.env.insert("HTTP_PROXY", "proxy.invalid:1".into());
    fake.env.insert("REQUEST_METHOD", "GET".into());
    let out = fake.run(&["echo"]).await;
    assert_eq!(
        out.stderr,
        "helion-run: refusing to use HTTP_PROXY in a CGI environment\n"
    );
    assert!(fake.clients.borrow().is_empty());
}

/// Whether a request for `coordinator` reaches the proxy under `no_proxy`.
/// The targets are `.invalid` names and documentation addresses, so a request
/// that does not use the proxy goes nowhere.
async fn proxied(coordinator: &str, no_proxy: &str) -> bool {
    let (proxy, seen) = server(201, JOB_REPLY).await;
    let mut fake = at(coordinator);
    fake.env.insert("HTTP_PROXY", proxy);
    fake.env.insert("NO_PROXY", no_proxy.into());
    fake.connect_limit = Some(std::time::Duration::from_millis(500));
    fake.run(&["echo"]).await;
    let hits = seen.lock().unwrap().len();
    hits == 1
}

async fn check_no_proxy(cases: &[(&str, &str, bool)]) {
    for &(coordinator, no_proxy, through) in cases {
        assert_eq!(
            proxied(coordinator, no_proxy).await,
            through,
            "{coordinator} with NO_PROXY={no_proxy}"
        );
    }
}

#[tokio::test]
async fn no_proxy_wildcard_matches_as_go() {
    check_no_proxy(&[
        ("http://a.corp.invalid", "other.invalid", true),
        ("http://a.corp.invalid", "x.invalid, *.corp.invalid", false),
        ("http://acorp.invalid", "*.corp.invalid", true),
        ("http://h.invalid", "*", false),
        ("http://192.0.2.1", "*", false),
        ("http://[2001:db8::1]:8080", "*", false),
        ("http://192.0.2.1", "a.example, *", false),
    ])
    .await;
}

#[tokio::test]
async fn no_proxy_port_matches_as_go() {
    check_no_proxy(&[
        ("http://h.invalid:8080", " h.invalid:8080 ", false),
        ("http://h.invalid:8080", "h.invalid:9", true),
        ("http://h.invalid", "h.invalid:80", false),
        ("http://a.corp.invalid:8080", "*.corp.invalid:8080", false),
        ("http://h.invalid", "*:80", true),
        ("http://[2001:db8::1]:8080", "[2001:db8::1]:8080", false),
        ("http://[2001:db8::1]:8080", "[2001:db8::1]:9", true),
    ])
    .await;
}

#[tokio::test]
async fn no_proxy_ip_and_cidr_entries_still_match() {
    check_no_proxy(&[
        ("http://[2001:db8::1]:8080", "2001:db8::1", false),
        ("http://[2001:db8::1]", "2001:db8::/32", false),
        ("http://192.0.2.1", "192.0.2.0/24", false),
        ("http://192.0.2.1", "198.51.100.0/24", true),
    ])
    .await;
}

#[tokio::test]
async fn no_proxy_names_match_as_go() {
    check_no_proxy(&[
        ("http://b\u{fc}cher.invalid", "b\u{fc}cher.invalid", false),
        ("http://xn--bcher-kva.invalid", "B\u{dc}CHER.invalid", false),
        ("http://h.invalid", "H.Invalid", false),
        ("http://example.invalid", ".example.invalid", true),
        ("http://a.example.invalid", ".example.invalid", false),
        ("http://example.invalid", "*.example.invalid", true),
        ("http://a.example.invalid", "example.invalid", false),
        ("http://aexample.invalid", "example.invalid", true),
        ("http://h.invalid.", ":80", true),
        ("http://192.0.2.1", ".0.2.1", true),
        ("http://a.corp.invalid", "*corp.invalid", true),
    ])
    .await;
}

#[tokio::test]
async fn no_proxy_unmaps_ipv4_mapped_addresses() {
    check_no_proxy(&[
        ("http://[::ffff:192.0.2.1]", "192.0.2.1", false),
        ("http://[::ffff:192.0.2.1]", "192.0.2.0/24", false),
        ("http://192.0.2.1", "::ffff:192.0.2.1", false),
        ("http://192.0.2.1", "::ffff:192.0.2.0/120", false),
        ("http://192.0.2.1", "::/0", true),
        ("http://192.0.2.1", "0.0.0.0/0", false),
        ("http://[2001:db8::1]", "::/0", false),
        ("http://[::ffff:127.0.0.1]:1", "", false),
    ])
    .await;
}

#[tokio::test]
async fn no_proxy_reads_the_port_and_prefix_as_written() {
    check_no_proxy(&[
        ("http://h.invalid:080", "h.invalid:080", false),
        ("http://h.invalid:080", "h.invalid:80", true),
        ("http://user@h.invalid:080/base", "h.invalid:080", false),
        ("http://192.0.2.1:080", "192.0.2.1:080", false),
        ("http://192.0.2.1:8080", "192.0.2.1:9", true),
        ("http://192.0.2.1", "192.0.2.0/024", false),
        ("http://192.0.2.1", "192.0.2.9/24", false),
        ("http://192.0.2.1", "192.0.2.0/+24", true),
        ("http://192.0.2.1", "192.0.2.0/33", true),
        ("http://[2001:db8::1]", "[2001:db8::1]:80", false),
        ("http://[2001:db8::1]", "[2001:db8::1]", true),
    ])
    .await;
}

#[tokio::test]
async fn no_proxy_sees_the_host_as_written_and_as_dialled() {
    check_no_proxy(&[
        ("http://192.0.513", "192.0.513", false),
        ("http://user@192.0.513", "192.0.513", false),
        // Go proxies this one: it knows only the spelling that was written.
        ("http://192.0.513", "192.0.2.1", false),
    ])
    .await;
}
