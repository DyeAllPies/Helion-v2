// internal/auth/node_server_credentials_test.go
//
// Dispatch over gRPC to a listener using NodeServerCredentials, as the node
// agent does.

package auth_test

import (
	"context"
	"net"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/auth"
	pb "github.com/DyeAllPies/Helion-v2/proto"
	"google.golang.org/grpc"
)

type acceptingNode struct {
	pb.UnimplementedNodeServiceServer
	calls chan string
}

func (n *acceptingNode) Dispatch(_ context.Context, req *pb.DispatchRequest) (*pb.DispatchAck, error) {
	n.calls <- req.JobId
	return &pb.DispatchAck{JobId: req.JobId, Accepted: true}, nil
}

func TestNodeServerCredentials_OnlyCoordinatorCanDispatch(t *testing.T) {
	coord, err := auth.NewCoordinatorBundle()
	if err != nil {
		t.Fatalf("NewCoordinatorBundle: %v", err)
	}
	node, err := auth.NewNodeBundle(coord.CA, "node-1")
	if err != nil {
		t.Fatalf("NewNodeBundle: %v", err)
	}
	otherNode, err := auth.NewNodeBundle(coord.CA, "node-2")
	if err != nil {
		t.Fatalf("NewNodeBundle: %v", err)
	}

	creds, err := node.NodeServerCredentials()
	if err != nil {
		t.Fatalf("NodeServerCredentials: %v", err)
	}
	lis, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	srv := grpc.NewServer(grpc.Creds(creds))
	impl := &acceptingNode{calls: make(chan string, 2)}
	pb.RegisterNodeServiceServer(srv, impl)
	go func() { _ = srv.Serve(lis) }()
	t.Cleanup(srv.Stop)

	dispatch := func(caller *auth.Bundle, jobID string) error {
		clientCreds, err := caller.ClientCredentials("node-1")
		if err != nil {
			t.Fatalf("ClientCredentials: %v", err)
		}
		conn, err := grpc.NewClient(lis.Addr().String(), grpc.WithTransportCredentials(clientCreds))
		if err != nil {
			t.Fatalf("NewClient: %v", err)
		}
		defer func() { _ = conn.Close() }()
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_, err = pb.NewNodeServiceClient(conn).Dispatch(ctx, &pb.DispatchRequest{JobId: jobID})
		return err
	}

	if err := dispatch(otherNode, "from-node"); err == nil {
		t.Error("another node dispatched a job, want it refused")
	}
	if err := dispatch(coord, "from-coordinator"); err != nil {
		t.Errorf("coordinator refused: %v", err)
	}
	close(impl.calls)
	for id := range impl.calls {
		if id != "from-coordinator" {
			t.Errorf("handler ran for %q", id)
		}
	}
}

func TestNodeServerCredentials_InvalidKey_ReturnsError(t *testing.T) {
	b, err := auth.NewCoordinatorBundle()
	if err != nil {
		t.Fatalf("NewCoordinatorBundle: %v", err)
	}
	b.KeyPEM = []byte("not a valid key")
	if _, err := b.NodeServerCredentials(); err == nil {
		t.Error("expected error for an invalid key")
	}
}
