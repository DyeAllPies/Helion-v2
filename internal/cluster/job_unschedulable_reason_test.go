package cluster_test

import (
	"context"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

func TestSetUnschedulableReason_PersistsAndClears(t *testing.T) {
	p := cluster.NewMemJobPersister()
	s := cluster.NewJobStore(p, nil)
	ctx := context.Background()

	if err := s.Submit(ctx, &cpb.Job{ID: "stuck-job"}); err != nil {
		t.Fatalf("Submit: %v", err)
	}

	if err := s.SetUnschedulableReason(ctx, "stuck-job", "no_matching_label"); err != nil {
		t.Fatalf("SetUnschedulableReason: %v", err)
	}
	got, err := s.Get("stuck-job")
	if err != nil {
		t.Fatalf("Get: %v", err)
	}
	if got.UnschedulableReason != "no_matching_label" {
		t.Errorf("UnschedulableReason = %q, want no_matching_label", got.UnschedulableReason)
	}

	// Clearing (the dispatch loop's path once the job picks a node).
	if err := s.SetUnschedulableReason(ctx, "stuck-job", ""); err != nil {
		t.Fatalf("SetUnschedulableReason clear: %v", err)
	}
	got, _ = s.Get("stuck-job")
	if got.UnschedulableReason != "" {
		t.Errorf("UnschedulableReason after clear = %q, want empty", got.UnschedulableReason)
	}
}

func TestSetUnschedulableReason_UnknownJob_ReturnsErrJobNotFound(t *testing.T) {
	s := cluster.NewJobStore(cluster.NewMemJobPersister(), nil)
	err := s.SetUnschedulableReason(context.Background(), "no-such-job", "no_healthy_node")
	if err != cluster.ErrJobNotFound {
		t.Errorf("want ErrJobNotFound, got %v", err)
	}
}
