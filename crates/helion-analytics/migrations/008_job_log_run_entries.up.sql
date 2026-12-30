-- Log lines whose run is known. job_log_entries stays as it is: the Go
-- coordinator shares that table and inserts with ON CONFLICT (job_id, seq),
-- which needs the pair to stay unique.
--
-- The Go coordinator also shares schema_migrations. It has no version 8 and
-- must not reuse the number.
CREATE TABLE IF NOT EXISTS job_log_run_entries (
    occurred_at TIMESTAMPTZ NOT NULL,
    job_id      TEXT        NOT NULL,
    run_id      BIGINT      NOT NULL,
    seq         BIGINT      NOT NULL,
    data        TEXT        NOT NULL,
    PRIMARY KEY (job_id, run_id, seq)
);
CREATE INDEX IF NOT EXISTS job_log_run_entries_at_idx ON job_log_run_entries (occurred_at DESC);
