//! CA bootstrap file I/O for node agents running in separate containers
//! from the coordinator. Replaces `internal/auth.WriteCAFile` /
//! `NewNodeBundleFromCAFile`.

use std::fs;
use std::path::Path;

use helion_pqcrypto::CA;

use crate::bundle::Bundle;
use crate::error::{Error, Result};

/// Writes `ca_pem` to `path` so a node agent in a separate container can
/// import the coordinator's CA cert. A no-op when `path` is empty.
pub fn write_ca_file(ca_pem: &[u8], path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir).map_err(|e| Error::Other(e.to_string()))?;
        }
    }
    fs::write(path, ca_pem).map_err(|e| Error::Other(e.to_string()))?;
    Ok(())
}

/// Creates a self-signed bootstrap bundle whose trust pool is the
/// coordinator's CA certificate read from `ca_path`. This lets a node
/// agent in a separate container verify the coordinator's TLS cert while
/// presenting its own self-signed client cert for the initial handshake.
pub fn new_node_bundle_from_ca_file(ca_path: impl AsRef<Path>) -> Result<Bundle> {
    let ca_pem = fs::read(ca_path).map_err(|e| Error::Other(e.to_string()))?;
    let ca_pem = String::from_utf8(ca_pem).map_err(|e| Error::Other(e.to_string()))?;

    // The node's own self-signed CA + cert (for client auth). The identity
    // string here is never checked by anything (it's this node's own
    // throwaway self-signed cert, not the coordinator's — see #140/#162's
    // `helion-node/src/main.rs` doc comments), so the coordinator default
    // is just a convenient constant, not a meaningful identity.
    let mut bundle = Bundle::new_coordinator_bundle(crate::bundle::DEFAULT_COORDINATOR_IDENTITY)?;

    // Replace the trust anchor: the node must trust the coordinator's CA,
    // not its own self-signed CA, for server certificate verification.
    let coord_ca = CA::from_cert_pem(&ca_pem)?;
    bundle.ca = std::sync::Arc::new(coord_ca);

    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_pqcrypto::CA;

    #[test]
    fn write_ca_file_empty_path_is_noop() {
        write_ca_file(b"pem", "").unwrap();
    }

    #[test]
    fn write_ca_file_writes_to_disk() {
        let ca = CA::new(None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("ca.pem");

        write_ca_file(ca.cert_pem().as_bytes(), &path).unwrap();

        let data = fs::read(&path).unwrap();
        assert!(!data.is_empty());
    }

    #[test]
    fn write_ca_file_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a").join("b").join("ca.pem");

        write_ca_file(b"test-pem", &path).unwrap();

        assert!(path.exists());
    }

    #[test]
    fn new_node_bundle_from_ca_file_succeeds() {
        let ca = CA::new(None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("coord-ca.pem");
        fs::write(&ca_path, ca.cert_pem()).unwrap();

        let bundle = new_node_bundle_from_ca_file(&ca_path).unwrap();
        assert_eq!(bundle.ca.cert_pem(), ca.cert_pem());
    }

    #[test]
    fn new_node_bundle_from_ca_file_missing_file() {
        let result = new_node_bundle_from_ca_file("/nonexistent/path/ca.pem");
        assert!(result.is_err());
    }

    #[test]
    fn new_node_bundle_from_ca_file_invalid_pem() {
        let dir = tempfile::tempdir().unwrap();
        let bad_path = dir.path().join("bad-ca.pem");
        fs::write(&bad_path, b"not valid PEM").unwrap();

        let result = new_node_bundle_from_ca_file(&bad_path);
        assert!(result.is_err());
    }
}
