// internal/api/handlers_webhooks.go
//
// Issue #9 — admin endpoints for webhook registration.
//
// Route map
// ─────────
//   POST   /webhooks        {url, topics, secret} -> Webhook (secret omitted)
//   GET    /webhooks                              -> [Webhook...] (secrets omitted)
//   DELETE /webhooks/{id}
//
// Every endpoint runs through s.adminMiddleware. Registering a
// webhook lets the operator-controlled URL receive a copy of every
// matching coordinator event, which is admin-equivalent visibility
// into cluster activity — the same trust tier as group management.
//
// The Secret is accepted on create and used server-side to sign
// deliveries (see internal/webhooks/delivery.go); it is never
// echoed back in any response.
package api

import (
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"

	"github.com/DyeAllPies/Helion-v2/internal/audit"
	"github.com/DyeAllPies/Helion-v2/internal/principal"
	"github.com/DyeAllPies/Helion-v2/internal/webhooks"
	"github.com/google/uuid"
)

// WebhookResponse is the JSON shape returned by /webhooks
// endpoints. Deliberately omits Secret.
type WebhookResponse struct {
	ID                  string   `json:"id"`
	URL                 string   `json:"url"`
	Topics              []string `json:"topics"`
	Enabled             bool     `json:"enabled"`
	ConsecutiveFailures int      `json:"consecutive_failures"`
	LastDeliveryAt      string   `json:"last_delivery_at,omitempty"`
	LastError           string   `json:"last_error,omitempty"`
	CreatedAt           string   `json:"created_at"`
	CreatedBy           string   `json:"created_by"`
	UpdatedAt           string   `json:"updated_at"`
}

// WebhookListResponse is the JSON body for GET /webhooks.
type WebhookListResponse struct {
	Webhooks []WebhookResponse `json:"webhooks"`
	Total    int               `json:"total"`
}

// WebhookCreateRequest is the JSON body for POST /webhooks.
type WebhookCreateRequest struct {
	URL    string   `json:"url"`
	Topics []string `json:"topics"`
	Secret string   `json:"secret"`
}

func webhookToResponse(w webhooks.Webhook) WebhookResponse {
	resp := WebhookResponse{
		ID:                  w.ID,
		URL:                 w.URL,
		Topics:              w.Topics,
		Enabled:             w.Enabled,
		ConsecutiveFailures: w.ConsecutiveFailures,
		LastError:           w.LastError,
		CreatedAt:           w.CreatedAt.UTC().Format("2006-01-02T15:04:05Z07:00"),
		CreatedBy:           w.CreatedBy,
		UpdatedAt:           w.UpdatedAt.UTC().Format("2006-01-02T15:04:05Z07:00"),
	}
	if !w.LastDeliveryAt.IsZero() {
		resp.LastDeliveryAt = w.LastDeliveryAt.UTC().Format("2006-01-02T15:04:05Z07:00")
	}
	return resp
}

// webhooksConfigured short-circuits with 404 when no webhook store
// is wired. Matches the pattern used by groupsConfigured.
func (s *Server) webhooksConfigured(w http.ResponseWriter) bool {
	if s.webhooks == nil {
		writeError(w, http.StatusNotFound, "webhooks are not configured on this coordinator")
		return false
	}
	return true
}

func (s *Server) handleCreateWebhook(w http.ResponseWriter, r *http.Request) {
	if !s.webhooksConfigured(w) {
		return
	}
	r.Body = http.MaxBytesReader(w, r.Body, 1<<16) // 64 KiB
	var req WebhookCreateRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid request body")
		return
	}
	if err := webhooks.ValidateURL(req.URL); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if err := webhooks.ValidateTopics(req.Topics); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if req.Secret == "" {
		writeError(w, http.StatusBadRequest, webhooks.ErrInvalidSecret.Error())
		return
	}
	actor := principal.FromContext(r.Context()).ID
	wh := webhooks.Webhook{
		ID:        uuid.New().String(),
		URL:       req.URL,
		Topics:    req.Topics,
		Secret:    req.Secret,
		Enabled:   true,
		CreatedBy: actor,
	}
	if err := s.webhooks.Create(r.Context(), wh); err != nil {
		slog.Error("webhook create failed", slog.Any("err", err))
		writeError(w, http.StatusInternalServerError, "webhook creation failed")
		return
	}

	s.auditWebhook(r, audit.EventWebhookCreated, map[string]any{
		"id":         wh.ID,
		"url":        wh.URL,
		"topics":     wh.Topics,
		"created_by": actor,
	})

	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusCreated)
	writeJSON(w, "handleCreateWebhook", webhookToResponse(wh))
}

func (s *Server) handleListWebhooks(w http.ResponseWriter, r *http.Request) {
	if !s.webhooksConfigured(w) {
		return
	}
	all, err := s.webhooks.List(r.Context())
	if err != nil {
		slog.Error("webhook list failed", slog.Any("err", err))
		writeError(w, http.StatusInternalServerError, "internal error")
		return
	}
	resp := WebhookListResponse{
		Webhooks: make([]WebhookResponse, len(all)),
		Total:    len(all),
	}
	for i, wh := range all {
		resp.Webhooks[i] = webhookToResponse(wh)
	}
	w.Header().Set("Content-Type", "application/json")
	writeJSON(w, "handleListWebhooks", resp)
}

func (s *Server) handleDeleteWebhook(w http.ResponseWriter, r *http.Request) {
	if !s.webhooksConfigured(w) {
		return
	}
	id := r.PathValue("id")
	if err := s.webhooks.Delete(r.Context(), id); err != nil {
		if errors.Is(err, webhooks.ErrNotFound) {
			writeError(w, http.StatusNotFound, "webhook not found")
			return
		}
		slog.Error("webhook delete failed", slog.String("id", id), slog.Any("err", err))
		writeError(w, http.StatusInternalServerError, "webhook deletion failed")
		return
	}
	s.auditWebhook(r, audit.EventWebhookDeleted, map[string]any{
		"id":         id,
		"deleted_by": principal.FromContext(r.Context()).ID,
	})
	w.WriteHeader(http.StatusNoContent)
}

// auditWebhook centralises the eventType + actor + details write,
// matching auditGroup's pattern.
func (s *Server) auditWebhook(r *http.Request, eventType string, details map[string]any) {
	if s.audit == nil {
		return
	}
	actor := principal.FromContext(r.Context()).ID
	if err := s.audit.Log(r.Context(), eventType, actor, details); err != nil {
		logAuditErr(true, eventType, err)
	}
}
