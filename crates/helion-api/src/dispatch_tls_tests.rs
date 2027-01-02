//! Dispatch over a real TCP connection (#213): [`GrpcNodeDispatcher`] against
//! a node serving the dispatch listener config, and the plaintext refusals.
//! Each refusal counts the dispatches the node received.

use super::*;
use helion_pqcrypto::ca::{ensure_crypto_provider, IssuedCert, CA};
use helion_pqcrypto::node_tls::node_listener_config;
use helion_pqcrypto::paramset::PqcDsa;
use helion_proto::node_service_server::{NodeService, NodeServiceServer};
use helion_proto::{Ack, CancelRequest, DispatchAck, Empty, NodeMetrics};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tonic::{Request, Response, Status};

const COORDINATOR: &str = "helion-coordinator";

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

/// A node on loopback TCP serving `node` as its certificate, behind the accept
/// loop and the coordinator-only listener config.
async fn spawn_tls_node(ca: &CA, node: &IssuedCert) -> (SocketAddr, Arc<AtomicUsize>) {
    let mut cfg = node_listener_config(
        ca.cert_pem(),
        &node.cert_pem,
        &node.key_pem,
        COORDINATOR,
        &ca.cosign_policy(),
    )
    .unwrap();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let (_cfg_tx, cfg_rx) = tokio::sync::watch::channel(Arc::new(cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = crate::tls_incoming(listener, cfg_rx);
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

async fn spawn_plaintext_node() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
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

fn dial_config(ca: &CA, pqc_required: bool, allow_plaintext: bool) -> NodeDialConfig {
    let coordinator = ca.issue_node_cert(COORDINATOR, &[]).unwrap();
    NodeDialConfig::from_bundle(
        ca.cert_pem(),
        &coordinator.cert_pem,
        &coordinator.key_pem,
        pqc_required,
        allow_plaintext,
        ca.cosign_policy(),
    )
    .unwrap()
}

/// Dispatches one job to the node record `node-1` at `address`.
async fn dispatch(dial: NodeDialConfig, address: String) -> Result<(), String> {
    let dispatcher = GrpcNodeDispatcher::new(tokio::runtime::Handle::current(), dial);
    let node = NodeRecord::new("node-1", address);
    let job = JobRecord::new("job-1");
    tokio::task::spawn_blocking(move || dispatcher.dispatch_to_node(&node, &job))
        .await
        .unwrap()
}

#[tokio::test]
async fn dispatch_over_tls_reaches_the_node() {
    let ca = new_ca();
    let node = ca.issue_node_cert("node-1", &[]).unwrap();
    let (addr, dispatched) = spawn_tls_node(&ca, &node).await;

    let result = dispatch(dial_config(&ca, false, false), addr.to_string()).await;

    assert_eq!(result, Ok(()));
    assert_eq!(dispatched.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dispatch_refuses_another_cn_under_the_right_san() {
    let ca = new_ca();
    let node = ca.issue_node_cert("node-2", &["node-1".into()]).unwrap();
    let (addr, dispatched) = spawn_tls_node(&ca, &node).await;

    let result = dispatch(dial_config(&ca, false, false), addr.to_string()).await;

    let err = result.unwrap_err();
    assert!(err.contains("TLS connect failed"), "{err}");
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dispatch_refuses_the_wrong_node() {
    let ca = new_ca();
    let node = ca.issue_node_cert("node-2", &[]).unwrap();
    let (addr, dispatched) = spawn_tls_node(&ca, &node).await;

    let result = dispatch(dial_config(&ca, false, false), addr.to_string()).await;

    let err = result.unwrap_err();
    assert!(err.contains("TLS connect failed"), "{err}");
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn plaintext_address_is_refused_by_default() {
    let ca = new_ca();
    let (addr, dispatched) = spawn_plaintext_node().await;

    let result = dispatch(dial_config(&ca, false, false), format!("http://{addr}")).await;

    let err = result.unwrap_err();
    assert!(err.contains("plaintext http:// address refused"), "{err}");
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn plaintext_address_is_refused_under_pqc_required() {
    let ca = new_ca();
    let (addr, dispatched) = spawn_plaintext_node().await;

    let result = dispatch(dial_config(&ca, true, true), format!("http://{addr}")).await;

    let err = result.unwrap_err();
    assert!(err.contains("HELION_PQC_REQUIRED"), "{err}");
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dispatch_refuses_a_node_of_another_ca() {
    let ca = new_ca();
    let node = new_ca().issue_node_cert("node-1", &[]).unwrap();
    // The listener still trusts the dialer's CA, so only the dialer can refuse.
    let (addr, dispatched) = spawn_tls_node(&ca, &node).await;

    let result = dispatch(dial_config(&ca, false, false), addr.to_string()).await;

    let err = result.unwrap_err();
    assert!(err.contains("TLS connect failed"), "{err}");
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
}
