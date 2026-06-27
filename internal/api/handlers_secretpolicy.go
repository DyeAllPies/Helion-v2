// internal/api/handlers_secretpolicy.go
//
// Issue #48 — admin endpoints for key-level secret ACL rules
// (part 2 of the #27 key-level-ACL breakdown). Builds on the
// feature-38 group directory (#47, closed) for the "group" side
// of each rule and on feature 26's secret_keys/reveal-secret
// surface for the "what's being restricted" side.
//
// Route map
// ─────────
//   POST   /admin/secret-policies            {action, key_pattern, group}
//   GET    /admin/secret-policies            -> [Rule...]
//   DELETE /admin/secret-policies/{id}
//
// Every endpoint runs through s.adminMiddleware (ActionAdmin
// against SystemResource) — same shape as handlers_groups.go.
// Enforcement against the rules (the "set" hook at job/workflow
// submit time and the "reveal" hook in handleRevealSecret) lives
// in handlers_jobs.go / handlers_workflows.go / handlers_admin.go
// respectively, not here — this file only owns rule CRUD.

package api

import (
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net/http"

	"github.com/DyeAllPies/Helion-v2/internal/audit"
	"github.com/DyeAllPies/Helion-v2/internal/principal"
	"github.com/DyeAllPies/Helion-v2/internal/secretpolicy"
)

// secretSetPolicyResult is the outcome of checkSecretSetPolicy.
type secretSetPolicyResult struct {
	// Status is 0 when every key is permitted, otherwise the
	// HTTP status the caller should write (403 on a policy
	// denial, 500 if the store itself errored).
	Status int
	Msg    string
	Key    string
}

// checkSecretSetPolicy enforces issue #48's "set" action against
// every key the caller flagged as secret. Called from
// handlers_jobs.go and handlers_workflows.go right after
// validateSecretKeys, so a denied submit never reaches job
// creation — same fail-closed shape as the existing validation.
// Stops at the first denied/erroring key rather than checking
// the rest, since one rejection is enough to fail the submit.
func (s *Server) checkSecretSetPolicy(r *http.Request, secretKeys []string) secretSetPolicyResult {
	if s.secretPolicy == nil || len(secretKeys) == 0 {
		return secretSetPolicyResult{}
	}
	p := principal.FromContext(r.Context())
	for _, key := range secretKeys {
		allowed, err := secretpolicy.Check(r.Context(), s.secretPolicy, secretpolicy.ActionSet, key, p)
		if err != nil {
			slog.Error("secret policy check failed", slog.String("key", key), slog.Any("err", err))
			return secretSetPolicyResult{Status: http.StatusInternalServerError, Msg: "secret policy check failed", Key: key}
		}
		if !allowed {
			s.auditSecretPolicyDeny(r, secretpolicy.ActionSet, key, "")
			return secretSetPolicyResult{
				Status: http.StatusForbidden,
				Msg:    fmt.Sprintf("not permitted to set %q as secret: a secret-policy rule restricts it to a different group", key),
				Key:    key,
			}
		}
	}
	return secretSetPolicyResult{}
}

// SecretPolicyResponse is the JSON shape returned by
// /admin/secret-policies endpoints.
type SecretPolicyResponse struct {
	ID         string `json:"id"`
	Action     string `json:"action"`
	KeyPattern string `json:"key_pattern"`
	Group      string `json:"group"`
	CreatedAt  string `json:"created_at"`
	CreatedBy  string `json:"created_by"`
}

// SecretPolicyListResponse is the JSON body for
// GET /admin/secret-policies.
type SecretPolicyListResponse struct {
	Rules []SecretPolicyResponse `json:"rules"`
	Total int                    `json:"total"`
}

// SecretPolicyCreateRequest is the JSON body for
// POST /admin/secret-policies.
type SecretPolicyCreateRequest struct {
	Action     string `json:"action"`
	KeyPattern string `json:"key_pattern"`
	Group      string `json:"group"`
}

func secretPolicyToResponse(r secretpolicy.Rule) SecretPolicyResponse {
	return SecretPolicyResponse{
		ID:         r.ID,
		Action:     string(r.Action),
		KeyPattern: r.KeyPattern,
		Group:      r.Group,
		CreatedAt:  r.CreatedAt.UTC().Format("2006-01-02T15:04:05Z07:00"),
		CreatedBy:  r.CreatedBy,
	}
}

// secretPolicyConfigured short-circuits with 404 when no policy
// store is wired. Matches the pattern used by groupsConfigured.
func (s *Server) secretPolicyConfigured(w http.ResponseWriter) bool {
	if s.secretPolicy == nil {
		writeError(w, http.StatusNotFound, "secret policy management is not configured on this coordinator")
		return false
	}
	return true
}

func (s *Server) handleCreateSecretPolicy(w http.ResponseWriter, r *http.Request) {
	if !s.secretPolicyConfigured(w) {
		return
	}
	r.Body = http.MaxBytesReader(w, r.Body, 1<<16)
	var req SecretPolicyCreateRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid request body")
		return
	}
	actor := principal.FromContext(r.Context()).ID
	rule := secretpolicy.Rule{
		Action:     secretpolicy.Action(req.Action),
		KeyPattern: req.KeyPattern,
		Group:      req.Group,
		CreatedBy:  actor,
	}
	stored, err := s.secretPolicy.Create(r.Context(), rule)
	if err != nil {
		if errors.Is(err, secretpolicy.ErrInvalidAction) ||
			errors.Is(err, secretpolicy.ErrInvalidKeyPattern) ||
			errors.Is(err, secretpolicy.ErrInvalidGroup) {
			writeError(w, http.StatusBadRequest, err.Error())
			return
		}
		slog.Error("secret policy create failed", slog.Any("err", err))
		writeError(w, http.StatusInternalServerError, "secret policy creation failed")
		return
	}

	s.auditSecretPolicy(r, audit.EventSecretPolicyCreated, map[string]any{
		"id":          stored.ID,
		"action":      string(stored.Action),
		"key_pattern": stored.KeyPattern,
		"group":       stored.Group,
		"created_by":  actor,
	})

	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusCreated)
	writeJSON(w, "handleCreateSecretPolicy", secretPolicyToResponse(stored))
}

func (s *Server) handleListSecretPolicies(w http.ResponseWriter, r *http.Request) {
	if !s.secretPolicyConfigured(w) {
		return
	}
	all, err := s.secretPolicy.List(r.Context())
	if err != nil {
		slog.Error("secret policy list failed", slog.Any("err", err))
		writeError(w, http.StatusInternalServerError, "internal error")
		return
	}
	resp := SecretPolicyListResponse{
		Rules: make([]SecretPolicyResponse, len(all)),
		Total: len(all),
	}
	for i, ru := range all {
		resp.Rules[i] = secretPolicyToResponse(ru)
	}
	w.Header().Set("Content-Type", "application/json")
	writeJSON(w, "handleListSecretPolicies", resp)
}

func (s *Server) handleDeleteSecretPolicy(w http.ResponseWriter, r *http.Request) {
	if !s.secretPolicyConfigured(w) {
		return
	}
	id := r.PathValue("id")
	if err := s.secretPolicy.Delete(r.Context(), id); err != nil {
		if errors.Is(err, secretpolicy.ErrRuleNotFound) {
			writeError(w, http.StatusNotFound, "secret policy rule not found")
			return
		}
		slog.Error("secret policy delete failed", slog.String("id", id), slog.Any("err", err))
		writeError(w, http.StatusInternalServerError, "secret policy deletion failed")
		return
	}
	s.auditSecretPolicy(r, audit.EventSecretPolicyDeleted, map[string]any{
		"id":         id,
		"deleted_by": principal.FromContext(r.Context()).ID,
	})
	w.WriteHeader(http.StatusNoContent)
}

// auditSecretPolicy centralises the eventType + actor + details
// write for rule CRUD. Mirrors auditGroup in handlers_groups.go.
func (s *Server) auditSecretPolicy(r *http.Request, eventType string, details map[string]any) {
	if s.audit == nil {
		return
	}
	actor := principal.FromContext(r.Context()).ID
	if err := s.audit.Log(r.Context(), eventType, actor, details); err != nil {
		logAuditErr(true, eventType, err)
	}
}

// auditSecretPolicyDeny records an enforcement denial (set or
// reveal blocked by a matching rule that the principal's groups
// didn't satisfy). jobID is empty for the "set" path (no job
// exists yet at submit-validation time in the workflow case) or
// the job ID for "reveal".
func (s *Server) auditSecretPolicyDeny(r *http.Request, action secretpolicy.Action, key, jobID string) {
	if s.audit == nil {
		return
	}
	actor := principal.FromContext(r.Context()).ID
	details := map[string]any{
		"action": string(action),
		"key":    key,
		"reason": "principal not in a group permitted by a matching secret-policy rule",
	}
	if jobID != "" {
		details["job_id"] = jobID
	}
	if err := s.audit.Log(r.Context(), audit.EventSecretPolicyDeny, actor, details); err != nil {
		logAuditErr(true, audit.EventSecretPolicyDeny, err)
	}
}
