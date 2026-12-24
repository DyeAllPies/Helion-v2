//! Runs `renew_node_certificate_loop` against a fake coordinator over real
//! mTLS. Real time throughout: certificate checks read the system clock.

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use helion_pqcrypto::ca::IssuedCert;
use helion_pqcrypto::cosign_tls::CosignPolicy;
use helion_pqcrypto::{renewal, CA};
use helion_proto::coordinator_service_server::{CoordinatorService, CoordinatorServiceServer};
use helion_proto::node_service_client::NodeServiceClient;
use helion_proto::{Ack, Empty, HeartbeatAck, JobResult, LogChunk, RegisterResponse, ServiceEvent};
use tonic::{Request, Response, Status};

use super::*;

const COORDINATOR: &str = "helion-coordinator";
const NODE: &str = "node-1";
const PROBE: &str = "node-1-probe";
const LIMIT: Duration = Duration::from_secs(15);

/// Each `register` caller's node id and peer certificate, in call order.
type Calls = Vec<(String, Option<Vec<u8>>)>;

struct FakeCoordinator {
    ca: Arc<CA>,
    refuse: bool,
    count: AtomicUsize,
    calls: Mutex<Calls>,
}

impl FakeCoordinator {
    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }
}

#[tonic::async_trait]
impl CoordinatorService for FakeCoordinator {
    async fn register(
        &self,
        request: Request<RegisterRequest>,
    ) -> Result<Response<RegisterResponse>, Status> {
        let peer = request
            .peer_certs()
            .and_then(|certs| certs.first().map(|leaf| leaf.as_ref().to_vec()));
        let node_id = request.into_inner().node_id;
        self.calls.lock().unwrap().push((node_id.clone(), peer));
        self.count.fetch_add(1, Ordering::SeqCst);
        if self.refuse {
            return Err(Status::permission_denied("refused"));
        }
        let issued = self
            .ca
            .issue_node_cert(&node_id, &[])
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(RegisterResponse {
            signed_certificate: format!("{}{}", issued.cert_pem, issued.key_pem).into_bytes(),
            ..Default::default()
        }))
    }

    type HeartbeatStream = std::pin::Pin<
        Box<dyn tonic::codegen::tokio_stream::Stream<Item = Result<HeartbeatAck, Status>> + Send>,
    >;

    async fn heartbeat(
        &self,
        _request: Request<tonic::Streaming<HeartbeatMessage>>,
    ) -> Result<Response<Self::HeartbeatStream>, Status> {
        unimplemented!()
    }

    async fn report_result(&self, _request: Request<JobResult>) -> Result<Response<Ack>, Status> {
        unimplemented!()
    }

    async fn stream_logs(
        &self,
        _request: Request<tonic::Streaming<LogChunk>>,
    ) -> Result<Response<Ack>, Status> {
        unimplemented!()
    }

    async fn report_service_event(
        &self,
        _request: Request<ServiceEvent>,
    ) -> Result<Response<Ack>, Status> {
        unimplemented!()
    }
}

/// A CA, the coordinator's long-lived certificate and the node's first one.
struct Cluster {
    ca: Arc<CA>,
    coordinator: IssuedCert,
    node: IssuedCert,
}

/// The coordinator's certificate is issued before the lifetime is shortened, so
/// only the node's certificates expire during a test.
fn cluster(node_ttl: Duration) -> Cluster {
    helion_pqcrypto::ca::ensure_crypto_provider();
    let ca = Arc::new(CA::new(None).unwrap());
    let coordinator = ca.issue_node_cert(COORDINATOR, &[]).unwrap();
    ca.set_node_cert_ttl(node_ttl);
    let node = ca.issue_node_cert(NODE, &[]).unwrap();
    Cluster {
        ca,
        coordinator,
        node,
    }
}

async fn spawn_coordinator(cluster: &Cluster, refuse: bool) -> (String, Arc<FakeCoordinator>) {
    let mut cfg = cluster
        .ca
        .server_tls_config_with_client_auth(
            &cluster.coordinator.cert_pem,
            &cluster.coordinator.key_pem,
            false,
        )
        .unwrap();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let fake = Arc::new(FakeCoordinator {
        ca: cluster.ca.clone(),
        refuse,
        count: AtomicUsize::new(0),
        calls: Mutex::new(Vec::new()),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("https://{}", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::watch::channel(Arc::new(cfg));
    let incoming = tls_listener::tls_incoming(listener, rx);
    let served = fake.clone();
    tokio::spawn(async move {
        let _keep = tx;
        tonic::transport::Server::builder()
            .add_service(CoordinatorServiceServer::from_arc(served))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    (endpoint, fake)
}

/// The arguments `renew_node_certificate_loop` takes, built as `main` builds them.
struct LoopSetup {
    ctx: ReconnectCtx,
    client: CoordinatorServiceClient<Channel>,
    client_cfg_tx: tokio::sync::watch::Sender<Arc<rustls::ClientConfig>>,
    listener_cfg_tx: tokio::sync::watch::Sender<Arc<rustls::ServerConfig>>,
    listener_cfg_rx: tokio::sync::watch::Receiver<Arc<rustls::ServerConfig>>,
}

fn loop_setup(cluster: &Cluster, endpoint: &str) -> LoopSetup {
    let cosign = CosignPolicy::default();
    let ctx = ReconnectCtx {
        endpoint: endpoint.to_string(),
        ca_cert_pem: cluster.ca.cert_pem().to_string(),
        coordinator_identity: COORDINATOR.to_string(),
        pqc_required: false,
        cosign: cosign.clone(),
        join_token: None,
        identity: None,
    };
    let client_cfg = coordinator_client_config(
        &ctx.ca_cert_pem,
        Some((&cluster.node.cert_pem, &cluster.node.key_pem)),
        false,
        &cosign,
    )
    .unwrap();
    let (client_cfg_tx, client_cfg_rx) = tokio::sync::watch::channel(client_cfg);
    let client =
        CoordinatorServiceClient::new(mtls_channel(endpoint, client_cfg_rx, COORDINATOR).unwrap());
    let (listener_cfg, _) = node_listener_server_config(
        &ctx.ca_cert_pem,
        &cluster.node.cert_pem,
        &cluster.node.key_pem,
        COORDINATOR,
        false,
        &cosign,
    )
    .unwrap();
    let (listener_cfg_tx, listener_cfg_rx) = tokio::sync::watch::channel(listener_cfg);
    LoopSetup {
        ctx,
        client,
        client_cfg_tx,
        listener_cfg_tx,
        listener_cfg_rx,
    }
}

fn spawn_loop(cluster: &Cluster, setup: LoopSetup) {
    tokio::spawn(renew_node_certificate_loop(
        setup.ctx,
        NODE.to_string(),
        "127.0.0.1:9100".to_string(),
        cluster.node.cert_pem.clone(),
        setup.client,
        setup.client_cfg_tx,
        setup.listener_cfg_tx,
    ));
}

/// The coordinator's side of a dial to the node, over its own new TLS config so
/// no session is resumed (which would skip the certificate check).
fn dial_node(cluster: &Cluster, endpoint: &str) -> NodeServiceClient<Channel> {
    let mut cfg = helion_pqcrypto::node_tls::coordinator_dial_config(
        cluster.ca.cert_pem(),
        &cluster.coordinator.cert_pem,
        &cluster.coordinator.key_pem,
        &CosignPolicy::default(),
    )
    .unwrap();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let (_tx, rx) = tokio::sync::watch::channel(Arc::new(cfg));
    NodeServiceClient::new(mtls_channel(endpoint, rx, NODE).unwrap())
}

async fn metrics(client: &mut NodeServiceClient<Channel>) {
    tokio::time::timeout(LIMIT, client.get_metrics(Empty {}))
        .await
        .expect("get_metrics timed out")
        .expect("get_metrics");
}

async fn wait_for_first_call(fake: &FakeCoordinator) {
    tokio::time::timeout(LIMIT, async {
        while fake.count() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the loop never registered");
}

#[tokio::test(flavor = "multi_thread")]
async fn renewed_node_accepts_and_makes_new_connections_after_first_certificate_expires() {
    let cluster = cluster(Duration::from_secs(8));
    let (coordinator_endpoint, fake) = spawn_coordinator(&cluster, false).await;
    let setup = loop_setup(&cluster, &coordinator_endpoint);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_endpoint = format!("https://{}", listener.local_addr().unwrap());
    let incoming = tls_listener::tls_incoming(listener, setup.listener_cfg_rx.clone());
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(NodeServiceServer::new(server::Server::new(
                "/nonexistent.sock",
                NODE,
            )))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });

    let mut early = dial_node(&cluster, &node_endpoint);
    metrics(&mut early).await;

    let renewed_cfg = setup.client_cfg_tx.subscribe();
    spawn_loop(&cluster, setup);

    let expiry = renewal::not_after(&cluster.node.cert_pem).unwrap() + Duration::from_millis(1500);
    tokio::time::sleep(expiry.duration_since(SystemTime::now()).unwrap_or_default()).await;

    metrics(&mut dial_node(&cluster, &node_endpoint)).await;

    let channel = mtls_channel(&coordinator_endpoint, renewed_cfg, COORDINATOR).unwrap();
    let mut probe = CoordinatorServiceClient::new(channel);
    let request = RegisterRequest {
        node_id: PROBE.to_string(),
        ..Default::default()
    };
    tokio::time::timeout(LIMIT, probe.register(request))
        .await
        .expect("register timed out")
        .expect("register over a new channel");

    {
        let calls = fake.calls.lock().unwrap();
        let first = &calls.first().expect("the loop's first register").1;
        let probed = &calls
            .iter()
            .find(|(id, _)| id == PROBE)
            .expect("probe call")
            .1;
        assert!(first.is_some() && probed.is_some());
        assert_ne!(
            first, probed,
            "the node still presents its first certificate"
        );
    }

    metrics(&mut early).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn already_due_renewed_certificate_waits_before_the_next_renewal() {
    let cluster = cluster(Duration::ZERO);
    let (endpoint, fake) = spawn_coordinator(&cluster, false).await;
    spawn_loop(&cluster, loop_setup(&cluster, &endpoint));

    wait_for_first_call(&fake).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(fake.count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_renewal_keeps_the_old_certificate_and_waits() {
    let cluster = cluster(Duration::ZERO);
    let (endpoint, fake) = spawn_coordinator(&cluster, true).await;
    let setup = loop_setup(&cluster, &endpoint);
    let client_rx = setup.client_cfg_tx.subscribe();
    let listener_rx = setup.listener_cfg_rx.clone();
    let initial_client = client_rx.borrow().clone();
    let initial_listener = listener_rx.borrow().clone();
    spawn_loop(&cluster, setup);

    wait_for_first_call(&fake).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(fake.count(), 1);
    assert!(Arc::ptr_eq(&client_rx.borrow(), &initial_client));
    assert!(Arc::ptr_eq(&listener_rx.borrow(), &initial_listener));
}
