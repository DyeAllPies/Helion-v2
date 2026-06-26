// tests/integration/workflow_service_leaf_test.go
//
// Issue #39 — end-to-end coverage for the train -> register -> serve
// single-workflow dispatch shape that issues #37 (ServeReady job
// lifecycle state) and #38 (leaf-only service validation) made possible.
//
// Unlike internal/cluster's unit tests (which call WorkflowStore.OnJobCompleted
// directly), this test drives the real RPC surface — grpcserver.ReportResult
// and grpcserver.ReportServiceEvent — the same paths a live node would use,
// so it also covers the coordinator's job-completion-callback wiring between
// gRPC and the workflow/service-registry stores.

package integration_test

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/auth"
	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	"github.com/DyeAllPies/Helion-v2/internal/grpcclient"
	"github.com/DyeAllPies/Helion-v2/internal/grpcserver"
	"github.com/DyeAllPies/Helion-v2/internal/ratelimit"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
	pb "github.com/DyeAllPies/Helion-v2/proto"
)

func TestWorkflow_TrainServeServiceLeaf_E2E(t *testing.T) {
	persister, err := cluster.NewBadgerJSONPersister(t.TempDir(), 10*time.Second)
	if err != nil {
		t.Fatalf("open BadgerDB: %v", err)
	}
	t.Cleanup(func() { _ = persister.Close() })

	jobs := cluster.NewJobStore(persister, nil)
	wfs := cluster.NewWorkflowStore(persister, nil)
	registry := cluster.NewServiceRegistry()

	// ── gRPC server wiring, mirroring cmd/helion-coordinator/main.go's
	// onJobCompleted callback: workflow notification fires on every
	// terminal job status (including ServeReady), and the service
	// registry is only cleared for statuses that mean the job is truly
	// gone — ServeReady means it's alive and must stay reported.
	coordBundle, err := auth.NewCoordinatorBundle()
	if err != nil {
		t.Fatalf("coord bundle: %v", err)
	}
	grpcSrv, err := grpcserver.New(coordBundle,
		grpcserver.WithJobStore(jobs),
		grpcserver.WithServiceRegistry(registry),
		grpcserver.WithJobCompletionCallback(func(cbCtx context.Context, jobID string, status cpb.JobStatus) {
			wfs.OnJobCompleted(cbCtx, jobID, status, jobs)
			if status != cpb.JobStatusServeReady {
				registry.Delete(jobID)
			}
		}),
	)
	if err != nil {
		t.Fatalf("grpc server: %v", err)
	}
	lis, _ := net.Listen("tcp", "127.0.0.1:0")
	grpcAddr := lis.Addr().String()
	lis.Close()
	go func() { _ = grpcSrv.Serve(grpcAddr) }()
	t.Cleanup(grpcSrv.Stop)
	time.Sleep(40 * time.Millisecond)

	nodeBundle, err := auth.NewNodeBundle(coordBundle.CA, "node-a")
	if err != nil {
		t.Fatalf("node bundle: %v", err)
	}
	grpcClient, err := grpcclient.New(grpcAddr, "helion-coordinator", nodeBundle)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer grpcClient.Close()

	// ── HTTP API server, with the workflow store and service registry
	// wired the same way the GET /api/services/{id} acceptance check
	// in #39 expects.
	httpAddr := freePort(t)
	jobsAdapter := api.NewJobStoreAdapter(jobs)
	srv := api.NewServer(jobsAdapter, nil, nil, nil, nil, ratelimit.NewNodeLimiter(), nil, nil)
	srv.DisableAuth()
	srv.SetWorkflowStore(wfs, jobs)
	srv.SetServiceRegistry(registry)
	go func() { _ = srv.Serve(httpAddr) }()
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		_ = srv.Shutdown(ctx)
	})
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if resp, err := http.Get("http://" + httpAddr + "/healthz"); err == nil {
			resp.Body.Close()
			break
		}
		time.Sleep(10 * time.Millisecond)
	}

	// ── Submit a single workflow: train -> register -> serve, where
	// serve is a service leaf (issue #38's leaf-only validation).
	const wfID = "wf-train-serve"
	body, _ := json.Marshal(map[string]interface{}{
		"id":   wfID,
		"name": "train then serve",
		"jobs": []map[string]interface{}{
			{"name": "train", "command": "echo", "args": []string{"training"}},
			{"name": "register", "command": "echo", "args": []string{"registering"}, "depends_on": []string{"train"}},
			{
				"name": "serve", "command": "serve", "depends_on": []string{"register"},
				"service": map[string]interface{}{"port": 8080, "health_path": "/healthz"},
			},
		},
	})
	resp, err := http.Post("http://"+httpAddr+"/workflows", "application/json", bytes.NewReader(body))
	if err != nil {
		t.Fatalf("POST /workflows: %v", err)
	}
	if resp.StatusCode != http.StatusCreated {
		var errResp api.ErrorResponse
		_ = json.NewDecoder(resp.Body).Decode(&errResp)
		resp.Body.Close()
		t.Fatalf("POST /workflows returned %d: %s", resp.StatusCode, errResp.Error)
	}
	resp.Body.Close()

	trainID := wfID + "/train"
	registerID := wfID + "/register"
	serveID := wfID + "/serve"

	// ── Upstream jobs complete via the real ReportResult RPC, the same
	// path a node agent uses.
	for _, jobID := range []string{trainID, registerID} {
		if err := jobs.Transition(context.Background(), jobID, cpb.JobStatusDispatching, cluster.TransitionOptions{}); err != nil {
			t.Fatalf("transition %s to dispatching: %v", jobID, err)
		}
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		err := grpcClient.ReportResult(ctx, &pb.JobResult{
			JobId:   jobID,
			NodeId:  "node-a",
			Success: true,
		})
		cancel()
		if err != nil {
			t.Fatalf("ReportResult(%s): %v", jobID, err)
		}
	}

	// ── Service job dispatches and starts running (simulating the
	// coordinator's dispatch loop + node agent starting the process).
	if err := jobs.Transition(context.Background(), serveID, cpb.JobStatusDispatching, cluster.TransitionOptions{}); err != nil {
		t.Fatalf("transition serve to dispatching: %v", err)
	}
	if err := jobs.Transition(context.Background(), serveID, cpb.JobStatusRunning, cluster.TransitionOptions{}); err != nil {
		t.Fatalf("transition serve to running: %v", err)
	}

	// ── Prober marks it healthy via ReportServiceEvent.
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	err = grpcClient.ReportServiceEvent(ctx, &pb.ServiceEvent{
		JobId:      serveID,
		NodeId:     "node-a",
		Port:       8080,
		HealthPath: "/healthz",
		Ready:      true,
	})
	cancel()
	if err != nil {
		t.Fatalf("ReportServiceEvent: %v", err)
	}

	// ── Job reaches ServeReady.
	serveJob, err := jobs.Get(serveID)
	if err != nil {
		t.Fatalf("Get(%s): %v", serveID, err)
	}
	if serveJob.Status != cpb.JobStatusServeReady {
		t.Fatalf("serve job status = %s, want serve_ready", serveJob.Status)
	}

	// ── Workflow reaches WorkflowStatusCompleted.
	wf, err := wfs.Get(wfID)
	if err != nil {
		t.Fatalf("WorkflowStore.Get(%s): %v", wfID, err)
	}
	if wf.Status != cpb.WorkflowStatusCompleted {
		t.Fatalf("workflow status = %s, want completed", wf.Status)
	}

	// ── GET /api/services/{id} still reports the service live.
	svcResp, err := http.Get(fmt.Sprintf("http://%s/api/services/%s", httpAddr, serveID))
	if err != nil {
		t.Fatalf("GET /api/services/%s: %v", serveID, err)
	}
	defer svcResp.Body.Close()
	if svcResp.StatusCode != http.StatusOK {
		t.Fatalf("GET /api/services/%s returned %d, want 200", serveID, svcResp.StatusCode)
	}
	var ep api.ServiceEndpointResponse
	if err := json.NewDecoder(svcResp.Body).Decode(&ep); err != nil {
		t.Fatalf("decode service endpoint: %v", err)
	}
	if !ep.Ready {
		t.Errorf("service endpoint ready = false, want true")
	}
	if ep.Port != 8080 {
		t.Errorf("service endpoint port = %d, want 8080", ep.Port)
	}
}
