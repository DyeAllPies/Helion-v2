// internal/api/handlers_jobs_patch_test.go
//
// Issue 6 — PATCH /jobs/{id} lets the owner change priority on a
// pending/scheduled job. Covers the success path, the not-mutable-anymore
// rejection once a job is running, and the owner-only authz boundary.

package api_test

import (
	"context"
	"net/http"
	"strings"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/audit"
	"github.com/DyeAllPies/Helion-v2/internal/auth"
	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	"github.com/DyeAllPies/Helion-v2/internal/events"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// patchFixture is shareFixture plus direct access to the backing
// *cluster.JobStore, needed here to force a job past pending/scheduled
// without going through a real dispatch loop.
func patchFixture(t *testing.T) (*api.Server, *auth.TokenManager, *cluster.JobStore) {
	t.Helper()
	store := newTokenStore()
	tmgr, err := auth.NewTokenManager(context.Background(), store, nil)
	if err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}
	aLog := audit.NewLogger(newAuditStore(), 0)

	cs := cluster.NewJobStore(cluster.NewMemJobPersister(), nil)
	adapter := api.NewJobStoreAdapter(cs)
	s := api.NewServer(adapter, nil, nil, aLog, tmgr, nil, nil, nil)
	s.SetEventBus(events.NewBus(10, nil))

	return s, tmgr, cs
}

func TestPatchJob_UpdatesPriority(t *testing.T) {
	srv, tm, _ := patchFixture(t)
	aliceTok := tokenForShares(t, tm, "alice", "user")

	rr := doWithToken(srv, "POST", "/jobs", `{"id":"j-pp1","command":"echo","priority":50}`, aliceTok)
	if rr.Code != http.StatusCreated {
		t.Fatalf("submit: %d %s", rr.Code, rr.Body.String())
	}

	rr = doWithToken(srv, "PATCH", "/jobs/j-pp1", `{"priority":90}`, aliceTok)
	if rr.Code != http.StatusOK {
		t.Fatalf("patch: want 200, got %d: %s", rr.Code, rr.Body.String())
	}

	rr = doWithToken(srv, "GET", "/jobs/j-pp1", "", aliceTok)
	if rr.Code != http.StatusOK {
		t.Fatalf("get: %d %s", rr.Code, rr.Body.String())
	}
	if !strings.Contains(rr.Body.String(), `"priority":90`) {
		t.Fatalf("expected updated priority in response, got %s", rr.Body.String())
	}
}

func TestPatchJob_RejectsAfterDispatch(t *testing.T) {
	srv, tm, cs := patchFixture(t)
	aliceTok := tokenForShares(t, tm, "alice", "user")

	rr := doWithToken(srv, "POST", "/jobs", `{"id":"j-pp2","command":"echo"}`, aliceTok)
	if rr.Code != http.StatusCreated {
		t.Fatalf("submit: %d %s", rr.Code, rr.Body.String())
	}

	ctx := context.Background()
	_ = cs.Transition(ctx, "j-pp2", cpb.JobStatusScheduled, cluster.TransitionOptions{})
	_ = cs.Transition(ctx, "j-pp2", cpb.JobStatusDispatching, cluster.TransitionOptions{})
	_ = cs.Transition(ctx, "j-pp2", cpb.JobStatusRunning, cluster.TransitionOptions{})

	rr = doWithToken(srv, "PATCH", "/jobs/j-pp2", `{"priority":10}`, aliceTok)
	if rr.Code != http.StatusConflict {
		t.Fatalf("patch on running job: want 409, got %d: %s", rr.Code, rr.Body.String())
	}
}

func TestPatchJob_NonOwnerForbidden(t *testing.T) {
	srv, tm, _ := patchFixture(t)
	aliceTok := tokenForShares(t, tm, "alice", "user")
	bobTok := tokenForShares(t, tm, "bob", "user")

	rr := doWithToken(srv, "POST", "/jobs", `{"id":"j-pp3","command":"echo"}`, aliceTok)
	if rr.Code != http.StatusCreated {
		t.Fatalf("submit: %d %s", rr.Code, rr.Body.String())
	}

	rr = doWithToken(srv, "PATCH", "/jobs/j-pp3", `{"priority":10}`, bobTok)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("non-owner patch: want 403, got %d", rr.Code)
	}
}

func TestPatchJob_InvalidPriorityRejected(t *testing.T) {
	srv, tm, _ := patchFixture(t)
	aliceTok := tokenForShares(t, tm, "alice", "user")

	rr := doWithToken(srv, "POST", "/jobs", `{"id":"j-pp4","command":"echo"}`, aliceTok)
	if rr.Code != http.StatusCreated {
		t.Fatalf("submit: %d %s", rr.Code, rr.Body.String())
	}

	rr = doWithToken(srv, "PATCH", "/jobs/j-pp4", `{"priority":101}`, aliceTok)
	if rr.Code != http.StatusBadRequest {
		t.Fatalf("priority>100: want 400, got %d", rr.Code)
	}
}
