// internal/cluster/workflow_retry_test.go
//
// Tests for WorkflowStore.RetryFromStep.

package cluster_test

import (
	"context"
	"errors"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// runToFailure drives a 3-stage workflow (build -> test -> deploy) to a
// failed state where build/test succeeded and deploy failed, with the
// cascade marking nothing further downstream (deploy is the leaf).
func setupFailedWorkflow(t *testing.T) (*cluster.WorkflowStore, *cluster.JobStore) {
	t.Helper()
	ws, _ := newTestWorkflowStore()
	js := newTestJobStore()
	ctx := context.Background()

	wf := &cpb.Workflow{
		ID: "wf-retry",
		Jobs: []cpb.WorkflowJob{
			{Name: "build", Command: "make"},
			{Name: "test", Command: "make", DependsOn: []string{"build"}},
			{Name: "deploy", Command: "make", DependsOn: []string{"test"}},
		},
	}
	if err := ws.Submit(ctx, wf); err != nil {
		t.Fatalf("Submit: %v", err)
	}
	if err := ws.Start(ctx, "wf-retry", js); err != nil {
		t.Fatalf("Start: %v", err)
	}

	complete := func(id string) {
		_ = js.Transition(ctx, id, cpb.JobStatusDispatching, cluster.TransitionOptions{})
		_ = js.Transition(ctx, id, cpb.JobStatusRunning, cluster.TransitionOptions{})
		_ = js.Transition(ctx, id, cpb.JobStatusCompleted, cluster.TransitionOptions{})
	}
	complete("wf-retry/build")
	complete("wf-retry/test")

	// deploy fails.
	_ = js.Transition(ctx, "wf-retry/deploy", cpb.JobStatusDispatching, cluster.TransitionOptions{})
	_ = js.Transition(ctx, "wf-retry/deploy", cpb.JobStatusRunning, cluster.TransitionOptions{})
	_ = js.Transition(ctx, "wf-retry/deploy", cpb.JobStatusFailed, cluster.TransitionOptions{ErrMsg: "boom"})
	ws.OnJobCompleted(ctx, "wf-retry/deploy", cpb.JobStatusFailed, js)

	wf2, err := ws.Get("wf-retry")
	if err != nil {
		t.Fatalf("Get: %v", err)
	}
	if wf2.Status != cpb.WorkflowStatusFailed {
		t.Fatalf("expected workflow failed, got %s", wf2.Status)
	}
	return ws, js
}

func TestRetryFromStep_ResetsTargetAndDescendantsOnly(t *testing.T) {
	ws, js := setupFailedWorkflow(t)
	ctx := context.Background()

	if err := ws.RetryFromStep(ctx, "wf-retry", "deploy", js); err != nil {
		t.Fatalf("RetryFromStep: %v", err)
	}

	wf, _ := ws.Get("wf-retry")
	if wf.Status != cpb.WorkflowStatusRunning {
		t.Fatalf("expected workflow running after retry, got %s", wf.Status)
	}

	deploy, _ := js.Get("wf-retry/deploy")
	if deploy.Status != cpb.JobStatusPending {
		t.Fatalf("expected deploy pending, got %s", deploy.Status)
	}
	if deploy.Error != "" {
		t.Fatalf("expected deploy error cleared, got %q", deploy.Error)
	}

	// Upstream jobs that already succeeded must be untouched.
	build, _ := js.Get("wf-retry/build")
	if build.Status != cpb.JobStatusCompleted {
		t.Fatalf("expected build to remain completed, got %s", build.Status)
	}
	test, _ := js.Get("wf-retry/test")
	if test.Status != cpb.JobStatusCompleted {
		t.Fatalf("expected test to remain completed, got %s", test.Status)
	}

	// deploy should now be eligible for dispatch since test is complete.
	eligible := ws.EligibleJobs("wf-retry", js)
	if len(eligible) != 1 || eligible[0] != "wf-retry/deploy" {
		t.Fatalf("expected deploy eligible, got %v", eligible)
	}
}

func TestRetryFromStep_FromMiddleStepResetsDownstreamToo(t *testing.T) {
	ws, js := setupFailedWorkflow(t)
	ctx := context.Background()

	if err := ws.RetryFromStep(ctx, "wf-retry", "test", js); err != nil {
		t.Fatalf("RetryFromStep: %v", err)
	}

	test, _ := js.Get("wf-retry/test")
	if test.Status != cpb.JobStatusPending {
		t.Fatalf("expected test pending, got %s", test.Status)
	}
	deploy, _ := js.Get("wf-retry/deploy")
	if deploy.Status != cpb.JobStatusPending {
		t.Fatalf("expected deploy (descendant of test) pending, got %s", deploy.Status)
	}
	build, _ := js.Get("wf-retry/build")
	if build.Status != cpb.JobStatusCompleted {
		t.Fatalf("expected build to remain completed, got %s", build.Status)
	}
}

func TestRetryFromStep_UnknownStepFails(t *testing.T) {
	ws, js := setupFailedWorkflow(t)
	ctx := context.Background()

	err := ws.RetryFromStep(ctx, "wf-retry", "nonexistent", js)
	if !errors.Is(err, cluster.ErrWorkflowStepNotFound) {
		t.Fatalf("expected ErrWorkflowStepNotFound, got %v", err)
	}
}

func TestRetryFromStep_NotFailedWorkflowFails(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	js := newTestJobStore()
	ctx := context.Background()

	wf := &cpb.Workflow{
		ID:   "wf-running",
		Jobs: []cpb.WorkflowJob{{Name: "build", Command: "make"}},
	}
	_ = ws.Submit(ctx, wf)
	_ = ws.Start(ctx, "wf-running", js)

	err := ws.RetryFromStep(ctx, "wf-running", "build", js)
	if !errors.Is(err, cluster.ErrWorkflowNotFailed) {
		t.Fatalf("expected ErrWorkflowNotFailed, got %v", err)
	}
}

func TestRetryFromStep_UnknownWorkflowFails(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	js := newTestJobStore()
	ctx := context.Background()

	err := ws.RetryFromStep(ctx, "nope", "build", js)
	if !errors.Is(err, cluster.ErrWorkflowNotFound) {
		t.Fatalf("expected ErrWorkflowNotFound, got %v", err)
	}
}
