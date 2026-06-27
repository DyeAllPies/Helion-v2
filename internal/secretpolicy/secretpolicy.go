// Package secretpolicy is the feature-26-follow-up (issue #48,
// part 2 of the #27 key-level-ACL breakdown) policy grammar for
// per-key secret env-var ACLs.
//
// Role
// ────
// Feature 26 shipped a single binary control on secrets: admin
// role can `reveal-secret` any declared secret key, audited via
// a mandatory `reason` string. Issue #27 asked for finer rules
// like "only group X may set/reveal key Y." Issue #47 (closed)
// supplied the identity substrate this needs — feature 38's
// `internal/groups` directory, surfaced on every authenticated
// request as `principal.Principal.Groups`. This package adds the
// missing piece: a small rule store plus the `Check` function
// that decides whether a given (action, key, principal) triple
// is permitted.
//
// Grammar
// ───────
// A Rule says: "only members of Group may perform Action on any
// key matching KeyPattern." KeyPattern is either an exact env-var
// name ("AWS_SECRET_ACCESS_KEY") or a prefix glob ending in "*"
// ("AWS_*") — no other wildcard position or regex syntax, so the
// match is always O(1) to reason about and impossible to use for
// ReDoS.
//
// Default-allow when unmatched
// ─────────────────────────────
// Unlike authz's "fail closed" stance (every Action needs an
// explicit Allow), this package is default-ALLOW when no rule
// matches: most keys never get an ACL rule, and feature 26's
// existing admin-role / declared-secret-key checks already gate
// access. A Rule only NARROWS access for the specific keys an
// operator chose to restrict — it cannot be used to broaden
// access beyond what authz/feature-26 already permit. This
// mirrors the issue's own framing ("only members of ml-training
// may set HF_TOKEN") — a positive carve-out, not a blanket regime
// change that would break every existing deployment with no
// rules configured.
//
// No admin bypass once a rule matches
// ────────────────────────────────────
// authz's "admin is the only break-glass" rule governs ownership
// authorization (internal/authz) — it does not apply here. The
// motivating example in issue #27 is explicitly a SUB-admin
// restriction: "only members of `sre` may call reveal-secret on
// `AWS_SECRET_ACCESS_KEY`." reveal-secret is already gated to
// admin role at the HTTP layer (adminMiddleware), so if Check
// also exempted every admin, a matching rule could never narrow
// anything — every caller who reaches the handler is an admin by
// construction. So once a Rule matches the (action, key) pair,
// EVERY principal — admin or not — must additionally be a member
// of the rule's Group. Keys with no matching rule remain
// unrestricted for everyone, same as before this package existed.
package secretpolicy

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/principal"
)

// Action names the verb a Rule governs.
type Action string

const (
	// ActionSet governs declaring a key as secret at job/workflow
	// submit time (the `secret_keys` list).
	ActionSet Action = "set"

	// ActionReveal governs POST /admin/jobs/{id}/reveal-secret.
	ActionReveal Action = "reveal"
)

// ── Errors ──────────────────────────────────────────────────

var (
	// ErrInvalidAction is returned when Action is not "set" or
	// "reveal".
	ErrInvalidAction = errors.New("secretpolicy: invalid action")

	// ErrInvalidKeyPattern is returned for an empty pattern, a
	// pattern with a '*' anywhere but the final byte, or a
	// pattern containing characters outside the env-var-name
	// charset (plus the trailing '*').
	ErrInvalidKeyPattern = errors.New("secretpolicy: invalid key pattern")

	// ErrInvalidGroup is returned when Group fails groups.ValidateName.
	ErrInvalidGroup = errors.New("secretpolicy: invalid group name")

	// ErrRuleNotFound is returned by Get/Delete for an unknown ID.
	ErrRuleNotFound = errors.New("secretpolicy: rule not found")
)

// ── Rule record ─────────────────────────────────────────────

// Rule is one ACL entry: "only members of Group may perform
// Action on a key matching KeyPattern."
type Rule struct {
	// ID is a server-generated opaque identifier. Callers never
	// choose it; Create ignores any value supplied and assigns a
	// fresh one.
	ID string `json:"id"`

	Action     Action `json:"action"`
	KeyPattern string `json:"key_pattern"`
	Group      string `json:"group"`

	CreatedAt time.Time `json:"created_at"`
	CreatedBy string    `json:"created_by"`
}

// ── Store interface ─────────────────────────────────────────

// Store is the narrow interface the admin endpoints and the
// submit/reveal enforcement hooks use. BadgerDB implementation
// in badger.go; an in-memory fake for tests lives in memstore.go.
type Store interface {
	// Create persists a new Rule, assigning a fresh ID. Returns
	// ErrInvalidAction / ErrInvalidKeyPattern / ErrInvalidGroup
	// on malformed input.
	Create(ctx context.Context, r Rule) (Rule, error)

	// Get reads a Rule by ID. Returns ErrRuleNotFound on a
	// missing key.
	Get(ctx context.Context, id string) (*Rule, error)

	// List returns every Rule, newest first.
	List(ctx context.Context) ([]Rule, error)

	// Delete removes a Rule by ID. Returns ErrRuleNotFound on a
	// missing key.
	Delete(ctx context.Context, id string) error

	// RulesFor returns every Rule whose Action matches action
	// and whose KeyPattern matches key. Used by Check; exposed
	// on the interface so callers needing the matched-rule list
	// (e.g. for a future audit-detail enrichment) don't need a
	// second code path.
	RulesFor(ctx context.Context, action Action, key string) ([]Rule, error)
}

// ── Validation ──────────────────────────────────────────────

// ValidateAction checks a is a known Action.
func ValidateAction(a Action) error {
	if a != ActionSet && a != ActionReveal {
		return fmt.Errorf("%w: %q", ErrInvalidAction, a)
	}
	return nil
}

// ValidateKeyPattern checks pattern is a bare env-var-style name
// optionally ending in a single trailing '*'. The charset matches
// the env-var key validation used elsewhere in the API (letters,
// digits, underscore) so a rule's pattern can never describe a
// key shape the submit path wouldn't otherwise accept.
func ValidateKeyPattern(pattern string) error {
	if pattern == "" {
		return fmt.Errorf("%w: empty", ErrInvalidKeyPattern)
	}
	if len(pattern) > 256 {
		return fmt.Errorf("%w: over 256 chars", ErrInvalidKeyPattern)
	}
	body := pattern
	if strings.HasSuffix(pattern, "*") {
		body = pattern[:len(pattern)-1]
		if body == "" {
			return fmt.Errorf("%w: bare '*' matches every key, which is not a narrowing rule", ErrInvalidKeyPattern)
		}
	}
	for i := 0; i < len(body); i++ {
		c := body[i]
		ok := (c >= 'a' && c <= 'z') ||
			(c >= 'A' && c <= 'Z') ||
			(c >= '0' && c <= '9') ||
			c == '_'
		if !ok {
			return fmt.Errorf("%w: disallowed char %q at %d", ErrInvalidKeyPattern, c, i)
		}
	}
	return nil
}

// MatchKey reports whether pattern matches key: an exact match,
// or — if pattern ends in '*' — a prefix match against
// everything before the '*'.
func MatchKey(pattern, key string) bool {
	if strings.HasSuffix(pattern, "*") {
		return strings.HasPrefix(key, pattern[:len(pattern)-1])
	}
	return pattern == key
}

// ── Check ────────────────────────────────────────────────────

// Check decides whether p may perform action on key, consulting
// store for matching rules. See package doc for the default-allow
// / admin-bypass semantics.
//
// A nil store means no policy is configured at all — every call
// is allowed, preserving feature 26's original behaviour for
// deployments that haven't opted into key-level ACLs.
func Check(ctx context.Context, store Store, action Action, key string, p *principal.Principal) (bool, error) {
	if store == nil {
		return true, nil
	}
	rules, err := store.RulesFor(ctx, action, key)
	if err != nil {
		return false, err
	}
	if len(rules) == 0 {
		return true, nil
	}
	if p == nil {
		return false, nil
	}
	for _, rule := range rules {
		for _, g := range p.Groups {
			if g == rule.Group {
				return true, nil
			}
		}
	}
	return false, nil
}
