// internal/secretpolicy/badger.go
//
// BadgerDB-backed Store implementation. Shares the coordinator's
// main BadgerDB instance — same call-out as internal/groups and
// internal/webhooks make: rule records are tiny and low-traffic,
// a dedicated DB would be operational overhead for no isolation
// benefit.
//
// Key layout
// ──────────
//   secretpolicy/rules/{id}   → JSON(Rule)
//
// RulesFor is a full scan over the (small, admin-managed) rule
// set, filtering by Action + MatchKey in memory. There is no
// secondary index — the rule count is operator-curated (dozens,
// not thousands), so a scan-and-filter is simpler and cheap
// enough; revisit if a deployment ever reports otherwise.

package secretpolicy

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"time"

	badger "github.com/dgraph-io/badger/v4"

	"github.com/DyeAllPies/Helion-v2/internal/groups"
)

const keyPrefixRule = "secretpolicy/rules/"

func ruleKey(id string) []byte {
	return []byte(keyPrefixRule + id)
}

// BadgerStore satisfies Store against a shared *badger.DB.
type BadgerStore struct {
	db *badger.DB
}

// NewBadgerStore returns a Store backed by db.
func NewBadgerStore(db *badger.DB) *BadgerStore {
	return &BadgerStore{db: db}
}

// newRuleID returns a fresh 16-byte hex-encoded random ID,
// matching the ID shape used elsewhere in the API (e.g. dataset
// upload tokens).
func newRuleID() (string, error) {
	buf := make([]byte, 16)
	if _, err := rand.Read(buf); err != nil {
		return "", fmt.Errorf("generate rule id: %w", err)
	}
	return hex.EncodeToString(buf), nil
}

func validateRule(r Rule) error {
	if err := ValidateAction(r.Action); err != nil {
		return err
	}
	if err := ValidateKeyPattern(r.KeyPattern); err != nil {
		return err
	}
	if err := groups.ValidateName(r.Group); err != nil {
		return fmt.Errorf("%w: %v", ErrInvalidGroup, err)
	}
	return nil
}

func (s *BadgerStore) Create(_ context.Context, r Rule) (Rule, error) {
	if err := validateRule(r); err != nil {
		return Rule{}, err
	}
	id, err := newRuleID()
	if err != nil {
		return Rule{}, err
	}
	r.ID = id
	if r.CreatedAt.IsZero() {
		r.CreatedAt = time.Now().UTC()
	}
	raw, err := json.Marshal(r)
	if err != nil {
		return Rule{}, fmt.Errorf("Create: marshal: %w", err)
	}
	if err := s.db.Update(func(txn *badger.Txn) error {
		return txn.Set(ruleKey(r.ID), raw)
	}); err != nil {
		return Rule{}, fmt.Errorf("Create: %w", err)
	}
	return r, nil
}

func (s *BadgerStore) Get(_ context.Context, id string) (*Rule, error) {
	var out *Rule
	err := s.db.View(func(txn *badger.Txn) error {
		item, err := txn.Get(ruleKey(id))
		if errors.Is(err, badger.ErrKeyNotFound) {
			return ErrRuleNotFound
		}
		if err != nil {
			return err
		}
		return item.Value(func(v []byte) error {
			var r Rule
			if err := json.Unmarshal(v, &r); err != nil {
				return fmt.Errorf("Get: unmarshal: %w", err)
			}
			out = &r
			return nil
		})
	})
	return out, err
}

func (s *BadgerStore) List(_ context.Context) ([]Rule, error) {
	var out []Rule
	prefix := []byte(keyPrefixRule)
	err := s.db.View(func(txn *badger.Txn) error {
		opts := badger.DefaultIteratorOptions
		opts.Prefix = prefix
		it := txn.NewIterator(opts)
		defer it.Close()
		for it.Rewind(); it.Valid(); it.Next() {
			var r Rule
			if err := it.Item().Value(func(v []byte) error {
				return json.Unmarshal(v, &r)
			}); err != nil {
				return fmt.Errorf("List: unmarshal %q: %w", it.Item().Key(), err)
			}
			out = append(out, r)
		}
		return nil
	})
	sort.Slice(out, func(i, j int) bool {
		return out[i].CreatedAt.After(out[j].CreatedAt)
	})
	return out, err
}

func (s *BadgerStore) Delete(_ context.Context, id string) error {
	return s.db.Update(func(txn *badger.Txn) error {
		if _, err := txn.Get(ruleKey(id)); errors.Is(err, badger.ErrKeyNotFound) {
			return ErrRuleNotFound
		} else if err != nil {
			return fmt.Errorf("Delete: probe: %w", err)
		}
		return txn.Delete(ruleKey(id))
	})
}

func (s *BadgerStore) RulesFor(_ context.Context, action Action, key string) ([]Rule, error) {
	var out []Rule
	prefix := []byte(keyPrefixRule)
	err := s.db.View(func(txn *badger.Txn) error {
		opts := badger.DefaultIteratorOptions
		opts.Prefix = prefix
		it := txn.NewIterator(opts)
		defer it.Close()
		for it.Rewind(); it.Valid(); it.Next() {
			var r Rule
			if err := it.Item().Value(func(v []byte) error {
				return json.Unmarshal(v, &r)
			}); err != nil {
				return fmt.Errorf("RulesFor: unmarshal %q: %w", it.Item().Key(), err)
			}
			if r.Action == action && MatchKey(r.KeyPattern, key) {
				out = append(out, r)
			}
		}
		return nil
	})
	// Longest-pattern-first so a caller inspecting the matched
	// list sees the most specific rule first; Check itself
	// doesn't care about order (any match suffices).
	sort.Slice(out, func(i, j int) bool {
		return len(out[i].KeyPattern) > len(out[j].KeyPattern)
	})
	return out, err
}
