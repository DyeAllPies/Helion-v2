package audit_test

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/google/uuid"

	"github.com/DyeAllPies/Helion-v2/internal/audit"
)

func day(t *testing.T, s string) time.Time {
	t.Helper()
	d, err := time.ParseInLocation("2006-01-02", s, time.UTC)
	if err != nil {
		t.Fatalf("parse date %q: %v", s, err)
	}
	return d
}

func TestComputeDailyRoot_FirstDay_HasNoPreviousHash(t *testing.T) {
	store := newMockStore()
	logger := audit.NewLogger(store, 0)
	ctx := context.Background()

	logEventOn(t, store, ctx, "2026-06-01T10:00:00Z", "job-1")

	dr, err := logger.ComputeDailyRoot(ctx, day(t, "2026-06-01"))
	if err != nil {
		t.Fatalf("ComputeDailyRoot: %v", err)
	}
	if dr.PreviousRootHash != "" {
		t.Errorf("expected empty previous_root_hash for the first day, got %q", dr.PreviousRootHash)
	}
	if dr.ChainIndex != 0 {
		t.Errorf("expected chain_index 0, got %d", dr.ChainIndex)
	}
	if dr.EventCount != 1 {
		t.Errorf("expected event_count 1, got %d", dr.EventCount)
	}
	if dr.Root == "" {
		t.Error("expected non-empty root")
	}
}

func TestComputeDailyRoot_ChainsToPreviousDay(t *testing.T) {
	store := newMockStore()
	logger := audit.NewLogger(store, 0)
	ctx := context.Background()

	logEventOn(t, store, ctx, "2026-06-01T10:00:00Z", "job-1")
	logEventOn(t, store, ctx, "2026-06-02T10:00:00Z", "job-2")

	day1, err := logger.ComputeDailyRoot(ctx, day(t, "2026-06-01"))
	if err != nil {
		t.Fatalf("ComputeDailyRoot day1: %v", err)
	}
	day2, err := logger.ComputeDailyRoot(ctx, day(t, "2026-06-02"))
	if err != nil {
		t.Fatalf("ComputeDailyRoot day2: %v", err)
	}

	if day2.PreviousRootHash != day1.Root {
		t.Errorf("day2.previous_root_hash = %q, want day1.root = %q", day2.PreviousRootHash, day1.Root)
	}
	if day2.ChainIndex != day1.ChainIndex+1 {
		t.Errorf("day2.chain_index = %d, want %d", day2.ChainIndex, day1.ChainIndex+1)
	}
}

func TestComputeDailyRoot_EmptyDay_StillProducesRoot(t *testing.T) {
	store := newMockStore()
	logger := audit.NewLogger(store, 0)
	ctx := context.Background()

	dr, err := logger.ComputeDailyRoot(ctx, day(t, "2026-06-01"))
	if err != nil {
		t.Fatalf("ComputeDailyRoot: %v", err)
	}
	if dr.EventCount != 0 {
		t.Errorf("expected event_count 0, got %d", dr.EventCount)
	}
	if dr.Root == "" {
		t.Error("expected a root even for an empty day")
	}
}

func TestVerifyRootChain_ValidChain(t *testing.T) {
	store := newMockStore()
	logger := audit.NewLogger(store, 0)
	ctx := context.Background()

	logEventOn(t, store, ctx, "2026-06-01T10:00:00Z", "job-1")
	logEventOn(t, store, ctx, "2026-06-02T10:00:00Z", "job-2")
	logEventOn(t, store, ctx, "2026-06-03T10:00:00Z", "job-3")

	for _, d := range []string{"2026-06-01", "2026-06-02", "2026-06-03"} {
		if _, err := logger.ComputeDailyRoot(ctx, day(t, d)); err != nil {
			t.Fatalf("ComputeDailyRoot(%s): %v", d, err)
		}
	}

	res, err := logger.VerifyRootChain(ctx, true)
	if err != nil {
		t.Fatalf("VerifyRootChain: %v", err)
	}
	if !res.Valid {
		t.Errorf("expected valid chain, got broken at %q: %s", res.BrokenAt, res.Reason)
	}
	if res.DaysChecked != 3 {
		t.Errorf("expected 3 days checked, got %d", res.DaysChecked)
	}
}

func TestVerifyRootChain_DetectsBrokenLink(t *testing.T) {
	store := newMockStore()
	logger := audit.NewLogger(store, 0)
	ctx := context.Background()

	logEventOn(t, store, ctx, "2026-06-01T10:00:00Z", "job-1")
	logEventOn(t, store, ctx, "2026-06-02T10:00:00Z", "job-2")

	if _, err := logger.ComputeDailyRoot(ctx, day(t, "2026-06-01")); err != nil {
		t.Fatalf("ComputeDailyRoot day1: %v", err)
	}
	if _, err := logger.ComputeDailyRoot(ctx, day(t, "2026-06-02")); err != nil {
		t.Fatalf("ComputeDailyRoot day2: %v", err)
	}

	// Corrupt day2's persisted previous_root_hash directly in the store,
	// simulating a tampered chain link.
	store.corruptDailyRootPreviousHash(t, "2026-06-02", "deadbeef")

	res, err := logger.VerifyRootChain(ctx, false)
	if err != nil {
		t.Fatalf("VerifyRootChain: %v", err)
	}
	if res.Valid {
		t.Fatal("expected chain to be detected as broken")
	}
	if res.BrokenAt != "2026-06-02" {
		t.Errorf("expected break at 2026-06-02, got %q", res.BrokenAt)
	}
}

func TestVerifyRootChain_RecomputeDetectsTamperedEvent(t *testing.T) {
	store := newMockStore()
	logger := audit.NewLogger(store, 0)
	ctx := context.Background()

	logEventOn(t, store, ctx, "2026-06-01T10:00:00Z", "job-1")
	if _, err := logger.ComputeDailyRoot(ctx, day(t, "2026-06-01")); err != nil {
		t.Fatalf("ComputeDailyRoot: %v", err)
	}

	// Tamper with the raw event after its root was already computed.
	store.tamperFirstAuditEvent(t)

	res, err := logger.VerifyRootChain(ctx, true)
	if err != nil {
		t.Fatalf("VerifyRootChain: %v", err)
	}
	if res.Valid {
		t.Fatal("expected recompute to detect the tampered event")
	}
	if res.BrokenAt != "2026-06-01" {
		t.Errorf("expected break at 2026-06-01, got %q", res.BrokenAt)
	}
}

func TestGetEventProof_VerifiesAgainstDailyRoot(t *testing.T) {
	store := newMockStore()
	logger := audit.NewLogger(store, 0)
	ctx := context.Background()

	id1 := logEventOn(t, store, ctx, "2026-06-01T08:00:00Z", "job-1")
	id2 := logEventOn(t, store, ctx, "2026-06-01T09:00:00Z", "job-2")
	id3 := logEventOn(t, store, ctx, "2026-06-01T10:00:00Z", "job-3")
	_ = id1
	_ = id3

	dr, err := logger.ComputeDailyRoot(ctx, day(t, "2026-06-01"))
	if err != nil {
		t.Fatalf("ComputeDailyRoot: %v", err)
	}

	proof, err := logger.GetEventProof(ctx, day(t, "2026-06-01"), id2)
	if err != nil {
		t.Fatalf("GetEventProof: %v", err)
	}
	if proof.Root != dr.Root {
		t.Fatalf("proof.Root = %q, want %q", proof.Root, dr.Root)
	}

	ok, err := audit.VerifyEventProof(proof, dr.Root)
	if err != nil {
		t.Fatalf("VerifyEventProof: %v", err)
	}
	if !ok {
		t.Error("expected proof to verify against the daily root")
	}

	// A proof checked against a different (wrong) root must fail.
	ok, err = audit.VerifyEventProof(proof, "0000000000000000000000000000000000000000000000000000000000000000")
	if err != nil {
		t.Fatalf("VerifyEventProof (wrong root): %v", err)
	}
	if ok {
		t.Error("expected proof to fail against a mismatched root")
	}
}

func TestGetEventProof_UnknownEvent_Errors(t *testing.T) {
	store := newMockStore()
	logger := audit.NewLogger(store, 0)
	ctx := context.Background()

	logEventOn(t, store, ctx, "2026-06-01T10:00:00Z", "job-1")

	if _, err := logger.GetEventProof(ctx, day(t, "2026-06-01"), "no-such-event"); err == nil {
		t.Error("expected an error for an unknown event id")
	}
}

// logEventOn writes a job_submit audit event directly into the
// store with a forced timestamp, bypassing Logger.Log (which always
// stamps time.Now()) so daily-root tests can control which UTC day
// an event falls on. Returns the event's ID.
func logEventOn(t *testing.T, store *mockStore, ctx context.Context, rfc3339 string, jobID string) string {
	t.Helper()
	ts, err := time.Parse(time.RFC3339, rfc3339)
	if err != nil {
		t.Fatalf("parse %q: %v", rfc3339, err)
	}
	event := audit.Event{
		ID:        uuid.New().String(),
		Timestamp: ts,
		Type:      audit.EventJobSubmit,
		Actor:     "user-1",
		Details:   map[string]interface{}{"job_id": jobID},
	}
	data, err := json.Marshal(event)
	if err != nil {
		t.Fatalf("marshal event: %v", err)
	}
	key := fmt.Sprintf("audit:%019d:%016d:%s", ts.UnixNano(), int64(0), event.ID)
	if err := store.Put(ctx, key, data); err != nil {
		t.Fatalf("put event: %v", err)
	}
	return event.ID
}

// corruptDailyRootPreviousHash overwrites a persisted DailyRoot's
// previous_root_hash field directly in the store, simulating a
// tampered chain link without going through ComputeDailyRoot.
func (m *mockStore) corruptDailyRootPreviousHash(t *testing.T, day, badHash string) {
	t.Helper()
	m.mu.Lock()
	defer m.mu.Unlock()
	key := "audit_root:" + day
	data, ok := m.entries[key]
	if !ok {
		t.Fatalf("no daily root persisted for %s", day)
	}
	var dr audit.DailyRoot
	if err := json.Unmarshal(data, &dr); err != nil {
		t.Fatalf("unmarshal daily root: %v", err)
	}
	dr.PreviousRootHash = badHash
	out, err := json.Marshal(dr)
	if err != nil {
		t.Fatalf("marshal daily root: %v", err)
	}
	m.entries[key] = out
}

// tamperFirstAuditEvent mutates the details of the first stored
// audit:* event in place, simulating a tampered historical row.
func (m *mockStore) tamperFirstAuditEvent(t *testing.T) {
	t.Helper()
	m.mu.Lock()
	defer m.mu.Unlock()
	for k, v := range m.entries {
		if !strings.HasPrefix(k, "audit:") {
			continue
		}
		var event audit.Event
		if err := json.Unmarshal(v, &event); err != nil {
			t.Fatalf("unmarshal event: %v", err)
		}
		event.Details["job_id"] = "tampered"
		out, err := json.Marshal(event)
		if err != nil {
			t.Fatalf("marshal tampered event: %v", err)
		}
		m.entries[k] = out
		return
	}
	t.Fatal("no audit:* event found to tamper with")
}
