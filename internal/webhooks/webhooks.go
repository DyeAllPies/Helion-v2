// Package webhooks implements issue #9 — HTTP webhook registration
// and delivery for external integrations.
//
// A Webhook subscribes to one or more event-bus topics (the same
// topics the dashboard's /ws/events stream uses — see
// internal/events/topics.go) and receives a signed HTTP POST for
// every matching event. Delivery is at-least-once: each attempt is
// retried up to maxDeliveryAttempts with exponential backoff, and a
// webhook that fails maxConsecutiveFailures times in a row is
// disabled so a permanently-broken endpoint doesn't retry forever.
//
// Secrets are never returned by the Store's read paths in API
// responses (see internal/api/handlers_webhooks.go) — only used
// server-side to compute the HMAC-SHA256 signature on each delivery.
package webhooks

import (
	"errors"
	"fmt"
	"net/url"
	"time"
)

// maxConsecutiveFailures is the threshold at which a webhook is
// auto-disabled. Matches the spec in issue #9 ("auto-disable after
// 50 consecutive failures").
const maxConsecutiveFailures = 50

// maxDeliveryAttempts is the number of delivery attempts (including
// the first) before an event is given up on for a given webhook.
const maxDeliveryAttempts = 5

// ── Errors ──────────────────────────────────────────────────

var (
	// ErrNotFound is returned by Get/Delete/Update when the webhook
	// ID does not exist.
	ErrNotFound = errors.New("webhooks: not found")

	// ErrInvalidURL is returned when the webhook URL is empty or
	// not an absolute http(s) URL.
	ErrInvalidURL = errors.New("webhooks: invalid url")

	// ErrInvalidTopics is returned when no topics are given.
	ErrInvalidTopics = errors.New("webhooks: at least one topic is required")

	// ErrInvalidSecret is returned when the HMAC secret is empty.
	ErrInvalidSecret = errors.New("webhooks: secret is required")
)

// ValidateURL requires an absolute http or https URL. Rejecting
// other schemes (file://, etc.) at the boundary keeps the delivery
// worker from being used as an arbitrary-protocol proxy.
func ValidateURL(raw string) error {
	if raw == "" {
		return fmt.Errorf("%w: empty", ErrInvalidURL)
	}
	u, err := url.Parse(raw)
	if err != nil {
		return fmt.Errorf("%w: %v", ErrInvalidURL, err)
	}
	if u.Scheme != "http" && u.Scheme != "https" {
		return fmt.Errorf("%w: scheme must be http or https", ErrInvalidURL)
	}
	if u.Host == "" {
		return fmt.Errorf("%w: missing host", ErrInvalidURL)
	}
	return nil
}

// ValidateTopics requires at least one non-empty topic pattern.
// Patterns follow the same glob rules as events.Bus.Subscribe
// ("job.*", "*", or an exact topic).
func ValidateTopics(topics []string) error {
	if len(topics) == 0 {
		return ErrInvalidTopics
	}
	for _, t := range topics {
		if t == "" {
			return fmt.Errorf("%w: empty topic", ErrInvalidTopics)
		}
	}
	return nil
}

// Webhook is a registered external delivery endpoint.
type Webhook struct {
	ID string `json:"id"`

	// URL receives the signed POST body on every matching event.
	URL string `json:"url"`

	// Topics is the list of event-bus topic patterns this webhook
	// subscribes to (e.g. "job.completed", "job.*", "*").
	Topics []string `json:"topics"`

	// Secret is the HMAC-SHA256 signing key. Never serialised back
	// to API clients — see api.WebhookResponse.
	Secret string `json:"secret"`

	// Enabled is false once ConsecutiveFailures reaches
	// maxConsecutiveFailures (auto-disable) or an admin explicitly
	// disables the webhook.
	Enabled bool `json:"enabled"`

	// ConsecutiveFailures counts delivery failures (all
	// maxDeliveryAttempts attempts exhausted) since the last
	// success. Reset to 0 on any successful delivery.
	ConsecutiveFailures int `json:"consecutive_failures"`

	LastDeliveryAt time.Time `json:"last_delivery_at,omitempty"`
	LastError      string    `json:"last_error,omitempty"`

	CreatedAt time.Time `json:"created_at"`
	CreatedBy string    `json:"created_by"`
	UpdatedAt time.Time `json:"updated_at"`
}

// DeliveryOutcome is recorded by the dispatcher after attempting
// (and exhausting retries for, if necessary) a delivery.
type DeliveryOutcome struct {
	Success bool
	Err     error
	At      time.Time
}
