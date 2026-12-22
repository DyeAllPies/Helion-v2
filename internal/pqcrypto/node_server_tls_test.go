// internal/pqcrypto/node_server_tls_test.go
//
// The node agent's listener must accept the coordinator and nobody else.
// Each case runs a real TLS handshake.

package pqcrypto_test

import (
	"crypto/tls"
	"io"
	"net"
	"strings"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/pqcrypto"
)

// handshakeWithNode runs a handshake against ca's node listener config and
// returns the listener's error. A nil certPEM presents no client certificate.
func handshakeWithNode(t *testing.T, ca *pqcrypto.CA, certPEM, keyPEM []byte) error {
	t.Helper()
	nodeCert, nodeKey, err := ca.IssueNodeCert("node-under-test")
	if err != nil {
		t.Fatalf("IssueNodeCert: %v", err)
	}
	serverCfg, err := ca.NodeServerTLSConfig(nodeCert, nodeKey)
	if err != nil {
		t.Fatalf("NodeServerTLSConfig: %v", err)
	}

	clientCfg := &tls.Config{
		RootCAs:    ca.ClientCertPool(),
		ServerName: "node-under-test",
		MinVersion: tls.VersionTLS13,
	}
	if certPEM != nil {
		pair, err := tls.X509KeyPair(certPEM, keyPEM)
		if err != nil {
			t.Fatalf("X509KeyPair: %v", err)
		}
		// Send the certificate whatever CAs the server asks for. With
		// Certificates, Go would withhold one from a foreign CA and the
		// case would only test "no certificate".
		clientCfg.GetClientCertificate = func(*tls.CertificateRequestInfo) (*tls.Certificate, error) {
			return &pair, nil
		}
	}

	serverConn, clientConn := net.Pipe()
	deadline := time.Now().Add(10 * time.Second)
	_ = serverConn.SetDeadline(deadline)
	_ = clientConn.SetDeadline(deadline)

	done := make(chan struct{})
	go func() {
		defer close(done)
		c := tls.Client(clientConn, clientCfg)
		if c.Handshake() == nil {
			_, _ = io.Copy(io.Discard, c) // drain session tickets or the alert
		}
		_ = clientConn.Close()
	}()
	err = tls.Server(serverConn, serverCfg).Handshake()
	_ = serverConn.Close()
	<-done
	return err
}

func TestNodeServerTLS_AcceptsCoordinator(t *testing.T) {
	ca, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	certPEM, keyPEM, err := ca.IssueNodeCert(pqcrypto.CoordinatorCertName)
	if err != nil {
		t.Fatalf("IssueNodeCert: %v", err)
	}
	if err := handshakeWithNode(t, ca, certPEM, keyPEM); err != nil {
		t.Fatalf("coordinator refused: %v", err)
	}
}

func TestNodeServerTLS_RefusesEveryoneElse(t *testing.T) {
	ca, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	foreignCA, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA (foreign): %v", err)
	}

	cases := []struct {
		name    string
		issue   func(t *testing.T) (certPEM, keyPEM []byte, err error)
		wantErr string
	}{
		{
			name:    "no certificate",
			issue:   func(*testing.T) ([]byte, []byte, error) { return nil, nil, nil },
			wantErr: "didn't provide a certificate",
		},
		{
			name: "coordinator name signed by another CA",
			issue: func(*testing.T) ([]byte, []byte, error) {
				return foreignCA.IssueNodeCert(pqcrypto.CoordinatorCertName)
			},
			wantErr: "failed to verify certificate",
		},
		{
			name:    "another node",
			issue:   func(*testing.T) ([]byte, []byte, error) { return ca.IssueNodeCert("node-2") },
			wantErr: "not the coordinator",
		},
		{
			name: "another node carrying the coordinator's DNS name",
			issue: func(t *testing.T) ([]byte, []byte, error) {
				t.Setenv("HELION_EXTRA_SANS", pqcrypto.CoordinatorCertName)
				return ca.IssueNodeCert("node-2")
			},
			wantErr: "not the coordinator",
		},
		{
			name: "operator named like the coordinator",
			issue: func(*testing.T) ([]byte, []byte, error) {
				return ca.IssueOperatorCert(pqcrypto.CoordinatorCertName, time.Hour)
			},
			wantErr: "is not the coordinator's",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			certPEM, keyPEM, err := tc.issue(t)
			if err != nil {
				t.Fatalf("issue: %v", err)
			}
			err = handshakeWithNode(t, ca, certPEM, keyPEM)
			if err == nil {
				t.Fatal("handshake succeeded, want it refused")
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Errorf("refused for the wrong reason: got %q, want it to contain %q", err, tc.wantErr)
			}
		})
	}
}

func TestNodeServerTLSConfig_InvalidKey_ReturnsError(t *testing.T) {
	ca, err := pqcrypto.NewCA()
	if err != nil {
		t.Fatalf("NewCA: %v", err)
	}
	certPEM, _, err := ca.IssueNodeCert("node-1")
	if err != nil {
		t.Fatalf("IssueNodeCert: %v", err)
	}
	if _, err := ca.NodeServerTLSConfig(certPEM, []byte("not a valid key")); err == nil {
		t.Error("expected error for mismatched cert/key")
	}
}
