// internal/cluster/usage_test.go
//
// Unit tests for issue #15 — coordinator-side in-use resource tracking.

package cluster_test

import (
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

func TestComputeNodeUsage_AggregatesByNode(t *testing.T) {
	jobs := []*cpb.Job{
		{ID: "j1", NodeID: "n1", Resources: cpb.ResourceRequest{CpuMillicores: 1000, MemoryBytes: 1 << 20, GPUs: 1}},
		{ID: "j2", NodeID: "n1", Resources: cpb.ResourceRequest{CpuMillicores: 500, MemoryBytes: 2 << 20, GPUs: 1}},
		{ID: "j3", NodeID: "n2", Resources: cpb.ResourceRequest{CpuMillicores: 2000, GPUs: 2}},
		{ID: "j4", NodeID: "", Resources: cpb.ResourceRequest{CpuMillicores: 9999, GPUs: 9}}, // not yet dispatched
	}

	usage := cluster.ComputeNodeUsage(jobs)

	n1 := usage["n1"]
	if n1.CpuMillicores != 1500 || n1.MemoryBytes != 3<<20 || n1.Gpus != 2 {
		t.Errorf("n1 usage = %+v, want {1500, 3MiB, 2}", n1)
	}
	n2 := usage["n2"]
	if n2.CpuMillicores != 2000 || n2.Gpus != 2 {
		t.Errorf("n2 usage = %+v, want {2000, _, 2}", n2)
	}
	if _, ok := usage[""]; ok {
		t.Error("expected jobs with no NodeID to be skipped, found entry for empty NodeID")
	}
}

func TestComputeNodeUsage_EmptyInput(t *testing.T) {
	usage := cluster.ComputeNodeUsage(nil)
	if len(usage) != 0 {
		t.Errorf("expected empty usage map, got %v", usage)
	}
}

// TestScheduler_PickForJob_GPUOversubscription reproduces the scenario
// from issue #15: a node advertises 4 total GPUs, 4 one-GPU jobs are
// already dispatched there, and a 5th one-GPU job arrives. Without usage
// tracking the node still looks free (TotalGpus=4 >= 1 requested); with it,
// the node is correctly excluded and the job falls through to the only
// node with a free device.
func TestScheduler_PickForJob_GPUOversubscription(t *testing.T) {
	src := &staticSource{nodes: []*cpb.Node{
		{NodeID: "full", Address: "full:1", Healthy: true, TotalGpus: 4},
		{NodeID: "free", Address: "free:1", Healthy: true, TotalGpus: 4},
	}}
	policy := cluster.NewRoundRobinPolicy()
	s := cluster.NewScheduler(src, policy)

	usage := map[string]cluster.NodeUsage{
		"full": {Gpus: 4}, // all 4 devices claimed by dispatched jobs
		"free": {Gpus: 1}, // 3 of 4 still free
	}
	s.SetNodeUsage(usage)

	for i := 0; i < 3; i++ {
		node, err := s.PickForJob(nil, 1)
		if err != nil {
			t.Fatalf("PickForJob() iteration %d: unexpected error %v", i, err)
		}
		if node.NodeID != "free" {
			t.Errorf("PickForJob() iteration %d = %q, want %q (the node with free GPUs)", i, node.NodeID, "free")
		}
	}
}

// TestScheduler_PickForJob_NoUsageSet_BehavesAsBefore guards against a
// regression where SetNodeUsage is never called (e.g. a test or caller
// that exercises the Scheduler without a dispatch loop) — Pick should
// fall back to raw heartbeat totals, same as before issue #15.
func TestScheduler_PickForJob_NoUsageSet_BehavesAsBefore(t *testing.T) {
	src := &staticSource{nodes: []*cpb.Node{
		{NodeID: "n1", Address: "n1:1", Healthy: true, TotalGpus: 2},
	}}
	s := cluster.NewScheduler(src, cluster.NewRoundRobinPolicy())

	node, err := s.PickForJob(nil, 1)
	if err != nil {
		t.Fatalf("PickForJob() unexpected error: %v", err)
	}
	if node.NodeID != "n1" {
		t.Errorf("PickForJob() = %q, want n1", node.NodeID)
	}
}
