# Credits

This project's design has been informed by patterns and ideas noticed in other codebases, with permission from their authors where applicable.

## @deniseribeiro-beep

Architectural patterns referenced (general technique only, no domain-specific code copied), with her permission:

- Merkle-tree audit log integrity with daily root chaining (#52):
  `internal/audit/merkle.go`, `internal/audit/daily_root.go`;
  `crates/helion-audit/src/merkle.rs`, `crates/helion-audit/src/daily_root.rs`.
- Tiered HTTP rate limiting, a global per-client-IP limit plus a stricter
  per-client-IP limit on the WebAuthn login ceremony (#56):
  `internal/api/middleware.go`; `crates/helion-api/src/global_rate_limit.rs`,
  `crates/helion-api/src/webauthn_handlers.rs`.

Update this file whenever a feature is implemented based on an externally noticed pattern, in the same pull request as the feature.
