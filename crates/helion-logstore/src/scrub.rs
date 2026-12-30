//! Feature 29 — stdout/stderr secret scrubbing on the write path.
//! Replaces `internal/logstore/scrub.go`.
//!
//! Feature 26 redacts secret env VALUES on every coordinator REST
//! response; this closes a second vector — a job that prints its own
//! secret env var to stdout writes plaintext into the log store. Every
//! occurrence of a known secret value is replaced with `[REDACTED]`
//! before the chunk is persisted.
//!
//! Threat model: catches accidental leaks (debug prints, echoed auth
//! headers). Does NOT catch a malicious job script that mutates the
//! value before printing (base64, splitting across chunks) — that is
//! operator-level trust the coordinator does not claim to sandbox
//! against. A secret split across two write chunks also isn't caught
//! here; the response-path redactor at `GET /jobs/{id}/logs` gives a
//! second chance by concatenating entries first.

use crate::error::Result;
use crate::reconciler::LogEntryKey;
use crate::store::{LogEntry, LogStore, Reconcilable};

/// Replacement text for every matched secret value.
pub const REDACTED_SENTINEL: &str = "[REDACTED]";

/// Replaces every occurrence of every non-empty value in `secrets` with
/// [`REDACTED_SENTINEL`]. Pure — no I/O, no locking.
///
/// Empty-string secrets are skipped: `str::replace` with an empty
/// pattern matches every byte position, which would blow up the chunk
/// and DoS the write path.
///
/// Loop order is stable (iteration over `secrets`) so a secret that is a
/// substring of another produces deterministic output — the first
/// matching rule wins on the overlap.
pub fn scrub(chunk: &str, secrets: &[String]) -> String {
    if chunk.is_empty() || secrets.is_empty() {
        return chunk.to_string();
    }
    let mut out = chunk.to_string();
    for v in secrets {
        if v.is_empty() || !out.contains(v.as_str()) {
            continue;
        }
        out = out.replace(v.as_str(), REDACTED_SENTINEL);
    }
    out
}

/// Resolves a job ID to the secret values that should be scrubbed from
/// its log chunks. `None` (or an empty vec) means "don't scrub" —
/// fail-open, since we prefer not dropping logs over a perfect redact.
pub trait SecretsLookup: Send + Sync {
    fn secrets_for(&self, job_id: &str) -> Option<Vec<String>>;
}

/// Decorates a [`LogStore`] and scrubs every [`LogStore::append`] chunk
/// before delegating to the inner store. Reads pass through unchanged —
/// the response-path redactor handles the GET side.
///
/// Zero-cost when the job has no secrets: the lookup short-circuits and
/// the chunk is written verbatim.
pub struct ScrubbingStore<S: LogStore, L: SecretsLookup> {
    inner: S,
    lookup: L,
}

impl<S: LogStore, L: SecretsLookup> ScrubbingStore<S, L> {
    pub fn new(inner: S, lookup: L) -> Self {
        Self { inner, lookup }
    }
}

impl<S: LogStore, L: SecretsLookup> LogStore for ScrubbingStore<S, L> {
    fn append(&self, mut entry: LogEntry) -> Result<()> {
        if let Some(secrets) = self.lookup.secrets_for(&entry.job_id) {
            if !secrets.is_empty() {
                entry.data = scrub(&entry.data, &secrets);
            }
        }
        self.inner.append(entry)
    }

    fn get(&self, job_id: &str) -> Result<Vec<LogEntry>> {
        self.inner.get(job_id)
    }
}

/// Forwards reconciliation to the inner store when it supports it —
/// needed so the reconciler loop keeps freeing entries when the
/// decorator sits in the middle of the store chain.
impl<S: Reconcilable, L: SecretsLookup> Reconcilable for ScrubbingStore<S, L> {
    fn reconcile_confirmed(
        &self,
        min_age_nanos: i64,
        confirmed_fn: &dyn Fn(&LogEntryKey) -> Result<bool>,
    ) -> Result<(usize, usize)> {
        self.inner.reconcile_confirmed(min_age_nanos, confirmed_fn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemLogStore;

    #[test]
    fn single_value_replaced_once() {
        let got = scrub("token=hf_sekret blah\n", &["hf_sekret".to_string()]);
        assert_eq!(got, "token=[REDACTED] blah\n");
    }

    #[test]
    fn multiple_values_all_replaced() {
        let got = scrub(
            "aws=AKIA1234 hf=hf_sekret dupe=hf_sekret",
            &["hf_sekret".to_string(), "AKIA1234".to_string()],
        );
        assert!(!got.contains("hf_sekret"));
        assert!(!got.contains("AKIA1234"));
        assert_eq!(got.matches(REDACTED_SENTINEL).count(), 3);
    }

    #[test]
    fn value_not_present_no_mutation() {
        let chunk = "regular output line";
        assert_eq!(scrub(chunk, &["never_printed".to_string()]), chunk);
    }

    #[test]
    fn empty_value_ignored_not_dos() {
        // A zero-length secret would match every position with a naive
        // replace, blowing up the chunk.
        let chunk = "short output";
        let got = scrub(chunk, &["".to_string(), "never_printed".to_string()]);
        assert_eq!(got, chunk);
    }

    #[test]
    fn empty_chunk_no_panic() {
        assert_eq!(scrub("", &["hf_sekret".to_string()]), "");
    }

    #[test]
    fn empty_secrets_pass_through() {
        assert_eq!(scrub("anything", &[]), "anything");
    }

    #[test]
    fn idempotent() {
        let once = scrub("token=hf_sekret", &["hf_sekret".to_string()]);
        let twice = scrub(&once, &["hf_sekret".to_string()]);
        assert_eq!(once, twice);
    }

    struct StaticLookup(Option<Vec<String>>);
    impl SecretsLookup for StaticLookup {
        fn secrets_for(&self, _job_id: &str) -> Option<Vec<String>> {
            self.0.clone()
        }
    }

    fn entry(job_id: &str, data: &str) -> LogEntry {
        LogEntry {
            job_id: job_id.to_string(),
            seq: 1,
            data: data.to_string(),
            timestamp: crate::store::now_nanos(),
            run_id: 0,
        }
    }

    #[test]
    fn decorator_scrubs_before_append() {
        let store = ScrubbingStore::new(
            MemLogStore::new(),
            StaticLookup(Some(vec!["hf_sekret".to_string()])),
        );
        store.append(entry("j1", "token=hf_sekret")).unwrap();
        let entries = store.get("j1").unwrap();
        assert_eq!(entries[0].data, "token=[REDACTED]");
    }

    #[test]
    fn decorator_passes_through_when_no_secrets_declared() {
        let store = ScrubbingStore::new(MemLogStore::new(), StaticLookup(None));
        store.append(entry("j1", "token=hf_sekret")).unwrap();
        let entries = store.get("j1").unwrap();
        assert_eq!(entries[0].data, "token=hf_sekret");
    }

    #[test]
    fn decorator_get_passes_through_unchanged() {
        let store = ScrubbingStore::new(
            MemLogStore::new(),
            StaticLookup(Some(vec!["x".to_string()])),
        );
        store.append(entry("j1", "no secret here")).unwrap();
        assert_eq!(store.get("j1").unwrap()[0].data, "no secret here");
    }
}
