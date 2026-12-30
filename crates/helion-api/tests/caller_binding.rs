//! The coordinator's RPCs bind the caller to its TLS client certificate (#218),
//! exercised over a real handshake through `tls_incoming` and `peer_interceptor`.

#![allow(clippy::result_large_err)] // tonic::Status is the error type gRPC code returns

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use helion_api::{AdminApiState, AuthState, CoordinatorServer, RateLimiter, StreamRegistry};
use helion_pqcrypto::cosign_tls::CosignPolicy;
use helion_pqcrypto::{join_token, CA};
use helion_proto::coordinator_service_client::CoordinatorServiceClient;
use helion_proto::coordinator_service_server::CoordinatorServiceServer;
use helion_proto::{
    HeartbeatAck, HeartbeatMessage, JobResult, LogChunk, RegisterRequest, RegisterResponse,
    ServiceEvent,
};
use helion_scheduler::join_policy::JoinPolicy;
use helion_scheduler::registry::{NodeRegistry, RegisterAuth};
use helion_scheduler::store::JobStore;
use tonic::transport::Channel;
use tonic::{Code, Request, Status};

const COORDINATOR: &str = "helion-coordinator";
const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const WRONG_TOKEN: &str = "fedcba9876543210fedcba9876543210";

type Client = CoordinatorServiceClient<Channel>;

/// A coordinator with node-1 and node-2 enrolled, serving on loopback.
struct Rig {
    dir: tempfile::TempDir,
    ca: Arc<CA>,
    registry: Arc<NodeRegistry>,
    streams: StreamRegistry,
    addr: SocketAddr,
}

fn token_policy() -> JoinPolicy {
    JoinPolicy::from_values(Some(TOKEN), None).unwrap()
}

async fn serve(policy: JoinPolicy, tls: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let ca = Arc::new(CA::new(None).unwrap());
    let registry =
        Arc::new(NodeRegistry::open(dir.path().join("nodes"), Duration::from_secs(30)).unwrap());
    registry.set_ca(Arc::clone(&ca));
    registry.set_coordinator_identity(COORDINATOR);
    for (node, address) in [("node-1", "10.0.0.1:9090"), ("node-2", "10.0.0.2:9090")] {
        registry
            .register(
                node,
                address,
                Default::default(),
                None,
                &RegisterAuth::admitted(),
            )
            .unwrap();
    }

    let jobs = Arc::new(JobStore::open(dir.path().join("jobs")).unwrap());
    let server = CoordinatorServer::new(jobs)
        .with_registry(Arc::clone(&registry), 10)
        .with_join_policy(policy);
    let streams = server.stream_registry();
    let service =
        CoordinatorServiceServer::with_interceptor(server, helion_api::peer_interceptor());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = tonic::transport::Server::builder().add_service(service);
    if tls {
        let issued = ca.issue_node_cert(COORDINATOR, &[]).unwrap();
        let mut cfg = ca
            .server_tls_config_with_client_auth(&issued.cert_pem, &issued.key_pem, false)
            .unwrap();
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        let (_cfg_tx, cfg_rx) = tokio::sync::watch::channel(Arc::new(cfg));
        let incoming = helion_api::tls_incoming(listener, cfg_rx);
        tokio::spawn(async move { router.serve_with_incoming(incoming).await.unwrap() });
    } else {
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        tokio::spawn(async move { router.serve_with_incoming(incoming).await.unwrap() });
    }

    Rig {
        dir,
        ca,
        registry,
        streams,
        addr,
    }
}

impl Rig {
    /// A client over TLS that presents a certificate issued to `node`, or none.
    /// The connector mirrors the node agent's: tonic's own TLS is not used.
    fn client(&self, node: Option<&str>) -> Client {
        let issued = node.map(|n| self.ca.issue_node_cert(n, &[]).unwrap());
        let identity = issued
            .as_ref()
            .map(|c| (c.cert_pem.as_str(), c.key_pem.as_str()));
        let mut cfg = helion_pqcrypto::ca::tls13_client_config(
            self.ca.cert_pem(),
            identity,
            &CosignPolicy::default(),
        )
        .unwrap();
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        let cfg = Arc::new(cfg);
        let server_name = rustls::pki_types::ServerName::try_from(COORDINATOR).unwrap();

        let connector = tower::service_fn(move |uri: tonic::transport::Uri| {
            let cfg = Arc::clone(&cfg);
            let server_name = server_name.clone();
            async move {
                let host = uri.host().unwrap_or_default().to_string();
                let port = uri.port_u16().unwrap_or(443);
                let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
                tcp.set_nodelay(true)?;
                let tls = tokio_rustls::TlsConnector::from(cfg)
                    .connect(server_name, tcp)
                    .await?;
                if tls.get_ref().1.alpn_protocol() != Some(b"h2".as_slice()) {
                    return Err(std::io::Error::other(
                        "coordinator did not negotiate ALPN h2",
                    ));
                }
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
            }
        });

        let channel = Channel::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .connect_with_connector_lazy(connector);
        CoordinatorServiceClient::new(channel)
    }

    /// A client for a rig served without TLS.
    fn plaintext_client(&self) -> Client {
        let channel = Channel::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .connect_lazy();
        CoordinatorServiceClient::new(channel)
    }
}

async fn register(
    client: &mut Client,
    node_id: &str,
    token: Option<&str>,
) -> Result<RegisterResponse, Status> {
    let mut req = Request::new(RegisterRequest {
        node_id: node_id.into(),
        address: "10.0.0.3:9090".into(),
        ..Default::default()
    });
    if let Some(token) = token {
        req.metadata_mut()
            .insert(join_token::METADATA_KEY, token.parse().unwrap());
    }
    client.register(req).await.map(|r| r.into_inner())
}

fn beat(node_id: &str, seq: u64) -> HeartbeatMessage {
    HeartbeatMessage {
        node_id: node_id.into(),
        seq,
        ..Default::default()
    }
}

/// Opens a heartbeat stream with one message and returns its first answer.
async fn heartbeat(client: &mut Client, node_id: &str) -> Result<HeartbeatAck, Status> {
    let mut stream = client
        .heartbeat(tokio_stream::iter([beat(node_id, 1)]))
        .await?
        .into_inner();
    Ok(stream.message().await?.expect("an ack or a status"))
}

async fn report_result(client: &mut Client, node_id: &str) -> Result<(), Status> {
    client
        .report_result(JobResult {
            job_id: "no-such-job".into(),
            node_id: node_id.into(),
            success: true,
            ..Default::default()
        })
        .await
        .map(|_| ())
}

async fn report_service_event(client: &mut Client, node_id: &str) -> Result<(), Status> {
    client
        .report_service_event(ServiceEvent {
            job_id: "job-1".into(),
            node_id: node_id.into(),
            ..Default::default()
        })
        .await
        .map(|_| ())
}

async fn stream_logs(client: &mut Client, node_id: &str) -> Result<(), Status> {
    let chunk = LogChunk {
        job_id: "job-1".into(),
        node_id: node_id.into(),
        data: b"out".to_vec(),
        seq: 1,
        sent_at: None,
        run_id: 0,
    };
    client
        .stream_logs(tokio_stream::iter([chunk]))
        .await
        .map(|_| ())
}

fn code<T: std::fmt::Debug>(result: Result<T, Status>) -> Code {
    result.unwrap_err().code()
}

#[tokio::test]
async fn register_binds_the_certificate() {
    let rig = serve(JoinPolicy::Closed, true).await;

    let none = register(&mut rig.client(None), "node-1", None).await;
    assert_eq!(code(none), Code::PermissionDenied);
    let other = register(&mut rig.client(Some("node-2")), "node-1", None).await;
    assert_eq!(code(other), Code::PermissionDenied);
    register(&mut rig.client(Some("node-1")), "node-1", None)
        .await
        .expect("own certificate");
    let empty = register(&mut rig.client(Some("node-1")), "", None).await;
    assert_eq!(code(empty), Code::InvalidArgument);
}

#[tokio::test]
async fn heartbeat_binds_the_certificate() {
    let rig = serve(JoinPolicy::Closed, true).await;

    let none = heartbeat(&mut rig.client(None), "node-1").await;
    assert_eq!(code(none), Code::Unauthenticated);
    let other = heartbeat(&mut rig.client(Some("node-2")), "node-1").await;
    assert_eq!(code(other), Code::PermissionDenied);
    let ack = heartbeat(&mut rig.client(Some("node-1")), "node-1")
        .await
        .expect("own certificate");
    assert_eq!(ack.seq, 1);
    let empty = heartbeat(&mut rig.client(Some("node-1")), "").await;
    assert_eq!(code(empty), Code::InvalidArgument);
}

#[tokio::test]
async fn heartbeat_rechecks_every_message() {
    let rig = serve(JoinPolicy::Closed, true).await;
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let mut stream = rig
        .client(Some("node-1"))
        .heartbeat(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();

    tx.send(beat("node-1", 1)).await.unwrap();
    assert_eq!(stream.message().await.unwrap().unwrap().seq, 1);
    tx.send(beat("node-2", 2)).await.unwrap();
    let err = stream.message().await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
}

#[tokio::test]
async fn report_result_binds_the_certificate() {
    let rig = serve(JoinPolicy::Closed, true).await;

    let none = report_result(&mut rig.client(None), "node-1").await;
    assert_eq!(code(none), Code::Unauthenticated);
    let other = report_result(&mut rig.client(Some("node-2")), "node-1").await;
    assert_eq!(code(other), Code::PermissionDenied);
    // Past the gate, the unknown job is what is refused.
    let own = report_result(&mut rig.client(Some("node-1")), "node-1").await;
    assert_eq!(code(own), Code::NotFound);
    let empty = report_result(&mut rig.client(Some("node-1")), "").await;
    assert_eq!(code(empty), Code::InvalidArgument);
}

#[tokio::test]
async fn report_service_event_binds_the_certificate() {
    let rig = serve(JoinPolicy::Closed, true).await;

    let none = report_service_event(&mut rig.client(None), "node-1").await;
    assert_eq!(code(none), Code::Unauthenticated);
    let other = report_service_event(&mut rig.client(Some("node-2")), "node-1").await;
    assert_eq!(code(other), Code::PermissionDenied);
    report_service_event(&mut rig.client(Some("node-1")), "node-1")
        .await
        .expect("own certificate");
    let empty = report_service_event(&mut rig.client(Some("node-1")), "").await;
    assert_eq!(code(empty), Code::InvalidArgument);
}

#[tokio::test]
async fn stream_logs_binds_the_certificate() {
    let rig = serve(JoinPolicy::Closed, true).await;

    let none = stream_logs(&mut rig.client(None), "node-1").await;
    assert_eq!(code(none), Code::Unauthenticated);
    let other = stream_logs(&mut rig.client(Some("node-2")), "node-1").await;
    assert_eq!(code(other), Code::PermissionDenied);
    // Past the gate, the unknown job is what is refused.
    let own = stream_logs(&mut rig.client(Some("node-1")), "node-1").await;
    assert_eq!(code(own), Code::NotFound);
    // An empty chunk id is refused as a mismatch, not as an invalid argument.
    let empty = stream_logs(&mut rig.client(Some("node-1")), "").await;
    assert_eq!(code(empty), Code::PermissionDenied);
}

#[tokio::test]
async fn join_policy_gates_a_new_node() {
    let rig = serve(token_policy(), true).await;
    let mut anonymous = rig.client(None);

    let missing = register(&mut anonymous, "node-3", None).await.unwrap_err();
    let wrong = register(&mut anonymous, "node-3", Some(WRONG_TOKEN))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), Code::PermissionDenied);
    assert_eq!(wrong.code(), missing.code());
    assert_eq!(wrong.message(), missing.message());

    let joined = register(&mut anonymous, "node-3", Some(TOKEN))
        .await
        .expect("right token");
    assert!(!joined.signed_certificate.is_empty());
    // The token does not stand in for a known id's certificate.
    let known = register(&mut anonymous, "node-3", Some(TOKEN)).await;
    assert_eq!(code(known), Code::PermissionDenied);

    let closed = serve(JoinPolicy::Closed, true).await;
    let refused = register(&mut closed.client(None), "node-3", None).await;
    assert_eq!(code(refused), Code::PermissionDenied);

    let open = serve(JoinPolicy::Open, true).await;
    register(&mut open.client(None), "node-3", None)
        .await
        .expect("open registration");
}

#[tokio::test]
async fn token_over_plaintext_is_ignored() {
    let rig = serve(token_policy(), false).await;
    let refused = register(&mut rig.plaintext_client(), "node-3", Some(TOKEN)).await;
    assert_eq!(code(refused), Code::PermissionDenied);
}

#[tokio::test]
async fn revoked_certificate_is_refused_everywhere() {
    let rig = serve(JoinPolicy::Closed, true).await;
    rig.registry.revoke_node("node-1", "compromised").unwrap();
    let mut client = rig.client(Some("node-1"));

    // regression guard, no single-edit control: register checks revocation twice.
    let registered = register(&mut client, "node-1", None).await;
    assert_eq!(code(registered), Code::PermissionDenied);

    let beaten = heartbeat(&mut client, "node-1").await;
    assert_eq!(code(beaten), Code::Unauthenticated);

    for (rpc, result) in [
        ("ReportResult", report_result(&mut client, "node-1").await),
        ("StreamLogs", stream_logs(&mut client, "node-1").await),
        (
            "ReportServiceEvent",
            report_service_event(&mut client, "node-1").await,
        ),
    ] {
        let err = result.expect_err(rpc);
        assert_eq!(err.code(), Code::PermissionDenied, "{rpc}");
        assert_eq!(err.message(), "node is revoked", "{rpc}");
    }
}

#[tokio::test]
async fn forgotten_id_is_refused() {
    let rig = serve(token_policy(), true).await;
    rig.registry.forget_node("node-1").unwrap();
    let mut client = rig.client(Some("node-1"));

    for (rpc, result) in [
        ("ReportResult", report_result(&mut client, "node-1").await),
        ("StreamLogs", stream_logs(&mut client, "node-1").await),
        (
            "ReportServiceEvent",
            report_service_event(&mut client, "node-1").await,
        ),
    ] {
        let err = result.expect_err(rpc);
        assert_eq!(err.code(), Code::PermissionDenied, "{rpc}");
    }

    register(&mut rig.client(None), "node-1", Some(TOKEN))
        .await
        .expect("a forgotten id enrols again with the token");
}

#[tokio::test]
async fn forget_cancels_the_open_stream() {
    let rig = serve(JoinPolicy::Closed, true).await;

    let auth_store =
        Arc::new(helion_persistence::Store::open(rig.dir.path().join("auth")).unwrap());
    let tokens = Arc::new(helion_auth::TokenManager::new(auth_store, None).unwrap());
    let admin_token = tokens
        .generate_token("alice", "admin", helion_auth::TOKEN_EXPIRY)
        .unwrap();
    let admin = helion_api::admin_router(AdminApiState {
        registry: Arc::clone(&rig.registry),
        streams: Some(rig.streams.clone()),
        auth: AuthState {
            tokens,
            groups: None,
        },
        audit: None,
        token_issue_limiter: Arc::new(RateLimiter::new(1.0, 5.0)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, admin).await.unwrap() });

    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let mut stream = rig
        .client(Some("node-1"))
        .heartbeat(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();
    tx.send(beat("node-1", 1)).await.unwrap();
    assert_eq!(stream.message().await.unwrap().unwrap().seq, 1);

    let resp = reqwest::Client::new()
        .post(format!("http://{admin_addr}/admin/nodes/node-1/forget"))
        .bearer_auth(admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    tx.send(beat("node-1", 2)).await.unwrap();
    let err = stream.message().await.unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);
}
