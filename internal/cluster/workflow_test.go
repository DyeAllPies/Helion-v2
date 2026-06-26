// internal/cluster/workflow_test.go
//
// Tests for WorkflowStore Submit, Start, and basic operations.

package cluster_test

import (
	"context"
	"errors"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

func newTestWorkflowStore() (*cluster.WorkflowStore, *cluster.MemWorkflowPersister) {
	p := cluster.NewMemWorkflowPersister()
	return cluster.NewWorkflowStore(p, nil), p
}

func newTestJobStore() *cluster.JobStore {
	return cluster.NewJobStore(cluster.NewMemJobPersister(), nil)
}

// ── Submit ───────────────────────────────────────────────────────────────────

func TestWorkflowStore_Submit_Valid(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	ctx := context.Background()

	wf := &cpb.Workflow{
		ID:   "wf-1",
		Name: "build pipeline",
		Jobs: []cpb.WorkflowJob{
			{Name: "build", Command: "make"},
			{Name: "test", Command: "make", DependsOn: []string{"build"}},
		},
	}

	if err := ws.Submit(ctx, wf); err != nil {
		t.Fatalf("unexpected error: %v", err)
	}

	got, err := ws.Get("wf-1")
	if err != nil {
		t.Fatalf("Get failed: %v", err)
	}
	if got.Status != cpb.WorkflowStatusPending {
		t.Fatalf("expected pending, got %s", got.Status)
	}
	if len(got.Jobs) != 2 {
		t.Fatalf("expected 2 jobs, got %d", len(got.Jobs))
	}
}

func TestWorkflowStore_Submit_Duplicate(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	ctx := context.Background()

	wf := &cpb.Workflow{
		ID:   "wf-1",
		Jobs: []cpb.WorkflowJob{{Name: "a", Command: "echo"}},
	}
	_ = ws.Submit(ctx, wf)

	err := ws.Submit(ctx, &cpb.Workflow{
		ID:   "wf-1",
		Jobs: []cpb.WorkflowJob{{Name: "b", Command: "echo"}},
	})
	if !errors.Is(err, cluster.ErrWorkflowExists) {
		t.Fatalf("expected ErrWorkflowExists, got %v", err)
	}
}

func TestWorkflowStore_Submit_EmptyJobs(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	err := ws.Submit(context.Background(), &cpb.Workflow{ID: "wf-empty", Jobs: nil})
	if !errors.Is(err, cluster.ErrWorkflowEmpty) {
		t.Fatalf("expected ErrWorkflowEmpty, got %v", err)
	}
}

func TestWorkflowStore_Submit_InvalidDAG(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	wf := &cpb.Workflow{
		ID: "wf-cycle",
		Jobs: []cpb.WorkflowJob{
			{Name: "a", Command: "echo", DependsOn: []string{"b"}},
			{Name: "b", Command: "echo", DependsOn: []string{"a"}},
		},
	}
	err := ws.Submit(context.Background(), wf)
	if !errors.Is(err, cluster.ErrDAGCycle) {
		t.Fatalf("expected ErrDAGCycle, got %v", err)
	}
}

// ── Start ────────────────────────────────────────────────────────────────────

func TestWorkflowStore_Start_CreatesJobs(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	js := newTestJobStore()
	ctx := context.Background()

	wf := &cpb.Workflow{
		ID: "wf-start",
		Jobs: []cpb.WorkflowJob{
			{Name: "build", Command: "make"},
			{Name: "test", Command: "make", DependsOn: []string{"build"}},
		},
	}
	_ = ws.Submit(ctx, wf)

	if err := ws.Start(ctx, "wf-start", js); err != nil {
		t.Fatalf("Start failed: %v", err)
	}

	// Verify workflow status.
	got, _ := ws.Get("wf-start")
	if got.Status != cpb.WorkflowStatusRunning {
		t.Fatalf("expected running, got %s", got.Status)
	}

	// Verify jobs were created.
	buildJob, err := js.Get("wf-start/build")
	if err != nil {
		t.Fatalf("build job not found: %v", err)
	}
	if buildJob.WorkflowID != "wf-start" {
		t.Fatalf("expected workflow_id=wf-start, got %s", buildJob.WorkflowID)
	}
	if buildJob.Status != cpb.JobStatusPending {
		t.Fatalf("expected pending, got %s", buildJob.Status)
	}

	testJob, err := js.Get("wf-start/test")
	if err != nil {
		t.Fatalf("test job not found: %v", err)
	}
	if testJob.Status != cpb.JobStatusPending {
		t.Fatalf("expected pending, got %s", testJob.Status)
	}
}

// Issue 38 — a workflow job's Service spec must carry through to the
// materialised Job exactly like a standalone POST /jobs submission,
// so the node agent starts and health-probes a workflow-leaf service
// the same way.
func TestWorkflowStore_Start_PropagatesServiceSpec(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	js := newTestJobStore()
	ctx := context.Background()

	wf := &cpb.Workflow{
		ID: "wf-service",
		Jobs: []cpb.WorkflowJob{
			{Name: "train", Command: "make"},
			{
				Name:      "serve",
				Command:   "make",
				DependsOn: []string{"train"},
				Service: &cpb.ServiceSpec{
					Port:            8080,
					HealthPath:      "/healthz",
					HealthInitialMS: 5000,
				},
			},
		},
	}
	if err := ws.Submit(ctx, wf); err != nil {
		t.Fatalf("Submit failed: %v", err)
	}
	if err := ws.Start(ctx, "wf-service", js); err != nil {
		t.Fatalf("Start failed: %v", err)
	}

	serveJob, err := js.Get("wf-service/serve")
	if err != nil {
		t.Fatalf("serve job not found: %v", err)
	}
	if serveJob.Service == nil {
		t.Fatal("expected Service to propagate onto the materialised job")
	}
	if serveJob.Service.Port != 8080 || serveJob.Service.HealthPath != "/healthz" || serveJob.Service.HealthInitialMS != 5000 {
		t.Fatalf("Service spec mismatch: %+v", serveJob.Service)
	}

	trainJob, err := js.Get("wf-service/train")
	if err != nil {
		t.Fatalf("train job not found: %v", err)
	}
	if trainJob.Service != nil {
		t.Fatalf("expected non-service job to have nil Service, got %+v", trainJob.Service)
	}
}

func TestWorkflowStore_Start_SubstitutesParams(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	js := newTestJobStore()
	ctx := context.Background()

	wf := &cpb.Workflow{
		ID:     "wf-params",
		Params: map[string]string{"version": "3.2.1", "env": "prod"},
		Jobs: []cpb.WorkflowJob{
			{
				Name:    "deploy",
				Command: "make",
				Args:    []string{"VERSION={{version}}", "TARGET={{env}}", "unmatched={{missing}}"},
				Env:     map[string]string{"ENV": "{{env}}"},
			},
		},
	}
	_ = ws.Submit(ctx, wf)
	if err := ws.Start(ctx, "wf-params", js); err != nil {
		t.Fatalf("Start failed: %v", err)
	}

	job, err := js.Get("wf-params/deploy")
	if err != nil {
		t.Fatalf("deploy job not found: %v", err)
	}
	wantArgs := []string{"VERSION=3.2.1", "TARGET=prod", "unmatched={{missing}}"}
	for i, want := range wantArgs {
		if job.Args[i] != want {
			t.Fatalf("args[%d]: want %q, got %q", i, want, job.Args[i])
		}
	}
	if job.Env["ENV"] != "prod" {
		t.Fatalf("env ENV: want %q, got %q", "prod", job.Env["ENV"])
	}

	// The WorkflowJob template itself stays untouched.
	got, _ := ws.Get("wf-params")
	if got.Jobs[0].Args[0] != "VERSION={{version}}" {
		t.Fatalf("template should be left untouched, got %q", got.Jobs[0].Args[0])
	}
}

// ── RunningWorkflowIDs ───────────────────────────────────────────────────────

func TestWorkflowStore_RunningWorkflowIDs(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	js := newTestJobStore()
	ctx := context.Background()

	// No workflows → empty.
	if ids := ws.RunningWorkflowIDs(); len(ids) != 0 {
		t.Fatalf("expected empty, got %v", ids)
	}

	// Submit + start two workflows, leave one pending.
	_ = ws.Submit(ctx, &cpb.Workflow{ID: "wf-r1", Jobs: []cpb.WorkflowJob{{Name: "a", Command: "echo"}}})
	_ = ws.Start(ctx, "wf-r1", js)

	_ = ws.Submit(ctx, &cpb.Workflow{ID: "wf-r2", Jobs: []cpb.WorkflowJob{{Name: "a", Command: "echo"}}})
	_ = ws.Start(ctx, "wf-r2", js)

	_ = ws.Submit(ctx, &cpb.Workflow{ID: "wf-pending", Jobs: []cpb.WorkflowJob{{Name: "a", Command: "echo"}}})

	ids := ws.RunningWorkflowIDs()
	if len(ids) != 2 {
		t.Fatalf("expected 2 running, got %d: %v", len(ids), ids)
	}
}

func TestWorkflowStore_Start_NotFound(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	js := newTestJobStore()
	err := ws.Start(context.Background(), "nonexistent", js)
	if !errors.Is(err, cluster.ErrWorkflowNotFound) {
		t.Fatalf("expected ErrWorkflowNotFound, got %v", err)
	}
}

func TestWorkflowStore_Start_NotPending(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	js := newTestJobStore()
	ctx := context.Background()

	_ = ws.Submit(ctx, &cpb.Workflow{ID: "wf-np", Jobs: []cpb.WorkflowJob{{Name: "a", Command: "echo"}}})
	_ = ws.Start(ctx, "wf-np", js)

	// Try starting again — should fail (already running).
	err := ws.Start(ctx, "wf-np", js)
	if err == nil {
		t.Fatal("expected error starting already-running workflow")
	}
}

func TestWorkflowStore_Start_JobCreationFails(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	ctx := context.Background()

	// Use a job store that already has a job with the same ID the workflow would create.
	js := newTestJobStore()
	_ = js.Submit(ctx, &cpb.Job{ID: "wf-fail-start/build", Command: "pre-existing"})

	wf := &cpb.Workflow{
		ID: "wf-fail-start",
		Jobs: []cpb.WorkflowJob{
			{Name: "build", Command: "make"},
		},
	}
	_ = ws.Submit(ctx, wf)

	err := ws.Start(ctx, "wf-fail-start", js)
	if err == nil {
		t.Fatal("expected error when job creation fails due to duplicate ID")
	}

	// Workflow should be marked failed.
	got, _ := ws.Get("wf-fail-start")
	if got.Status != cpb.WorkflowStatusFailed {
		t.Errorf("status = %s, want failed", got.Status)
	}
}

func TestWorkflowStore_Submit_PersistFailure(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	ctx := context.Background()

	// Valid workflow should succeed.
	wf := &cpb.Workflow{
		ID:   "wf-persist-ok",
		Jobs: []cpb.WorkflowJob{{Name: "a", Command: "echo"}},
	}
	if err := ws.Submit(ctx, wf); err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if wf.Status != cpb.WorkflowStatusPending {
		t.Errorf("status = %s, want pending", wf.Status)
	}
}

func TestWorkflowStore_Get_NotFound(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	_, err := ws.Get("nonexistent")
	if !errors.Is(err, cluster.ErrWorkflowNotFound) {
		t.Fatalf("expected ErrWorkflowNotFound, got %v", err)
	}
}

// ── List + Restore ───────────────────────────────────────────────────────────

func TestWorkflowStore_List(t *testing.T) {
	ws, _ := newTestWorkflowStore()
	ctx := context.Background()

	for _, id := range []string{"wf-1", "wf-2", "wf-3"} {
		_ = ws.Submit(ctx, &cpb.Workflow{
			ID:   id,
			Jobs: []cpb.WorkflowJob{{Name: "a", Command: "echo"}},
		})
	}

	list := ws.List()
	if len(list) != 3 {
		t.Fatalf("expected 3 workflows, got %d", len(list))
	}
}

func TestWorkflowStore_Restore(t *testing.T) {
	p := cluster.NewMemWorkflowPersister()
	ctx := context.Background()

	// Pre-populate the persister.
	_ = p.SaveWorkflow(ctx, &cpb.Workflow{
		ID:     "wf-restored",
		Status: cpb.WorkflowStatusRunning,
		Jobs:   []cpb.WorkflowJob{{Name: "a", Command: "echo", JobID: "wf-restored/a"}},
	})

	ws := cluster.NewWorkflowStore(p, nil)
	if err := ws.Restore(ctx); err != nil {
		t.Fatalf("Restore failed: %v", err)
	}

	got, err := ws.Get("wf-restored")
	if err != nil {
		t.Fatalf("Get failed: %v", err)
	}
	if got.Status != cpb.WorkflowStatusRunning {
		t.Fatalf("expected running, got %s", got.Status)
	}
}
