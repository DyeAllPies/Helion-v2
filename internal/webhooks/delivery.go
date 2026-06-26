// internal/webhooks/delivery.go
//
// Dispatcher subscribes to the coordinator's event bus and delivers
// matching events to every enabled Webhook as a signed HTTP POST.
//
// Delivery guarantees (issue #9):
//   - At-least-once: each event is retried up to maxDeliveryAttempts
//     times with exponential backoff before being given up on.
//   - HMAC-SHA256 signature over the raw JSON body, sent as
//     X-Helion-Signature: sha256=<hex>, so the receiver can verify
//     the payload came from this coordinator and wasn't tampered
//     with in transit.
//   - Auto-disable after maxConsecutiveFailures consecutive failed
//     deliveries, so a permanently-broken endpoint stops being
//     retried forever (an admin re-enables by recreating it).
//
// Each webhook's deliveries run in their own goroutine so one slow
// or unreachable endpoint can't delay delivery to the others.
package webhooks

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"strings"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/events"
)

// deliveryTimeout bounds a single HTTP attempt so an unresponsive
// receiver can't hold a goroutine open indefinitely.
const deliveryTimeout = 10 * time.Second

// deliveryBaseBackoff is the delay before the first retry; each
// subsequent retry doubles it (1s, 2s, 4s, 8s — four retries after
// the initial attempt, for maxDeliveryAttempts = 5 total).
const deliveryBaseBackoff = 1 * time.Second

// Dispatcher delivers event-bus events to registered webhooks.
type Dispatcher struct {
	store  Store
	bus    *events.Bus
	client *http.Client
	log    *slog.Logger
}

// NewDispatcher creates a Dispatcher. client may be nil, in which
// case a client with deliveryTimeout is used.
func NewDispatcher(store Store, bus *events.Bus, client *http.Client, log *slog.Logger) *Dispatcher {
	if client == nil {
		client = &http.Client{Timeout: deliveryTimeout}
	}
	if log == nil {
		log = slog.Default()
	}
	return &Dispatcher{store: store, bus: bus, client: client, log: log}
}

// Run subscribes to every topic and delivers matching events to
// enabled webhooks until ctx is cancelled.
func (d *Dispatcher) Run(ctx context.Context) {
	sub := d.bus.Subscribe("*")
	defer sub.Cancel()

	for {
		select {
		case <-ctx.Done():
			return
		case ev, ok := <-sub.C:
			if !ok {
				return
			}
			d.fanOut(ctx, ev)
		}
	}
}

// fanOut finds every enabled webhook subscribed to ev.Type and
// delivers it in its own goroutine.
func (d *Dispatcher) fanOut(ctx context.Context, ev events.Event) {
	hooks, err := d.store.List(ctx)
	if err != nil {
		d.log.Warn("webhooks: list failed during fan-out", slog.Any("err", err))
		return
	}
	for _, w := range hooks {
		if !w.Enabled || !matchesAny(ev.Type, w.Topics) {
			continue
		}
		go d.deliverWithRetry(ctx, w, ev)
	}
}

// deliverWithRetry attempts delivery up to maxDeliveryAttempts times
// with exponential backoff, then records the final outcome.
func (d *Dispatcher) deliverWithRetry(ctx context.Context, w Webhook, ev events.Event) {
	body, err := json.Marshal(ev)
	if err != nil {
		d.log.Error("webhooks: marshal event failed", slog.Any("err", err))
		return
	}
	sig := sign(w.Secret, body)

	backoff := deliveryBaseBackoff
	var lastErr error
	for attempt := 1; attempt <= maxDeliveryAttempts; attempt++ {
		if err := ctx.Err(); err != nil {
			return
		}
		lastErr = d.deliverOnce(ctx, w.URL, sig, body)
		if lastErr == nil {
			_ = d.store.RecordDelivery(ctx, w.ID, DeliveryOutcome{Success: true, At: time.Now().UTC()})
			return
		}
		if attempt < maxDeliveryAttempts {
			select {
			case <-ctx.Done():
				return
			case <-time.After(backoff):
			}
			backoff *= 2
		}
	}
	d.log.Warn("webhooks: delivery exhausted retries",
		slog.String("webhook_id", w.ID), slog.String("url", w.URL),
		slog.String("event_type", ev.Type), slog.Any("err", lastErr))
	_ = d.store.RecordDelivery(ctx, w.ID, DeliveryOutcome{Success: false, Err: lastErr, At: time.Now().UTC()})
}

// deliverOnce performs a single HTTP POST attempt. A non-2xx
// response is treated as a delivery failure so retry/backoff kicks
// in the same way a transport error would.
func (d *Dispatcher) deliverOnce(ctx context.Context, url, sig string, body []byte) error {
	reqCtx, cancel := context.WithTimeout(ctx, deliveryTimeout)
	defer cancel()

	req, err := http.NewRequestWithContext(reqCtx, http.MethodPost, url, bytes.NewReader(body))
	if err != nil {
		return fmt.Errorf("build request: %w", err)
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("X-Helion-Signature", "sha256="+sig)

	resp, err := d.client.Do(req)
	if err != nil {
		return fmt.Errorf("do request: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("receiver returned status %d", resp.StatusCode)
	}
	return nil
}

// sign computes the hex-encoded HMAC-SHA256 of body using secret.
func sign(secret string, body []byte) string {
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write(body)
	return hex.EncodeToString(mac.Sum(nil))
}

// matchesAny mirrors events.Bus's topic glob semantics (trailing
// "job.*" wildcard, or "*" for everything) so a webhook's Topics
// list behaves identically to a bus Subscribe call. Duplicated here
// because the bus does not export its matcher.
func matchesAny(eventType string, patterns []string) bool {
	for _, p := range patterns {
		if matchGlob(p, eventType) {
			return true
		}
	}
	return false
}

func matchGlob(pattern, s string) bool {
	if pattern == "*" {
		return true
	}
	if strings.HasSuffix(pattern, ".*") {
		prefix := strings.TrimSuffix(pattern, ".*")
		return strings.HasPrefix(s, prefix+".")
	}
	return pattern == s
}
