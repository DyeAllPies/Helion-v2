// internal/audit/merkle.go
//
// Generic Merkle-tree utility: build a tree from leaf hashes, and
// generate/verify inclusion proofs. Used by daily_root.go to give the
// audit log tamper-evidence (see that file for the chaining scheme);
// nothing here is audit-specific.

package audit

import "crypto/sha256"

func sha256Sum(data []byte) []byte {
	sum := sha256.Sum256(data)
	return sum[:]
}

// hashPair returns sha256(left || right), the standard internal-node
// hash for a binary Merkle tree.
func hashPair(left, right []byte) []byte {
	buf := make([]byte, 0, len(left)+len(right))
	buf = append(buf, left...)
	buf = append(buf, right...)
	return sha256Sum(buf)
}

// merkleRoot builds a binary Merkle tree over leaves (already-hashed
// leaf values, not raw data) and returns its root hash. An odd layer
// is padded by duplicating its last node rather than failing, so any
// non-empty leaf count produces a single root. Returns an error only
// when leaves is empty — there is no meaningful root for zero events.
func merkleRoot(leaves [][]byte) ([]byte, error) {
	if len(leaves) == 0 {
		return nil, errEmptyLeaves
	}
	layer := leaves
	for len(layer) > 1 {
		next := make([][]byte, 0, (len(layer)+1)/2)
		for i := 0; i < len(layer); i += 2 {
			if i+1 < len(layer) {
				next = append(next, hashPair(layer[i], layer[i+1]))
			} else {
				next = append(next, hashPair(layer[i], layer[i]))
			}
		}
		layer = next
	}
	return layer[0], nil
}

// merkleProof returns the sibling hash at each level needed to
// recompute the root from leaves[index], in bottom-up order.
func merkleProof(leaves [][]byte, index int) ([][]byte, error) {
	if len(leaves) == 0 {
		return nil, errEmptyLeaves
	}
	if index < 0 || index >= len(leaves) {
		return nil, errProofIndexRange
	}
	var proof [][]byte
	layer := leaves
	idx := index
	for len(layer) > 1 {
		next := make([][]byte, 0, (len(layer)+1)/2)
		for i := 0; i < len(layer); i += 2 {
			left := layer[i]
			right := layer[i]
			if i+1 < len(layer) {
				right = layer[i+1]
			}
			if i == idx || i+1 == idx {
				if idx == i {
					proof = append(proof, right)
				} else {
					proof = append(proof, left)
				}
			}
			next = append(next, hashPair(left, right))
		}
		idx /= 2
		layer = next
	}
	return proof, nil
}

// verifyMerkleProof recomputes the root from leafHash + proof and
// reports whether it matches root. index identifies leafHash's
// original position so the proof's siblings are combined on the
// correct side at each level.
func verifyMerkleProof(leafHash []byte, proof [][]byte, index int, root []byte) bool {
	hash := leafHash
	idx := index
	for _, sibling := range proof {
		if idx%2 == 0 {
			hash = hashPair(hash, sibling)
		} else {
			hash = hashPair(sibling, hash)
		}
		idx /= 2
	}
	return string(hash) == string(root)
}
