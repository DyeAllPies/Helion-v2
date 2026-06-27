// internal/auth/secret_encryption_test.go
//
// Tests for issue #62 — envelope encryption of the JWT signing secret and
// root token at rest, including the legacy-plaintext migration path and
// the fail-closed behaviour when an encrypted record can't be opened.

package auth_test

import (
	"strings"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/auth"
	"github.com/DyeAllPies/Helion-v2/internal/secretstore"
)

func newTestKeyRing(t *testing.T) *secretstore.KeyRing {
	t.Helper()
	kek := make([]byte, secretstore.KEKSize)
	for i := range kek {
		kek[i] = byte(i + 1)
	}
	ring, err := secretstore.NewKeyRing(1, kek)
	if err != nil {
		t.Fatalf("NewKeyRing: %v", err)
	}
	return ring
}

func TestNewTokenManager_WithKeyRing_StoresSecretEncrypted(t *testing.T) {
	store := newMockStore()
	ring := newTestKeyRing(t)

	if _, err := auth.NewTokenManager(ctx, store, ring); err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}

	if _, ok := store.data[auth.JWTSecretKey]; ok {
		t.Error("JWT secret must not be persisted in plaintext when a keyring is configured")
	}
	encData, ok := store.data[auth.JWTSecretEncKey]
	if !ok {
		t.Fatal("expected JWT secret to be persisted under the encrypted key")
	}
	if len(encData) == 0 {
		t.Error("encrypted JWT secret record is empty")
	}
}

func TestNewTokenManager_MigratesLegacyPlaintextSecret(t *testing.T) {
	store := newMockStore()
	plaintext := []byte("legacy-plaintext-secret-32-bytes")
	store.data[auth.JWTSecretKey] = plaintext
	ring := newTestKeyRing(t)

	tm, err := auth.NewTokenManager(ctx, store, ring)
	if err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}

	if _, ok := store.data[auth.JWTSecretKey]; ok {
		t.Error("legacy plaintext secret should be deleted after migration")
	}
	if _, ok := store.data[auth.JWTSecretEncKey]; !ok {
		t.Error("migrated secret should be persisted under the encrypted key")
	}

	// The migrated secret must still sign tokens identically to before —
	// migration changes storage form, not the active signing key.
	tok, err := tm.GenerateToken(ctx, "user", "admin", auth.TokenExpiry)
	if err != nil {
		t.Fatalf("GenerateToken after migration: %v", err)
	}
	if _, err := tm.ValidateToken(ctx, tok); err != nil {
		t.Errorf("token signed with migrated secret failed validation: %v", err)
	}
}

func TestNewTokenManager_EncryptedSecretNoKeyring_FailsClosed(t *testing.T) {
	store := newMockStore()
	ring := newTestKeyRing(t)
	if _, err := auth.NewTokenManager(ctx, store, ring); err != nil {
		t.Fatalf("seed NewTokenManager with ring: %v", err)
	}

	// Simulate a restart with HELION_SECRETSTORE_KEK unset — the encrypted
	// record exists but nothing can open it.
	_, err := auth.NewTokenManager(ctx, store, nil)
	if err == nil {
		t.Fatal("expected NewTokenManager to fail closed when an encrypted secret exists but no keyring is configured")
	}
	if !strings.Contains(err.Error(), "keyring") {
		t.Errorf("want a keyring-related error, got: %v", err)
	}
}

func TestNewTokenManager_RoundTripsAcrossRestarts(t *testing.T) {
	store := newMockStore()
	ring := newTestKeyRing(t)

	tm1, err := auth.NewTokenManager(ctx, store, ring)
	if err != nil {
		t.Fatalf("first NewTokenManager: %v", err)
	}
	tok, err := tm1.GenerateToken(ctx, "user", "admin", auth.TokenExpiry)
	if err != nil {
		t.Fatalf("GenerateToken: %v", err)
	}

	tm2, err := auth.NewTokenManager(ctx, store, ring)
	if err != nil {
		t.Fatalf("second NewTokenManager (simulated restart): %v", err)
	}
	if _, err := tm2.ValidateToken(ctx, tok); err != nil {
		t.Errorf("token from a previous run failed validation after restart: %v", err)
	}
}

func TestRotateRootToken_WithKeyRing_StoresEncrypted(t *testing.T) {
	store := newMockStore()
	ring := newTestKeyRing(t)
	tm, err := auth.NewTokenManager(ctx, store, ring)
	if err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}

	tok, err := tm.RotateRootToken(ctx)
	if err != nil {
		t.Fatalf("RotateRootToken: %v", err)
	}

	if _, ok := store.data[auth.RootTokenKey]; ok {
		t.Error("root token must not be persisted in plaintext when a keyring is configured")
	}
	if _, ok := store.data[auth.RootTokenEncKey]; !ok {
		t.Error("expected root token to be persisted under the encrypted key")
	}

	got, err := tm.GetRootToken(ctx)
	if err != nil {
		t.Fatalf("GetRootToken: %v", err)
	}
	if got != tok {
		t.Errorf("GetRootToken mismatch: want %q, got %q", tok, got)
	}
}

func TestGetRootToken_MigratesLegacyPlaintext(t *testing.T) {
	store := newMockStore()
	ring := newTestKeyRing(t)
	tm, err := auth.NewTokenManager(ctx, store, nil)
	if err != nil {
		t.Fatalf("NewTokenManager (no ring): %v", err)
	}
	tok, err := tm.RotateRootToken(ctx)
	if err != nil {
		t.Fatalf("RotateRootToken: %v", err)
	}
	if _, ok := store.data[auth.RootTokenKey]; !ok {
		t.Fatal("expected legacy plaintext root token to be stored")
	}

	// Re-open the manager with a keyring configured (simulated restart with
	// HELION_SECRETSTORE_KEK newly set) and read the root token back.
	tm2, err := auth.NewTokenManager(ctx, store, ring)
	if err != nil {
		t.Fatalf("NewTokenManager (with ring): %v", err)
	}
	got, err := tm2.GetRootToken(ctx)
	if err != nil {
		t.Fatalf("GetRootToken: %v", err)
	}
	if got != tok {
		t.Errorf("root token mismatch after migration: want %q, got %q", tok, got)
	}
	if _, ok := store.data[auth.RootTokenKey]; ok {
		t.Error("legacy plaintext root token should be deleted after migration")
	}
	if _, ok := store.data[auth.RootTokenEncKey]; !ok {
		t.Error("expected migrated root token under the encrypted key")
	}
}

func TestRotateRootToken_EncryptedExistingTokenNoKeyring_FailsClosed(t *testing.T) {
	store := newMockStore()
	ring := newTestKeyRing(t)
	tm, err := auth.NewTokenManager(ctx, store, ring)
	if err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}
	if _, err := tm.RotateRootToken(ctx); err != nil {
		t.Fatalf("seed RotateRootToken: %v", err)
	}

	// A second TokenManager without the ring can't even construct itself
	// (the JWT secret is also locked), but exercise RotateRootToken's own
	// fail-closed branch directly against a store that has an encrypted
	// root token and an unwrapped (legacy) JWT secret, to isolate the
	// root-token-specific guard.
	store2 := newMockStore()
	store2.data[auth.JWTSecretKey] = []byte("plaintext-secret-not-relevant-32b")
	store2.data[auth.RootTokenEncKey] = store.data[auth.RootTokenEncKey]
	tmLocked, err := auth.NewTokenManager(ctx, store2, nil)
	if err != nil {
		t.Fatalf("NewTokenManager (legacy secret, locked root token): %v", err)
	}
	if _, err := tmLocked.RotateRootToken(ctx); err == nil {
		t.Fatal("expected RotateRootToken to fail closed when the existing root token is encrypted but no keyring is configured")
	}
}
