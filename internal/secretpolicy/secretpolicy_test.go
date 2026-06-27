// internal/secretpolicy/secretpolicy_test.go
//
// Behavioural tests for the Store interface, run against both
// MemStore and BadgerStore (same matrix pattern as
// internal/groups/groups_test.go), plus pure-function tests for
// MatchKey / ValidateKeyPattern / Check.

package secretpolicy_test

import (
	"context"
	"errors"
	"testing"

	badger "github.com/dgraph-io/badger/v4"

	"github.com/DyeAllPies/Helion-v2/internal/principal"
	"github.com/DyeAllPies/Helion-v2/internal/secretpolicy"
)

type backend struct {
	name    string
	factory func(t *testing.T) secretpolicy.Store
}

func backends(t *testing.T) []backend {
	return []backend{
		{"MemStore", func(*testing.T) secretpolicy.Store { return secretpolicy.NewMemStore() }},
		{"BadgerStore", func(t *testing.T) secretpolicy.Store {
			opts := badger.DefaultOptions(t.TempDir()).WithLogger(nil)
			db, err := badger.Open(opts)
			if err != nil {
				t.Fatalf("badger.Open: %v", err)
			}
			t.Cleanup(func() { _ = db.Close() })
			return secretpolicy.NewBadgerStore(db)
		}},
	}
}

func forEachStore(t *testing.T, fn func(t *testing.T, s secretpolicy.Store)) {
	t.Helper()
	for _, b := range backends(t) {
		t.Run(b.name, func(t *testing.T) {
			fn(t, b.factory(t))
		})
	}
}

func TestStore_CreateGetListDelete_RoundTrip(t *testing.T) {
	forEachStore(t, func(t *testing.T, s secretpolicy.Store) {
		ctx := context.Background()
		stored, err := s.Create(ctx, secretpolicy.Rule{
			Action:     secretpolicy.ActionSet,
			KeyPattern: "HF_TOKEN",
			Group:      "ml-training",
			CreatedBy:  "user:alice",
		})
		if err != nil {
			t.Fatalf("Create: %v", err)
		}
		if stored.ID == "" {
			t.Fatal("Create did not assign an ID")
		}

		got, err := s.Get(ctx, stored.ID)
		if err != nil {
			t.Fatalf("Get: %v", err)
		}
		if got.KeyPattern != "HF_TOKEN" || got.Group != "ml-training" {
			t.Errorf("Get mismatch: %+v", got)
		}

		all, err := s.List(ctx)
		if err != nil {
			t.Fatalf("List: %v", err)
		}
		if len(all) != 1 {
			t.Fatalf("List: want 1 rule, got %d", len(all))
		}

		if err := s.Delete(ctx, stored.ID); err != nil {
			t.Fatalf("Delete: %v", err)
		}
		if _, err := s.Get(ctx, stored.ID); !errors.Is(err, secretpolicy.ErrRuleNotFound) {
			t.Errorf("Get after Delete: want ErrRuleNotFound, got %v", err)
		}
	})
}

func TestStore_Delete_NotFound(t *testing.T) {
	forEachStore(t, func(t *testing.T, s secretpolicy.Store) {
		if err := s.Delete(context.Background(), "nonexistent"); !errors.Is(err, secretpolicy.ErrRuleNotFound) {
			t.Errorf("want ErrRuleNotFound, got %v", err)
		}
	})
}

func TestStore_Create_RejectsInvalidInput(t *testing.T) {
	forEachStore(t, func(t *testing.T, s secretpolicy.Store) {
		ctx := context.Background()
		cases := []struct {
			name string
			rule secretpolicy.Rule
			want error
		}{
			{"bad action", secretpolicy.Rule{Action: "delete", KeyPattern: "X", Group: "g"}, secretpolicy.ErrInvalidAction},
			{"empty pattern", secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "", Group: "g"}, secretpolicy.ErrInvalidKeyPattern},
			{"bare star", secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "*", Group: "g"}, secretpolicy.ErrInvalidKeyPattern},
			{"bad char", secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "FOO BAR", Group: "g"}, secretpolicy.ErrInvalidKeyPattern},
			{"bad group", secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "FOO", Group: "../etc"}, secretpolicy.ErrInvalidGroup},
		}
		for _, c := range cases {
			t.Run(c.name, func(t *testing.T) {
				if _, err := s.Create(ctx, c.rule); !errors.Is(err, c.want) {
					t.Errorf("Create(%+v): want %v, got %v", c.rule, c.want, err)
				}
			})
		}
	})
}

func TestStore_RulesFor_FiltersByActionAndKey(t *testing.T) {
	forEachStore(t, func(t *testing.T, s secretpolicy.Store) {
		ctx := context.Background()
		mustCreate(t, s, secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "HF_TOKEN", Group: "ml"})
		mustCreate(t, s, secretpolicy.Rule{Action: secretpolicy.ActionReveal, KeyPattern: "AWS_*", Group: "sre"})
		mustCreate(t, s, secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "OTHER_KEY", Group: "ml"})

		rules, err := s.RulesFor(ctx, secretpolicy.ActionSet, "HF_TOKEN")
		if err != nil {
			t.Fatalf("RulesFor: %v", err)
		}
		if len(rules) != 1 || rules[0].Group != "ml" {
			t.Errorf("want 1 rule for set/HF_TOKEN, got %+v", rules)
		}

		rules, err = s.RulesFor(ctx, secretpolicy.ActionReveal, "AWS_SECRET_ACCESS_KEY")
		if err != nil {
			t.Fatalf("RulesFor: %v", err)
		}
		if len(rules) != 1 || rules[0].Group != "sre" {
			t.Errorf("want 1 rule for reveal/AWS_SECRET_ACCESS_KEY, got %+v", rules)
		}

		rules, err = s.RulesFor(ctx, secretpolicy.ActionSet, "UNRELATED")
		if err != nil {
			t.Fatalf("RulesFor: %v", err)
		}
		if len(rules) != 0 {
			t.Errorf("want 0 rules for unmatched key, got %+v", rules)
		}
	})
}

func mustCreate(t *testing.T, s secretpolicy.Store, r secretpolicy.Rule) secretpolicy.Rule {
	t.Helper()
	stored, err := s.Create(context.Background(), r)
	if err != nil {
		t.Fatalf("Create: %v", err)
	}
	return stored
}

// ── Pure-function tests ────────────────────────────────────

func TestMatchKey(t *testing.T) {
	cases := []struct {
		pattern, key string
		want         bool
	}{
		{"HF_TOKEN", "HF_TOKEN", true},
		{"HF_TOKEN", "HF_TOKEN2", false},
		{"AWS_*", "AWS_SECRET_ACCESS_KEY", true},
		{"AWS_*", "AWS_", true},
		{"AWS_*", "OTHER", false},
	}
	for _, c := range cases {
		if got := secretpolicy.MatchKey(c.pattern, c.key); got != c.want {
			t.Errorf("MatchKey(%q, %q) = %v, want %v", c.pattern, c.key, got, c.want)
		}
	}
}

func TestValidateKeyPattern(t *testing.T) {
	valid := []string{"HF_TOKEN", "AWS_*", "A"}
	for _, p := range valid {
		if err := secretpolicy.ValidateKeyPattern(p); err != nil {
			t.Errorf("ValidateKeyPattern(%q): want nil, got %v", p, err)
		}
	}
	invalid := []string{"", "*", "FOO BAR", "FOO=BAR", "FOO*BAR*"}
	for _, p := range invalid {
		if err := secretpolicy.ValidateKeyPattern(p); !errors.Is(err, secretpolicy.ErrInvalidKeyPattern) {
			t.Errorf("ValidateKeyPattern(%q): want ErrInvalidKeyPattern, got %v", p, err)
		}
	}
}

// ── Check ───────────────────────────────────────────────────

func TestCheck_NilStore_AlwaysAllowed(t *testing.T) {
	allowed, err := secretpolicy.Check(context.Background(), nil, secretpolicy.ActionSet, "ANY_KEY", nil)
	if err != nil || !allowed {
		t.Errorf("nil store: want (true, nil), got (%v, %v)", allowed, err)
	}
}

func TestCheck_MatchingRule_DeniesAdminNotInGroup(t *testing.T) {
	// reveal-secret is already admin-only at the HTTP layer; a
	// matching rule narrows further to a specific group, so an
	// admin who isn't in that group is still denied. See package
	// doc "No admin bypass once a rule matches."
	s := secretpolicy.NewMemStore()
	mustCreate(t, s, secretpolicy.Rule{Action: secretpolicy.ActionReveal, KeyPattern: "AWS_SECRET_ACCESS_KEY", Group: "sre"})

	admin := &principal.Principal{ID: "user:bob", Role: "admin"}
	allowed, err := secretpolicy.Check(context.Background(), s, secretpolicy.ActionReveal, "AWS_SECRET_ACCESS_KEY", admin)
	if err != nil || allowed {
		t.Errorf("admin not in matching group: want (false, nil), got (%v, %v)", allowed, err)
	}
}

func TestCheck_MatchingRule_AllowsAdminInGroup(t *testing.T) {
	s := secretpolicy.NewMemStore()
	mustCreate(t, s, secretpolicy.Rule{Action: secretpolicy.ActionReveal, KeyPattern: "AWS_SECRET_ACCESS_KEY", Group: "sre"})

	admin := &principal.Principal{ID: "user:bob", Role: "admin", Groups: []string{"sre"}}
	allowed, err := secretpolicy.Check(context.Background(), s, secretpolicy.ActionReveal, "AWS_SECRET_ACCESS_KEY", admin)
	if err != nil || !allowed {
		t.Errorf("admin in matching group: want (true, nil), got (%v, %v)", allowed, err)
	}
}

func TestCheck_NoMatchingRule_DefaultAllow(t *testing.T) {
	s := secretpolicy.NewMemStore()
	mustCreate(t, s, secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "HF_TOKEN", Group: "ml"})

	user := &principal.Principal{ID: "user:carol", Role: "user"}
	allowed, err := secretpolicy.Check(context.Background(), s, secretpolicy.ActionSet, "UNRELATED_KEY", user)
	if err != nil || !allowed {
		t.Errorf("unmatched key: want (true, nil), got (%v, %v)", allowed, err)
	}
}

func TestCheck_MatchingRule_DeniesNonMember(t *testing.T) {
	s := secretpolicy.NewMemStore()
	mustCreate(t, s, secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "HF_TOKEN", Group: "ml"})

	outsider := &principal.Principal{ID: "user:dave", Role: "user", Groups: []string{"sre"}}
	allowed, err := secretpolicy.Check(context.Background(), s, secretpolicy.ActionSet, "HF_TOKEN", outsider)
	if err != nil || allowed {
		t.Errorf("non-member: want (false, nil), got (%v, %v)", allowed, err)
	}
}

func TestCheck_MatchingRule_AllowsMember(t *testing.T) {
	s := secretpolicy.NewMemStore()
	mustCreate(t, s, secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "HF_TOKEN", Group: "ml"})

	member := &principal.Principal{ID: "user:erin", Role: "user", Groups: []string{"ml", "other"}}
	allowed, err := secretpolicy.Check(context.Background(), s, secretpolicy.ActionSet, "HF_TOKEN", member)
	if err != nil || !allowed {
		t.Errorf("member: want (true, nil), got (%v, %v)", allowed, err)
	}
}

func TestCheck_MatchingRule_NilPrincipal_Denied(t *testing.T) {
	s := secretpolicy.NewMemStore()
	mustCreate(t, s, secretpolicy.Rule{Action: secretpolicy.ActionSet, KeyPattern: "HF_TOKEN", Group: "ml"})

	allowed, err := secretpolicy.Check(context.Background(), s, secretpolicy.ActionSet, "HF_TOKEN", nil)
	if err != nil || allowed {
		t.Errorf("nil principal against a matched rule: want (false, nil), got (%v, %v)", allowed, err)
	}
}
