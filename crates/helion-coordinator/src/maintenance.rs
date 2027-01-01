//! `helion-coordinator analytics backfill` — one-shot maintenance
//! subcommand. Replaces `cmd/helion-coordinator/backfill.go` on the frozen
//! `v2` Go reference: dispatched from `argv` before any server/persistence
//! bring-up in [`crate::main`], and exits without falling through to
//! normal startup.
//!
//! Unlike Go's read-only BadgerDB open (chosen there because Badger's
//! normal open takes an exclusive write lock even for a read-only scan),
//! `helion_persistence::Store::open` has no read-only mode — this is fine
//! here because `redb`'s own file lock already refuses a second writer, so
//! running this subcommand against a `db_path` whose coordinator server is
//! still up fails fast with a clear lock error instead of silently
//! corrupting anything.

use std::sync::Arc;

use anyhow::{Context, Result};
use helion_audit::Logger as AuditLogger;
use helion_persistence::Store;

/// True when `argv[1..]` is `analytics backfill` (mirrors Go's
/// `isBackfillSubcommand`), so `main` can dispatch before parsing the rest
/// of its own config/env surface.
pub fn is_backfill_subcommand(argv: &[String]) -> bool {
    argv.len() >= 3 && argv[1] == "analytics" && argv[2] == "backfill"
}

/// Runs the backfill: reads every durable audit event under
/// `db_path/audit` and inserts it into the analytics PostgreSQL database
/// pointed to by `pg_dsn`, applying migrations first. Returns the number
/// of events processed.
///
/// `argv[3..]` may contain `--pg-dsn=<dsn>` / `--db-path=<path>` overrides;
/// otherwise falls back to `HELION_ANALYTICS_DSN` / `HELION_DB_PATH` (same
/// env vars and default `db_path` the server itself uses), mirroring Go's
/// flag-with-env-fallback shape.
pub async fn run(argv: &[String]) -> Result<usize> {
    let mut pg_dsn = std::env::var("HELION_ANALYTICS_DSN").ok();
    let mut db_path = std::env::var("HELION_DB_PATH")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/var/lib/helion/db".to_string());

    for arg in &argv[3..] {
        if let Some(v) = arg.strip_prefix("--pg-dsn=") {
            pg_dsn = Some(v.to_string());
        } else if let Some(v) = arg.strip_prefix("--db-path=") {
            db_path = v.to_string();
        }
    }
    let pg_dsn = pg_dsn.context(
        "analytics backfill: no Postgres DSN — set HELION_ANALYTICS_DSN or pass --pg-dsn=<dsn>",
    )?;
    // The backfill writes actor columns, so it hashes exactly as the server does.
    let pii = crate::config::analytics_pii_from_env()?;

    tracing::info!(db_path = %db_path, "analytics backfill: opening audit store");
    let db_root = std::path::Path::new(&db_path);
    let audit_store = Arc::new(Store::open(db_root.join("audit")).context("open audit store")?);
    let audit = AuditLogger::new(audit_store, None);

    tracing::info!("analytics backfill: connecting to PostgreSQL");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect(&pg_dsn)
        .await
        .context("analytics backfill: connect to PostgreSQL")?;

    let applied = helion_analytics::migrations::migrate(&pool)
        .await
        .context("analytics backfill: migrations failed")?;
    if applied > 0 {
        tracing::info!(count = applied, "analytics backfill: migrations applied");
    }

    let sink = helion_analytics::PgSink::new(pool, pii);
    let processed = helion_analytics::backfill::backfill(&audit, &sink)
        .await
        .context("analytics backfill failed")?;
    tracing::info!(events_processed = processed, "analytics backfill: complete");
    Ok(processed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn recognizes_analytics_backfill() {
        assert!(is_backfill_subcommand(&argv(&[
            "helion-coordinator",
            "analytics",
            "backfill"
        ])));
        assert!(is_backfill_subcommand(&argv(&[
            "helion-coordinator",
            "analytics",
            "backfill",
            "--pg-dsn=postgres://x",
        ])));
    }

    #[test]
    fn rejects_other_argv_shapes() {
        assert!(!is_backfill_subcommand(&argv(&["helion-coordinator"])));
        assert!(!is_backfill_subcommand(&argv(&[
            "helion-coordinator",
            "analytics"
        ])));
        assert!(!is_backfill_subcommand(&argv(&[
            "helion-coordinator",
            "other",
            "backfill"
        ])));
        assert!(!is_backfill_subcommand(&argv(&[
            "helion-coordinator",
            "analytics",
            "other"
        ])));
    }
}
