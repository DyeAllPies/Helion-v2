// internal/cluster/registry_read.go
//
// Read-only Registry operations: Snapshot, HealthyNodes, Lookup, Len,
// CountTotal, CountHealthy, and the startup Restore.

package cluster

import (
	"context"
	"fmt"
	"log/slog"

	"github.com/DyeAllPies/Helion-v2/internal/pqcrypto"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// Snapshot returns a point-in-time copy of all nodes (healthy and unhealthy).
func (r *Registry) Snapshot() []*cpb.Node {
	r.mu.RLock()
	entries := make([]*nodeEntry, 0, len(r.nodes))
	for _, e := range r.nodes {
		entries = append(entries, e)
	}
	r.mu.RUnlock()

	nodes := make([]*cpb.Node, 0, len(entries))
	for _, e := range entries {
		nodes = append(nodes, e.snapshot(r.staleAfter))
	}
	return nodes
}

// HealthyNodes returns only healthy nodes, used by the Scheduler.
func (r *Registry) HealthyNodes() []*cpb.Node {
	r.mu.RLock()
	entries := make([]*nodeEntry, 0, len(r.nodes))
	for _, e := range r.nodes {
		entries = append(entries, e)
	}
	r.mu.RUnlock()

	var healthy []*cpb.Node
	for _, e := range entries {
		if e.isHealthy(r.staleAfter) {
			healthy = append(healthy, e.snapshot(r.staleAfter))
		}
	}
	return healthy
}

// Lookup returns the node with the given ID, or false if not found.
func (r *Registry) Lookup(nodeID string) (*cpb.Node, bool) {
	r.mu.RLock()
	e, ok := r.nodes[nodeID]
	r.mu.RUnlock()
	if !ok {
		return nil, false
	}
	return e.snapshot(r.staleAfter), true
}

// Len returns the total number of registered nodes.
func (r *Registry) Len() int {
	r.mu.RLock()
	n := len(r.nodes)
	r.mu.RUnlock()
	return n
}

// CountTotal implements metrics.NodeCounter.
func (r *Registry) CountTotal(_ context.Context) (int, error) {
	return r.Len(), nil
}

// CountHealthy implements metrics.NodeCounter.
func (r *Registry) CountHealthy(_ context.Context) (int, error) {
	return len(r.HealthyNodes()), nil
}

// Restore loads persisted nodes into memory on startup.
// Restored nodes start unhealthy — they must send a heartbeat to become healthy.
func (r *Registry) Restore(ctx context.Context) error {
	nodes, err := r.persister.LoadAllNodes(ctx)
	if err != nil {
		return fmt.Errorf("registry.Restore: %w", err)
	}

	restored := 0
	r.mu.Lock()
	for _, n := range nodes {
		// A persisted node whose ID is a name the coordinator's certificate
		// carries must not come back. The persister has no delete, so the
		// record stays on disk and is skipped on every start.
		if pqcrypto.IsCoordinatorName(n.NodeID) {
			r.log.Warn("registry: dropping persisted node whose ID is a coordinator name",
				slog.String("node_id", n.NodeID))
			continue
		}
		restored++
		entry := &nodeEntry{
			nodeID:       n.NodeID,
			registeredAt: n.RegisteredAt,
		}
		entry.storeAddress(n.Address)
		// _lastSeenNano stays 0 → isHealthy() returns false until heartbeat arrives.
		r.nodes[n.NodeID] = entry
	}
	r.mu.Unlock()

	r.log.Info("registry: restored from persistence", slog.Int("count", restored))
	return nil
}
