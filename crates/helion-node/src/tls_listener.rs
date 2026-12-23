// TLS accept loop for the node's NodeService listener. The server config is
// read from a watch channel for each accepted connection, so a replaced config
// (certificate renewal) applies to later connections without a restart.

use std::sync::Arc;
use std::time::Duration;

use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::Stream;

/// Accepts TCP connections on `listener` and yields the ones whose TLS
/// handshake completes. Each handshake runs in its own task so a slow client
/// cannot block the others; a failed or timed-out handshake is dropped.
/// The current config is cloned out of `cfg` per connection; the watch borrow
/// is never held across an await.
pub fn tls_incoming(
    listener: tokio::net::TcpListener,
    cfg: tokio::sync::watch::Receiver<Arc<rustls::ServerConfig>>,
) -> impl Stream<Item = Result<tokio_rustls::server::TlsStream<tokio::net::TcpStream>, std::io::Error>>
{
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
    ReceiverStream::new(rx)
}
