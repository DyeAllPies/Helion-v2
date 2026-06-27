// internal/audit/daily_root.go
//
// Issue #52 — tamper-evident audit-log integrity.
//
// Once per UTC day, hash that day's audit events into a Merkle tree
// and persist the root chained to the previous day's root
// (root[i].previous_root_hash == root[i-1].root). Altering any past
// audit event changes its leaf hash, which changes that day's root,
// which breaks the chain link recorded in every subsequent day — so
// VerifyRootChain can detect retroactive tampering without
// re-verifying every raw event on every check.
//
// Roots are stored under "audit_root:<YYYY-MM-DD>" via the same
// Store the events themselves use, so no new storage dependency is
// introduced.

package audit

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"sort"
	"time"
)

var (
	errEmptyLeaves      = errors.New("audit: no leaves to build merkle tree from")
	errProofIndexRange   = errors.New("audit: proof index out of range")
)

const dailyRootPrefix = "audit_root:"
const dayLayout = "2006-01-02"

func dailyRootKey(day string) string {
	return dailyRootPrefix + day
}

// DailyRoot is the persisted tamper-evidence record for one UTC day.
type DailyRoot struct {
	Date             string `json:"date"`               // YYYY-MM-DD, UTC
	Root             string `json:"root"`                // hex-encoded Merkle root over that day's events
	PreviousRootHash string `json:"previous_root_hash"` // hex; "" for the first day in the chain
	ChainIndex       int    `json:"chain_index"`         // 0-based position in the chain
	EventCount       int    `json:"event_count"`
}

// ComputeDailyRoot builds and persists the Merkle root for all audit
// events timestamped within [day 00:00, day+1 00:00) UTC, chaining it
// to the most recently persisted earlier day's root. A day with zero
// events still gets a root (over a single empty-string leaf) so the
// chain has no gaps to silently skip when verifying.
//
// Calling this again for a day that already has a persisted root
// recomputes and overwrites it — VerifyRootChain's recompute mode
// uses this to detect tampering with raw events after the fact.
func (l *Logger) ComputeDailyRoot(ctx context.Context, date time.Time) (*DailyRoot, error) {
	day := date.UTC().Format(dayLayout)
	start, err := time.ParseInLocation(dayLayout, day, time.UTC)
	if err != nil {
		return nil, fmt.Errorf("audit: parse date %q: %w", day, err)
	}
	end := start.Add(24 * time.Hour)

	events, err := l.QueryEvents(ctx, Query{StartTime: start, EndTime: end})
	if err != nil {
		return nil, fmt.Errorf("audit: query events for %s: %w", day, err)
	}
	// QueryEvents returns newest-first; the tree must be built in a
	// stable order so recompute-on-verify reproduces the same root.
	sort.Slice(events, func(i, j int) bool { return events[i].Timestamp.Before(events[j].Timestamp) })

	leaves := make([][]byte, 0, len(events))
	for _, e := range events {
		data, err := json.Marshal(e)
		if err != nil {
			return nil, fmt.Errorf("audit: marshal event %s: %w", e.ID, err)
		}
		leaves = append(leaves, sha256Sum(data))
	}
	if len(leaves) == 0 {
		leaves = append(leaves, sha256Sum([]byte(day))) // empty day still chains
	}

	root, err := merkleRoot(leaves)
	if err != nil {
		return nil, fmt.Errorf("audit: build merkle tree for %s: %w", day, err)
	}

	prevHash, chainIndex, err := l.latestRootBefore(ctx, day)
	if err != nil {
		return nil, fmt.Errorf("audit: load previous daily root: %w", err)
	}

	dr := &DailyRoot{
		Date:             day,
		Root:             hex.EncodeToString(root),
		PreviousRootHash: prevHash,
		ChainIndex:       chainIndex,
		EventCount:       len(events),
	}
	data, err := json.Marshal(dr)
	if err != nil {
		return nil, fmt.Errorf("audit: marshal daily root for %s: %w", day, err)
	}
	if err := l.store.Put(ctx, dailyRootKey(day), data); err != nil {
		return nil, fmt.Errorf("audit: persist daily root for %s: %w", day, err)
	}
	return dr, nil
}

// latestRootBefore scans persisted daily roots and returns the root
// hash + chain index to chain a new root for `day` onto: the most
// recent existing root strictly before `day`, or ("", 0) if none
// exists yet (day is the first link in the chain).
func (l *Logger) latestRootBefore(ctx context.Context, day string) (string, int, error) {
	raw, err := l.store.Scan(ctx, dailyRootPrefix, 0)
	if err != nil {
		return "", 0, err
	}
	var latest *DailyRoot
	for _, data := range raw {
		var dr DailyRoot
		if err := json.Unmarshal(data, &dr); err != nil {
			continue
		}
		if dr.Date >= day {
			continue
		}
		if latest == nil || dr.Date > latest.Date {
			latest = &dr
		}
	}
	if latest == nil {
		return "", 0, nil
	}
	return latest.Root, latest.ChainIndex + 1, nil
}

// AllDailyRoots returns every persisted daily root, oldest first.
func (l *Logger) AllDailyRoots(ctx context.Context) ([]DailyRoot, error) {
	raw, err := l.store.Scan(ctx, dailyRootPrefix, 0)
	if err != nil {
		return nil, fmt.Errorf("audit: scan daily roots: %w", err)
	}
	roots := make([]DailyRoot, 0, len(raw))
	for _, data := range raw {
		var dr DailyRoot
		if err := json.Unmarshal(data, &dr); err != nil {
			continue
		}
		roots = append(roots, dr)
	}
	sort.Slice(roots, func(i, j int) bool { return roots[i].Date < roots[j].Date })
	return roots, nil
}

// ChainVerifyResult is the outcome of walking the persisted root
// chain, optionally recomputing each day's root from raw events.
type ChainVerifyResult struct {
	Valid       bool   `json:"valid"`
	DaysChecked int    `json:"days_checked"`
	BrokenAt    string `json:"broken_at,omitempty"` // date of the first break, if any
	Reason      string `json:"reason,omitempty"`
}

// VerifyRootChain confirms previousRootHash[i] == root[i-1] across
// all persisted daily roots. When recompute is true, it also
// rebuilds each day's root from its raw events and checks that the
// rebuilt root still matches the persisted one — catching tampering
// with historical audit rows, not just a broken chain link.
func (l *Logger) VerifyRootChain(ctx context.Context, recompute bool) (*ChainVerifyResult, error) {
	roots, err := l.AllDailyRoots(ctx)
	if err != nil {
		return nil, err
	}
	res := &ChainVerifyResult{Valid: true}
	prevRoot := ""
	for _, dr := range roots {
		if dr.PreviousRootHash != prevRoot {
			res.Valid = false
			res.BrokenAt = dr.Date
			res.Reason = "previous_root_hash does not match prior day's root"
			return res, nil
		}
		if recompute {
			date, err := time.ParseInLocation(dayLayout, dr.Date, time.UTC)
			if err != nil {
				return nil, fmt.Errorf("audit: parse persisted date %q: %w", dr.Date, err)
			}
			rebuilt, err := l.rebuildRoot(ctx, date)
			if err != nil {
				return nil, fmt.Errorf("audit: rebuild root for %s: %w", dr.Date, err)
			}
			if rebuilt != dr.Root {
				res.Valid = false
				res.BrokenAt = dr.Date
				res.Reason = "recomputed root does not match persisted root (events tampered with)"
				return res, nil
			}
		}
		res.DaysChecked++
		prevRoot = dr.Root
	}
	return res, nil
}

// rebuildRoot recomputes a day's Merkle root from its current raw
// events WITHOUT persisting it — used by VerifyRootChain's recompute
// mode so a verify call never mutates stored state.
func (l *Logger) rebuildRoot(ctx context.Context, date time.Time) (string, error) {
	day := date.UTC().Format(dayLayout)
	start, err := time.ParseInLocation(dayLayout, day, time.UTC)
	if err != nil {
		return "", err
	}
	end := start.Add(24 * time.Hour)

	events, err := l.QueryEvents(ctx, Query{StartTime: start, EndTime: end})
	if err != nil {
		return "", err
	}
	sort.Slice(events, func(i, j int) bool { return events[i].Timestamp.Before(events[j].Timestamp) })

	leaves := make([][]byte, 0, len(events))
	for _, e := range events {
		data, err := json.Marshal(e)
		if err != nil {
			return "", err
		}
		leaves = append(leaves, sha256Sum(data))
	}
	if len(leaves) == 0 {
		leaves = append(leaves, sha256Sum([]byte(day)))
	}
	root, err := merkleRoot(leaves)
	if err != nil {
		return "", err
	}
	return hex.EncodeToString(root), nil
}

// EventProof is an inclusion proof that a specific event was part of
// the day's Merkle tree at the time its root was computed.
type EventProof struct {
	EventID string   `json:"event_id"`
	Index   int      `json:"index"`
	Leaf    string   `json:"leaf"`  // hex-encoded leaf hash
	Path    []string `json:"path"`  // hex-encoded sibling hashes, bottom-up
	Root    string   `json:"root"`  // hex-encoded root the proof resolves to
}

// GetEventProof builds an inclusion proof for eventID against the
// current raw events of the UTC day it falls on. Pair with the
// persisted DailyRoot for that day (AllDailyRoots) and VerifyEventProof
// to confirm the event was included in that day's chained root
// without trusting the audit store's current contents alone.
func (l *Logger) GetEventProof(ctx context.Context, date time.Time, eventID string) (*EventProof, error) {
	day := date.UTC().Format(dayLayout)
	start, err := time.ParseInLocation(dayLayout, day, time.UTC)
	if err != nil {
		return nil, fmt.Errorf("audit: parse date %q: %w", day, err)
	}
	end := start.Add(24 * time.Hour)

	events, err := l.QueryEvents(ctx, Query{StartTime: start, EndTime: end})
	if err != nil {
		return nil, fmt.Errorf("audit: query events for %s: %w", day, err)
	}
	sort.Slice(events, func(i, j int) bool { return events[i].Timestamp.Before(events[j].Timestamp) })

	leaves := make([][]byte, len(events))
	index := -1
	for i, e := range events {
		data, err := json.Marshal(e)
		if err != nil {
			return nil, fmt.Errorf("audit: marshal event %s: %w", e.ID, err)
		}
		leaves[i] = sha256Sum(data)
		if e.ID == eventID {
			index = i
		}
	}
	if index == -1 {
		return nil, fmt.Errorf("audit: event %s not found on %s", eventID, day)
	}

	proof, err := merkleProof(leaves, index)
	if err != nil {
		return nil, fmt.Errorf("audit: build proof for %s: %w", eventID, err)
	}
	root, err := merkleRoot(leaves)
	if err != nil {
		return nil, fmt.Errorf("audit: build merkle tree for %s: %w", day, err)
	}

	path := make([]string, len(proof))
	for i, p := range proof {
		path[i] = hex.EncodeToString(p)
	}
	return &EventProof{
		EventID: eventID,
		Index:   index,
		Leaf:    hex.EncodeToString(leaves[index]),
		Path:    path,
		Root:    hex.EncodeToString(root),
	}, nil
}

// VerifyEventProof recomputes the root from proof and reports
// whether it matches expectedRootHex (typically the persisted
// DailyRoot.Root for that event's day).
func VerifyEventProof(proof *EventProof, expectedRootHex string) (bool, error) {
	leaf, err := hex.DecodeString(proof.Leaf)
	if err != nil {
		return false, fmt.Errorf("audit: decode leaf: %w", err)
	}
	path := make([][]byte, len(proof.Path))
	for i, p := range proof.Path {
		decoded, err := hex.DecodeString(p)
		if err != nil {
			return false, fmt.Errorf("audit: decode proof path[%d]: %w", i, err)
		}
		path[i] = decoded
	}
	expectedRoot, err := hex.DecodeString(expectedRootHex)
	if err != nil {
		return false, fmt.Errorf("audit: decode expected root: %w", err)
	}
	return verifyMerkleProof(leaf, path, proof.Index, expectedRoot), nil
}

// RunDailyRootLoop computes and persists yesterday's daily root once
// per day (first at the next UTC midnight, then every 24h) until ctx
// is cancelled. Yesterday rather than "today so far" so the root
// covers a day's events in full instead of racing new writes still
// landing under today's date.
func (l *Logger) RunDailyRootLoop(ctx context.Context, log *slog.Logger) {
	for {
		now := time.Now().UTC()
		nextMidnight := now.Truncate(24 * time.Hour).Add(24 * time.Hour)
		select {
		case <-time.After(time.Until(nextMidnight)):
			yesterday := time.Now().UTC().Add(-24 * time.Hour)
			dr, err := l.ComputeDailyRoot(ctx, yesterday)
			if err != nil {
				if log != nil {
					log.Error("audit daily root computation failed", slog.String("error", err.Error()))
				}
				continue
			}
			if log != nil {
				log.Info("audit daily root computed",
					slog.String("date", dr.Date),
					slog.Int("event_count", dr.EventCount),
					slog.Int("chain_index", dr.ChainIndex))
			}
		case <-ctx.Done():
			return
		}
	}
}
