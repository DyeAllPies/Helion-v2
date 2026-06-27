//! mTLS bundle: a CA plus an issued cert/key pair, wired into rustls configs
//! for tonic's gRPC transport. Replaces Go's `internal/auth.Bundle`.

use std::sync::Arc;

use helion_pqcrypto::CA;

use crate::error::Result;

/// Everything a coordinator or node needs to establish mTLS.
pub struct Bundle {
    pub ca: Arc<CA>,
    pub cert_pem: String,
    pub key_pem: String,
}

impl Bundle {
    /// Creates a CA and issues a coordinator certificate from it.
    pub fn new_coordinator_bundle() -> Result<Self> {
        let ca = CA::new(None)?;
        let issued = ca.issue_node_cert("helion-coordinator", &[])?;
        Ok(Bundle {
            ca: Arc::new(ca),
            cert_pem: issued.cert_pem,
            key_pem: issued.key_pem,
        })
    }

    /// Issues a node certificate from an existing CA. If the CA has ML-DSA
    /// enabled, the resulting cert is dual-signed (its out-of-band signature
    /// is queryable via [`helion_pqcrypto::CA::verify_node_cert_mldsa`]).
    pub fn new_node_bundle(ca: Arc<CA>, node_id: &str) -> Result<Self> {
        let issued = ca.issue_node_cert(node_id, &[])?;
        Ok(Bundle {
            ca,
            cert_pem: issued.cert_pem,
            key_pem: issued.key_pem,
        })
    }

    /// Server-side rustls config for the coordinator's gRPC listener.
    pub fn server_tls_config(&self) -> Result<rustls::ServerConfig> {
        Ok(self.ca.server_tls_config(&self.cert_pem, &self.key_pem)?)
    }

    /// Client-side rustls config for a node agent dialing the coordinator.
    pub fn client_tls_config(&self) -> Result<rustls::ClientConfig> {
        Ok(self.ca.node_tls_config(&self.cert_pem, &self.key_pem)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_bundle_builds_tls_configs() {
        let bundle = Bundle::new_coordinator_bundle().unwrap();
        bundle.server_tls_config().unwrap();
        bundle.client_tls_config().unwrap();
    }

    #[test]
    fn node_bundle_shares_ca_with_coordinator() {
        let coord = Bundle::new_coordinator_bundle().unwrap();
        let node = Bundle::new_node_bundle(coord.ca.clone(), "node-1").unwrap();
        assert_eq!(node.ca.cert_pem(), coord.ca.cert_pem());
        assert_ne!(node.cert_pem, coord.cert_pem);
    }
}
