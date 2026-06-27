package audit

import (
	"bytes"
	"testing"
)

func leaf(s string) []byte { return sha256Sum([]byte(s)) }

func TestMerkleRoot_EmptyLeaves_Errors(t *testing.T) {
	if _, err := merkleRoot(nil); err == nil {
		t.Error("expected an error for zero leaves")
	}
}

func TestMerkleRoot_SingleLeaf_IsItself(t *testing.T) {
	l := leaf("a")
	root, err := merkleRoot([][]byte{l})
	if err != nil {
		t.Fatalf("merkleRoot: %v", err)
	}
	if !bytes.Equal(root, l) {
		t.Error("a single-leaf tree's root should equal the leaf itself")
	}
}

func TestMerkleRoot_OddLeafCount_PadsByDuplicatingLast(t *testing.T) {
	leaves := [][]byte{leaf("a"), leaf("b"), leaf("c")}
	root, err := merkleRoot(leaves)
	if err != nil {
		t.Fatalf("merkleRoot: %v", err)
	}
	want := hashPair(hashPair(leaves[0], leaves[1]), hashPair(leaves[2], leaves[2]))
	if !bytes.Equal(root, want) {
		t.Error("odd leaf count should pad by duplicating the last node, not panic or skip it")
	}
}

func TestMerkleRoot_DeterministicForSameInput(t *testing.T) {
	leaves := [][]byte{leaf("a"), leaf("b"), leaf("c"), leaf("d")}
	r1, _ := merkleRoot(leaves)
	r2, _ := merkleRoot(leaves)
	if !bytes.Equal(r1, r2) {
		t.Error("merkleRoot should be deterministic for identical input")
	}
}

func TestMerkleRoot_DifferentLeafOrderChangesRoot(t *testing.T) {
	a := [][]byte{leaf("a"), leaf("b"), leaf("c"), leaf("d")}
	b := [][]byte{leaf("b"), leaf("a"), leaf("c"), leaf("d")}
	r1, _ := merkleRoot(a)
	r2, _ := merkleRoot(b)
	if bytes.Equal(r1, r2) {
		t.Error("swapping leaf order should change the root")
	}
}

func TestMerkleProof_VerifiesForEveryLeaf(t *testing.T) {
	leaves := [][]byte{leaf("a"), leaf("b"), leaf("c"), leaf("d"), leaf("e")}
	root, err := merkleRoot(leaves)
	if err != nil {
		t.Fatalf("merkleRoot: %v", err)
	}
	for i := range leaves {
		proof, err := merkleProof(leaves, i)
		if err != nil {
			t.Fatalf("merkleProof(%d): %v", i, err)
		}
		if !verifyMerkleProof(leaves[i], proof, i, root) {
			t.Errorf("proof for leaf %d failed to verify", i)
		}
	}
}

func TestMerkleProof_FailsForWrongLeaf(t *testing.T) {
	leaves := [][]byte{leaf("a"), leaf("b"), leaf("c"), leaf("d")}
	root, _ := merkleRoot(leaves)
	proof, err := merkleProof(leaves, 1)
	if err != nil {
		t.Fatalf("merkleProof: %v", err)
	}
	if verifyMerkleProof(leaf("not-b"), proof, 1, root) {
		t.Error("expected verification to fail for a substituted leaf")
	}
}

func TestMerkleProof_OutOfRangeIndex_Errors(t *testing.T) {
	leaves := [][]byte{leaf("a"), leaf("b")}
	if _, err := merkleProof(leaves, 5); err == nil {
		t.Error("expected an error for an out-of-range index")
	}
	if _, err := merkleProof(leaves, -1); err == nil {
		t.Error("expected an error for a negative index")
	}
}
