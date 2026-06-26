// internal/api/handlers_workflows_model_filter_test.go
//
// Deferred/26 — HTTP-layer test for GET /workflows?has_registered_model=true.
// Submits two workflows, registers a model whose source_job_id points at
// one of them, and asserts the filter keeps only the workflow that
// produced a registered model.

package api_test

import (
	"encoding/json"
	"net/http"
	"testing"

	badger "github.com/dgraph-io/badger/v4"

	"github.com/DyeAllPies/Helion-v2/internal/registry"
)

func TestListWorkflows_HasRegisteredModelFilter(t *testing.T) {
	srv := newWorkflowServer()

	opts := badger.DefaultOptions(t.TempDir()).WithLogger(nil)
	db, err := badger.Open(opts)
	if err != nil {
		t.Fatalf("badger open: %v", err)
	}
	t.Cleanup(func() { _ = db.Close() })
	srv.SetRegistryStore(registry.NewBadgerStore(db))

	// "trains" produces a model; "infra" doesn't.
	if rr := do(srv, "POST", "/workflows", `{
		"id": "trains",
		"name": "training pipeline",
		"jobs": [{"name": "train", "command": "echo"}]
	}`); rr.Code != http.StatusCreated {
		t.Fatalf("submit trains: %d %s", rr.Code, rr.Body.String())
	}
	if rr := do(srv, "POST", "/workflows", `{
		"id": "infra",
		"name": "infra pipeline",
		"jobs": [{"name": "noop", "command": "echo"}]
	}`); rr.Code != http.StatusCreated {
		t.Fatalf("submit infra: %d %s", rr.Code, rr.Body.String())
	}

	// Register a model whose source_job_id matches "trains"'s only job:
	// Start() assigns JobID as "<workflowID>/<jobName>".
	if rr := do(srv, "POST", "/api/models", `{
		"name": "resnet",
		"version": "v0.1",
		"uri": "s3://helion/jobs/train/out/model.pt",
		"framework": "pytorch",
		"source_job_id": "trains/train"
	}`); rr.Code != http.StatusCreated {
		t.Fatalf("register model: %d %s", rr.Code, rr.Body.String())
	}

	rr := do(srv, "GET", "/workflows?has_registered_model=true", "")
	if rr.Code != http.StatusOK {
		t.Fatalf("want 200, got %d: %s", rr.Code, rr.Body.String())
	}
	var raw struct {
		Workflows []struct {
			ID string `json:"id"`
		} `json:"workflows"`
		Total int `json:"total"`
	}
	if err := json.NewDecoder(rr.Body).Decode(&raw); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if raw.Total != 1 {
		t.Fatalf("total: got %d, want 1 (raw=%+v)", raw.Total, raw)
	}
	if len(raw.Workflows) != 1 || raw.Workflows[0].ID != "trains" {
		t.Fatalf("workflows: got %+v, want only 'trains'", raw.Workflows)
	}

	// Sanity: without the filter, both workflows are listed.
	rr = do(srv, "GET", "/workflows", "")
	if rr.Code != http.StatusOK {
		t.Fatalf("want 200, got %d: %s", rr.Code, rr.Body.String())
	}
	raw.Workflows = nil
	if err := json.NewDecoder(rr.Body).Decode(&raw); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if raw.Total != 2 {
		t.Fatalf("unfiltered total: got %d, want 2", raw.Total)
	}
}
