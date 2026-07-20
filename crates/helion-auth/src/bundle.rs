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

/// Identity a coordinator uses when none is configured — a single-
/// coordinator cluster's cert CN/SAN and the value the node side checks
/// for (`helion-node/src/main.rs`'s `mtls_channel`) when it isn't told to
/// expect anything else. Kept as a named constant (rather than inlined at
/// both call sites) so the coordinator and node defaults can't drift.
pub const DEFAULT_COORDINATOR_IDENTITY: &str = "helion-coordinator";

impl Bundle {
    /// Creates a CA and issues a coordinator certificate from it, with the
    /// given `identity` as the cert's CN/SAN.
    ///
    /// Prior to #162, this identity was always the fixed literal
    /// `"helion-coordinator"` (see #157's security review) — fine for a
    /// single-coordinator cluster, but it meant every coordinator in a
    /// deployment shared one identity, so nothing on the node side could
    /// distinguish which coordinator issued a cert. Callers running a
    /// single coordinator should keep passing [`DEFAULT_COORDINATOR_IDENTITY`]
    /// (`helion-coordinator/src/config.rs`'s `HELION_COORDINATOR_IDENTITY`
    /// defaults to it); a deployment running more than one coordinator
    /// (active/standby, sharded control plane) gives each one its own
    /// `identity` here, and configures each node with the specific identity
    /// it should trust (`helion-node`'s `--coordinator-identity` /
    /// `HELION_COORDINATOR_IDENTITY`) rather than relying on a single
    /// baked-in literal both sides happened to agree on. The trust boundary
    /// is still the CA, not the hostname — `identity` only narrows "a cert
    /// this cluster's CA issued" down to "...to the specific coordinator
    /// this node was told to expect," which matters once more than one
    /// coordinator identity can exist under the same CA.
    pub fn new_coordinator_bundle(identity: &str) -> Result<Self> {
        let ca = CA::new(None)?;
        let issued = ca.issue_node_cert(identity, &[])?;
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
        let bundle = Bundle::new_coordinator_bundle(DEFAULT_COORDINATOR_IDENTITY).unwrap();
        bundle.server_tls_config().unwrap();
        bundle.client_tls_config().unwrap();
    }

    #[test]
    fn node_bundle_shares_ca_with_coordinator() {
        let coord = Bundle::new_coordinator_bundle(DEFAULT_COORDINATOR_IDENTITY).unwrap();
        let node = Bundle::new_node_bundle(coord.ca.clone(), "node-1").unwrap();
        assert_eq!(node.ca.cert_pem(), coord.ca.cert_pem());
        assert_ne!(node.cert_pem, coord.cert_pem);
    }

    #[test]
    fn distinct_coordinator_identities_are_not_mutually_trusted_by_name() {
        // #162: two coordinators sharing a CA but issued distinct
        // identities get distinct cert CNs — a node expecting one must not
        // silently accept the other.
        helion_pqcrypto::ca::ensure_crypto_provider();
        let a = Bundle::new_coordinator_bundle("coordinator-a").unwrap();
        let b = Bundle::new_coordinator_bundle("coordinator-b").unwrap();
        assert_ne!(a.cert_pem, b.cert_pem);
    }
}
