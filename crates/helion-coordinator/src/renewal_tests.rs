//! Runs `coordinator_renewal_loop` against real listeners and a real dial. Real
//! time throughout: certificate checks read the system clock.

use std::sync::Mutex;
use std::time::SystemTime;

use axum_server::tls_rustls::RustlsConfig;
use futures_util::StreamExt;
use helion_pqcrypto::cosign_tls::CosignPolicy;
use helion_pqcrypto::{renewal, CA};
use helion_proto::node_service_server::{NodeService, NodeServiceServer};
use helion_proto::{Ack, CancelRequest, DispatchAck, DispatchRequest, Empty, NodeMetrics};
use helion_scheduler::node_record::NodeRecord;
use helion_scheduler::record::JobRecord;
use helion_scheduler::recovery::NodeDispatcher;
use tonic::{Request, Response, Status};

use super::*;

const COORDINATOR: &str = "helion-coordinator";
const NODE: &str = "node-1";
const LIMIT: Duration = Duration::from_secs(15);

/// Records the certificate of each caller that dispatches to it.
#[derive(Default)]
struct FakeNode {
    peers: Arc<Mutex<Vec<Vec<u8>>>>,
}

#[tonic::async_trait]
impl NodeService for FakeNode {
    async fn dispatch(
        &self,
        request: Request<DispatchRequest>,
    ) -> Result<Response<DispatchAck>, Status> {
        if let Some(leaf) = request.peer_certs().and_then(|c| c.first().cloned()) {
            self.peers.lock().unwrap().push(leaf.as_ref().to_vec());
        }
        Ok(Response::new(DispatchAck {
            job_id: request.into_inner().job_id,
            accepted: true,
            error: String::new(),
        }))
    }

    async fn cancel(&self, _request: Request<CancelRequest>) -> Result<Response<Ack>, Status> {
        unimplemented!()
    }

    async fn get_metrics(&self, _request: Request<Empty>) -> Result<Response<NodeMetrics>, Status> {
        unimplemented!()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn renewed_coordinator_accepts_and_dials_new_connections_after_first_certificate_expires() {
    helion_pqcrypto::ca::ensure_crypto_provider();
    let ca = Arc::new(CA::new(None).unwrap());
    // Issued before the lifetime is shortened: the node's certificate stays valid.
    let node = ca.issue_node_cert(NODE, &[]).unwrap();
    ca.set_node_cert_ttl(Duration::from_secs(8));
    let first = ca.issue_node_cert(COORDINATOR, &[]).unwrap();

    let node_dial = NodeDialConfig::from_bundle(
        ca.cert_pem(),
        &first.cert_pem,
        &first.key_pem,
        false,
        false,
        CosignPolicy::default(),
    )
    .unwrap();
    let (grpc_tx, grpc_rx) = tokio::sync::watch::channel(
        grpc_server_config(&ca, &first.cert_pem, &first.key_pem, false).unwrap(),
    );
    let rest = RustlsConfig::from_config(
        rest_server_config(&ca, &first.cert_pem, &first.key_pem, false)
            .unwrap()
            .0,
    );
    let first_rest = rest.get_inner();

    tokio::spawn(coordinator_renewal_loop(
        ca.clone(),
        COORDINATOR.to_string(),
        false,
        node_dial.clone(),
        grpc_tx,
        Some(rest.clone()),
        first.cert_pem.clone(),
    ));

    let expiry = renewal::not_after(&first.cert_pem).unwrap() + Duration::from_millis(1500);
    tokio::time::sleep(expiry.duration_since(SystemTime::now()).unwrap_or_default()).await;

    // Node to coordinator: a new handshake against the gRPC listener.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut accepted = Box::pin(helion_api::tls_incoming(listener, grpc_rx));
    let client_cfg = helion_pqcrypto::ca::tls13_client_config(
        ca.cert_pem(),
        Some((&node.cert_pem, &node.key_pem)),
        &CosignPolicy::default(),
    )
    .unwrap();
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let server_name = rustls::pki_types::ServerName::try_from(COORDINATOR).unwrap();
    let _client = tokio::time::timeout(
        LIMIT,
        tokio_rustls::TlsConnector::from(Arc::new(client_cfg)).connect(server_name, tcp),
    )
    .await
    .expect("node to coordinator handshake timed out")
    .expect("node to coordinator handshake");
    tokio::time::timeout(LIMIT, accepted.next())
        .await
        .expect("gRPC listener accepted nothing")
        .expect("accept stream ended")
        .expect("accepted stream");

    // Coordinator to node: a real dispatch.
    let mut listener_cfg = helion_pqcrypto::node_tls::node_listener_config(
        ca.cert_pem(),
        &node.cert_pem,
        &node.key_pem,
        COORDINATOR,
        &CosignPolicy::default(),
    )
    .unwrap();
    listener_cfg.alpn_protocols = vec![b"h2".to_vec()];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_addr = listener.local_addr().unwrap().to_string();
    let (_listener_tx, listener_rx) = tokio::sync::watch::channel(Arc::new(listener_cfg));
    let incoming = helion_api::tls_incoming(listener, listener_rx);
    let fake = FakeNode::default();
    let peers = fake.peers.clone();
    tokio::spawn(async move {
        GrpcServer::builder()
            .add_service(NodeServiceServer::new(fake))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    let dispatcher = GrpcNodeDispatcher::new(tokio::runtime::Handle::current(), node_dial.clone());
    let record = NodeRecord::new(NODE, node_addr);
    let job = JobRecord::new("job-1");
    tokio::time::timeout(
        LIMIT,
        tokio::task::spawn_blocking(move || dispatcher.dispatch_to_node(&record, &job)),
    )
    .await
    .expect("dispatch timed out")
    .unwrap()
    .expect("dispatch to the node");
    let first_der = pem::parse(&first.cert_pem).unwrap();
    let presented = peers.lock().unwrap().first().cloned().expect("peer cert");
    assert_ne!(presented, first_der.contents());

    // REST: the listener's config was replaced.
    assert!(!Arc::ptr_eq(&first_rest, &rest.get_inner()));
}
