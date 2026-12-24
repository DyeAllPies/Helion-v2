// cmd/helion-node/join_test.go
//
// joinCoordinator against an in-process TLS gRPC coordinator.

package main

import (
	"context"
	"crypto/tls"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/auth"
	pb "github.com/DyeAllPies/Helion-v2/proto"
	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials"
	"google.golang.org/grpc/peer"
)

// joinCoordinatorFake answers Register with a signed certificate and records
// whose certificate the next ReportResult arrives with.
type joinCoordinatorFake struct {
	pb.UnimplementedCoordinatorServiceServer
	signed   []byte
	callerCN chan string
}

func (f *joinCoordinatorFake) Register(context.Context, *pb.RegisterRequest) (*pb.RegisterResponse, error) {
	return &pb.RegisterResponse{SignedCertificate: f.signed}, nil
}

func (f *joinCoordinatorFake) ReportResult(ctx context.Context, _ *pb.JobResult) (*pb.Ack, error) {
	cn := ""
	if p, ok := peer.FromContext(ctx); ok {
		if info, ok := p.AuthInfo.(credentials.TLSInfo); ok && len(info.State.PeerCertificates) > 0 {
			cn = info.State.PeerCertificates[0].Subject.CommonName
		}
	}
	f.callerCN <- cn
	return &pb.Ack{}, nil
}

func TestJoinCoordinator_UsesCoordinatorNameAndSignedCert(t *testing.T) {
	// The certificate must carry only the names every coordinator's does.
	t.Setenv("HELION_EXTRA_SANS", "")

	coord, err := auth.NewCoordinatorBundle()
	if err != nil {
		t.Fatalf("NewCoordinatorBundle: %v", err)
	}
	certPEM, keyPEM, err := coord.CA.IssueNodeCert("join-node")
	if err != nil {
		t.Fatalf("IssueNodeCert: %v", err)
	}
	fake := &joinCoordinatorFake{
		signed:   append(append([]byte{}, certPEM...), keyPEM...),
		callerCN: make(chan string, 1),
	}

	serverCert, err := tls.X509KeyPair(coord.CertPEM, coord.KeyPEM)
	if err != nil {
		t.Fatalf("X509KeyPair: %v", err)
	}
	srv := grpc.NewServer(grpc.Creds(credentials.NewTLS(&tls.Config{
		Certificates: []tls.Certificate{serverCert},
		MinVersion:   tls.VersionTLS13,
		ClientAuth:   tls.RequestClientCert,
	})))
	pb.RegisterCoordinatorServiceServer(srv, fake)
	lis, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	go func() { _ = srv.Serve(lis) }()
	t.Cleanup(srv.Stop)

	caPath := filepath.Join(t.TempDir(), "ca.pem")
	if err := os.WriteFile(caPath, coord.CA.CertPEM, 0o600); err != nil {
		t.Fatalf("write CA: %v", err)
	}
	bundle, err := auth.NewNodeBundleFromCAFile(caPath)
	if err != nil {
		t.Fatalf("NewNodeBundleFromCAFile: %v", err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	client, err := joinCoordinator(ctx, lis.Addr().String(), bundle, "join-node", "127.0.0.1:1", nil, discardLogger())
	if err != nil {
		t.Fatalf("joinCoordinator: %v", err)
	}
	t.Cleanup(func() { _ = client.Close() })

	if _, err := client.Client.ReportResult(ctx, &pb.JobResult{}); err != nil {
		t.Fatalf("ReportResult: %v", err)
	}
	if got := <-fake.callerCN; got != "join-node" {
		t.Errorf("caller certificate CN = %q, want %q", got, "join-node")
	}
}
