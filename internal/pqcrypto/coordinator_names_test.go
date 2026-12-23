// internal/pqcrypto/coordinator_names_test.go
//
// HELION_EXTRA_SANS names go into the coordinator's certificate only, and no node certificate may carry a coordinator name.

package pqcrypto_test

import (
	"slices"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/pqcrypto"
)

const extraSANs = " coordinator , api-gw ,"

var reservedNames = []string{
	"helion-coordinator", "Helion-Coordinator", "localhost", "LOCALHOST",
	"coordinator", "COORDINATOR", "Api-GW",
}

func TestIssueNodeCert_OmitsExtraSANs(t *testing.T) {
	t.Setenv("HELION_EXTRA_SANS", extraSANs)
	ca, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	certPEM, _, err := ca.IssueNodeCert("node-1")
	if err != nil {
		t.Fatalf("IssueNodeCert: %v", err)
	}
	got := parseCertPEM(t, certPEM).DNSNames
	if want := []string{"node-1", "localhost"}; !slices.Equal(got, want) {
		t.Errorf("DNSNames = %q, want %q", got, want)
	}
}

func TestIssueCoordinatorCert_CarriesExtraSANs(t *testing.T) {
	t.Setenv("HELION_EXTRA_SANS", extraSANs)
	ca, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	certPEM, _, err := ca.IssueCoordinatorCert()
	if err != nil {
		t.Fatalf("IssueCoordinatorCert: %v", err)
	}
	cert := parseCertPEM(t, certPEM)
	want := []string{"helion-coordinator", "localhost", "coordinator", "api-gw"}
	if !slices.Equal(cert.DNSNames, want) {
		t.Errorf("DNSNames = %q, want %q", cert.DNSNames, want)
	}
	if cn := cert.Subject.CommonName; cn != pqcrypto.CoordinatorCertName {
		t.Errorf("CommonName = %q, want %q", cn, pqcrypto.CoordinatorCertName)
	}
}

func TestIssueNodeCert_RefusesCoordinatorName(t *testing.T) {
	t.Setenv("HELION_EXTRA_SANS", extraSANs)
	ca, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	for _, name := range reservedNames {
		t.Run(name, func(t *testing.T) {
			certPEM, keyPEM, err := ca.IssueNodeCert(name)
			if err == nil {
				t.Errorf("IssueNodeCert(%q): got nil error", name)
			}
			if certPEM != nil || keyPEM != nil {
				t.Errorf("IssueNodeCert(%q): got a certificate or key, want neither", name)
			}
		})
	}
}

func TestIssueNodeCertWithMLDSA_RefusesCoordinatorName(t *testing.T) {
	t.Setenv("HELION_EXTRA_SANS", extraSANs)
	ca, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	if err := ca.EnhanceWithMLDSA(); err != nil {
		t.Fatalf("EnhanceWithMLDSA: %v", err)
	}
	for _, name := range reservedNames {
		t.Run(name, func(t *testing.T) {
			certPEM, keyPEM, err := ca.IssueNodeCertWithMLDSA(name)
			if err == nil {
				t.Errorf("IssueNodeCertWithMLDSA(%q): got nil error", name)
			}
			if certPEM != nil || keyPEM != nil {
				t.Errorf("IssueNodeCertWithMLDSA(%q): got a certificate or key, want neither", name)
			}
		})
	}
}
