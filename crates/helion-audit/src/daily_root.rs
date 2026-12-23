//! Issue #52 — tamper-evident audit-log integrity.
//!
//! Once per UTC day, hash that day's audit events into a Merkle tree and
//! persist the root chained to the previous day's root
//! (`root[i].previous_root_hash == root[i-1].root`). Altering any past
//! audit event changes its leaf hash, which changes that day's root, which
//! breaks the chain link recorded in every subsequent day —
//! [`Logger::verify_root_chain`] can detect retroactive tampering without
//! re-verifying every raw event on every check.
//!
//! Roots are stored under `audit_root:<YYYY-MM-DD>` via the same store the
//! events themselves use.

use serde::{Deserialize, Serialize};
use time::macros::format_description;
use time::{Date, Duration as TimeDuration, OffsetDateTime};

use crate::error::{Error, Result};
use crate::logger::{Logger, Query};
use crate::merkle::{merkle_proof, merkle_root, sha256, verify_merkle_proof};
use crate::signing::{verify_root_signature, AuditPublicKeys};

const DAILY_ROOT_PREFIX: &str = "audit_root:";
const DAY_FORMAT: &[time::format_description::FormatItem<'static>] =
    format_description!("[year]-[month]-[day]");

fn daily_root_key(day: &str) -> Vec<u8> {
    format!("{DAILY_ROOT_PREFIX}{day}").into_bytes()
}

fn format_day(date: Date) -> String {
    date.format(DAY_FORMAT).expect("static format description")
}

fn parse_day(day: &str) -> Result<Date> {
    Date::parse(day, DAY_FORMAT).map_err(|_| Error::InvalidDate(day.to_string()))
}

/// `[start, end)` unix-nanos bounds for the UTC day `date`.
fn day_bounds_nanos(date: Date) -> (i64, i64) {
    let start = date.midnight().assume_utc();
    let end = start + TimeDuration::days(1);
    (
        start.unix_timestamp_nanos() as i64,
        end.unix_timestamp_nanos() as i64,
    )
}

/// The persisted tamper-evidence record for one UTC day.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyRoot {
    /// `YYYY-MM-DD`, UTC.
    pub date: String,
    /// Hex-encoded Merkle root over that day's events.
    pub root: String,
    /// Hex; empty for the first day in the chain.
    #[serde(default)]
    pub previous_root_hash: String,
    /// 0-based position in the chain.
    pub chain_index: usize,
    pub event_count: usize,
    /// Hybrid signature over the root; absent for unsigned roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<crate::signing::RootSignature>,
}

/// An inclusion proof that a specific event was part of the day's Merkle
/// tree at the time its root was computed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventProof {
    pub event_id: String,
    pub index: usize,
    /// Hex-encoded leaf hash.
    pub leaf: String,
    /// Hex-encoded sibling hashes, bottom-up.
    pub path: Vec<String>,
    /// Hex-encoded root the proof resolves to.
    pub root: String,
}

/// The outcome of walking the persisted root chain, optionally recomputing
/// each day's root from raw events.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChainVerifyResult {
    pub valid: bool,
    pub days_checked: usize,
    /// Date of the first break, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broken_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Roots accepted without a signature (stored before signing began).
    #[serde(default)]
    pub unsigned_days: usize,
}

fn leaves_for_day(logger: &Logger, date: Date) -> Result<(Vec<Vec<u8>>, Vec<crate::event::Event>)> {
    let (start, end) = day_bounds_nanos(date);
    let mut events = logger.query_events(Query {
        start_nanos: Some(start),
        end_nanos: Some(end),
        ..Default::default()
    })?;
    // query_events returns newest-first; the tree must be built in a stable
    // order so recompute-on-verify reproduces the same root.
    events.sort_by_key(|e| e.timestamp);

    let mut leaves = Vec::with_capacity(events.len());
    for e in &events {
        let data = serde_json::to_vec(e).map_err(Error::Encode)?;
        leaves.push(sha256(&data));
    }
    if leaves.is_empty() {
        leaves.push(sha256(format_day(date).as_bytes()));
    }
    Ok((leaves, events))
}

impl Logger {
    /// Builds and persists the Merkle root for all audit events timestamped
    /// within UTC day `date`, chaining it to the most recently persisted
    /// earlier day's root. A day with zero events still gets a root (over a
    /// single empty-string leaf) so the chain has no gaps to silently skip
    /// when verifying.
    ///
    /// Calling this again for a day that already has a persisted root
    /// recomputes and overwrites it — [`Logger::verify_root_chain`]'s
    /// recompute mode uses this to detect tampering with raw events after
    /// the fact.
    pub fn compute_daily_root(&self, date: OffsetDateTime) -> Result<DailyRoot> {
        let day = date.date();
        let (leaves, events) = leaves_for_day(self, day)?;
        let root = merkle_root(&leaves)?;
        let (prev_hash, chain_index) = self.latest_root_before(&format_day(day))?;

        let mut dr = DailyRoot {
            date: format_day(day),
            root: hex::encode(root),
            previous_root_hash: prev_hash,
            chain_index,
            event_count: events.len(),
            signature: None,
        };
        if let Some(s) = self.signer() {
            dr.signature = Some(s.sign_root(&dr)?);
        }
        let data = serde_json::to_vec(&dr).map_err(Error::Encode)?;
        self.store().put_raw(&daily_root_key(&dr.date), &data)?;
        Ok(dr)
    }

    /// Returns the root hash + chain index to chain a new root for `day`
    /// onto: the most recent existing root strictly before `day`, or
    /// `("", 0)` if none exists yet (`day` is the first link in the chain).
    fn latest_root_before(&self, day: &str) -> Result<(String, usize)> {
        let raw = self.store().scan_raw(DAILY_ROOT_PREFIX.as_bytes(), 0)?;
        let latest = raw
            .iter()
            .filter_map(|data| serde_json::from_slice::<DailyRoot>(data).ok())
            .filter(|dr| dr.date.as_str() < day)
            .max_by(|a, b| a.date.cmp(&b.date));
        Ok(match latest {
            Some(dr) => (dr.root, dr.chain_index + 1),
            None => (String::new(), 0),
        })
    }

    /// Every persisted daily root, oldest first.
    pub fn all_daily_roots(&self) -> Result<Vec<DailyRoot>> {
        let raw = self.store().scan_raw(DAILY_ROOT_PREFIX.as_bytes(), 0)?;
        let mut roots: Vec<DailyRoot> = raw
            .iter()
            .filter_map(|data| serde_json::from_slice::<DailyRoot>(data).ok())
            .collect();
        roots.sort_by(|a, b| a.date.cmp(&b.date));
        Ok(roots)
    }

    /// Confirms `previous_root_hash[i] == root[i-1]` across all persisted
    /// daily roots. When `recompute` is true, also rebuilds each day's root
    /// from its raw events and checks that the rebuilt root still matches the
    /// persisted one — catching tampering with historical audit rows, not
    /// just a broken chain link.
    pub fn verify_root_chain(&self, recompute: bool) -> Result<ChainVerifyResult> {
        let roots = self.all_daily_roots()?;
        let mut res = ChainVerifyResult {
            valid: true,
            ..Default::default()
        };
        let mut prev_root = String::new();
        for dr in &roots {
            if dr.previous_root_hash != prev_root {
                res.valid = false;
                res.broken_at = Some(dr.date.clone());
                res.reason = Some("previous_root_hash does not match prior day's root".to_string());
                return Ok(res);
            }
            if recompute {
                let date = parse_day(&dr.date)?;
                let rebuilt = self.rebuild_root(date)?;
                if rebuilt != dr.root {
                    res.valid = false;
                    res.broken_at = Some(dr.date.clone());
                    res.reason = Some(
                        "recomputed root does not match persisted root (events tampered with)"
                            .to_string(),
                    );
                    return Ok(res);
                }
            }
            res.days_checked += 1;
            prev_root = dr.root.clone();
        }
        Ok(res)
    }

    /// Verifies the hash chain, then every root's hybrid signature against
    /// `keys`. An unsigned root is accepted only before the first signed root
    /// and only when `require_signed` is false. Persists nothing.
    pub fn verify_signed_roots(
        &self,
        keys: &AuditPublicKeys,
        require_signed: bool,
    ) -> Result<ChainVerifyResult> {
        let mut res = self.verify_root_chain(false)?;
        if !res.valid {
            return Ok(res);
        }
        res.days_checked = 0;
        let mut signed_seen = false;
        for dr in &self.all_daily_roots()? {
            if dr.signature.is_some() {
                if let Err(e) = verify_root_signature(dr, keys) {
                    res.valid = false;
                    res.broken_at = Some(dr.date.clone());
                    res.reason = Some(format!("signature does not verify: {e}"));
                    return Ok(res);
                }
                signed_seen = true;
            } else {
                if require_signed || signed_seen {
                    res.valid = false;
                    res.broken_at = Some(dr.date.clone());
                    res.reason = Some(if require_signed {
                        "unsigned root, signatures required".to_string()
                    } else {
                        "unsigned root after signing began".to_string()
                    });
                    return Ok(res);
                }
                res.unsigned_days += 1;
            }
            res.days_checked += 1;
        }
        Ok(res)
    }

    /// Recomputes a day's Merkle root from its current raw events WITHOUT
    /// persisting it — used by [`Logger::verify_root_chain`]'s recompute mode
    /// so a verify call never mutates stored state.
    fn rebuild_root(&self, date: Date) -> Result<String> {
        let (leaves, _) = leaves_for_day(self, date)?;
        Ok(hex::encode(merkle_root(&leaves)?))
    }

    /// Builds an inclusion proof for `event_id` against the current raw
    /// events of the UTC day `date` falls on. Pair with the persisted
    /// [`DailyRoot`] for that day ([`Logger::all_daily_roots`]) and
    /// [`verify_event_proof`] to confirm the event was included in that
    /// day's chained root without trusting the audit store's current
    /// contents alone.
    pub fn get_event_proof(&self, date: OffsetDateTime, event_id: &str) -> Result<EventProof> {
        let day = date.date();
        let (leaves, events) = leaves_for_day(self, day)?;
        let index = events
            .iter()
            .position(|e| e.id == event_id)
            .ok_or_else(|| Error::EventNotFound(event_id.to_string(), format_day(day)))?;

        let proof = merkle_proof(&leaves, index)?;
        let root = merkle_root(&leaves)?;
        Ok(EventProof {
            event_id: event_id.to_string(),
            index,
            leaf: hex::encode(&leaves[index]),
            path: proof.iter().map(hex::encode).collect(),
            root: hex::encode(root),
        })
    }
}

/// Recomputes the root from `proof` and reports whether it matches
/// `expected_root_hex` (typically the persisted [`DailyRoot::root`] for that
/// event's day).
pub fn verify_event_proof(proof: &EventProof, expected_root_hex: &str) -> Result<bool> {
    let leaf = hex::decode(&proof.leaf)?;
    let path: Vec<Vec<u8>> = proof
        .path
        .iter()
        .map(hex::decode)
        .collect::<std::result::Result<_, _>>()?;
    let expected_root = hex::decode(expected_root_hex)?;
    Ok(verify_merkle_proof(
        &leaf,
        &path,
        proof.index,
        &expected_root,
    ))
}

/// Computes and persists yesterday's daily root once per day (first at the
/// next UTC midnight, then every 24h) until `shutdown` resolves. Yesterday
/// rather than "today so far" so the root covers a day's events in full
/// instead of racing new writes still landing under today's date.
pub async fn run_daily_root_loop(
    logger: &Logger,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
) {
    loop {
        let now = OffsetDateTime::now_utc();
        let next_midnight = (now.date() + TimeDuration::days(1)).midnight().assume_utc();
        let until_midnight = (next_midnight - now).unsigned_abs();

        tokio::select! {
            _ = tokio::time::sleep(until_midnight) => {
                let yesterday = OffsetDateTime::now_utc() - TimeDuration::days(1);
                match logger.compute_daily_root(yesterday) {
                    Ok(dr) => tracing::info!(
                        date = %dr.date,
                        event_count = dr.event_count,
                        chain_index = dr.chain_index,
                        "audit daily root computed"
                    ),
                    Err(err) => tracing::error!(error = %err, "audit daily root computation failed"),
                }
            }
            _ = &mut shutdown => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use helion_persistence::Store;
    use time::macros::date;

    use super::*;

    fn open_temp() -> (tempfile::TempDir, Logger) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(dir.path().join("db")).expect("open"));
        (dir, Logger::new(store, None))
    }

    #[test]
    fn day_with_zero_events_still_gets_a_root() {
        let (_dir, logger) = open_temp();
        let day = date!(2026 - 1 - 5).midnight().assume_utc();

        let dr = logger.compute_daily_root(day).unwrap();
        assert_eq!(dr.event_count, 0);
        assert_eq!(dr.previous_root_hash, "");
        assert_eq!(dr.chain_index, 0);
        assert!(!dr.root.is_empty());
    }

    #[test]
    fn second_day_chains_to_first_days_root() {
        let (_dir, logger) = open_temp();
        let day1 = date!(2026 - 1 - 5).midnight().assume_utc();
        let day2 = date!(2026 - 1 - 6).midnight().assume_utc();

        let dr1 = logger.compute_daily_root(day1).unwrap();
        let dr2 = logger.compute_daily_root(day2).unwrap();

        assert_eq!(dr2.previous_root_hash, dr1.root);
        assert_eq!(dr2.chain_index, dr1.chain_index + 1);
    }

    #[test]
    fn verify_root_chain_passes_for_an_untampered_chain() {
        let (_dir, logger) = open_temp();
        let day1 = date!(2026 - 1 - 5).midnight().assume_utc();
        let day2 = date!(2026 - 1 - 6).midnight().assume_utc();
        logger.compute_daily_root(day1).unwrap();
        logger.compute_daily_root(day2).unwrap();

        let result = logger.verify_root_chain(false).unwrap();
        assert!(result.valid);
        assert_eq!(result.days_checked, 2);
    }

    #[test]
    fn verify_root_chain_detects_broken_link() {
        let (_dir, logger) = open_temp();
        let day1 = date!(2026 - 1 - 5).midnight().assume_utc();
        let day2 = date!(2026 - 1 - 6).midnight().assume_utc();
        logger.compute_daily_root(day1).unwrap();
        let dr2 = logger.compute_daily_root(day2).unwrap();

        // Corrupt the persisted day-2 root's chain link directly.
        let mut tampered = dr2.clone();
        tampered.previous_root_hash = "deadbeef".to_string();
        let data = serde_json::to_vec(&tampered).unwrap();
        logger
            .store()
            .put_raw(&daily_root_key(&tampered.date), &data)
            .unwrap();

        let result = logger.verify_root_chain(false).unwrap();
        assert!(!result.valid);
        assert_eq!(result.broken_at, Some(tampered.date));
    }

    #[test]
    fn verify_root_chain_recompute_detects_event_tampering() {
        let (_dir, logger) = open_temp();
        let day = OffsetDateTime::now_utc();
        logger.log_job_submit("actor", "job-1", "cmd").unwrap();
        logger.compute_daily_root(day).unwrap();

        // Mutate the stored event directly so the persisted root no longer
        // matches what recompute rebuilds from raw events.
        let raw = logger
            .store()
            .scan_raw(helion_persistence::PREFIX_AUDIT.as_bytes(), 0)
            .unwrap();
        let mut event: crate::event::Event = serde_json::from_slice(&raw[0]).unwrap();
        event.actor = "tampered".to_string();
        let key = helion_persistence::audit_key(event.timestamp, &event.id);
        logger
            .store()
            .put_raw(&key, &serde_json::to_vec(&event).unwrap())
            .unwrap();

        let result = logger.verify_root_chain(true).unwrap();
        assert!(!result.valid);
        assert!(result.reason.unwrap().contains("tampered"));
    }

    #[test]
    fn event_proof_round_trips_against_daily_root() {
        let (_dir, logger) = open_temp();
        let day = OffsetDateTime::now_utc();
        let event = logger.log_job_submit("actor", "job-1", "cmd").unwrap();
        let dr = logger.compute_daily_root(day).unwrap();

        let proof = logger.get_event_proof(day, &event.id).unwrap();
        assert!(verify_event_proof(&proof, &dr.root).unwrap());
        assert!(!verify_event_proof(&proof, "00").unwrap_or(false));
    }

    #[test]
    fn get_event_proof_errors_for_unknown_event_id() {
        let (_dir, logger) = open_temp();
        let day = date!(2026 - 1 - 5).midnight().assume_utc();
        let err = logger.get_event_proof(day, "no-such-id").unwrap_err();
        assert!(matches!(err, Error::EventNotFound(..)));
    }

    #[test]
    fn format_and_parse_day_round_trip() {
        let day = date!(2026 - 1 - 5);
        assert_eq!(format_day(day), "2026-01-05");
        assert_eq!(parse_day("2026-01-05").unwrap(), day);
    }
}
