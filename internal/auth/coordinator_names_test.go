// internal/auth/coordinator_names_test.go
//
// NewNodeBundle refuses a node ID that is a name the coordinator's certificate carries.

package auth_test

import (
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/auth"
	"github.com/DyeAllPies/Helion-v2/internal/pqcrypto"
)

func TestNewNodeBundle_RefusesCoordinatorName(t *testing.T) {
	t.Setenv("HELION_EXTRA_SANS", " coordinator , api-gw ,")
	plain, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	mldsa, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	if err := mldsa.EnhanceWithMLDSA(); err != nil {
		t.Fatalf("EnhanceWithMLDSA: %v", err)
	}
	for _, name := range []string{
		"helion-coordinator", "Helion-Coordinator", "localhost", "LOCALHOST",
		"coordinator", "COORDINATOR", "Api-GW",
	} {
		t.Run(name, func(t *testing.T) {
			for label, ca := range map[string]*pqcrypto.CA{"plain": plain, "ML-DSA": mldsa} {
				b, err := auth.NewNodeBundle(ca, name)
				if err == nil {
					t.Errorf("%s CA: NewNodeBundle(%q): got nil error", label, name)
				}
				if b != nil {
					t.Errorf("%s CA: NewNodeBundle(%q): got a bundle, want nil", label, name)
				}
			}
		})
	}
}
