// internal/pqcrypto/testhelpers_test.go
//
// Shared helpers and fixtures for pqcrypto test files.

package pqcrypto_test

import (
	"crypto/x509"
	"encoding/pem"
	"testing"
)

// badPEM is reused by multiple TLS-config error tests.
var badPEM = []byte("this is not valid PEM data")

// parseCertPEM decodes PEM and parses the first certificate.
func parseCertPEM(t *testing.T, certPEM []byte) *x509.Certificate {
	t.Helper()
	block, _ := pem.Decode(certPEM)
	if block == nil {
		t.Fatal("failed to decode PEM")
	}
	cert, err := x509.ParseCertificate(block.Bytes)
	if err != nil {
		t.Fatalf("x509.ParseCertificate: %v", err)
	}
	return cert
}
