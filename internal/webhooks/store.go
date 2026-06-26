// internal/webhooks/store.go
//
// Store is the narrow interface the HTTP handlers and the delivery
// dispatcher use. The BadgerDB implementation is in badger.go;
// tests use the in-memory fake in memstore.go.

package webhooks

import "context"

// Store persists Webhook records.
type Store interface {
	// Create persists a new Webhook. The caller is responsible for
	// assigning a unique ID (handlers_webhooks.go generates a UUID).
	Create(ctx context.Context, w Webhook) error

	// Get reads a Webhook by ID. Returns ErrNotFound on a missing key.
	Get(ctx context.Context, id string) (*Webhook, error)

	// List returns every Webhook, newest first.
	List(ctx context.Context) ([]Webhook, error)

	// Delete removes a Webhook. Returns ErrNotFound if it does not exist.
	Delete(ctx context.Context, id string) error

	// RecordDelivery updates a webhook's delivery bookkeeping after
	// an attempt completes. On success it resets ConsecutiveFailures
	// to 0; on failure it increments ConsecutiveFailures and
	// auto-disables (Enabled = false) once the count reaches
	// maxConsecutiveFailures. Returns ErrNotFound if the webhook was
	// deleted mid-flight (the dispatcher should just drop the event).
	RecordDelivery(ctx context.Context, id string, outcome DeliveryOutcome) error
}
