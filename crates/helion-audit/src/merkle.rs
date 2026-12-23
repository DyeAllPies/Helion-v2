//! Generic Merkle-tree utility: build a tree from leaf hashes, and
//! generate/verify inclusion proofs. Used by [`crate::daily_root`] to give
//! the audit log tamper-evidence; nothing here is audit-specific.

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

fn sha256_sum(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

/// `sha256(left || right)`, the standard internal-node hash for a binary
/// Merkle tree.
fn hash_pair(left: &[u8], right: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(left);
    hasher.update(right);
    hasher.finalize().to_vec()
}

/// Builds a binary Merkle tree over `leaves` (already-hashed leaf values,
/// not raw data) and returns its root hash. An odd layer is padded by
/// duplicating its last node rather than failing, so any non-empty leaf
/// count produces a single root.
pub fn merkle_root(leaves: &[Vec<u8>]) -> Result<Vec<u8>> {
    if leaves.is_empty() {
        return Err(Error::EmptyLeaves);
    }
    let mut layer = leaves.to_vec();
    while layer.len() > 1 {
        let mut next = Vec::with_capacity(layer.len().div_ceil(2));
        for pair in layer.chunks(2) {
            let right = pair.get(1).unwrap_or(&pair[0]);
            next.push(hash_pair(&pair[0], right));
        }
        layer = next;
    }
    Ok(layer[0].clone())
}

/// Returns the sibling hash at each level needed to recompute the root from
/// `leaves[index]`, in bottom-up order.
pub fn merkle_proof(leaves: &[Vec<u8>], index: usize) -> Result<Vec<Vec<u8>>> {
    if leaves.is_empty() {
        return Err(Error::EmptyLeaves);
    }
    if index >= leaves.len() {
        return Err(Error::ProofIndexRange);
    }
    let mut proof = Vec::new();
    let mut layer = leaves.to_vec();
    let mut idx = index;
    while layer.len() > 1 {
        let mut next = Vec::with_capacity(layer.len().div_ceil(2));
        for (i, pair) in layer.chunks(2).enumerate() {
            let left = &pair[0];
            let right = pair.get(1).unwrap_or(left);
            let base = i * 2;
            if base == idx {
                proof.push(right.clone());
            } else if base + 1 == idx {
                proof.push(left.clone());
            }
            next.push(hash_pair(left, right));
        }
        idx /= 2;
        layer = next;
    }
    Ok(proof)
}

/// Recomputes the root from `leaf_hash` + `proof` and reports whether it
/// matches `root`. `index` identifies `leaf_hash`'s original position so the
/// proof's siblings are combined on the correct side at each level.
pub fn verify_merkle_proof(leaf_hash: &[u8], proof: &[Vec<u8>], index: usize, root: &[u8]) -> bool {
    let mut hash = leaf_hash.to_vec();
    let mut idx = index;
    for sibling in proof {
        hash = if idx.is_multiple_of(2) {
            hash_pair(&hash, sibling)
        } else {
            hash_pair(sibling, &hash)
        };
        idx /= 2;
    }
    hash == root
}

pub(crate) fn sha256(data: &[u8]) -> Vec<u8> {
    sha256_sum(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_leaf_root_is_the_leaf() {
        let leaf = sha256_sum(b"a");
        assert_eq!(merkle_root(std::slice::from_ref(&leaf)).unwrap(), leaf);
    }

    #[test]
    fn empty_leaves_errors() {
        assert!(matches!(merkle_root(&[]), Err(Error::EmptyLeaves)));
        assert!(matches!(merkle_proof(&[], 0), Err(Error::EmptyLeaves)));
    }

    #[test]
    fn odd_layer_pads_by_duplicating_last_node() {
        let leaves: Vec<Vec<u8>> = vec![sha256_sum(b"a"), sha256_sum(b"b"), sha256_sum(b"c")];
        let root = merkle_root(&leaves).unwrap();
        let expected = hash_pair(
            &hash_pair(&leaves[0], &leaves[1]),
            &hash_pair(&leaves[2], &leaves[2]),
        );
        assert_eq!(root, expected);
    }

    #[test]
    fn proof_round_trips_for_every_index() {
        let leaves: Vec<Vec<u8>> = (0..5).map(|i| sha256_sum(&[i])).collect();
        let root = merkle_root(&leaves).unwrap();
        for (i, leaf) in leaves.iter().enumerate() {
            let proof = merkle_proof(&leaves, i).unwrap();
            assert!(verify_merkle_proof(leaf, &proof, i, &root));
        }
    }

    #[test]
    fn proof_index_out_of_range_errors() {
        let leaves: Vec<Vec<u8>> = vec![sha256_sum(b"a")];
        assert!(matches!(
            merkle_proof(&leaves, 1),
            Err(Error::ProofIndexRange)
        ));
    }

    #[test]
    fn tampered_leaf_fails_verification() {
        let leaves: Vec<Vec<u8>> = (0..4).map(|i| sha256_sum(&[i])).collect();
        let root = merkle_root(&leaves).unwrap();
        let proof = merkle_proof(&leaves, 1).unwrap();
        let tampered = sha256_sum(b"tampered");
        assert!(!verify_merkle_proof(&tampered, &proof, 1, &root));
    }
}
