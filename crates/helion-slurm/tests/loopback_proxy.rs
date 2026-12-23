//! An environment proxy must not see the token of a loopback `http://`
//! endpoint. This file is its own test binary because the proxy variables are
//! process-wide.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use helion_scheduler::backend::ComputeBackend;
use helion_slurm::{SlurmBackend, SlurmConfig};

/// Serves `listener`, counting requests and answering each with an empty job
/// list. Returns the count.
fn counting_server(listener: std::net::TcpListener) -> Arc<AtomicUsize> {
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let app = axum::Router::new().fallback(move || {
        seen.fetch_add(1, Ordering::SeqCst);
        async { r#"{"jobs":[],"errors":[]}"# }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    count
}

/// Polls once through a new backend on `url`. The poll itself fails (the job
/// is not listed); only where the request went matters.
async fn poll_once(url: String, allow_http: bool) {
    let work_dir = std::env::current_dir().unwrap();
    let cfg = SlurmConfig::from_lookup(&|k| match k {
        "HELION_SLURM_URL" => Some(url.clone()),
        "HELION_SLURM_ALLOW_HTTP" => allow_http.then(|| "1".to_string()),
        "HELION_SLURM_API_VERSION" => Some("v0.0.42".to_string()),
        "HELION_SLURM_USER" => Some("helion".to_string()),
        "HELION_SLURM_TOKEN" => Some("test-token".to_string()),
        "HELION_SLURM_WORK_DIR" => Some(work_dir.display().to_string()),
        _ => None,
    })
    .unwrap()
    .unwrap();
    let backend = SlurmBackend::new(cfg, tokio::runtime::Handle::current(), false).unwrap();
    let got = tokio::task::spawn_blocking(move || backend.poll("42"))
        .await
        .unwrap();
    assert!(got.is_err(), "{got:?}");
}

#[test]
fn loopback_http_skips_the_env_proxy() {
    // Every removal comes before the set: Windows variable names ignore case,
    // so removing `http_proxy` afterwards would undo it.
    for name in [
        "NO_PROXY",
        "no_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "REQUEST_METHOD",
    ] {
        std::env::remove_var(name);
    }
    let bind = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = bind();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    // Set before the runtime exists, so no other thread reads the environment.
    std::env::set_var("HTTP_PROXY", proxy_url);
    let slurm = bind();
    let slurm_url = format!("http://{}", slurm.local_addr().unwrap());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let proxied = counting_server(proxy);
        let direct = counting_server(slurm);

        poll_once(slurm_url, false).await;
        assert_eq!(direct.load(Ordering::SeqCst), 1);
        assert_eq!(proxied.load(Ordering::SeqCst), 0);

        // Positive control: the proxy variable is honoured at all.
        poll_once("http://slurm.test:6820".to_string(), true).await;
        assert_eq!(proxied.load(Ordering::SeqCst), 1);
    });
}
