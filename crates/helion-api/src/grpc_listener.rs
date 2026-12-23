//! The gRPC listener's accept loop and the caller identity it derives (#218).
//!
//! The identity of a caller comes only from the TLS peer certificate, which
//! tonic stores in the request extensions for a TLS stream. A client cannot set
//! request extensions, so nothing a client sends can stand in for it.
//! [`peer_interceptor`] derives it once per call and never refuses; each handler
//! judges it, and a handler that finds no [`PeerAuth`] refuses.

use std::sync::Arc;
use std::time::Duration;

/// What the transport proved about the caller of one RPC.
#[derive(Clone, Debug)]
pub struct PeerAuth {
    /// The connection is TLS (tonic recorded its connection info).
    pub tls: bool,
    /// The node id the caller's certificate was issued to, when it presented a
    /// node certificate (one Subject CN, serverAuth and clientAuth). `None` when
    /// it presented no certificate or one that is not a node certificate.
    pub node_cn: Option<String>,
}

/// A tonic interceptor that attaches a [`PeerAuth`] to every request. It never
/// returns an error.
#[allow(clippy::result_large_err)] // tonic::Status is the error type gRPC code returns
pub fn peer_interceptor() -> impl tonic::service::Interceptor + Clone {
    use tonic::transport::server::{TcpConnectInfo, TlsConnectInfo};
    |mut req: tonic::Request<()>| -> Result<tonic::Request<()>, tonic::Status> {
        let tls = req
            .extensions()
            .get::<TlsConnectInfo<TcpConnectInfo>>()
            .is_some();
        let node_cn = req
            .peer_certs()
            .and_then(|certs| certs.first().map(|leaf| leaf.as_ref().to_vec()))
            .and_then(|der| helion_pqcrypto::node_identity::node_cn_from_der(&der).ok());
        req.extensions_mut().insert(PeerAuth { tls, node_cn });
        Ok(req)
    }
}

/// Accepts TCP connections on `listener` and yields the ones whose TLS
/// handshake completes. Each handshake runs in its own task so a slow client
/// cannot block the others; a failed or timed-out handshake is dropped.
/// The current config is cloned out of `cfg` per accepted connection, so a
/// replaced config (certificate renewal) applies to later connections; the
/// watch borrow is never held across an await.
pub fn tls_incoming(
    listener: tokio::net::TcpListener,
    cfg: tokio::sync::watch::Receiver<Arc<rustls::ServerConfig>>,
) -> impl futures_util::Stream<
    Item = Result<tokio_rustls::server::TlsStream<tokio::net::TcpStream>, std::io::Error>,
> {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = tx.closed() => break,
                accepted = listener.accept() => accepted,
            };
            let (tcp, peer) = match accepted {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::warn!(error = %err, "gRPC accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            if let Err(err) = tcp.set_nodelay(true) {
                tracing::warn!(error = %err, "gRPC set_nodelay failed");
            }
            let current: Arc<rustls::ServerConfig> = Arc::clone(&cfg.borrow());
            let acceptor = tokio_rustls::TlsAcceptor::from(current);
            let tx = tx.clone();
            tokio::spawn(async move {
                match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp)).await {
                    Ok(Ok(tls)) => {
                        let _ = tx.send(Ok(tls)).await;
                    }
                    Ok(Err(err)) => {
                        tracing::debug!(%peer, error = %err, "gRPC TLS handshake failed")
                    }
                    Err(_) => tracing::debug!(%peer, "gRPC TLS handshake timed out"),
                }
            });
        }
    });
    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}
