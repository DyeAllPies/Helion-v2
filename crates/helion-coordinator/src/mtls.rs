//! REST-listener mTLS acceptor (#154) — wraps `axum-server`'s
//! `RustlsAcceptor`, extracting the CN + hex serial of a client cert that
//! the TLS layer verified against the coordinator's CA and stamping it into
//! the connection's requests as `Extension<Option<helion_api::VerifiedPeerCert>>`.
//! Mirrors Go's `r.TLS.PeerCertificates` read inside `extractVerifiedPeer`,
//! done once per TCP connection (REST connections aren't multiplexed across
//! distinct peer identities) rather than per-request.

use std::io;

use axum::middleware::AddExtension;
use axum::Extension;
use axum_server::accept::Accept;
use axum_server::tls_rustls::RustlsAcceptor;
use futures_util::future::BoxFuture;
use helion_api::VerifiedPeerCert;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::server::TlsStream;
use tower::Layer;

#[derive(Debug, Clone)]
pub struct ClientCertAcceptor {
    inner: RustlsAcceptor,
}

impl ClientCertAcceptor {
    pub fn new(inner: RustlsAcceptor) -> Self {
        Self { inner }
    }
}

impl<I, S> Accept<I, S> for ClientCertAcceptor
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Send + 'static,
{
    type Stream = TlsStream<I>;
    type Service = AddExtension<S, Option<VerifiedPeerCert>>;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        let acceptor = self.inner.clone();
        Box::pin(async move {
            let (stream, service) = acceptor.accept(stream, service).await?;
            let peer = extract_verified_peer(&stream);
            let service = Extension(peer).layer(service);
            Ok((stream, service))
        })
    }
}

fn extract_verified_peer<I>(stream: &TlsStream<I>) -> Option<VerifiedPeerCert> {
    let (_, session) = stream.get_ref();
    let leaf = session.peer_certificates()?.first()?;
    parse_cn_and_serial(leaf.as_ref())
}

/// Parses the Subject CommonName + lowercase-hex serial out of a DER-encoded
/// leaf certificate. Returns `None` (rather than erroring the connection) on
/// any parse failure or a missing CN — a cert that verified against our CA
/// chain but somehow carries no CN is treated the same as no cert at all,
/// matching Go's `extractVerifiedPeer`'s `leaf.Subject.CommonName != ""` guard.
fn parse_cn_and_serial(der: &[u8]) -> Option<VerifiedPeerCert> {
    use x509_parser::prelude::FromDer;
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(der).ok()?;
    let cn = cert
        .subject()
        .iter_common_name()
        .next()
        .and_then(|attr| attr.as_str().ok())
        .filter(|s| !s.is_empty())?
        .to_string();
    let serial_hex = cert
        .raw_serial()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    Some(VerifiedPeerCert { cn, serial_hex })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cn_and_serial_extracts_operator_cn() {
        let ca = helion_pqcrypto::CA::new(None).unwrap();
        let issued = ca.issue_operator_cert("alice@ops", None).unwrap();
        let pem_obj = pem::parse(&issued.cert_pem).unwrap();
        let parsed = parse_cn_and_serial(pem_obj.contents()).unwrap();
        assert_eq!(parsed.cn, "alice@ops");
        assert!(!parsed.serial_hex.is_empty());
    }

    #[test]
    fn parse_cn_and_serial_rejects_garbage_der() {
        assert!(parse_cn_and_serial(b"not a certificate").is_none());
    }
}
