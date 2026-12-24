// cmd/helion-node/join.go
//
// The node agent's first contact with the coordinator.

package main

import (
	"context"
	"fmt"
	"log/slog"

	"github.com/DyeAllPies/Helion-v2/internal/auth"
	grpcclient "github.com/DyeAllPies/Helion-v2/internal/grpcclient"
	"github.com/DyeAllPies/Helion-v2/internal/pqcrypto"
)

// joinCoordinator registers the node and returns the client to use from then
// on. When the coordinator answers with a signed certificate it is stored in
// bundle and the coordinator is dialled again: a gRPC connection keeps the
// credentials it was dialled with, and the coordinator accepts Heartbeat and
// ReportResult only from a certificate whose CommonName is the node id.
//
// addr is only where to connect. The TLS server name is the one a coordinator
// certificate carries by default; a Rust coordinator started with another
// HELION_COORDINATOR_IDENTITY is not supported by this node.
func joinCoordinator(ctx context.Context, addr string, bundle *auth.Bundle, nodeID, nodeAddr string, labels map[string]string, log *slog.Logger) (*grpcclient.Client, error) {
	serverName := pqcrypto.CoordinatorCertName
	client, err := grpcclient.New(addr, serverName, bundle)
	if err != nil {
		return nil, fmt.Errorf("dial coordinator: %w", err)
	}

	regResp, err := client.RegisterWithLabels(ctx, nodeID, nodeAddr, labels)
	if err != nil {
		_ = client.Close()
		return nil, fmt.Errorf("register with coordinator: %w", err)
	}

	// AUDIT 2026-04-12-01/H1: the signed certificate chains to the
	// coordinator's CA, so the coordinator can verify the node on dispatch.
	certPEM, keyPEM := splitCertKeyPEM(regResp.GetSignedCertificate())
	if len(certPEM) > 0 && len(keyPEM) > 0 {
		bundle.CertPEM = certPEM
		bundle.KeyPEM = keyPEM
		log.Info("using coordinator-signed certificate for the gRPC server and coordinator calls")
		_ = client.Close()
		client, err = grpcclient.New(addr, serverName, bundle)
		if err != nil {
			return nil, fmt.Errorf("redial coordinator: %w", err)
		}
	}
	return client, nil
}
