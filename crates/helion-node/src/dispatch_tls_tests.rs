//! Who reaches `Dispatch` through the node listener over a real TCP connection
//! (#213). A TLS 1.3 client finishes its handshake before the server rejects
//! its certificate, so a refusal is read from the failed call and from the
//! count of dispatches the service received.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use helion_pqcrypto::ca::{ensure_crypto_provider, tls13_client_config, IssuedCert, CA};
use helion_pqcrypto::node_tls::coordinator_dial_config;
use helion_pqcrypto::paramset::PqcDsa;
use helion_proto::node_service_client::NodeServiceClient;
use helion_proto::node_service_server::{NodeService, NodeServiceServer};
use helion_proto::{Ack, CancelRequest, DispatchAck, DispatchRequest, Empty, NodeMetrics};
use tonic::{Request, Response, Status};

const COORDINATOR: &str = "helion-coordinator";
const NODE: &str = "node-1";

struct CountingNode {
    dispatched: Arc<AtomicUsize>,
}

#[tonic::async_trait]
impl NodeService for CountingNode {
    async fn dispatch(
        &self,
        request: Request<DispatchRequest>,
    ) -> Result<Response<DispatchAck>, Status> {
        self.dispatched.fetch_add(1, Ordering::SeqCst);
        Ok(Response::new(DispatchAck {
            job_id: request.into_inner().job_id,
            accepted: true,
            error: String::new(),
        }))
    }

    async fn cancel(&self, _request: Request<CancelRequest>) -> Result<Response<Ack>, Status> {
        Ok(Response::new(Ack { ok: true }))
    }

    async fn get_metrics(&self, _request: Request<Empty>) -> Result<Response<NodeMetrics>, Status> {
        Ok(Response::new(NodeMetrics::default()))
    }
}

fn new_ca() -> CA {
    ensure_crypto_provider();
    CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap()
}

/// The node's listener as start-up builds it, with `HELION_PQC_REQUIRED` on.
async fn spawn_listener(ca: &CA) -> (SocketAddr, Arc<AtomicUsize>) {
    let node = ca.issue_node_cert(NODE, &[]).unwrap();
    let (cfg, _posture) = crate::node_listener_server_config(
        ca.cert_pem(),
        &node.cert_pem,
        &node.key_pem,
        COORDINATOR,
        true,
        &ca.cosign_policy(),
    )
    .unwrap();
    let (_cfg_tx, cfg_rx) = tokio::sync::watch::channel(cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = crate::tls_listener::tls_incoming(listener, cfg_rx);
    let dispatched = Arc::new(AtomicUsize::new(0));
    let service = CountingNode {
        dispatched: Arc::clone(&dispatched),
    };
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(NodeServiceServer::new(service))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    (addr, dispatched)
}

/// A dial config trusting `ca` and presenting `cert`.
fn dial_as(ca: &CA, cert: &IssuedCert) -> rustls::ClientConfig {
    coordinator_dial_config(
        ca.cert_pem(),
        &cert.cert_pem,
        &cert.key_pem,
        &ca.cosign_policy(),
    )
    .unwrap()
}

/// Connects to `addr` as node `node-1` and sends one `Dispatch`.
async fn connect_and_dispatch(
    addr: SocketAddr,
    mut cfg: rustls::ClientConfig,
) -> Result<(), String> {
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let cfg = Arc::new(cfg);
    let server_name = rustls::pki_types::ServerName::try_from(NODE).unwrap();
    let connector = tower::service_fn(move |_: tonic::transport::Uri| {
        let cfg = Arc::clone(&cfg);
        let server_name = server_name.clone();
        async move {
            let tcp = tokio::net::TcpStream::connect(addr).await?;
            let tls = tokio_rustls::TlsConnector::from(cfg)
                .connect(server_name, tcp)
                .await?;
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
        }
    });
    let attempt = async {
        let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
            .map_err(|e| e.to_string())?
            .connect_with_connector(connector)
            .await
            .map_err(|e| format!("connect: {e}"))?;
        NodeServiceClient::new(channel)
            .dispatch(DispatchRequest {
                job_id: "job-1".into(),
                ..Default::default()
            })
            .await
            .map_err(|e| format!("dispatch: {e}"))?;
        Ok::<(), String>(())
    };
    tokio::time::timeout(Duration::from_secs(20), attempt)
        .await
        .expect("connect and dispatch timed out")
}

/// The coordinator gets through this listener; the count is then reset.
async fn coordinator_gets_through(ca: &CA, addr: SocketAddr, dispatched: &AtomicUsize) {
    let coordinator = ca.issue_node_cert(COORDINATOR, &[]).unwrap();
    let result = connect_and_dispatch(addr, dial_as(ca, &coordinator)).await;
    assert_eq!(result, Ok(()));
    assert_eq!(dispatched.swap(0, Ordering::SeqCst), 1);
}

async fn assert_refused(addr: SocketAddr, dispatched: &AtomicUsize, cfg: rustls::ClientConfig) {
    let result = connect_and_dispatch(addr, cfg).await;
    assert!(result.is_err(), "the listener accepted the caller");
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn coordinator_reaches_dispatch() {
    let ca = new_ca();
    let (addr, dispatched) = spawn_listener(&ca).await;

    coordinator_gets_through(&ca, addr, &dispatched).await;
}

#[tokio::test]
async fn no_client_certificate_never_reaches_dispatch() {
    let ca = new_ca();
    let (addr, dispatched) = spawn_listener(&ca).await;
    coordinator_gets_through(&ca, addr, &dispatched).await;

    let cfg = tls13_client_config(ca.cert_pem(), None, &ca.cosign_policy()).unwrap();

    assert_refused(addr, &dispatched, cfg).await;
}

#[tokio::test]
async fn another_node_never_reaches_dispatch() {
    let ca = new_ca();
    let (addr, dispatched) = spawn_listener(&ca).await;
    coordinator_gets_through(&ca, addr, &dispatched).await;

    let other = ca.issue_node_cert("node-2", &[]).unwrap();

    assert_refused(addr, &dispatched, dial_as(&ca, &other)).await;
}

#[tokio::test]
async fn operator_never_reaches_dispatch() {
    let ca = new_ca();
    let (addr, dispatched) = spawn_listener(&ca).await;
    coordinator_gets_through(&ca, addr, &dispatched).await;

    let operator = ca.issue_operator_cert(COORDINATOR, None).unwrap();

    assert_refused(addr, &dispatched, dial_as(&ca, &operator)).await;
}

#[tokio::test]
async fn another_ca_never_reaches_dispatch() {
    let ca_a = new_ca();
    let ca_b = new_ca();
    let (addr, dispatched) = spawn_listener(&ca_a).await;
    coordinator_gets_through(&ca_a, addr, &dispatched).await;

    // Trusts the node's CA, but presents a coordinator certificate from another.
    let foreign = ca_b.issue_node_cert(COORDINATOR, &[]).unwrap();

    assert_refused(addr, &dispatched, dial_as(&ca_a, &foreign)).await;
}
