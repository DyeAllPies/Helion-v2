// internal/cluster/registry_reserved_id_test.go
//
// Register signs a certificate for the node ID it is given, so no name the
// coordinator's certificate carries may be accepted as one, and Restore must
// not bring back a persisted node holding such a name.

package cluster_test

import (
	"context"
	"fmt"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	"github.com/DyeAllPies/Helion-v2/internal/pqcrypto"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
	pb "github.com/DyeAllPies/Helion-v2/proto"
)

const extraSANs = " coordinator , api-gw ,"

var reservedNames = []string{
	"helion-coordinator", "Helion-Coordinator", "localhost", "LOCALHOST",
	"coordinator", "COORDINATOR", "Api-GW",
}

func TestRegister_CoordinatorNameIsReserved(t *testing.T) {
	t.Setenv("HELION_EXTRA_SANS", extraSANs)
	ca, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	for _, id := range reservedNames {
		t.Run(id, func(t *testing.T) {
			r := newRegistry(t)
			r.SetCertIssuer(ca)
			resp, err := r.Register(context.Background(), &pb.RegisterRequest{NodeId: id, Address: "127.0.0.1:9090"})
			if err == nil {
				t.Errorf("registered as %q, certificate issued: %v", id, len(resp.GetSignedCertificate()) > 0)
			}
			if n := r.Len(); n != 0 {
				t.Errorf("registry holds %d nodes, want 0", n)
			}
		})
	}
}

func TestRestore_DropsCoordinatorName(t *testing.T) {
	t.Setenv("HELION_EXTRA_SANS", extraSANs)
	p := cluster.NewMemPersister()
	ctx := context.Background()
	// MemPersister keys nodes by address, so each record needs its own.
	for i, id := range append([]string{"node-1"}, reservedNames...) {
		n := &cpb.Node{NodeID: id, Address: fmt.Sprintf("10.0.0.%d:8080", i+1)}
		if err := p.SaveNode(ctx, n); err != nil {
			t.Fatalf("SaveNode %q: %v", id, err)
		}
	}

	r := cluster.NewRegistry(p, testInterval, nil)
	if err := r.Restore(ctx); err != nil {
		t.Fatalf("Restore: %v", err)
	}
	if n := r.Len(); n != 1 {
		t.Errorf("Len after Restore = %d, want 1", n)
	}
	if _, ok := r.Lookup("node-1"); !ok {
		t.Error("Lookup node-1 after Restore: not found")
	}
	for _, id := range reservedNames {
		t.Run(id, func(t *testing.T) {
			if _, ok := r.Lookup(id); ok {
				t.Errorf("Lookup %q after Restore: found, want it dropped", id)
			}
		})
	}
}

func TestRegister_NameContainingCoordinatorIsAllowed(t *testing.T) {
	registerNode(t, newRegistry(t), pqcrypto.CoordinatorCertName+"-2", "127.0.0.1:9090")
}
