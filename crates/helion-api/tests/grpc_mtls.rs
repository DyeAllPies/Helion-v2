//! The coordinator's gRPC service over a real mTLS listener: the transport,
//! the peer interceptor and `Register` together.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use helion_api::CoordinatorServer;
use helion_pqcrypto::ca::{ensure_crypto_provider, tls13_client_config, CA};
use helion_pqcrypto::cosign_tls::CosignPolicy;
use helion_pqcrypto::paramset::PqcDsa;
use helion_proto::coordinator_service_client::CoordinatorServiceClient;
use helion_proto::coordinator_service_server::CoordinatorServiceServer;
use helion_proto::RegisterRequest;
use helion_scheduler::join_policy::JoinPolicy;
use helion_scheduler::registry::NodeRegistry;
use helion_scheduler::store::JobStore;
use tonic::transport::Channel;

fn new_ca() -> CA {
    ensure_crypto_provider();
    CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap()
}

/// Serves the coordinator on loopback behind the mTLS accept loop, with a
/// certificate of `ca`.
async fn spawn_coordinator(ca: &CA) -> (tempfile::TempDir, SocketAddr, Arc<NodeRegistry>) {
    let dir = tempfile::tempdir().unwrap();
    let jobs = Arc::new(JobStore::open(dir.path().join("jobs")).unwrap());
    let registry =
        Arc::new(NodeRegistry::open(dir.path().join("nodes"), Duration::from_secs(10)).unwrap());
    let server = CoordinatorServer::new(jobs)
        .with_registry(Arc::clone(&registry), 10)
        .with_join_policy(JoinPolicy::Open);

    let leaf = ca.issue_node_cert("helion-coordinator", &[]).unwrap();
    let mut cfg = ca
        .server_tls_config_with_client_auth(&leaf.cert_pem, &leaf.key_pem, false)
        .unwrap();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let (_cfg_tx, cfg_rx) = tokio::sync::watch::channel(Arc::new(cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = helion_api::tls_incoming(listener, cfg_rx);
    let service =
        CoordinatorServiceServer::with_interceptor(server, helion_api::peer_interceptor());
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    (dir, addr, registry)
}

/// Registers `node-1` over TLS, trusting `server_ca` and presenting a `node-1`
/// certificate of `client_ca`.
async fn register(addr: SocketAddr, server_ca: &CA, client_ca: &CA) -> Result<String, String> {
    let leaf = client_ca.issue_node_cert("node-1", &[]).unwrap();
    let mut cfg = tls13_client_config(
        server_ca.cert_pem(),
        Some((&leaf.cert_pem, &leaf.key_pem)),
        &CosignPolicy::new(false, |_| {}),
    )
    .unwrap();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let cfg = Arc::new(cfg);

    let connector = tower::service_fn(move |_: tonic::transport::Uri| {
        let cfg = Arc::clone(&cfg);
        async move {
            let tcp = tokio::net::TcpStream::connect(addr).await?;
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let tls = tokio_rustls::TlsConnector::from(cfg)
                .connect(name, tcp)
                .await?;
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
        }
    });
    let call = async {
        // The channel URI is plain http: the connector does the TLS.
        let channel = Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect_with_connector(connector)
            .await
            .map_err(|e| format!("connect: {e}"))?;
        CoordinatorServiceClient::new(channel)
            .register(RegisterRequest {
                node_id: "node-1".into(),
                address: "10.0.0.1:9090".into(),
                ..Default::default()
            })
            .await
            .map(|r| r.into_inner().node_id)
            .map_err(|e| format!("register: {e}"))
    };
    tokio::time::timeout(Duration::from_secs(30), call)
        .await
        .expect("the register call did not return")
}

#[tokio::test]
async fn register_over_mtls_returns_the_node_id() {
    let ca = new_ca();
    let (_dir, addr, registry) = spawn_coordinator(&ca).await;

    let node_id = register(addr, &ca, &ca).await;

    assert_eq!(node_id, Ok("node-1".to_string()));
    assert!(registry.lookup("node-1").is_some());
}

#[tokio::test]
async fn a_client_certificate_of_another_ca_is_refused() {
    let ca = new_ca();
    let (_dir, addr, registry) = spawn_coordinator(&ca).await;

    let result = register(addr, &ca, &new_ca()).await;

    assert!(result.is_err(), "registered: {result:?}");
    assert!(registry.is_empty());
}
