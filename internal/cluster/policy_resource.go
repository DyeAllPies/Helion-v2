// internal/cluster/policy_resource.go
//
// ResourceAwarePolicy — best-fit scheduling based on node capacity.
//
// Selects the node with the least remaining capacity after placing the job.
// This minimizes fragmentation (bin-packing). Nodes without capacity info
// or with insufficient resources are skipped.

package cluster

import (
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// ResourceAwarePolicy picks the healthy node with the least remaining
// capacity after placing the job (best-fit bin-packing).
type ResourceAwarePolicy struct{}

// NewResourceAwarePolicy returns a ready-to-use ResourceAwarePolicy.
func NewResourceAwarePolicy() *ResourceAwarePolicy {
	return &ResourceAwarePolicy{}
}

func (p *ResourceAwarePolicy) Name() string { return "resource-aware" }

// Pick selects a node using best-fit bin-packing. Nodes without capacity
// info (CpuMillicores == 0) are skipped. If no node has capacity, falls
// back to the node with the fewest running jobs (least-loaded fallback).
func (p *ResourceAwarePolicy) Pick(nodes []*cpb.Node) *cpb.Node {
	if len(nodes) == 0 {
		return nil
	}

	// Find nodes that have capacity info and available slots.
	var best *cpb.Node
	bestScore := uint64(0) // lower is better for best-fit

	for _, n := range nodes {
		if n.CpuMillicores == 0 && n.MaxSlots == 0 {
			continue // no capacity info — skip for resource-aware
		}

		// Check slot availability.
		if n.MaxSlots > 0 && uint32(n.RunningJobs) >= n.MaxSlots {
			continue // full
		}

		// Score = remaining capacity after placement.
		// Lower score = tighter fit = better for bin-packing.
		score := remainingScore(n)
		if best == nil || score < bestScore {
			best = n
			bestScore = score
		}
	}

	if best != nil {
		return best
	}

	// Fallback: no node has capacity info or all are full.
	// Pick least-loaded (same as LeastLoadedPolicy).
	fallback := nodes[0]
	for _, n := range nodes[1:] {
		if n.RunningJobs < fallback.RunningJobs {
			fallback = n
		}
	}
	return fallback
}

// remainingScore computes a composite score representing remaining resources.
// Lower = less remaining = tighter fit (better for bin-packing).
//
// n.CpuMillicores and n.TotalMemBytes are taken at face value here. When
// Pick is reached via the Scheduler, those fields already had in-use job
// claims subtracted by applyUsage (see usage.go, issue #15) — RunningJobs
// is no longer used as a CPU/memory proxy. Direct callers of Pick (e.g.
// unit tests) that pass raw heartbeat totals get the same behaviour as
// before for slot-bound scenarios, since slots are the only dimension that
// still derives from RunningJobs.
func remainingScore(n *cpb.Node) uint64 {
	var score uint64

	// Remaining slots.
	if n.MaxSlots > 0 {
		used := uint32(n.RunningJobs)
		if used < n.MaxSlots {
			score += uint64(n.MaxSlots - used)
		}
	}

	// Remaining CPU (in millicores), scaled down into comparable units.
	score += uint64(n.CpuMillicores) / 100

	// Remaining memory (in bytes), scaled down so it doesn't dominate the
	// CPU/slot terms — 100 MiB per scoring unit, same order of magnitude
	// as the CPU scaling above.
	score += n.TotalMemBytes / (100 << 20)

	return score
}
