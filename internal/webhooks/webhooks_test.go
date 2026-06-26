package webhooks_test

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/events"
	"github.com/DyeAllPies/Helion-v2/internal/webhooks"
)

// ── validation ───────────────────────────────────────────────

func TestValidateURL(t *testing.T) {
	cases := []struct {
		url string
		ok  bool
	}{
		{"", false},
		{"not a url", false},
		{"ftp://example.com", false},
		{"https://example.com/hook", true},
		{"http://example.com/hook", true},
	}
	for _, c := range cases {
		err := webhooks.ValidateURL(c.url)
		if (err == nil) != c.ok {
			t.Errorf("ValidateURL(%q): err=%v, want ok=%v", c.url, err, c.ok)
		}
	}
}

func TestValidateTopics(t *testing.T) {
	if err := webhooks.ValidateTopics(nil); err == nil {
		t.Error("expected error for empty topics")
	}
	if err := webhooks.ValidateTopics([]string{""}); err == nil {
		t.Error("expected error for empty topic string")
	}
	if err := webhooks.ValidateTopics([]string{"job.completed"}); err != nil {
		t.Errorf("unexpected error: %v", err)
	}
}

// ── MemStore CRUD ────────────────────────────────────────────

func TestMemStore_CreateGetListDelete(t *testing.T) {
	s := webhooks.NewMemStore()
	ctx := context.Background()

	w := webhooks.Webhook{ID: "wh-1", URL: "https://example.com/hook", Topics: []string{"job.completed"}, Secret: "s3cr3t", Enabled: true}
	if err := s.Create(ctx, w); err != nil {
		t.Fatalf("Create: %v", err)
	}

	got, err := s.Get(ctx, "wh-1")
	if err != nil {
		t.Fatalf("Get: %v", err)
	}
	if got.URL != w.URL {
		t.Errorf("URL = %q, want %q", got.URL, w.URL)
	}

	list, err := s.List(ctx)
	if err != nil || len(list) != 1 {
		t.Fatalf("List: %v, len=%d", err, len(list))
	}

	if err := s.Delete(ctx, "wh-1"); err != nil {
		t.Fatalf("Delete: %v", err)
	}
	if _, err := s.Get(ctx, "wh-1"); err != webhooks.ErrNotFound {
		t.Errorf("Get after delete: got %v, want ErrNotFound", err)
	}
}

func TestMemStore_RecordDelivery_AutoDisablesAfterThreshold(t *testing.T) {
	s := webhooks.NewMemStore()
	ctx := context.Background()
	_ = s.Create(ctx, webhooks.Webhook{ID: "wh-2", URL: "https://example.com", Topics: []string{"*"}, Secret: "x", Enabled: true})

	for i := 0; i < 49; i++ {
		_ = s.RecordDelivery(ctx, "wh-2", webhooks.DeliveryOutcome{Success: false, At: time.Now()})
	}
	w, _ := s.Get(ctx, "wh-2")
	if !w.Enabled {
		t.Fatal("should still be enabled at 49 consecutive failures")
	}

	_ = s.RecordDelivery(ctx, "wh-2", webhooks.DeliveryOutcome{Success: false, At: time.Now()})
	w, _ = s.Get(ctx, "wh-2")
	if w.Enabled {
		t.Error("should be auto-disabled at 50 consecutive failures")
	}
	if w.ConsecutiveFailures != 50 {
		t.Errorf("ConsecutiveFailures = %d, want 50", w.ConsecutiveFailures)
	}

	// A success resets the counter (would re-arm auto-disable if re-enabled).
	_ = s.RecordDelivery(ctx, "wh-2", webhooks.DeliveryOutcome{Success: true, At: time.Now()})
	w, _ = s.Get(ctx, "wh-2")
	if w.ConsecutiveFailures != 0 {
		t.Errorf("ConsecutiveFailures after success = %d, want 0", w.ConsecutiveFailures)
	}
}

// ── Dispatcher delivery ──────────────────────────────────────

func TestDispatcher_DeliversMatchingEventWithValidSignature(t *testing.T) {
	var received int32
	var gotSig string
	var gotBody []byte
	var mu sync.Mutex

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		atomic.AddInt32(&received, 1)
		mu.Lock()
		gotSig = r.Header.Get("X-Helion-Signature")
		gotBody, _ = io.ReadAll(r.Body)
		mu.Unlock()
		w.WriteHeader(http.StatusOK)
	}))
	defer srv.Close()

	store := webhooks.NewMemStore()
	ctx := context.Background()
	secret := "topsecret"
	_ = store.Create(ctx, webhooks.Webhook{
		ID: "wh-deliver", URL: srv.URL, Topics: []string{"job.completed"}, Secret: secret, Enabled: true,
	})

	bus := events.NewBus(16, nil)
	d := webhooks.NewDispatcher(store, bus, nil, nil)

	runCtx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go d.Run(runCtx)
	time.Sleep(50 * time.Millisecond) // let Run subscribe before we publish

	bus.Publish(events.Event{ID: "ev-1", Type: "job.completed", Timestamp: time.Now(), Data: map[string]any{"job_id": "j1"}})

	deadline := time.Now().Add(2 * time.Second)
	for atomic.LoadInt32(&received) == 0 && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	if atomic.LoadInt32(&received) == 0 {
		t.Fatal("webhook was not delivered")
	}

	mu.Lock()
	defer mu.Unlock()
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write(gotBody)
	want := "sha256=" + hex.EncodeToString(mac.Sum(nil))
	if gotSig != want {
		t.Errorf("signature = %q, want %q", gotSig, want)
	}

	var ev events.Event
	if err := json.Unmarshal(gotBody, &ev); err != nil {
		t.Fatalf("unmarshal delivered body: %v", err)
	}
	if ev.Type != "job.completed" {
		t.Errorf("delivered event type = %q, want job.completed", ev.Type)
	}
}

func TestDispatcher_SkipsNonMatchingAndDisabledWebhooks(t *testing.T) {
	var received int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		atomic.AddInt32(&received, 1)
		w.WriteHeader(http.StatusOK)
	}))
	defer srv.Close()

	store := webhooks.NewMemStore()
	ctx := context.Background()
	_ = store.Create(ctx, webhooks.Webhook{ID: "wh-nomatch", URL: srv.URL, Topics: []string{"node.stale"}, Secret: "x", Enabled: true})
	_ = store.Create(ctx, webhooks.Webhook{ID: "wh-disabled", URL: srv.URL, Topics: []string{"*"}, Secret: "x", Enabled: false})

	bus := events.NewBus(16, nil)
	d := webhooks.NewDispatcher(store, bus, nil, nil)
	runCtx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go d.Run(runCtx)

	bus.Publish(events.Event{ID: "ev-2", Type: "job.completed", Timestamp: time.Now()})

	time.Sleep(200 * time.Millisecond)
	if atomic.LoadInt32(&received) != 0 {
		t.Errorf("expected no delivery, got %d", received)
	}
}
