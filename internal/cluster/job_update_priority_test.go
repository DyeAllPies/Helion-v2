package cluster_test

import (
	"context"
	"errors"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

func TestUpdatePriority_Pending_Succeeds(t *testing.T) {
	js := newTestJobStore()
	ctx := context.Background()

	_ = js.Submit(ctx, &cpb.Job{ID: "prio-1", Command: "echo", Priority: 50})
	if err := js.UpdatePriority(ctx, "prio-1", 90); err != nil {
		t.Fatalf("UpdatePriority: %v", err)
	}

	j, _ := js.Get("prio-1")
	if j.Priority != 90 {
		t.Errorf("priority = %d, want 90", j.Priority)
	}
}

func TestUpdatePriority_Scheduled_Succeeds(t *testing.T) {
	js := newTestJobStore()
	ctx := context.Background()

	_ = js.Submit(ctx, &cpb.Job{ID: "prio-2", Command: "echo"})
	_ = js.Transition(ctx, "prio-2", cpb.JobStatusScheduled, cluster.TransitionOptions{NodeID: "node-1"})

	if err := js.UpdatePriority(ctx, "prio-2", 10); err != nil {
		t.Fatalf("UpdatePriority: %v", err)
	}

	j, _ := js.Get("prio-2")
	if j.Priority != 10 {
		t.Errorf("priority = %d, want 10", j.Priority)
	}
}

func TestUpdatePriority_Running_Rejected(t *testing.T) {
	js := newTestJobStore()
	ctx := context.Background()

	_ = js.Submit(ctx, &cpb.Job{ID: "prio-3", Command: "echo"})
	_ = js.Transition(ctx, "prio-3", cpb.JobStatusScheduled, cluster.TransitionOptions{})
	_ = js.Transition(ctx, "prio-3", cpb.JobStatusDispatching, cluster.TransitionOptions{})
	_ = js.Transition(ctx, "prio-3", cpb.JobStatusRunning, cluster.TransitionOptions{})

	err := js.UpdatePriority(ctx, "prio-3", 10)
	if !errors.Is(err, cluster.ErrJobNotMutable) {
		t.Fatalf("expected ErrJobNotMutable, got %v", err)
	}
}

func TestUpdatePriority_NotFound(t *testing.T) {
	js := newTestJobStore()
	err := js.UpdatePriority(context.Background(), "nonexistent", 50)
	if !errors.Is(err, cluster.ErrJobNotFound) {
		t.Fatalf("expected ErrJobNotFound, got %v", err)
	}
}
