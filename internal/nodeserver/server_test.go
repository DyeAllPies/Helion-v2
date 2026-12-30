package nodeserver

import (
	"context"
	"errors"
	"log/slog"
	"net"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/auth"
	"github.com/DyeAllPies/Helion-v2/internal/grpcclient"
	"github.com/DyeAllPies/Helion-v2/internal/runtime"
	pb "github.com/DyeAllPies/Helion-v2/proto"
	"google.golang.org/grpc"
)

// ── mock runtime ──────────────────────────────────────────────────────────────

type mockRuntime struct {
	mu      sync.Mutex
	result  runtime.RunResult
	err     error
	delay   time.Duration
	cancels map[string]context.CancelFunc
}

func newMock(result runtime.RunResult, err error) *mockRuntime {
	return &mockRuntime{result: result, err: err, cancels: make(map[string]context.CancelFunc)}
}

func (m *mockRuntime) Run(ctx context.Context, req runtime.RunRequest) (runtime.RunResult, error) {
	jctx, cancel := context.WithCancel(ctx)
	m.mu.Lock()
	m.cancels[req.JobID] = cancel
	m.mu.Unlock()
	defer func() {
		m.mu.Lock()
		delete(m.cancels, req.JobID)
		m.mu.Unlock()
		cancel()
	}()

	if m.delay > 0 {
		select {
		case <-time.After(m.delay):
		case <-jctx.Done():
			return runtime.RunResult{ExitCode: -1}, nil
		}
	}
	return m.result, m.err
}

func (m *mockRuntime) Cancel(jobID string) error {
	m.mu.Lock()
	cancel, ok := m.cancels[jobID]
	m.mu.Unlock()
	if ok {
		cancel()
	}
	return nil
}

func (m *mockRuntime) Close() error { return nil }

// ── helpers ───────────────────────────────────────────────────────────────────

func newServer(rt runtime.Runtime) *Server {
	return New(rt, nil, nil, "test-node", "go", slog.Default())
}

// ── Dispatch tests ────────────────────────────────────────────────────────────

func TestDispatch_Success(t *testing.T) {
	rt := newMock(runtime.RunResult{ExitCode: 0, Stdout: []byte("ok")}, nil)
	srv := newServer(rt)

	ack, err := srv.Dispatch(context.Background(), &pb.DispatchRequest{
		JobId:   "j1",
		Command: "/bin/true",
	})
	if err != nil {
		t.Fatalf("Dispatch: %v", err)
	}
	if !ack.Accepted {
		t.Errorf("expected Accepted=true, got error: %q", ack.Error)
	}
	if ack.JobId != "j1" {
		t.Errorf("job_id: got %q want %q", ack.JobId, "j1")
	}
}

// TestDispatch_ServiceJob_ReturnsAckImmediately pins the feature-19
// acceptance-run fix: service jobs must ACK the Dispatch RPC before
// the runtime finishes, otherwise the coordinator's 10-second dial
// deadline kills every service launch with DeadlineExceeded. The
// node forks the runtime + prober into a background goroutine; the
// RPC returns Accepted=true right after Prepare completes.
//
// Without this guard, the iris demo's `docker compose up` path
// submits a service job via POST /jobs, the coordinator dispatches
// it, the node's Dispatch handler blocks on rt.Run (which never
// returns for IsService=true), the coordinator times out after 10s,
// and the job lands in Failed with "context deadline exceeded".
// That's exactly the symptom the acceptance run surfaced before the
// background-run split.
//
// The mock runtime here blocks on a channel to simulate a long-
// running service. Before the fix, Dispatch would block on this
// channel too; now it returns within the test's 2s timeout.
func TestDispatch_ServiceJob_ReturnsAckImmediately(t *testing.T) {
	// Runtime that blocks until released — mimics IsService=true
	// keeping the subprocess alive indefinitely.
	blocked := make(chan struct{})
	rt := &blockingServiceRuntime{release: blocked}
	srv := newServer(rt)

	done := make(chan *pb.DispatchAck, 1)
	go func() {
		ack, err := srv.Dispatch(context.Background(), &pb.DispatchRequest{
			JobId:   "svc",
			Command: "/bin/true",
			Service: &pb.ServiceSpec{
				Port:       8080,
				HealthPath: "/healthz",
			},
		})
		if err != nil {
			t.Errorf("Dispatch: %v", err)
		}
		done <- ack
	}()

	select {
	case ack := <-done:
		if !ack.Accepted {
			t.Fatalf("service Dispatch should ACK Accepted=true; got error=%q", ack.Error)
		}
	case <-time.After(2 * time.Second):
		close(blocked) // unblock the goroutine so the test exits cleanly
		t.Fatal("service Dispatch blocked on rt.Run — background-run fix regressed")
	}
	close(blocked)
}

// blockingServiceRuntime's Run blocks on a channel until release is
// closed, simulating a long-running service whose runtime.Run would
// never return on its own.
type blockingServiceRuntime struct {
	release chan struct{}
}

func (m *blockingServiceRuntime) Run(ctx context.Context, _ runtime.RunRequest) (runtime.RunResult, error) {
	select {
	case <-m.release:
	case <-ctx.Done():
	}
	return runtime.RunResult{ExitCode: 0}, nil
}
func (m *blockingServiceRuntime) Cancel(_ string) error { return nil }
func (m *blockingServiceRuntime) Close() error          { return nil }

// TestDispatch_StagerLess_RefusesArtifactBindings locks in feature
// 12's "unconfigured nodes refuse blind runs" security posture. A
// node started without `HELION_ARTIFACTS_BACKEND` has `stager ==
// nil`; its Dispatch handler must reject any job that declares
// Inputs, Outputs, or WorkingDir rather than running the command
// with those bindings silently ignored.
//
// Without this guard, a misconfigured node would accept a workflow
// job, run the command, and upload nothing — the coordinator's
// resolver (feature 13) would then time out waiting for outputs
// that never arrived, the iris demo would hang, and the operator
// would have no obvious "your node isn't configured for ML" signal.
//
// The guard lives at internal/nodeserver/server.go:98:
//
//	if s.stager == nil {
//	    msg := "node has no artifact stager; job declares inputs/outputs"
//	    ...
//	}
//
// This test is the alarm for a regression that removed or widened
// the branch. Exercises all three declaration shapes:
//   1. Inputs only
//   2. Outputs only
//   3. WorkingDir only (declares a per-job workdir without bindings
//      — still needs a stager to mint it safely).
func TestDispatch_StagerLess_RefusesArtifactBindings(t *testing.T) {
	cases := []struct {
		name string
		req  *pb.DispatchRequest
	}{
		{
			name: "inputs",
			req: &pb.DispatchRequest{
				JobId:   "ji",
				Command: "/bin/true",
				Inputs: []*pb.ArtifactBinding{
					{Name: "X", Uri: "s3://helion/k", LocalPath: "in/x"},
				},
			},
		},
		{
			name: "outputs",
			req: &pb.DispatchRequest{
				JobId:   "jo",
				Command: "/bin/true",
				Outputs: []*pb.ArtifactBinding{
					{Name: "Y", LocalPath: "out/y"},
				},
			},
		},
		{
			name: "working_dir",
			req: &pb.DispatchRequest{
				JobId:      "jw",
				Command:    "/bin/true",
				WorkingDir: "per-job",
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			// newServer here passes stager=nil; that's the point.
			rt := newMock(runtime.RunResult{ExitCode: 0}, nil)
			srv := newServer(rt)

			ack, err := srv.Dispatch(context.Background(), tc.req)
			if err != nil {
				t.Fatalf("Dispatch returned gRPC error: %v", err)
			}
			if ack.Accepted {
				t.Fatal("stager-less node must NOT accept a job that declares bindings")
			}
			if ack.Error == "" || !containsFold(ack.Error, "stager") {
				t.Fatalf("expected a stager-specific refusal message, got %q", ack.Error)
			}
		})
	}
}

// containsFold is a tiny case-insensitive Contains helper so the
// test doesn't lock in the exact casing of the refusal message.
func containsFold(haystack, needle string) bool {
	h := make([]byte, len(haystack))
	n := make([]byte, len(needle))
	for i := 0; i < len(haystack); i++ {
		h[i] = lower(haystack[i])
	}
	for i := 0; i < len(needle); i++ {
		n[i] = lower(needle[i])
	}
	return bytesContains(h, n)
}
func lower(b byte) byte {
	if b >= 'A' && b <= 'Z' {
		return b + 32
	}
	return b
}
func bytesContains(h, n []byte) bool {
	if len(n) == 0 {
		return true
	}
	for i := 0; i+len(n) <= len(h); i++ {
		match := true
		for j := 0; j < len(n); j++ {
			if h[i+j] != n[j] {
				match = false
				break
			}
		}
		if match {
			return true
		}
	}
	return false
}

func TestDispatch_RuntimeError(t *testing.T) {
	rt := newMock(runtime.RunResult{}, errors.New("exec failed"))
	srv := newServer(rt)

	ack, err := srv.Dispatch(context.Background(), &pb.DispatchRequest{
		JobId:   "j2",
		Command: "/bin/false",
	})
	if err != nil {
		t.Fatalf("Dispatch returned gRPC error: %v", err)
	}
	if ack.Accepted {
		t.Error("expected Accepted=false on runtime error")
	}
	if ack.Error == "" {
		t.Error("expected non-empty Error on runtime error")
	}
}

func TestDispatch_KillReasonPropagated(t *testing.T) {
	for _, reason := range []string{"OOMKilled", "Seccomp", "Timeout"} {
		t.Run(reason, func(t *testing.T) {
			rt := newMock(runtime.RunResult{ExitCode: -1, KillReason: reason}, nil)
			srv := newServer(rt)

			ack, err := srv.Dispatch(context.Background(), &pb.DispatchRequest{
				JobId:   "jkill",
				Command: "/bin/true",
			})
			if err != nil {
				t.Fatalf("Dispatch: %v", err)
			}
			if ack.Error != reason {
				t.Errorf("Error field: got %q want %q", ack.Error, reason)
			}
		})
	}
}

func TestDispatch_MissingJobID(t *testing.T) {
	rt := newMock(runtime.RunResult{}, nil)
	srv := newServer(rt)

	_, err := srv.Dispatch(context.Background(), &pb.DispatchRequest{Command: "/bin/true"})
	if err == nil {
		t.Error("expected error for missing job_id")
	}
}

// TestDispatch_RunningJobsCounter verifies the atomic counter is correct
// during and after execution.
func TestDispatch_RunningJobsCounter(t *testing.T) {
	rt := &mockRuntime{
		delay:   50 * time.Millisecond,
		result:  runtime.RunResult{ExitCode: 0},
		cancels: make(map[string]context.CancelFunc),
	}
	srv := newServer(rt)

	if got := srv.RunningJobs(); got != 0 {
		t.Fatalf("initial RunningJobs: got %d want 0", got)
	}

	done := make(chan struct{})
	go func() {
		srv.Dispatch(context.Background(), &pb.DispatchRequest{JobId: "j-counter", Command: "cmd"}) //nolint:errcheck
		close(done)
	}()

	// Give the goroutine time to enter Run().
	time.Sleep(10 * time.Millisecond)
	if got := srv.RunningJobs(); got != 1 {
		t.Errorf("during RunningJobs: got %d want 1", got)
	}

	<-done
	if got := srv.RunningJobs(); got != 0 {
		t.Errorf("after RunningJobs: got %d want 0", got)
	}
}

// ── Cancel tests ──────────────────────────────────────────────────────────────

func TestCancel_RunningJob(t *testing.T) {
	rt := &mockRuntime{
		delay:   500 * time.Millisecond,
		result:  runtime.RunResult{ExitCode: 0},
		cancels: make(map[string]context.CancelFunc),
	}
	srv := newServer(rt)

	done := make(chan struct{})
	go func() {
		srv.Dispatch(context.Background(), &pb.DispatchRequest{JobId: "jcancel", Command: "cmd"}) //nolint:errcheck
		close(done)
	}()
	time.Sleep(20 * time.Millisecond)

	ack, err := srv.Cancel(context.Background(), &pb.CancelRequest{JobId: "jcancel"})
	if err != nil {
		t.Fatalf("Cancel: %v", err)
	}
	if !ack.Ok {
		t.Error("expected Ok=true from Cancel")
	}

	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Error("job did not terminate after Cancel")
	}
}

func TestCancel_MissingJobID(t *testing.T) {
	srv := newServer(newMock(runtime.RunResult{}, nil))
	_, err := srv.Cancel(context.Background(), &pb.CancelRequest{})
	if err == nil {
		t.Error("expected error for missing job_id")
	}
}

// failCancelRuntime always returns an error from Cancel.
type failCancelRuntime struct{ *mockRuntime }

func (f *failCancelRuntime) Cancel(_ string) error {
	return errors.New("runtime cancel failed")
}

func TestCancel_RuntimeError_ReturnsNotFound(t *testing.T) {
	rt := &failCancelRuntime{newMock(runtime.RunResult{}, nil)}
	srv := newServer(rt)

	_, err := srv.Cancel(context.Background(), &pb.CancelRequest{JobId: "nonexistent"})
	if err == nil {
		t.Error("expected error when runtime Cancel fails, got nil")
	}
}

// ── GetMetrics tests ──────────────────────────────────────────────────────────

func TestGetMetrics_Idle(t *testing.T) {
	srv := newServer(newMock(runtime.RunResult{}, nil))
	m, err := srv.GetMetrics(context.Background(), &pb.Empty{})
	if err != nil {
		t.Fatalf("GetMetrics: %v", err)
	}
	if m.RunningJobs != 0 {
		t.Errorf("RunningJobs: got %d want 0", m.RunningJobs)
	}
	if m.TotalJobs != 0 {
		t.Errorf("TotalJobs: got %d want 0", m.TotalJobs)
	}
}

// ── reportResult (with non-nil client) ───────────────────────────────────────

func TestReportResult_WithFailingClient_LogsWarning(t *testing.T) {
	// Create a real node bundle + a client pointing to an unreachable address.
	// This exercises the reportResult code path after the nil-client early return.
	coordBundle, err := auth.NewCoordinatorBundle()
	if err != nil {
		t.Fatalf("NewCoordinatorBundle: %v", err)
	}
	nb, err := auth.NewNodeBundle(coordBundle.CA, "rr-node")
	if err != nil {
		t.Fatalf("NewNodeBundle: %v", err)
	}
	// Point to an address where nothing is listening — ReportResult will fail.
	client, err := grpcclient.New("127.0.0.1:1", "helion-coordinator", nb)
	if err != nil {
		t.Fatalf("grpcclient.New: %v", err)
	}
	defer client.Close()

	rt := newMock(runtime.RunResult{ExitCode: 0}, nil)
	srv := New(rt, nil, client, "rr-node", "go", slog.Default())

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()

	// Dispatch runs the job, then calls reportResult which calls client.ReportResult.
	// The RPC will fail (nothing listening) and a warning will be logged.
	// The Dispatch itself should still succeed.
	ack, err := srv.Dispatch(ctx, &pb.DispatchRequest{JobId: "rr-job", Command: "/bin/true"})
	if err != nil {
		t.Fatalf("Dispatch: %v", err)
	}
	if !ack.Accepted {
		t.Errorf("expected Accepted=true, got: %q", ack.Error)
	}
}

func TestGetMetrics_AfterJobs(t *testing.T) {
	rt := newMock(runtime.RunResult{ExitCode: 0}, nil)
	srv := newServer(rt)

	for i, id := range []string{"m1", "m2", "m3"} {
		srv.Dispatch(context.Background(), &pb.DispatchRequest{JobId: id, Command: "cmd"}) //nolint:errcheck
		_ = i
	}

	m, err := srv.GetMetrics(context.Background(), &pb.Empty{})
	if err != nil {
		t.Fatalf("GetMetrics: %v", err)
	}
	if m.TotalJobs != 3 {
		t.Errorf("TotalJobs: got %d want 3", m.TotalJobs)
	}
}

// ── Limits forwarded to runtime ───────────────────────────────────────────────

// capturingRuntime records the last RunRequest so tests can inspect it.
type capturingRuntime struct {
	last runtime.RunRequest
}

func (c *capturingRuntime) Run(_ context.Context, req runtime.RunRequest) (runtime.RunResult, error) {
	c.last = req
	return runtime.RunResult{ExitCode: 0}, nil
}
func (c *capturingRuntime) Cancel(_ string) error { return nil }
func (c *capturingRuntime) Close() error          { return nil }

func TestDispatch_LimitsForwardedToRuntime(t *testing.T) {
	cap := &capturingRuntime{}
	srv := newServer(cap)

	_, err := srv.Dispatch(context.Background(), &pb.DispatchRequest{
		JobId:   "lim-job",
		Command: "stress",
		Limits: &pb.ResourceLimits{
			MemoryBytes: 536870912,
			CpuQuotaUs:  50000,
			CpuPeriodUs: 100000,
		},
	})
	if err != nil {
		t.Fatalf("Dispatch: %v", err)
	}

	if cap.last.Limits.MemoryBytes != 536870912 {
		t.Errorf("MemoryBytes: want 536870912, got %d", cap.last.Limits.MemoryBytes)
	}
	if cap.last.Limits.CPUQuotaUS != 50000 {
		t.Errorf("CPUQuotaUS: want 50000, got %d", cap.last.Limits.CPUQuotaUS)
	}
	if cap.last.Limits.CPUPeriodUS != 100000 {
		t.Errorf("CPUPeriodUS: want 100000, got %d", cap.last.Limits.CPUPeriodUS)
	}
}

func TestDispatch_NilLimits_NoRuntimePanic(t *testing.T) {
	cap := &capturingRuntime{}
	srv := newServer(cap)

	_, err := srv.Dispatch(context.Background(), &pb.DispatchRequest{
		JobId:   "nolim-job",
		Command: "echo",
		// Limits intentionally nil
	})
	if err != nil {
		t.Fatalf("Dispatch: %v", err)
	}

	// All limit fields should be zero — no panic.
	lim := cap.last.Limits
	if lim.MemoryBytes != 0 || lim.CPUQuotaUS != 0 || lim.CPUPeriodUS != 0 {
		t.Errorf("expected zero limits, got %+v", lim)
	}
}

// ── re-sent and broken Dispatch calls ─────────────────────────────────────────

// gatedRuntime hands each run's context to started, then blocks until release
// is closed or the context ends.
type gatedRuntime struct {
	runs    atomic.Int32
	started chan context.Context
	release chan struct{}
	open    func() // closes release; safe to call twice
	// passFirst lets the first run return at once.
	passFirst bool
}

func newGated(t *testing.T) *gatedRuntime {
	g := &gatedRuntime{started: make(chan context.Context, 8), release: make(chan struct{})}
	g.open = sync.OnceFunc(func() { close(g.release) })
	t.Cleanup(g.open)
	return g
}

func (g *gatedRuntime) Run(ctx context.Context, _ runtime.RunRequest) (runtime.RunResult, error) {
	run := g.runs.Add(1)
	g.started <- ctx
	if run == 1 && g.passFirst {
		return runtime.RunResult{ExitCode: 0}, nil
	}
	select {
	case <-g.release:
	case <-ctx.Done():
	}
	return runtime.RunResult{ExitCode: 0}, nil
}
func (g *gatedRuntime) Cancel(_ string) error { return nil }
func (g *gatedRuntime) Close() error          { return nil }

func dispatchAsync(ctx context.Context, srv *Server, req *pb.DispatchRequest) <-chan *pb.DispatchAck {
	done := make(chan *pb.DispatchAck, 1)
	go func() {
		ack, _ := srv.Dispatch(ctx, req)
		done <- ack
	}()
	return done
}

func receive[T any](t *testing.T, ch <-chan T, what string) T {
	t.Helper()
	select {
	case v := <-ch:
		return v
	case <-time.After(2 * time.Second):
		t.Fatalf("timed out waiting for %s", what)
		panic("unreachable")
	}
}

func TestDispatch_DuplicateBatchJob_RunsOnce(t *testing.T) {
	rt := newGated(t)
	srv := newServer(rt)
	req := &pb.DispatchRequest{JobId: "dup", Command: "cmd"}

	first := dispatchAsync(context.Background(), srv, req)
	receive(t, rt.started, "the first run")

	ack := receive(t, dispatchAsync(context.Background(), srv, req), "the duplicate's ack")
	if !ack.GetAccepted() || ack.GetError() != "" {
		t.Errorf("duplicate ack: accepted=%v error=%q", ack.GetAccepted(), ack.GetError())
	}
	if got := rt.runs.Load(); got != 1 {
		t.Errorf("runs: got %d want 1", got)
	}
	if got := srv.totalJobs.Load(); got != 1 {
		t.Errorf("totalJobs: got %d want 1", got)
	}

	rt.open()
	receive(t, first, "the first call")
	receive(t, dispatchAsync(context.Background(), srv, req), "the call after release")
	if got := rt.runs.Load(); got != 2 {
		t.Errorf("runs after release: got %d want 2", got)
	}
}

func TestDispatch_DuplicateServiceJob_RunsOnce(t *testing.T) {
	rt := newGated(t)
	srv := newServer(rt)
	req := &pb.DispatchRequest{
		JobId:   "dup-svc",
		Command: "cmd",
		Service: &pb.ServiceSpec{Port: 8080, HealthPath: "/healthz"},
	}
	defer srv.Cancel(context.Background(), &pb.CancelRequest{JobId: req.JobId}) //nolint:errcheck

	receive(t, dispatchAsync(context.Background(), srv, req), "the first ack")
	receive(t, rt.started, "the first run")

	ack := receive(t, dispatchAsync(context.Background(), srv, req), "the duplicate's ack")
	if !ack.GetAccepted() || ack.GetError() != "" {
		t.Errorf("duplicate ack: accepted=%v error=%q", ack.GetAccepted(), ack.GetError())
	}
	if got := srv.totalJobs.Load(); got != 1 {
		t.Fatalf("totalJobs: got %d want 1", got)
	}

	// Once the run has ended, the same id runs again. The release follows the
	// run on its goroutine, so send until a run starts.
	rt.open()
	deadline := time.After(2 * time.Second)
	for {
		receive(t, dispatchAsync(context.Background(), srv, req), "an ack after release")
		select {
		case <-rt.started:
			return
		case <-deadline:
			t.Fatal("the id was never released")
		case <-time.After(10 * time.Millisecond):
		}
	}
}

// gatedCoordinator holds the first ReportResult until proceed is closed.
type gatedCoordinator struct {
	pb.UnimplementedCoordinatorServiceServer
	reports   atomic.Int32
	reporting chan struct{}
	proceed   chan struct{}
	// chunkRuns gets the RunId of each log chunk received.
	chunkRuns chan int64
}

func (c *gatedCoordinator) StreamLogs(stream grpc.ClientStreamingServer[pb.LogChunk, pb.Ack]) error {
	for {
		chunk, err := stream.Recv()
		if err != nil {
			return stream.SendAndClose(&pb.Ack{Ok: true})
		}
		c.chunkRuns <- chunk.GetRunId()
	}
}

func (c *gatedCoordinator) ReportResult(ctx context.Context, _ *pb.JobResult) (*pb.Ack, error) {
	if c.reports.Add(1) == 1 {
		close(c.reporting)
		select {
		case <-c.proceed:
		case <-ctx.Done():
		}
	}
	return &pb.Ack{Ok: true}, nil
}

// newReportingServer returns a Server whose reports go to an in-process
// coordinator, and a func that lets the held first report finish.
func newReportingServer(t *testing.T, rt runtime.Runtime) (*Server, *gatedCoordinator, func()) {
	t.Helper()
	bundle, err := auth.NewCoordinatorBundle()
	if err != nil {
		t.Fatalf("NewCoordinatorBundle: %v", err)
	}
	nb, err := auth.NewNodeBundle(bundle.CA, "retry-node")
	if err != nil {
		t.Fatalf("NewNodeBundle: %v", err)
	}
	creds, err := bundle.ServerCredentials()
	if err != nil {
		t.Fatalf("ServerCredentials: %v", err)
	}
	coord := &gatedCoordinator{
		reporting: make(chan struct{}),
		proceed:   make(chan struct{}),
		chunkRuns: make(chan int64, 8),
	}
	gs := grpc.NewServer(grpc.Creds(creds))
	pb.RegisterCoordinatorServiceServer(gs, coord)
	lis, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	go func() { _ = gs.Serve(lis) }()
	t.Cleanup(gs.Stop)
	client, err := grpcclient.New(lis.Addr().String(), "helion-coordinator", nb)
	if err != nil {
		t.Fatalf("grpcclient.New: %v", err)
	}
	t.Cleanup(func() { client.Close() })
	proceed := sync.OnceFunc(func() { close(coord.proceed) })
	t.Cleanup(proceed)
	return New(rt, nil, client, "retry-node", "go", slog.Default()), coord, proceed
}

func TestDispatch_RetryDuringReport_Runs(t *testing.T) {
	rt := newGated(t)
	rt.passFirst = true
	srv, coord, proceed := newReportingServer(t, rt)
	req := &pb.DispatchRequest{JobId: "retry", Command: "cmd"}

	first := dispatchAsync(context.Background(), srv, req)
	receive(t, rt.started, "the first run")
	receive(t, coord.reporting, "the first report")

	second := dispatchAsync(context.Background(), srv, req)
	receive(t, rt.started, "the retry's run")

	// The first call's return must leave the retry's claim in place.
	proceed()
	receive(t, first, "the first call")
	receive(t, dispatchAsync(context.Background(), srv, req), "the duplicate's ack")
	if got := rt.runs.Load(); got != 2 {
		t.Errorf("runs: got %d want 2", got)
	}

	rt.open()
	receive(t, second, "the retry's call")
}

func TestDispatch_RetryDuringServiceReport_Runs(t *testing.T) {
	rt := newGated(t)
	rt.passFirst = true
	srv, coord, _ := newReportingServer(t, rt)
	req := &pb.DispatchRequest{
		JobId:   "retry-svc",
		Command: "cmd",
		Service: &pb.ServiceSpec{Port: 8080, HealthPath: "/healthz"},
	}

	receive(t, dispatchAsync(context.Background(), srv, req), "the first ack")
	receive(t, rt.started, "the first run")
	receive(t, coord.reporting, "the first report")

	receive(t, dispatchAsync(context.Background(), srv, req), "the retry's ack")
	receive(t, rt.started, "the retry's run")
}

func TestDispatch_BrokenCall_KeepsJobRunning(t *testing.T) {
	rt := newGated(t)
	srv := newServer(rt)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	done := dispatchAsync(ctx, srv, &pb.DispatchRequest{JobId: "broken", Command: "cmd"})
	runCtx := receive(t, rt.started, "the run")
	cancel()
	if err := runCtx.Err(); err != nil {
		t.Errorf("run context ended with the call: %v", err)
	}
	rt.open()
	receive(t, done, "the call")
}

func TestDispatch_CallWithDeadline_StopsJob(t *testing.T) {
	rt := newGated(t)
	srv := newServer(rt)
	ctx, cancel := context.WithTimeout(context.Background(), time.Hour)
	defer cancel()

	done := dispatchAsync(ctx, srv, &pb.DispatchRequest{JobId: "deadline", Command: "cmd"})
	runCtx := receive(t, rt.started, "the run")
	cancel()
	if runCtx.Err() == nil {
		t.Error("run context outlived a call that had a deadline")
	}
	rt.open()
	receive(t, done, "the call")
}

func TestDispatch_RunID(t *testing.T) {
	for _, tc := range []struct {
		name      string
		second    int64
		wantError string
	}{
		{name: "other run is refused", second: 2, wantError: "an earlier run of this job is still going on this node; run it again once that run has ended"},
		{name: "same run is accepted", second: 1},
		{name: "zero is accepted", second: 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rt := newGated(t)
			srv := newServer(rt)

			first := dispatchAsync(context.Background(), srv, &pb.DispatchRequest{JobId: "j1", Command: "cmd", RunId: 1})
			receive(t, rt.started, "the first run")

			ack := receive(t, dispatchAsync(context.Background(), srv,
				&pb.DispatchRequest{JobId: "j1", Command: "cmd", RunId: tc.second}), "the second ack")
			if ack.GetAccepted() != (tc.wantError == "") || ack.GetError() != tc.wantError {
				t.Errorf("second ack: accepted=%v error=%q", ack.GetAccepted(), ack.GetError())
			}
			if got := srv.totalJobs.Load(); got != 1 {
				t.Errorf("totalJobs: got %d want 1", got)
			}
			if got := srv.RunningJobs(); got != 1 {
				t.Errorf("running jobs: got %d want 1", got)
			}

			rt.open()
			done := receive(t, first, "the first call")
			if !done.GetAccepted() || done.GetError() != "" {
				t.Errorf("first ack: accepted=%v error=%q", done.GetAccepted(), done.GetError())
			}
			if got := rt.runs.Load(); got != 1 {
				t.Errorf("runs: got %d want 1", got)
			}
		})
	}
}

// ── output names its run ──────────────────────────────────────────────────────

// outputRuntime returns at once with something on stdout.
type outputRuntime struct{}

func (outputRuntime) Run(context.Context, runtime.RunRequest) (runtime.RunResult, error) {
	return runtime.RunResult{Stdout: []byte("out")}, nil
}
func (outputRuntime) Cancel(string) error { return nil }
func (outputRuntime) Close() error        { return nil }

func TestDispatch_OutputNamesItsRun(t *testing.T) {
	srv, coord, proceed := newReportingServer(t, outputRuntime{})
	proceed()
	req := &pb.DispatchRequest{JobId: "run-output", Command: "cmd", RunId: 7}

	receive(t, dispatchAsync(context.Background(), srv, req), "the ack")
	if got := receive(t, coord.chunkRuns, "a log chunk"); got != 7 {
		t.Errorf("chunk run id: got %d want 7", got)
	}
}

func TestDispatch_ServiceOutputNamesItsRun(t *testing.T) {
	srv, coord, proceed := newReportingServer(t, outputRuntime{})
	proceed()
	// Port 0 starts no prober.
	req := &pb.DispatchRequest{
		JobId:   "run-output-svc",
		Command: "cmd",
		RunId:   7,
		Service: &pb.ServiceSpec{HealthPath: "/healthz"},
	}

	receive(t, dispatchAsync(context.Background(), srv, req), "the ack")
	if got := receive(t, coord.chunkRuns, "a log chunk"); got != 7 {
		t.Errorf("chunk run id: got %d want 7", got)
	}
}
