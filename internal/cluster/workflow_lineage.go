// internal/cluster/workflow_lineage.go
//
// Feature 18 → deferred/24: coordinator-side join that powers
// GET /api/workflows/{id}/lineage. Walks a workflow's job spec,
// resolves each job's live status + resolved outputs via JobStore,
// joins outputs against the model registry by SourceJobID, and
// emits edges for both dependency arrows (DependsOn) and artifact
// flow (Inputs[i].From).
//
// Doing the join on the coordinator avoids N+1 fan-out from the
// dashboard: one HTTP request per workflow view instead of one
// per-job plus one per-output.
//
// This file is the data-shaping layer only. The HTTP handler in
// internal/api/handlers_workflows_lineage.go wraps it with auth +
// response marshalling; the frontend in dashboard/features/ml/
// renders it with mermaid.

package cluster

import (
	"context"
	"errors"
	"strings"
	"time"

	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
	"github.com/DyeAllPies/Helion-v2/internal/registry"
)

// ── Response types ───────────────────────────────────────────────────────────

// WorkflowLineage is the response shape. IDs and names are
// coordinator-native strings; callers render them however they like.
type WorkflowLineage struct {
	WorkflowID   string          `json:"workflow_id"`
	Name         string          `json:"name"`
	Status       string          `json:"status"`
	Jobs         []LineageJob    `json:"jobs"`
	ArtifactEdges []ArtifactEdge `json:"artifact_edges"`
}

// LineageJob captures one job in the workflow plus its live status
// and the registered models (if any) that point back at it via
// SourceJobID. DependsOn uses the workflow-local job name (not the
// generated JobID), matching how workflow specs declare edges.
//
// Timing + node placement fields (DispatchedAt, FinishedAt, NodeID)
// are surfaced so the dashboard can render per-job elapsed/run-
// duration indicators and attribute each job to the node that
// executed it. Zero time.Time serialises to Go's zero-instant,
// which the frontend treats as "not started yet" via omitempty —
// so pending jobs don't carry misleading 1970-epoch timestamps.
type LineageJob struct {
	Name           string            `json:"name"`
	JobID          string            `json:"job_id,omitempty"` // generated, empty before Start()
	Status         string            `json:"status"`
	Command        string            `json:"command,omitempty"`
	DependsOn      []string          `json:"depends_on,omitempty"`
	Outputs        []LineageOutput   `json:"outputs,omitempty"`
	ModelsProduced []LineageModelRef `json:"models_produced,omitempty"`
	NodeID         string            `json:"node_id,omitempty"`
	DispatchedAt   *time.Time        `json:"dispatched_at,omitempty"`
	FinishedAt     *time.Time        `json:"finished_at,omitempty"`

	// Deferred/25 — Pipelines-view diagnostic surfacing. Error mirrors
	// the job's terminal failure message verbatim (covers
	// ml.resolve_failed: the dispatch loop sets this on the job
	// before transitioning it to Failed). PendingDiagnostic mirrors
	// the most recent job.unschedulable reason for a job that's
	// still Pending — empty once the job dispatches.
	Error             string `json:"error,omitempty"`
	PendingDiagnostic string `json:"pending_diagnostic,omitempty"`
}

// LineageOutput is a trimmed ArtifactOutput — URI / size / sha256
// are the bits the dashboard shows on edge tooltips.
type LineageOutput struct {
	Name   string `json:"name"`
	URI    string `json:"uri"`
	Size   int64  `json:"size,omitempty"`
	SHA256 string `json:"sha256,omitempty"`
}

// LineageModelRef is a pointer to a registered model that was
// produced by this job. Bare (name, version) — the frontend links
// back into the /ml/models view.
type LineageModelRef struct {
	Name    string `json:"name"`
	Version string `json:"version"`
}

// ArtifactEdge represents one `from: upstream.OUTPUT` reference —
// distinct from the DependsOn edge which is a pure ordering arrow.
// An artifact edge implies a DependsOn edge but carries the
// additional "this bytes went from A to B" semantics the dashboard
// surfaces on hover.
type ArtifactEdge struct {
	FromJob    string `json:"from_job"`
	FromOutput string `json:"from_output"`
	ToJob      string `json:"to_job"`
	ToInput    string `json:"to_input"`
}

// ── Errors ───────────────────────────────────────────────────────────────────

var (
	// ErrWorkflowLineageNotFound surfaces to the HTTP handler as 404.
	ErrWorkflowLineageNotFound = errors.New("workflow lineage: not found")
)

// ── Interfaces (narrow; tests can inject fakes) ──────────────────────────────

// LineageWorkflowReader is the subset of WorkflowStore the builder
// needs — just Get. Kept narrow so tests don't need a full store.
type LineageWorkflowReader interface {
	Get(workflowID string) (*cpb.Workflow, error)
}

// LineageJobReader is the subset of JobStore the builder needs.
// JobStore already exposes Get; this interface exists so the same
// type can be satisfied by a test stub.
type LineageJobReader interface {
	Get(jobID string) (*cpb.Job, error)
}

// LineageModelReader is the subset of registry.ModelStore the
// builder needs: ListBySourceJob, for the produced-model join.
type LineageModelReader interface {
	ListBySourceJob(ctx context.Context, sourceJobID string) ([]*registry.Model, error)
}

// ── Builder ──────────────────────────────────────────────────────────────────

// BuildWorkflowLineage joins a workflow's jobs against the job store
// and the model registry. Returns ErrWorkflowLineageNotFound when
// the workflow does not exist; unwraps model-store errors verbatim
// because the coordinator's handler turns them into 500s.
//
// Missing per-job data (job not yet created, or its ResolvedOutputs
// empty because the job hasn't completed) is rendered as a job with
// status but no outputs. The lineage view is a snapshot; a running
// workflow's mid-flight state is a valid render.
func BuildWorkflowLineage(
	ctx context.Context,
	workflowID string,
	workflows LineageWorkflowReader,
	jobs LineageJobReader,
	models LineageModelReader,
) (*WorkflowLineage, error) {
	wf, err := workflows.Get(workflowID)
	if err != nil || wf == nil {
		return nil, ErrWorkflowLineageNotFound
	}

	lineage := &WorkflowLineage{
		WorkflowID:    wf.ID,
		Name:          wf.Name,
		Status:        string(wf.Status),
		Jobs:          make([]LineageJob, 0, len(wf.Jobs)),
		ArtifactEdges: nil,
	}

	// First pass: build per-job records from the workflow spec.
	// JobStore lookups are best-effort — a workflow whose Start()
	// hasn't run yet has empty JobIDs, which is a valid "pending"
	// render.
	for _, wfJob := range wf.Jobs {
		lj := LineageJob{
			Name:      wfJob.Name,
			JobID:     wfJob.JobID,
			Command:   wfJob.Command,
			DependsOn: append([]string(nil), wfJob.DependsOn...),
			// Matches cpb.JobStatus.String() casing so the dashboard
			// can compare this field against all the status strings it
			// already knows without a parallel-casing branch.
			Status: "pending", // overwritten below if the job exists
		}

		if wfJob.JobID != "" {
			if job, jerr := jobs.Get(wfJob.JobID); jerr == nil && job != nil {
				lj.Status = job.Status.String()
				lj.NodeID = job.NodeID
				lj.Error = job.Error
				lj.PendingDiagnostic = job.UnschedulableReason
				// Serialise only non-zero timestamps — a never-
				// dispatched pending job must not look like it
				// started in 1970. Pointer-to-time matches the
				// `omitempty` on the JSON tag.
				if !job.DispatchedAt.IsZero() {
					t := job.DispatchedAt
					lj.DispatchedAt = &t
				}
				if !job.FinishedAt.IsZero() {
					t := job.FinishedAt
					lj.FinishedAt = &t
				}
				for _, out := range job.ResolvedOutputs {
					lj.Outputs = append(lj.Outputs, LineageOutput{
						Name: out.Name, URI: out.URI, Size: out.Size, SHA256: out.SHA256,
					})
				}
				// Join produced models. Skip on registry wiring-
				// absent (models == nil) so a coordinator without
				// the registry still serves lineage with just the
				// job view.
				if models != nil {
					produced, merr := models.ListBySourceJob(ctx, wfJob.JobID)
					if merr != nil {
						return nil, merr
					}
					for _, m := range produced {
						lj.ModelsProduced = append(lj.ModelsProduced, LineageModelRef{
							Name: m.Name, Version: m.Version,
						})
					}
				}
			}
		}

		lineage.Jobs = append(lineage.Jobs, lj)
	}

	// Second pass: artifact edges. Walk each job's declared Inputs
	// and split any `From: "<upstream>.<name>"` reference into an
	// ArtifactEdge. This mirrors firstFromRef's split rule in
	// dispatch.go so the two stay consistent.
	for _, wfJob := range wf.Jobs {
		for _, in := range wfJob.Inputs {
			if in.From == "" {
				continue
			}
			upstream, outputName := splitFromRef(in.From)
			if upstream == "" {
				continue
			}
			lineage.ArtifactEdges = append(lineage.ArtifactEdges, ArtifactEdge{
				FromJob: upstream, FromOutput: outputName,
				ToJob:   wfJob.Name, ToInput: in.Name,
			})
		}
	}

	return lineage, nil
}

// splitFromRef splits "<upstream>.<output>" into its two halves at
// the LAST '.', matching api.SplitFromRef / cluster.splitDotRef /
// firstFromRef. Workflow job names may contain dots, so a first-dot
// split would misattribute upstream vs. output. Returns ("", "") for
// malformed refs (empty, leading/trailing dot) — the caller skips
// those so the lineage edge is simply omitted.
func splitFromRef(ref string) (upstream, outputName string) {
	if ref == "" {
		return "", ""
	}
	dot := strings.LastIndexByte(ref, '.')
	if dot <= 0 || dot == len(ref)-1 {
		return "", ""
	}
	return ref[:dot], ref[dot+1:]
}
