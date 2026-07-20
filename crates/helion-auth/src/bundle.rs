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
    ///
    /// The issued cert's CN/SAN is always the fixed literal
    /// `"helion-coordinator"` — deliberately pinned, not derived from any
    /// network address or env var (see #157's security review). The node
    /// agent's client-side TLS config checks against that same literal
    /// (`helion-node/src/main.rs`'s `mtls_channel`), so hostname
    /// verification here isn't confirming "the address I dialed," it's
    /// confirming "a cert this cluster's own private CA issued to the one
    /// coordinator identity that's allowed to exist." That's the actual
    /// trust boundary — the CA — for a single-coordinator cluster, and a
    /// fixed pin removes a class of misconfiguration (a SAN list an
    /// operator has to keep in sync with however nodes dial) at the cost of
    /// requiring a code change, not just a new env var, to ever support
    /// more than one coordinator identity. Go's equivalent instead used a
    /// second hardcoded literal (`"coordinator"`, in `cmd/helion-node/
    /// main.go`) reconciled against the CN via the `HELION_EXTRA_SANS` env
    /// var — no more dynamic in practice, just an extra layer of
    /// indirection between two literals that don't match. This crate's two
    /// literals already match, so that indirection (and `HELION_EXTRA_SANS`
    /// itself) is dropped entirely; the coordinator now fails fast at
    /// startup if that var is set (`helion-coordinator/src/config.rs`)
    /// rather than silently ignoring it.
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
        // See helion_pqcrypto::ca::ensure_crypto_provider's doc comment:
        // workspace-wide `cargo test` links other crates' rustls usage
        // (aws-lc-rs) into this same process, so rustls can't auto-pick a
        // provider without this explicit install (#105).
        helion_pqcrypto::ca::ensure_crypto_provider();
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
