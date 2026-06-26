// internal/api/handlers_workflows_retry_test.go
//
// Tests for POST /workflows/{id}/retry?from=<step>.

package api_test

import (
	"context"
	"encoding/json"
	"net/http"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	"github.com/DyeAllPies/Helion-v2/internal/events"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// newRetryTestServer mirrors newWorkflowServer but also returns the
// underlying WorkflowStore/JobStore so tests can drive jobs to failure
// directly (the HTTP surface has no way to fail a job from the outside).
func newRetryTestServer() (*api.Server, *cluster.WorkflowStore, *cluster.JobStore) {
	jobs := newMockJobStore()
	srv := newServer(jobs, nil, nil)

	p := cluster.NewMemWorkflowPersister()
	js := cluster.NewJobStore(cluster.NewMemJobPersister(), nil)
	ws := cluster.NewWorkflowStore(p, nil)
	srv.SetWorkflowStore(ws, js)

	bus := events.NewBus(10, nil)
	srv.SetEventBus(bus)

	return srv, ws, js
}

func failWorkflowJob(ws *cluster.WorkflowStore, js *cluster.JobStore, jobID string) {
	ctx := context.Background()
	_ = js.Transition(ctx, jobID, cpb.JobStatusDispatching, cluster.TransitionOptions{})
	_ = js.Transition(ctx, jobID, cpb.JobStatusRunning, cluster.TransitionOptions{})
	_ = js.Transition(ctx, jobID, cpb.JobStatusFailed, cluster.TransitionOptions{ErrMsg: "boom"})
	ws.OnJobCompleted(ctx, jobID, cpb.JobStatusFailed, js)
}

func TestWorkflowAPI_Retry_Success(t *testing.T) {
	srv, ws, js := newRetryTestServer()
	rr := do(srv, "POST", "/workflows", `{"id":"wf-retry-api","jobs":[{"name":"build","command":"echo"},{"name":"deploy","command":"echo","depends_on":["build"]}]}`)
	if rr.Code != http.StatusCreated {
		t.Fatalf("submit = %d, want 201; body: %s", rr.Code, rr.Body.String())
	}

	wf, err := ws.Get("wf-retry-api")
	if err != nil {
		t.Fatalf("Get: %v", err)
	}
	var buildJobID string
	for _, wj := range wf.Jobs {
		if wj.Name == "build" {
			buildJobID = wj.JobID
		}
	}

	failWorkflowJob(ws, js, buildJobID)

	rr2 := do(srv, "POST", "/workflows/wf-retry-api/retry?from=build", "")
	if rr2.Code != http.StatusOK {
		t.Fatalf("retry = %d, want 200; body: %s", rr2.Code, rr2.Body.String())
	}

	var resp map[string]interface{}
	_ = json.NewDecoder(rr2.Body).Decode(&resp)
	if resp["status"] != "running" {
		t.Errorf("status = %v, want running", resp["status"])
	}

	rr3 := do(srv, "GET", "/workflows/wf-retry-api", "")
	var wfResp api.WorkflowResponse
	_ = json.NewDecoder(rr3.Body).Decode(&wfResp)
	if wfResp.Status != "running" {
		t.Errorf("workflow status after retry = %q, want running", wfResp.Status)
	}
}

func TestWorkflowAPI_Retry_NotFound(t *testing.T) {
	srv := newWorkflowServer()
	rr := do(srv, "POST", "/workflows/nope/retry?from=build", "")
	if rr.Code != http.StatusNotFound {
		t.Errorf("status = %d, want 404", rr.Code)
	}
}

func TestWorkflowAPI_Retry_MissingFromParam(t *testing.T) {
	srv := newWorkflowServer()
	do(srv, "POST", "/workflows", `{"id":"wf-retry-missing","jobs":[{"name":"a","command":"echo"}]}`)

	rr := do(srv, "POST", "/workflows/wf-retry-missing/retry", "")
	if rr.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400", rr.Code)
	}
}

func TestWorkflowAPI_Retry_NotFailedConflict(t *testing.T) {
	srv := newWorkflowServer()
	do(srv, "POST", "/workflows", `{"id":"wf-retry-running","jobs":[{"name":"a","command":"echo"}]}`)

	rr := do(srv, "POST", "/workflows/wf-retry-running/retry?from=a", "")
	if rr.Code != http.StatusConflict {
		t.Errorf("status = %d, want 409; body: %s", rr.Code, rr.Body.String())
	}
}

func TestWorkflowAPI_Retry_UnknownStepBadRequest(t *testing.T) {
	srv, ws, js := newRetryTestServer()
	do(srv, "POST", "/workflows", `{"id":"wf-retry-badstep","jobs":[{"name":"build","command":"echo"}]}`)

	wf, _ := ws.Get("wf-retry-badstep")
	failWorkflowJob(ws, js, wf.Jobs[0].JobID)

	rr := do(srv, "POST", "/workflows/wf-retry-badstep/retry?from=nonexistent", "")
	if rr.Code != http.StatusBadRequest {
		t.Errorf("status = %d, want 400; body: %s", rr.Code, rr.Body.String())
	}
}
