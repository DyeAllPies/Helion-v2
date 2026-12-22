// internal/cluster/registry_reserved_id_test.go
//
// Register signs a certificate for the node ID it is given, so the
// coordinator's own certificate name must never be accepted as one.

package cluster_test

import (
	"context"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/pqcrypto"
	pb "github.com/DyeAllPies/Helion-v2/proto"
)

func TestRegister_CoordinatorNameIsReserved(t *testing.T) {
	ca, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	for _, id := range []string{pqcrypto.CoordinatorCertName, "Helion-Coordinator", "HELION-COORDINATOR"} {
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

func TestRegister_NameContainingCoordinatorIsAllowed(t *testing.T) {
	registerNode(t, newRegistry(t), pqcrypto.CoordinatorCertName+"-2", "127.0.0.1:9090")
}
