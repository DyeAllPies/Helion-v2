// internal/cluster/usage.go
//
// Coordinator-side in-use resource tracking (issue #15).
//
// The scheduler's node list comes from heartbeats and reports total
// capacity (CpuMillicores, TotalMemBytes, TotalGpus), not what's actually
// free. RunningJobs alone is too coarse a proxy for GPU placement: a node
// with 4 GPUs and 4 dispatched 1-GPU jobs still looks "available" until the
// node-local allocator rejects a 5th. ComputeNodeUsage + applyUsage close
// that gap by subtracting resources claimed by non-terminal dispatched jobs
// before a Policy ever sees the node list.

package cluster

import (
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// NodeUsage holds the resources currently claimed on a node by jobs that
// have been dispatched there but have not yet reached a terminal state.
type NodeUsage struct {
	CpuMillicores uint32
	MemoryBytes   uint64
	Gpus          uint32
}

// ComputeNodeUsage aggregates per-node resource claims from non-terminal
// jobs, keyed by NodeID. Jobs with no NodeID (not yet dispatched) are
// skipped — they haven't claimed capacity on any node yet. Intended to be
// called once per dispatch tick (see DispatchLoop.dispatchPending) and fed
// into Scheduler.SetNodeUsage, rather than recomputed per Pick call.
func ComputeNodeUsage(jobs []*cpb.Job) map[string]NodeUsage {
	usage := make(map[string]NodeUsage, len(jobs))
	for _, j := range jobs {
		if j == nil || j.NodeID == "" {
			continue
		}
		u := usage[j.NodeID]
		u.CpuMillicores += j.Resources.CpuMillicores
		u.MemoryBytes += j.Resources.MemoryBytes
		u.Gpus += j.Resources.GPUs
		usage[j.NodeID] = u
	}
	return usage
}

// applyUsage returns nodes with CpuMillicores, TotalMemBytes, and TotalGpus
// reduced by usage, so policies and the GPU-capacity filter see resources
// actually free for new work rather than the raw totals from the last
// heartbeat. Nodes without a usage entry pass through unmodified (no
// allocation); when usage is empty the input slice is returned as-is.
func applyUsage(nodes []*cpb.Node, usage map[string]NodeUsage) []*cpb.Node {
	if len(usage) == 0 {
		return nodes
	}
	out := make([]*cpb.Node, len(nodes))
	for i, n := range nodes {
		u, ok := usage[n.NodeID]
		if !ok {
			out[i] = n
			continue
		}
		adj := *n
		adj.CpuMillicores = satSub32(n.CpuMillicores, u.CpuMillicores)
		adj.TotalMemBytes = satSub64(n.TotalMemBytes, u.MemoryBytes)
		adj.TotalGpus = satSub32(n.TotalGpus, u.Gpus)
		out[i] = &adj
	}
	return out
}

// satSub32 and satSub64 subtract without underflow — usage can briefly
// exceed a node's last-reported total (e.g. the node hasn't sent a fresh
// heartbeat since accepting more work), in which case "0 free" is the
// correct answer.
func satSub32(a, b uint32) uint32 {
	if b >= a {
		return 0
	}
	return a - b
}

func satSub64(a, b uint64) uint64 {
	if b >= a {
		return 0
	}
	return a - b
}
