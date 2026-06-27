// cmd/helion-coordinator/main.go
//
// Helion coordinator process entry point.
//
// Wires together:
//   BadgerJSONPersister → Registry + JobStore
//   gRPC server (mTLS) with Registry + JobStore
//   HTTP API server with JobStore
//   Background goroutines: PruneLoop
//
// Environment variables
// ─────────────────────
//   HELION_DB_PATH          BadgerDB directory (default: /var/lib/helion/db)
//   HELION_GRPC_ADDR        gRPC listen address   (default: 0.0.0.0:9090)
//   HELION_HTTP_ADDR        HTTP API listen address (default: 0.0.0.0:8080)
//   HELION_HEARTBEAT_SEC    Heartbeat interval in seconds (default: 10)
//   HELION_ROTATE_TOKEN     Rotate root token on startup: "true" or "false" (default: true)
//   HELION_TOKEN_FILE       Path to write the root token (default: /var/lib/helion/root-token)
//   HELION_NODE_PINS        Pre-configured cert pins (AUDIT M5), format:
//                             nodeID1:sha256hex,nodeID2:sha256hex,...
//                           Unconfigured nodes fall back to first-seen (dev mode).
//   HELION_ANALYTICS_DSN    PostgreSQL connection string for the analytics pipeline.
//                           When unset, analytics is disabled (no PostgreSQL dependency).
//                           Example: "postgres://helion:secret@localhost:5432/helion_analytics?sslmode=disable"
//   HELION_ANALYTICS_BATCH  Events per flush batch (default: 100)
//   HELION_ANALYTICS_FLUSH_MS  Max ms between flushes (default: 500)
//   HELION_ANALYTICS_BUFFER Max in-memory event buffer before dropping (default: 10000)

package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/analytics"
	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/artifacts"
	"github.com/DyeAllPies/Helion-v2/internal/audit"
	"github.com/DyeAllPies/Helion-v2/internal/auth"
	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	"github.com/DyeAllPies/Helion-v2/internal/events"
	groupspkg "github.com/DyeAllPies/Helion-v2/internal/groups"
	secretpolicypkg "github.com/DyeAllPies/Helion-v2/internal/secretpolicy"
	registrypkg "github.com/DyeAllPies/Helion-v2/internal/registry"
	webhookspkg "github.com/DyeAllPies/Helion-v2/internal/webhooks"
	"github.com/DyeAllPies/Helion-v2/internal/pqcrypto"
	"github.com/DyeAllPies/Helion-v2/internal/secretstore"
	webauthnpkg "github.com/DyeAllPies/Helion-v2/internal/webauthn"

	webauthnlib "github.com/go-webauthn/webauthn/webauthn"
	"github.com/DyeAllPies/Helion-v2/internal/grpcserver"
	"github.com/DyeAllPies/Helion-v2/internal/logstore"
	"github.com/DyeAllPies/Helion-v2/internal/metrics"
	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
	"github.com/DyeAllPies/Helion-v2/internal/ratelimit"
	"github.com/jackc/pgx/v5/pgxpool"
)

// isBackfillSubcommand reports whether argv describes the
// `helion-coordinator analytics backfill [...]` invocation. Extracted
// so the dispatch condition is unit-testable (main() itself is not).
func isBackfillSubcommand(argv []string) bool {
	return len(argv) >= 3 && argv[1] == "analytics" && argv[2] == "backfill"
}

func main() {
	log := slog.Default()

	// ── Subcommands ───────────────────────────────────────────────────────
	// Support `helion-coordinator analytics backfill --pg-dsn=...` as a
	// one-shot utility that exits after completing. The default (no args)
	// runs the long-lived coordinator server.
	if isBackfillSubcommand(os.Args) {
		runAnalyticsBackfill(log, os.Args[3:])
		return
	}

	// ── Configuration ─────────────────────────────────────────────────────
	dbPath := envOr("HELION_DB_PATH", "/var/lib/helion/db")
	grpcAddr := envOr("HELION_GRPC_ADDR", "0.0.0.0:9090")
	httpAddr := envOr("HELION_HTTP_ADDR", "0.0.0.0:8080")
	heartbeatSec := envInt("HELION_HEARTBEAT_SEC", 10)
	heartbeatInterval := time.Duration(heartbeatSec) * time.Second

	log.Info("helion-coordinator starting",
		slog.String("grpc_addr", grpcAddr),
		slog.String("http_addr", httpAddr),
		slog.String("db_path", dbPath),
		slog.Duration("heartbeat_interval", heartbeatInterval),
	)

	// ── Persistence ───────────────────────────────────────────────────────
	persister, err := cluster.NewBadgerJSONPersister(dbPath, heartbeatInterval)
	if err != nil {
		log.Error("open BadgerDB", slog.Any("err", err))
		os.Exit(1)
	}
	defer func() {
		if err := persister.Close(); err != nil {
			log.Error("close BadgerDB", slog.Any("err", err))
		}
	}()

	// ── Feature 30 — envelope encryption for secret env values ────────────
	//
	// HELION_SECRETSTORE_KEK is the root KEK, hex-encoded 32
	// bytes (64 chars) or base64. When set, the persister
	// moves secret env values into on-disk envelopes at
	// SaveJob/SaveWorkflow and reverses the transform at
	// load time.
	//
	// Unset → legacy behaviour (plaintext on disk). We log a
	// security-relevant warning so operators see the gap in
	// deployment logs. Production deployments should always
	// configure this.
	//
	// HELION_SECRETSTORE_KEK_VERSION defaults to 1. Operators
	// rotating KEKs bump this and keep the old version loaded
	// via HELION_SECRETSTORE_KEK_V<N>=<hex> env vars until
	// the rewrap sweep completes. See SECURITY.md for the
	// operator playbook.
	//
	// The same keyring also wraps the JWT signing secret and root
	// token (issue #62) — both auth.NewTokenManager and the
	// persister get a reference to it below.
	var secretRing *secretstore.KeyRing
	if kekStr := os.Getenv("HELION_SECRETSTORE_KEK"); kekStr != "" {
		kek, err := secretstore.ParseKEK(kekStr)
		if err != nil {
			log.Error("HELION_SECRETSTORE_KEK parse failed — refusing to start",
				slog.Any("err", err))
			os.Exit(1)
		}
		version := uint32(envInt("HELION_SECRETSTORE_KEK_VERSION", 1))
		if version == 0 {
			log.Error("HELION_SECRETSTORE_KEK_VERSION must be non-zero")
			os.Exit(1)
		}
		ring, err := secretstore.NewKeyRing(version, kek)
		if err != nil {
			log.Error("create secretstore keyring", slog.Any("err", err))
			os.Exit(1)
		}
		// Wipe the parsed KEK bytes from the intermediate
		// variable now that the keyring owns its own copy.
		for i := range kek {
			kek[i] = 0
		}
		// Load any additional KEK versions. Supports up to 16
		// parallel versions during long rotations; anyone
		// needing more has a bigger problem than a constant.
		for v := uint32(1); v <= 16; v++ {
			if v == version {
				continue
			}
			raw := os.Getenv("HELION_SECRETSTORE_KEK_V" + strconv.FormatUint(uint64(v), 10))
			if raw == "" {
				continue
			}
			extra, err := secretstore.ParseKEK(raw)
			if err != nil {
				log.Error("additional KEK parse failed — refusing to start",
					slog.Uint64("version", uint64(v)),
					slog.Any("err", err))
				os.Exit(1)
			}
			if err := ring.AddKEK(v, extra); err != nil {
				log.Error("add KEK to ring",
					slog.Uint64("version", uint64(v)),
					slog.Any("err", err))
				os.Exit(1)
			}
			for i := range extra {
				extra[i] = 0
			}
		}
		persister.SetKeyRing(ring)
		secretRing = ring
		log.Info("secretstore keyring configured",
			slog.Uint64("active_version", uint64(ring.ActiveVersion())),
			slog.Int("loaded_versions", len(ring.Versions())))
	} else {
		log.Warn("HELION_SECRETSTORE_KEK not set — secret env values, the JWT signing secret, and the root token will be persisted in plaintext; set the env var to enable envelope encryption at rest")
	}

	// ── Business logic ────────────────────────────────────────────────────
	// ── Job log storage ───────────────────────────────────────────────────
	rawLogStore := logstore.NewBadgerLogStore(persister, 7*24*time.Hour)
	log.Info("job log store initialized", slog.Duration("retention", 7*24*time.Hour))

	// ── Event bus ─────────────────────────────────────────────────────────
	eventBus := events.NewBus(256, log)
	log.Info("event bus initialized")

	registry := cluster.NewRegistry(persister, heartbeatInterval, log)
	jobs := cluster.NewJobStore(persister, log)
	jobs.SetEventBus(eventBus)

	// Feature 29 — wrap the raw log store in a ScrubbingStore
	// that consults the JobStore for each incoming chunk's
	// declared SecretKeys and replaces every occurrence of
	// their plaintext values with "[REDACTED]" before the
	// chunk lands in BadgerDB. A job prints its own
	// $HELION_TOKEN to stdout → the operator viewing the
	// log never sees the plaintext.
	//
	// The same SecretsLookup is also handed to the gRPC
	// server so the feature-28 analytics mirror (events.Bus
	// → PG) sees the redacted bytes — PG must not become a
	// side-channel around the Badger scrubbing.
	secretsLookup := func(jobID string) ([]string, bool) {
		j, err := jobs.Get(jobID)
		if err != nil {
			return nil, false
		}
		if len(j.SecretKeys) == 0 {
			return nil, false
		}
		out := make([]string, 0, len(j.SecretKeys))
		for _, k := range j.SecretKeys {
			if v, ok := j.Env[k]; ok && v != "" {
				out = append(out, v)
			}
		}
		if len(out) == 0 {
			return nil, false
		}
		return out, true
	}
	logStore := logstore.NewScrubbingStore(rawLogStore, secretsLookup)
	workflows := cluster.NewWorkflowStore(persister, log)
	workflows.SetEventBus(eventBus)

	ctx, cancel := signal.NotifyContext(context.Background(),
		syscall.SIGINT, syscall.SIGTERM)
	defer cancel()

	// Restore persisted state before serving any traffic.
	if err := registry.Restore(ctx); err != nil {
		log.Error("restore registry", slog.Any("err", err))
		os.Exit(1)
	}
	if err := jobs.Restore(ctx); err != nil {
		log.Error("restore job store", slog.Any("err", err))
		os.Exit(1)
	}
	if err := workflows.Restore(ctx); err != nil {
		log.Error("restore workflow store", slog.Any("err", err))
		os.Exit(1)
	}

	// ── gRPC server ───────────────────────────────────────────────────────
	bundle, err := auth.NewCoordinatorBundle()
	if err != nil {
		log.Error("create auth bundle", slog.Any("err", err))
		os.Exit(1)
	}

	// ── Phase 4: Enhance CA with Post-Quantum Cryptography ───────────────
	log.Info("enhancing CA with post-quantum cryptography")

	// Add ML-DSA (Dilithium-3) signing capability to CA
	if err := bundle.CA.EnhanceWithMLDSA(); err != nil {
		log.Error("enhance CA with ML-DSA", slog.Any("err", err))
		os.Exit(1)
	}

	// Add Hybrid KEM (X25519 + ML-KEM-768) capability
	bundle.CA.EnhanceWithHybridKEM()

	log.Info("post-quantum cryptography enabled",
		slog.String("kem", "X25519+ML-KEM-768"),
		slog.String("signature", "ECDSA+ML-DSA-65"))

	// ── Export CA cert for node agents in separate containers ─────────────
	if caFile := os.Getenv("HELION_CA_FILE"); caFile != "" {
		if err := auth.WriteCAFile(bundle.CA.CertPEM, caFile); err != nil {
			log.Error("write CA file", slog.Any("err", err))
			os.Exit(1)
		}
		log.Info("CA cert exported", slog.String("path", caFile))
	}

	// ── Phase 4: Initialize Authentication & Audit ───────────────────────
	log.Info("initializing Phase 4 security components")

	// Create auth store adapter for BadgerDB
	// NewStoreAdapter wraps BadgerDB and returns TokenStore interface
	tokenStore := auth.NewStoreAdapter(persister)

	// Initialize token manager
	tokenManager, err := auth.NewTokenManager(ctx, tokenStore, secretRing)
	if err != nil {
		log.Error("create token manager", slog.Any("err", err))
		os.Exit(1)
	}

	// AUDIT L2 (fixed): root token is rotated on every startup by default,
	// invalidating any token leaked from a prior run. Set HELION_ROTATE_TOKEN=false
	// only in automation contexts where the token must remain stable across restarts.
	// Rotation revokes the previous token so a leaked token from a prior run is
	// immediately invalid. Disable rotation only when a stable token is required
	// (e.g. in automation that cannot capture stdout on every restart).
	//
	// AUDIT 2026-04-11-01/L4 (fixed): parse the env var strictly with
	// strconv.ParseBool so that HELION_ROTATE_TOKEN=0 / no / False also
	// disable rotation as the operator expects. Unknown values are a
	// fatal startup error rather than the previous
	// "anything-not-literal-false rotates" behaviour, so a typo surfaces
	// immediately.
	rotateToken := true
	if v := os.Getenv("HELION_ROTATE_TOKEN"); v != "" {
		parsed, perr := strconv.ParseBool(v)
		if perr != nil {
			log.Error("invalid HELION_ROTATE_TOKEN value",
				slog.String("value", v), slog.Any("err", perr))
			os.Exit(1)
		}
		rotateToken = parsed
	}
	var rootToken string
	if rotateToken {
		rootToken, err = tokenManager.RotateRootToken(ctx)
		if err != nil {
			log.Error("rotate root token", slog.Any("err", err))
			os.Exit(1)
		}
	} else {
		rootToken, err = tokenManager.GetRootToken(ctx)
		if err != nil {
			// No existing token — issue one for the first time.
			rootToken, err = tokenManager.RotateRootToken(ctx)
			if err != nil {
				log.Error("issue initial root token", slog.Any("err", err))
				os.Exit(1)
			}
		}
	}
	// AUDIT H1 (fixed): write the token to a file with mode 0600 instead of
	// printing it to stdout. HELION_TOKEN_FILE defaults to a well-known path
	// under /var/lib/helion; override for containers/dev environments.
	tokenFilePath := envOr("HELION_TOKEN_FILE", "/var/lib/helion/root-token")
	if err := auth.WriteRootToken(rootToken, tokenFilePath); err != nil {
		log.Error("write root token", slog.Any("err", err))
		os.Exit(1)
	}

	// Initialize audit logger (90-day retention)
	auditLogger := audit.NewLogger(persister, 90*24*time.Hour)

	// Log coordinator startup
	if err := auditLogger.LogCoordinatorStart(ctx, "v2.0-phase4"); err != nil {
		log.Warn("failed to log coordinator start", slog.Any("err", err))
	}

	// Initialize rate limiter
	rateLimiter := ratelimit.NewNodeLimiter()
	log.Info("rate limiter initialized",
		slog.Float64("limit_rps", rateLimiter.GetRate()))

	// Feature 17 — inference-service endpoint registry, shared
	// between gRPC (populates it on ReportServiceEvent) and HTTP
	// (reads it at GET /api/services/{id}).
	serviceRegistry := cluster.NewServiceRegistry()

	// ── gRPC server with Phase 4 security ────────────────────────────────
	grpcSrv, err := grpcserver.New(bundle,
		grpcserver.WithRegistry(registry),
		grpcserver.WithJobStore(jobs),
		grpcserver.WithLogger(log),
		grpcserver.WithRateLimiter(rateLimiter),
		grpcserver.WithAuditLogger(auditLogger),
		grpcserver.WithRevocationChecker(registry),
		grpcserver.WithJobCompletionCallback(func(cbCtx context.Context, jobID string, status cpb.JobStatus) {
			workflows.OnJobCompleted(cbCtx, jobID, status, jobs)
			// Terminal job transitions clear the service registry entry
			// so /api/services/{id} stops returning a stale upstream URL —
			// except ServeReady (issue #39), which means the service is
			// alive and healthy, not gone; the registry entry must stay so
			// GET /api/services/{id} keeps reporting it live after the
			// workflow containing it completes.
			if status != cpb.JobStatusServeReady {
				serviceRegistry.Delete(jobID)
			}
		}),
		grpcserver.WithRetryChecker(jobs),
		grpcserver.WithLogStore(logStore),
		grpcserver.WithServiceRegistry(serviceRegistry),
		grpcserver.WithEventBus(eventBus),            // feature 28
		grpcserver.WithSecretsLookup(secretsLookup), // feature 29
	)
	if err != nil {
		log.Error("create gRPC server", slog.Any("err", err))
		os.Exit(1)
	}

	// Wire stream revocation: when RevokeNode is called the gRPC server
	// immediately closes the target node's active heartbeat stream.
	registry.SetStreamRevoker(grpcSrv)

	// AUDIT M5 (fixed): parse HELION_NODE_PINS to pre-provision expected cert
	// fingerprints. Nodes not in the map fall back to first-seen (TOFU) — an
	// acceptable dev-mode path but NOT hardened. Production deployments should
	// enumerate every known node ID in the env var.
	parsedPins, err := parseNodePins(os.Getenv("HELION_NODE_PINS"))
	if err != nil {
		log.Error("parse HELION_NODE_PINS", slog.Any("err", err))
		os.Exit(1)
	}
	if len(parsedPins) > 0 {
		log.Info("cert pinner: using pre-configured pins",
			slog.Int("count", len(parsedPins)))
	}
	registry.SetCertPinner(cluster.NewConfiguredCertPinner(parsedPins))

	// Wire ML-DSA verifier: at Register time the coordinator checks that the
	// node cert carries a valid out-of-band ML-DSA signature from this CA.
	registry.SetCertVerifier(bundle.CA)

	// AUDIT 2026-04-12-01/H1: wire cert issuer so Register returns a
	// coordinator-signed cert for the node's gRPC server.
	registry.SetCertIssuer(bundle.CA)

	go func() {
		log.Info("gRPC server listening", slog.String("addr", grpcAddr))
		if err := grpcSrv.Serve(grpcAddr); err != nil {
			log.Error("gRPC server stopped", slog.Any("err", err))
		}
	}()

	// ── HTTP API server ───────────────────────────────────────────────────
	// Wrap JobStore with adapter to provide paginated List method
	jobsAdapter := api.NewJobStoreAdapter(jobs)

	// AUDIT H5 (fixed): use real adapters backed by the live cluster.Registry
	// and JobStore so GET /nodes and GET /metrics report actual cluster state.
	// Previously wired NewStubNodeRegistry() / NewStubMetricsProvider() which
	// returned empty/fabricated data.
	nodeRegistry := api.NewRegistryNodeAdapter(registry)
	metricsProvider := api.NewRegistryMetricsAdapter(registry, jobs)

	// Dataset + model registry rides the coordinator's existing
	// BadgerDB under its own key prefix — metadata is small + low
	// traffic, and a separate DB would be operational overhead for
	// no isolation benefit. Built up-front so the Prometheus collector
	// can pull entry counts on scrape.
	registryStore := registrypkg.NewBadgerStore(persister.DB())

	// ── Prometheus metrics ────────────────────────────────────────────────────
	_, promHandler := metrics.NewRegistry(jobs, registry, jobsAdapter, registryStore, serviceRegistry)

	readiness := &coordinatorReadiness{db: persister, reg: registry}
	apiSrv := api.NewServer(jobsAdapter, nodeRegistry, metricsProvider, auditLogger, tokenManager, rateLimiter, readiness, promHandler)
	apiSrv.SetWorkflowStore(workflows, jobs)
	apiSrv.SetLogStore(logStore)
	apiSrv.SetEventBus(eventBus)
	apiSrv.SetRegistryStore(registryStore)
	apiSrv.SetServiceRegistry(serviceRegistry)

	// Issue #44 — signed-URL dataset upload endpoint. Opt-in like the
	// node agent's stager (cmd/helion-node/main.go): unset
	// HELION_ARTIFACTS_BACKEND means no artifact store, so the
	// coordinator skips wiring rather than failing a deployment that
	// never registers datasets via upload. Reuses the same BadgerDB
	// TokenStore as the JWT token manager for the file-backend's
	// single-use upload tokens (distinct key prefix avoids collision).
	if os.Getenv("HELION_ARTIFACTS_BACKEND") != "" {
		artifactStore, err := artifacts.Open(artifacts.ConfigFromEnv())
		if err != nil {
			log.Error("artifact store open", slog.Any("err", err))
			os.Exit(1)
		}
		apiSrv.SetArtifactStore(artifactStore, tokenStore)
	}

	// Feature 38 — group + share management. Shares the main
	// BadgerDB with jobs / workflows / registry; group records
	// are tiny and low-traffic so a dedicated DB would be
	// operational overhead for no isolation benefit. Enables
	// the /admin/groups/* and /admin/resources/*/share endpoints
	// and populates Principal.Groups on every authenticated
	// request.
	groupsStore := groupspkg.NewBadgerStore(persister.DB())
	apiSrv.SetGroupsStore(groupsStore)

	// Issue #48 — key-level secret ACL policy rules (part 2 of
	// the #27 breakdown). Shares the main BadgerDB, same call-out
	// as groups above. A nil store would mean no policy is
	// enforced at all; always wiring a real store here keeps
	// set/reveal-secret behaviour unchanged for deployments with
	// zero rules configured (default-allow) while letting an
	// admin add rules later via /admin/secret-policies without a
	// coordinator restart needed.
	secretPolicyStore := secretpolicypkg.NewBadgerStore(persister.DB())
	apiSrv.SetSecretPolicyStore(secretPolicyStore)

	// Issue #9 — webhook registration + delivery. Shares the main
	// BadgerDB, same call-out as groups above. The dispatcher
	// subscribes to the event bus and signs/delivers events to
	// every enabled webhook; SetWebhooksStore only wires the CRUD
	// surface, so both must be set up together.
	webhooksStore := webhookspkg.NewBadgerStore(persister.DB())
	apiSrv.SetWebhooksStore(webhooksStore)
	webhookDispatcher := webhookspkg.NewDispatcher(webhooksStore, eventBus, nil, log)
	go webhookDispatcher.Run(ctx)

	// Feature 30 — admin rotation endpoint. Only wired when
	// the persister carries a keyring (i.e.
	// HELION_SECRETSTORE_KEK was configured at boot); a
	// deployment without encryption never registers the
	// route, so callers get a clean 404 instead of a
	// confusing 503.
	if persister.KeyRing() != nil {
		apiSrv.SetSecretStoreAdmin(persister)
	}

	// Feature 31 — operator-cert revocation. Backed by the
	// shared BadgerDB; CRL signer is the same CA used to
	// issue operator certs. CRL signer MUST be set BEFORE
	// the revocation store so the /admin/ca/crl route
	// registers (see SetRevocationStore comment). A nil
	// store (rare — initial Scan failed) is logged and the
	// coordinator keeps booting; revocation endpoints are
	// simply absent in that mode.
	revStore, err := pqcrypto.NewBadgerRevocationStore(ctx, persister)
	if err != nil {
		log.Error("failed to load operator-cert revocation store — revocation endpoints will be disabled",
			slog.Any("err", err))
	} else {
		apiSrv.SetCRLSigner(bundle.CA)
		apiSrv.SetRevocationStore(revStore)
		log.Info("operator-cert revocation store loaded")
	}

	// Feature 34 — WebAuthn / FIDO2 for admin operators.
	// Three env knobs:
	//
	//   HELION_WEBAUTHN_RPID       — relying-party ID (e.g.
	//                                helion.example.com). Skip
	//                                to disable the feature.
	//   HELION_WEBAUTHN_DISPLAY    — RP display name. Defaults
	//                                to "Helion Coordinator".
	//   HELION_WEBAUTHN_ORIGINS    — comma-separated list of
	//                                permitted origins (must
	//                                match the dashboard URL).
	//
	// Plus HELION_AUTH_WEBAUTHN_REQUIRED (off/warn/on) — the
	// middleware enforcement tier.
	if rpID := strings.TrimSpace(os.Getenv("HELION_WEBAUTHN_RPID")); rpID != "" {
		origins := []string{}
		for _, o := range strings.Split(os.Getenv("HELION_WEBAUTHN_ORIGINS"), ",") {
			o = strings.TrimSpace(o)
			if o != "" {
				origins = append(origins, o)
			}
		}
		if len(origins) == 0 {
			log.Error("HELION_WEBAUTHN_RPID set but HELION_WEBAUTHN_ORIGINS empty — refusing to start")
			os.Exit(1)
		}
		displayName := strings.TrimSpace(os.Getenv("HELION_WEBAUTHN_DISPLAY"))
		if displayName == "" {
			displayName = "Helion Coordinator"
		}
		waCfg := &webauthnlib.Config{
			RPID:          rpID,
			RPDisplayName: displayName,
			RPOrigins:     origins,
		}
		waLib, err := webauthnlib.New(waCfg)
		if err != nil {
			log.Error("HELION_WEBAUTHN config invalid — refusing to start",
				slog.Any("err", err))
			os.Exit(1)
		}
		waStore := webauthnpkg.NewBadgerStore(persister.DB())
		apiSrv.SetWebAuthn(waLib, waStore, webauthnpkg.NewSessionStore(5*time.Minute))
		log.Info("WebAuthn configured",
			slog.String("rpid", rpID),
			slog.String("display_name", displayName),
			slog.Int("origins", len(origins)))

		tier, err := webauthnpkg.ParseTier(os.Getenv("HELION_AUTH_WEBAUTHN_REQUIRED"))
		if err != nil {
			log.Error("HELION_AUTH_WEBAUTHN_REQUIRED invalid — refusing to start",
				slog.Any("err", err))
			os.Exit(1)
		}
		apiSrv.SetWebAuthnTier(tier)
		if tier != webauthnpkg.TierOff {
			log.Warn("WebAuthn enforcement active",
				slog.String("tier", tier.String()),
				slog.String("hint", "admin-surface endpoints require auth_method=webauthn tokens"))
		}
	} else {
		log.Info("WebAuthn not configured — set HELION_WEBAUTHN_RPID + HELION_WEBAUTHN_ORIGINS to enable")
	}

	// Feature 25 — per-node env-denylist overrides. Optional. If set,
	// must parse cleanly: a malformed rule fails the coordinator to
	// start rather than silently running with the denylist disabled.
	//
	// Format: <selector_key>=<selector_value>:<env_key>[,<env_key>]*[;<next_rule>]
	// Example: HELION_ENV_DENYLIST_EXCEPTIONS=role=gpu:LD_LIBRARY_PATH
	if rawEx := os.Getenv("HELION_ENV_DENYLIST_EXCEPTIONS"); rawEx != "" {
		exceptions, exErr := api.ParseEnvDenylistExceptions(rawEx)
		if exErr != nil {
			log.Error("HELION_ENV_DENYLIST_EXCEPTIONS parse failed — refusing to start",
				slog.Any("err", exErr))
			os.Exit(1)
		}
		apiSrv.SetEnvDenylistExceptions(exceptions)
		log.Warn("HELION_ENV_DENYLIST_EXCEPTIONS active — denylist overrides enabled",
			slog.Int("rule_count", len(exceptions)))
	}

	// ── Analytics pipeline (opt-in) ──────────────────────────────────────
	// Set HELION_ANALYTICS_DSN to a PostgreSQL connection string to enable
	// the analytics pipeline. When unset, nothing happens — no PostgreSQL
	// dependency, zero overhead.
	var analyticsSink *analytics.Sink
	if analyticsDSN := os.Getenv("HELION_ANALYTICS_DSN"); analyticsDSN != "" {
		log.Info("analytics: connecting to PostgreSQL")
		// Use a connection pool — *pgx.Conn is NOT safe for concurrent use, and
		// the sink (writing) and API handlers (reading) run in parallel.
		pgPool, pgErr := pgxpool.New(ctx, analyticsDSN)
		if pgErr != nil {
			log.Error("analytics: connect to PostgreSQL", slog.Any("err", pgErr))
			os.Exit(1)
		}
		defer pgPool.Close()

		// Run pending schema migrations.
		applied, migErr := analytics.Migrate(ctx, pgPool, log)
		if migErr != nil {
			log.Error("analytics: migrations failed", slog.Any("err", migErr))
			os.Exit(1)
		}
		if applied > 0 {
			log.Info("analytics: migrations applied", slog.Int("count", applied))
		}

		// Start the event bus → PostgreSQL sink.
		//
		// Feature 28 — PII mode + salt read at boot. `hash_actor`
		// mode writes sha256(salt||actor) into feature-28 actor
		// columns; empty salt is allowed but logged as WARN since
		// it makes the hash trivially brute-forceable against a
		// small subject list.
		piiMode := os.Getenv("HELION_ANALYTICS_PII_MODE")
		piiSalt := os.Getenv("HELION_ANALYTICS_PII_SALT")
		if piiMode == analytics.PIIModeHashActor && piiSalt == "" {
			log.Warn("HELION_ANALYTICS_PII_MODE=hash_actor without HELION_ANALYTICS_PII_SALT — " +
				"actor hashes are unsalted and trivially brute-forceable")
		}
		sinkCfg := analytics.SinkConfig{
			BatchSize:     envInt("HELION_ANALYTICS_BATCH", 100),
			FlushInterval: time.Duration(envInt("HELION_ANALYTICS_FLUSH_MS", 500)) * time.Millisecond,
			BufferLimit:   envInt("HELION_ANALYTICS_BUFFER", 10_000),
			PIIMode:       piiMode,
			PIISalt:       piiSalt,
		}
		analyticsSink = analytics.NewSink(pgPool, eventBus, sinkCfg, log)
		analyticsSink.Start(ctx)

		// Wire analytics API endpoints.
		apiSrv.SetAnalyticsDB(pgPool)

		// Feature 28 — retention cron. OPT-IN: default 0 (disabled).
		// PostgreSQL is the long-term analytics store; operators who
		// want PG to age rows out set a positive retention window.
		// The cron NEVER prunes job_log_entries — PG is the
		// forever-home for per-job logs (see analytics/retention.go
		// comment on retainedTables). Audit log (BadgerDB `audit/`
		// prefix) is untouched by retention either way.
		retentionDays := envInt("HELION_ANALYTICS_RETENTION_DAYS", 0)
		if retentionDays > 0 {
			retCron := analytics.NewRetentionCron(pgPool, retentionDays, log)
			retCron.Start(ctx)
			log.Info("analytics retention cron started",
				slog.Int("retention_days", retentionDays),
				slog.String("note", "job_log_entries excluded — PG is the forever-home for logs"))
		} else {
			log.Info("analytics retention cron disabled (HELION_ANALYTICS_RETENTION_DAYS=0)",
				slog.String("effect", "analytics rows persist indefinitely"))
		}

		// Feature 28 — Badger→Postgres log reconciler.
		//
		// Opt-in. When enabled, a background loop deletes Badger log
		// entries that are confirmed present in PostgreSQL's
		// `job_log_entries`. Lets the Badger log cache stay small
		// while PG becomes the authoritative long-term store. Never
		// deletes unconfirmed entries (see
		// internal/logstore/reconciler.go for the safety story).
		//
		// Off by default because operators who want belt-and-braces
		// "both stores forever" can simply leave it off and let
		// Badger's TTL free space naturally. On: explicit opt-in
		// for clusters that feel Badger's log volume.
		if envOr("HELION_LOGSTORE_RECONCILE", "") != "" {
			confirmer := analytics.NewLogConfirmer(pgPool)
			reconciler := logstore.NewReconciler(logStore, confirmer, logstore.ReconcilerConfig{
				Interval:  time.Duration(envInt("HELION_LOGSTORE_RECONCILE_INTERVAL_MIN", 10)) * time.Minute,
				MinAge:    time.Duration(envInt("HELION_LOGSTORE_RECONCILE_MIN_AGE_MIN", 5)) * time.Minute,
				BatchSize: envInt("HELION_LOGSTORE_RECONCILE_BATCH", 200),
			}, log)
			reconciler.Start(ctx)
			log.Info("logstore reconciler started — Badger log entries will be freed once PG confirms them",
				slog.Int("interval_min", envInt("HELION_LOGSTORE_RECONCILE_INTERVAL_MIN", 10)),
				slog.Int("min_age_min", envInt("HELION_LOGSTORE_RECONCILE_MIN_AGE_MIN", 5)))
		}

		log.Info("analytics pipeline enabled",
			slog.Int("batch_size", sinkCfg.BatchSize),
			slog.Int("buffer_limit", sinkCfg.BufferLimit),
			slog.String("pii_mode", nonEmptyOr(piiMode, "off")))
	}

	// ── REST + WebSocket listener (feature 23) ────────────────────────────
	//
	// Serves over TLS 1.3 with the hybrid-PQC curve preferences by default.
	// The dashboard + in-workflow Python scripts both talk to this listener,
	// so upgrading it covers every dashboard → coordinator byte and every
	// in-job callback (register.py posting to /api/models etc.).
	//
	// Three knobs:
	//
	//   HELION_REST_TLS=off     — serve plain HTTP instead. Dev-only
	//                             escape hatch; logged as a WARN so the
	//                             choice is visible on every startup.
	//
	//   HELION_PQC_REQUIRED=1   — refuse to start if ApplyHybridKEM silently
	//                             fell back to classical-only (Go runtime
	//                             GODEBUG=tlskyber=0 or pre-1.23 toolchain).
	//                             Production coordinators should set this so
	//                             "hybrid where supported" hardens into
	//                             "hybrid or don't start".
	//
	// The gRPC listener already runs on the same hybrid KEM setup (see the
	// dispatch-side wiring below); this just plumbs the same enhancement
	// onto the REST side too.
	restTLSDisabled := strings.EqualFold(os.Getenv("HELION_REST_TLS"), "off")
	if restTLSDisabled {
		log.Warn("HELION_REST_TLS=off — REST listener will serve plaintext; dev use only",
			slog.String("addr", httpAddr))
		go func() {
			log.Info("HTTP API listening (plaintext)", slog.String("addr", httpAddr))
			if err := apiSrv.Serve(httpAddr); err != nil && !errors.Is(err, http.ErrServerClosed) {
				log.Error("HTTP server stopped", slog.Any("err", err))
			}
		}()
	} else {
		restTLSCfg, err := bundle.CA.EnhancedTLSConfig(bundle.CertPEM, bundle.KeyPEM)
		if err != nil {
			log.Error("REST TLS config", slog.Any("err", err))
			os.Exit(1)
		}
		// HELION_PQC_REQUIRED guard: check after ApplyHybridKEM ran so we
		// catch the silent-fallback case. hybridKEMEnabled() inside the
		// pqcrypto package reads the runtime's GODEBUG kyber flag; if it
		// returned false ApplyHybridKEM did nothing and CurvePreferences
		// is empty. That's a compliance failure in strict mode.
		if os.Getenv("HELION_PQC_REQUIRED") == "1" {
			if !hasKyberCurve(restTLSCfg.CurvePreferences) {
				log.Error("HELION_PQC_REQUIRED=1 but hybrid KEM missing from REST CurvePreferences",
					slog.String("hint", "check Go version (≥1.23) + GODEBUG (tlskyber not disabled)"))
				os.Exit(1)
			}
			log.Info("REST listener PQC-compliant", slog.String("kem", "X25519+ML-KEM-768"))
		}
		// Feature 27 — browser mTLS for dashboard operators.
		//
		//   HELION_REST_CLIENT_CERT_REQUIRED = off  (default; current behaviour)
		//   HELION_REST_CLIENT_CERT_REQUIRED = warn (audit cert-less requests, still serve)
		//   HELION_REST_CLIENT_CERT_REQUIRED = on   (reject cert-less requests at 401)
		//
		// Malformed values are fatal — defaulting a typo to `off`
		// silently would be a security regression.
		//
		// TLS layer: in warn + on, set ClientAuth to
		// VerifyClientCertIfGiven so the TLS handshake verifies any
		// cert the client presents against our CA but does NOT
		// reject cert-less handshakes at layer 4. The HTTP middleware
		// then decides whether to serve, warn-audit, or 401 the
		// request. This keeps /healthz + /readyz reachable without
		// a cert even in `on` mode (k8s probe ergonomics).
		clientCertTier, err := api.ParseClientCertTierFromEnv(os.Getenv("HELION_REST_CLIENT_CERT_REQUIRED"))
		if err != nil {
			log.Error("HELION_REST_CLIENT_CERT_REQUIRED invalid", slog.Any("err", err))
			os.Exit(1)
		}
		if clientCertTier != api.ClientCertOff {
			restTLSCfg.ClientAuth = tls.VerifyClientCertIfGiven
			restTLSCfg.ClientCAs = bundle.CA.ClientCertPool()
			apiSrv.SetClientCertTier(clientCertTier)
			apiSrv.SetOperatorCA(bundle.CA)
			log.Warn("HELION_REST_CLIENT_CERT_REQUIRED active",
				slog.String("tier", clientCertTier.String()),
				slog.String("hint", "operators must import a P12 issued via POST /admin/operator-certs"))
		} else {
			// Issuance endpoint is still useful without enforcement
			// (admin can pre-issue certs before flipping to warn/on).
			apiSrv.SetOperatorCA(bundle.CA)
		}
		go func() {
			log.Info("HTTP API listening (TLS + hybrid KEM)",
				slog.String("addr", httpAddr),
				slog.String("kem", "X25519+ML-KEM-768"))
			if err := apiSrv.ServeTLS(httpAddr, restTLSCfg); err != nil && !errors.Is(err, http.ErrServerClosed) {
				log.Error("HTTPS server stopped", slog.Any("err", err))
			}
		}()
	}

	// ── Job dispatch loop ────────────────────────────────────────────────
	policy := cluster.PolicyFromEnv()
	scheduler := cluster.NewScheduler(registry, policy)
	log.Info("scheduler initialized", slog.String("policy", scheduler.PolicyName()))

	// AUDIT 2026-04-12-01/H1 (fixed): Build a TLS config for dialing node agents.
	// Nodes now present coordinator-signed certificates on their gRPC server
	// (issued during Register and returned in RegisterResponse.SignedCertificate).
	// The coordinator verifies the cert chain against its own CA.
	//
	// InsecureSkipVerify=true is still needed because each node has a unique
	// CN/SAN (its nodeID) and the dispatcher connects to different nodes.
	// VerifyConnection manually checks the CA chain — this is the standard
	// pattern for services connecting to peers with dynamic hostnames.
	dispatchTLS, err := bundle.RawTLSConfig("helion-node")
	if err != nil {
		log.Error("dispatch TLS config", slog.Any("err", err))
		os.Exit(1)
	}
	caPool := dispatchTLS.RootCAs
	dispatchTLS.InsecureSkipVerify = true
	dispatchTLS.VerifyConnection = func(cs tls.ConnectionState) error {
		if len(cs.PeerCertificates) == 0 {
			return fmt.Errorf("dispatch TLS: no peer certificates presented")
		}
		opts := x509.VerifyOptions{
			Roots:         caPool,
			Intermediates: x509.NewCertPool(),
		}
		for _, ic := range cs.PeerCertificates[1:] {
			opts.Intermediates.AddCert(ic)
		}
		if _, err := cs.PeerCertificates[0].Verify(opts); err != nil {
			return fmt.Errorf("dispatch TLS: cert not signed by coordinator CA: %w", err)
		}
		return nil
	}
	nodeDispatcher := cluster.NewGRPCNodeDispatcher(dispatchTLS)
	dispatchLoop := cluster.NewDispatchLoop(jobs, scheduler, nodeDispatcher, 2*time.Second, log)
	dispatchLoop.SetWorkflowStore(workflows)
	dispatchLoop.SetEventBus(eventBus)
	go dispatchLoop.Run(ctx)

	// ── Background goroutines ─────────────────────────────────────────────
	go registry.RunPruneLoop(ctx)

	// Issue #52 — daily Merkle-root chaining for tamper-evident audit
	// log integrity. Runs once per UTC day; see audit.RunDailyRootLoop.
	go auditLogger.RunDailyRootLoop(ctx, log)

	// AUDIT M1 (fixed): rate-limiter map was previously unbounded — each node
	// that ever connected would accumulate an entry forever. This GC goroutine
	// evicts entries that have been idle for 2× the heartbeat interval, bounding
	// the map to O(active nodes) rather than O(all nodes ever seen).
	// Stale threshold = 2× heartbeat interval; GC runs every 5 minutes.
	go func() {
		ticker := time.NewTicker(5 * time.Minute)
		defer ticker.Stop()
		staleThreshold := 2 * heartbeatInterval
		for {
			select {
			case <-ticker.C:
				evicted := rateLimiter.GarbageCollect(staleThreshold)
				if evicted > 0 {
					log.Info("rate limiter GC", slog.Int("evicted", evicted))
				}
			case <-ctx.Done():
				return
			}
		}
	}()

	// ── Wait for shutdown signal ──────────────────────────────────────────
	<-ctx.Done()
	log.Info("shutdown signal received")

	// Log coordinator shutdown to audit log
	if err := auditLogger.LogCoordinatorStop(context.Background(), "graceful shutdown"); err != nil {
		log.Warn("failed to log coordinator stop", slog.Any("err", err))
	}

	shutdownCtx, shutdownCancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer shutdownCancel()

	grpcSrv.Stop()
	if err := apiSrv.Shutdown(shutdownCtx); err != nil {
		log.Error("HTTP server shutdown", slog.Any("err", err))
	}

	// Drain the analytics sink before closing the PostgreSQL connection.
	if analyticsSink != nil {
		analyticsSink.Stop()
		log.Info("analytics sink stopped")
	}

	// AUDIT 2026-04-11-01/M1 (fixed): drain in-flight audit writes and async
	// node persists before returning so the last-second events are not
	// lost on SIGTERM.
	jobs.Close(5 * time.Second)
	registry.Close(5 * time.Second)

	log.Info("helion-coordinator stopped")
}

// coordinatorReadiness implements api.ReadinessChecker using the real
// BadgerDB persister and node registry.
type coordinatorReadiness struct {
	db  interface{ Ping() error }
	reg interface{ Len() int }
}

func (r *coordinatorReadiness) Ping() error    { return r.db.Ping() }
func (r *coordinatorReadiness) RegistryLen() int { return r.reg.Len() }

func envOr(key, def string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return def
}

// nonEmptyOr returns v if non-empty, else def. Same shape as
// envOr but takes the string directly — used by log annotations
// that want "off" printed when an env var is unset.
func nonEmptyOr(v, def string) string {
	if v != "" {
		return v
	}
	return def
}

// hasKyberCurve reports whether a tls.Config's CurvePreferences list
// contains the hybrid ML-KEM-768 curve ID (0x6399, assigned by Go 1.23+
// for X25519Kyber768Draft00). Used by the HELION_PQC_REQUIRED startup
// check so an operator who asked for strict PQ compliance gets a clear
// failure instead of a silent plaintext-equivalent handshake when the
// Go runtime's Kyber support has been turned off by GODEBUG or build
// flag.
func hasKyberCurve(prefs []tls.CurveID) bool {
	const kyberID = tls.CurveID(0x6399)
	for _, c := range prefs {
		if c == kyberID {
			return true
		}
	}
	return false
}

func envInt(key string, def int) int {
	if v := os.Getenv(key); v != "" {
		n, err := strconv.Atoi(v)
		if err != nil {
			slog.Warn("invalid integer env var, using default",
				slog.String("key", key), slog.String("value", v), slog.Int("default", def))
			return def
		}
		return n
	}
	return def
}

// parseNodePins parses HELION_NODE_PINS into a nodeID → fingerprint map.
// Format: "nodeID1:sha256hex,nodeID2:sha256hex,...".  Whitespace around
// entries and their components is trimmed; empty entries are skipped.
//
// Each fingerprint must be exactly 64 hex characters (the output of
// cluster.CertFingerprint). Any malformed entry is a fatal configuration
// error so the operator finds out at startup rather than at 3am when a
// node fails to register.
//
// An empty or unset value returns a nil map with no error, meaning
// "no pre-configured pins — fall back to first-seen".
func parseNodePins(raw string) (map[string]string, error) {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return nil, nil
	}
	pins := make(map[string]string)
	for _, entry := range strings.Split(raw, ",") {
		entry = strings.TrimSpace(entry)
		if entry == "" {
			continue
		}
		nodeID, fp, found := strings.Cut(entry, ":")
		if !found {
			return nil, fmt.Errorf("HELION_NODE_PINS: entry %q missing ':' separator", entry)
		}
		nodeID = strings.TrimSpace(nodeID)
		fp = strings.TrimSpace(fp)
		if nodeID == "" {
			return nil, fmt.Errorf("HELION_NODE_PINS: entry %q has empty node ID", entry)
		}
		if len(fp) != 64 {
			return nil, fmt.Errorf("HELION_NODE_PINS: entry %q: fingerprint must be 64 hex chars (got %d)", entry, len(fp))
		}
		if !isLowerHex(fp) {
			return nil, fmt.Errorf("HELION_NODE_PINS: entry %q: fingerprint contains non-hex characters", entry)
		}
		pins[nodeID] = fp
	}
	if len(pins) == 0 {
		return nil, nil
	}
	return pins, nil
}

// isLowerHex reports whether s contains only lowercase hex digits 0-9 a-f.
// cluster.CertFingerprint emits lowercase via hex.EncodeToString, so the
// pinned value must use the same encoding for exact string comparison.
func isLowerHex(s string) bool {
	for _, c := range s {
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')) {
			return false
		}
	}
	return true
}
