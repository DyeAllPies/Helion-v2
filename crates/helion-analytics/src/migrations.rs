//! Embedded SQL migrations and a sequential runner for the analytics
//! PostgreSQL schema. Replaces `internal/analytics/migrations.go`.
//!
//! Migrations are embedded at compile time via `include_str!` so the
//! coordinator binary is self-contained — no external files to deploy, and
//! (unlike the Go version's `go:embed` + runtime filename parsing) the
//! up/down pairing and version order are checked by the compiler, not at
//! runtime.

use sqlx::{PgPool, Postgres, Row, Transaction};
use thiserror::Error;

/// A single numbered migration with its up and down SQL.
pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    pub up: &'static str,
    pub down: &'static str,
}

/// All known migrations, in ascending version order.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "001_create_events",
        up: include_str!("../migrations/001_create_events.up.sql"),
        down: include_str!("../migrations/001_create_events.down.sql"),
    },
    Migration {
        version: 2,
        name: "002_create_job_summary",
        up: include_str!("../migrations/002_create_job_summary.up.sql"),
        down: include_str!("../migrations/002_create_job_summary.down.sql"),
    },
    Migration {
        version: 3,
        name: "003_create_node_summary",
        up: include_str!("../migrations/003_create_node_summary.up.sql"),
        down: include_str!("../migrations/003_create_node_summary.down.sql"),
    },
    Migration {
        version: 4,
        name: "004_create_views",
        up: include_str!("../migrations/004_create_views.up.sql"),
        down: include_str!("../migrations/004_create_views.down.sql"),
    },
    Migration {
        version: 5,
        name: "005_unified_sink",
        up: include_str!("../migrations/005_unified_sink.up.sql"),
        down: include_str!("../migrations/005_unified_sink.down.sql"),
    },
    Migration {
        version: 6,
        name: "006_workflow_outcomes",
        up: include_str!("../migrations/006_workflow_outcomes.up.sql"),
        down: include_str!("../migrations/006_workflow_outcomes.down.sql"),
    },
    Migration {
        version: 7,
        name: "007_workflow_outcomes_duration",
        up: include_str!("../migrations/007_workflow_outcomes_duration.up.sql"),
        down: include_str!("../migrations/007_workflow_outcomes_duration.down.sql"),
    },
    Migration {
        version: 8,
        name: "008_job_log_run_entries",
        up: include_str!("../migrations/008_job_log_run_entries.up.sql"),
        down: include_str!("../migrations/008_job_log_run_entries.down.sql"),
    },
];

#[derive(Debug, Error)]
pub enum MigrationError {
    #[error("migration {version} ({name}) failed: {source}")]
    Apply {
        version: i32,
        name: &'static str,
        #[source]
        source: sqlx::Error,
    },
    #[error("rollback of migration {version} ({name}) failed: {source}")]
    Rollback {
        version: i32,
        name: &'static str,
        #[source]
        source: sqlx::Error,
    },
    #[error("migration {0} not found in embedded migrations")]
    NotFound(i32),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

async fn ensure_tracking_table(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        r#"
        CREATE TABLE IF NOT EXISTS schema_migrations (
            version    INT         PRIMARY KEY,
            name       TEXT        NOT NULL,
            applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
        )
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn applied_versions(pool: &PgPool) -> Result<Vec<i32>, sqlx::Error> {
    let rows = sqlx::query("SELECT version FROM schema_migrations ORDER BY version")
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().map(|r| r.get::<i32, _>("version")).collect())
}

/// Applies all pending up-migrations in order, each in its own transaction.
/// Returns the number of migrations applied.
pub async fn migrate(pool: &PgPool) -> Result<usize, MigrationError> {
    ensure_tracking_table(pool).await?;
    let applied = applied_versions(pool).await?;

    let mut count = 0;
    for m in MIGRATIONS {
        if applied.contains(&m.version) {
            continue;
        }

        tracing::info!(version = m.version, name = m.name, "applying migration");

        let mut tx: Transaction<'_, Postgres> = pool.begin().await?;
        sqlx::raw_sql(m.up)
            .execute(&mut *tx)
            .await
            .map_err(|source| MigrationError::Apply {
                version: m.version,
                name: m.name,
                source,
            })?;

        sqlx::query("INSERT INTO schema_migrations (version, name) VALUES ($1, $2)")
            .bind(m.version)
            .bind(m.name)
            .execute(&mut *tx)
            .await
            .map_err(|source| MigrationError::Apply {
                version: m.version,
                name: m.name,
                source,
            })?;

        tx.commit().await?;
        tracing::info!(version = m.version, name = m.name, "migration applied");
        count += 1;
    }

    Ok(count)
}

/// Reverts the most recently applied migration. Returns the version that
/// was rolled back, or `None` if no migrations were applied.
pub async fn rollback(pool: &PgPool) -> Result<Option<i32>, MigrationError> {
    ensure_tracking_table(pool).await?;
    let applied = applied_versions(pool).await?;

    let Some(&max_version) = applied.iter().max() else {
        tracing::info!("no migrations to roll back");
        return Ok(None);
    };

    let target = MIGRATIONS
        .iter()
        .find(|m| m.version == max_version)
        .ok_or(MigrationError::NotFound(max_version))?;

    tracing::info!(
        version = target.version,
        name = target.name,
        "rolling back migration"
    );

    let mut tx: Transaction<'_, Postgres> = pool.begin().await?;
    sqlx::raw_sql(target.down)
        .execute(&mut *tx)
        .await
        .map_err(|source| MigrationError::Rollback {
            version: target.version,
            name: target.name,
            source,
        })?;

    sqlx::query("DELETE FROM schema_migrations WHERE version = $1")
        .bind(target.version)
        .execute(&mut *tx)
        .await
        .map_err(|source| MigrationError::Rollback {
            version: target.version,
            name: target.name,
            source,
        })?;

    tx.commit().await?;
    tracing::info!(
        version = target.version,
        name = target.name,
        "migration rolled back"
    );
    Ok(Some(target.version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_ordered_and_complete() {
        for (i, m) in MIGRATIONS.iter().enumerate() {
            assert!(m.version > 0, "migration {i}: version must be positive");
            if i > 0 {
                assert!(
                    MIGRATIONS[i - 1].version < m.version,
                    "migration {i}: version {} is not greater than previous {}",
                    m.version,
                    MIGRATIONS[i - 1].version
                );
            }
            assert!(!m.name.is_empty(), "migration {i}: empty name");
            assert!(
                !m.up.is_empty(),
                "migration {} ({}): empty up SQL",
                m.version,
                m.name
            );
            assert!(
                !m.down.is_empty(),
                "migration {} ({}): empty down SQL",
                m.version,
                m.name
            );
        }
    }

    #[test]
    fn expected_versions() {
        let expected = [
            (1, "001_create_events"),
            (2, "002_create_job_summary"),
            (3, "003_create_node_summary"),
            (4, "004_create_views"),
            (5, "005_unified_sink"),
            (6, "006_workflow_outcomes"),
            (7, "007_workflow_outcomes_duration"),
            (8, "008_job_log_run_entries"),
        ];
        assert_eq!(MIGRATIONS.len(), expected.len());
        for (m, (version, name)) in MIGRATIONS.iter().zip(expected.iter()) {
            assert_eq!(m.version, *version);
            assert_eq!(m.name, *name);
        }
    }

    #[test]
    fn up_sql_contains_expected_statements() {
        let checks: &[(i32, &str)] = &[
            (1, "CREATE TABLE IF NOT EXISTS events"),
            (2, "CREATE TABLE IF NOT EXISTS job_summary"),
            (3, "CREATE TABLE IF NOT EXISTS node_summary"),
            (4, "CREATE OR REPLACE VIEW v_hourly_throughput"),
        ];
        for (version, contains) in checks {
            let m = MIGRATIONS.iter().find(|m| m.version == *version).unwrap();
            assert!(
                m.up.contains(contains),
                "migration {} ({}): up SQL does not contain {:?}",
                m.version,
                m.name,
                contains
            );
        }
    }

    #[test]
    fn down_sql_contains_drop() {
        for m in MIGRATIONS {
            assert!(
                m.down.contains("DROP"),
                "migration {} ({}): down SQL does not contain DROP",
                m.version,
                m.name
            );
        }
    }
}
