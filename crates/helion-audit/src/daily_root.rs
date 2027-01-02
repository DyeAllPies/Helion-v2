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

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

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

/// How long after midnight a day is read. An event stamped just before midnight
/// can commit after it, and one left out of the root would make verification
/// report that day for ever.
const SETTLE_DELAY: TimeDuration = TimeDuration::seconds(60);
/// A root written more than this after its day ended is marked late.
const ON_TIME_LIMIT: TimeDuration = TimeDuration::seconds(120);
/// How soon a failed pass is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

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
    /// Unix nanos at which a late root was written; the day's events were open
    /// to change until then. `None` for a root written on time and for roots
    /// stored before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_written_at: Option<i64>,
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

/// The outcome of [`Logger::verify_audit_log`]: every check made per day.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AuditVerifyReport {
    pub valid: bool,
    /// Date of the first failing root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broken_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Roots that passed, expired days included.
    pub days_checked: usize,
    /// Days whose events could not be checked because some may have expired.
    pub expired_days: Vec<String>,
    /// Past days that have events but no root, so nothing covers them: today's
    /// run has not made it yet, or the day is older than the newest root and so
    /// is never filled.
    pub days_without_root: Vec<String>,
    /// Days whose root was written late; their events were open to change until
    /// then. Listed, not a failure.
    pub late_days: Vec<String>,
    /// Roots accepted without a signature.
    pub unsigned_days: usize,
    pub signatures_checked: bool,
    pub signatures_required: bool,
    /// Date of the newest persisted root.
    pub last_root: Option<String>,
}

impl AuditVerifyReport {
    fn broken(mut self, date: &str, reason: String) -> Self {
        self.valid = false;
        self.broken_at = Some(date.to_string());
        self.reason = Some(reason);
        self
    }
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
        self.compute_daily_root_at(date, OffsetDateTime::now_utc())
    }

    /// [`Logger::compute_daily_root`] with the write time given, which decides
    /// whether the root is marked late.
    fn compute_daily_root_at(
        &self,
        date: OffsetDateTime,
        written_at: OffsetDateTime,
    ) -> Result<DailyRoot> {
        let day = date.date();
        let (leaves, events) = leaves_for_day(self, day)?;
        let root = merkle_root(&leaves)?;
        let (prev_hash, chain_index) = self.latest_root_before(&format_day(day))?;

        let written_at = written_at.unix_timestamp_nanos() as i64;
        let on_time_until = day_bounds_nanos(day)
            .1
            .saturating_add(ON_TIME_LIMIT.whole_nanoseconds() as i64);

        let mut dr = DailyRoot {
            date: format_day(day),
            root: hex::encode(root),
            previous_root_hash: prev_hash,
            chain_index,
            event_count: events.len(),
            signature: None,
            // Set before signing, so the signature covers the mark.
            late_written_at: (written_at > on_time_until).then_some(written_at),
        };
        if let Some(s) = self.signer() {
            dr.signature = Some(s.sign_root(&dr)?);
        }
        let data = serde_json::to_vec(&dr).map_err(Error::Encode)?;
        self.store().put_raw(&daily_root_key(&dr.date), &data)?;
        Ok(dr)
    }

    /// Writes the missing roots of closed days newer than the newest persisted
    /// root, oldest first, and returns them. With no root at all, every closed
    /// day with events is filled.
    ///
    /// A day older than the newest root is left without one: inserting it would
    /// break the next root's chain link unless later roots were rewritten. For
    /// the same reason the first failure ends the pass, since writing a later
    /// day would lock the failed one out. An existing record is never
    /// overwritten, even one that does not decode.
    pub fn write_missing_daily_roots(&self, now: OffsetDateTime) -> Result<Vec<DailyRoot>> {
        // A day still settling, and today, are not touched.
        let last_closed = format_day((now - SETTLE_DELAY).date() - TimeDuration::days(1));
        let newest = self.all_daily_roots()?.pop().map(|dr| dr.date);

        let mut candidates = self.event_days()?;
        // Yesterday gets a root even with no events.
        candidates.insert(last_closed.clone());

        let mut missing = Vec::new();
        for day in candidates.into_iter().filter(|day| *day <= last_closed) {
            match self.store().get_raw(&daily_root_key(&day)) {
                Ok(_) => {}
                Err(helion_persistence::Error::NotFound) => missing.push(day),
                Err(e) => return Err(e.into()),
            }
        }
        let (passed_over, to_write): (Vec<String>, Vec<String>) = missing
            .into_iter()
            .partition(|day| newest.as_ref().is_some_and(|newest| day <= newest));
        if let Some(oldest) = passed_over.first() {
            tracing::warn!(
                count = passed_over.len(),
                oldest = %oldest,
                "audit days older than the newest root have no root and are not filled"
            );
        }

        let mut written = Vec::with_capacity(to_write.len());
        for day in to_write {
            let date = parse_day(&day)?.midnight().assume_utc();
            let dr = self.compute_daily_root_at(date, now)?;
            tracing::info!(
                date = %dr.date,
                event_count = dr.event_count,
                chain_index = dr.chain_index,
                late = dr.late_written_at.is_some(),
                "audit daily root computed"
            );
            written.push(dr);
        }
        Ok(written)
    }

    /// Every UTC day that has at least one stored audit event.
    fn event_days(&self) -> Result<BTreeSet<String>> {
        let mut days = BTreeSet::new();
        self.store()
            .scan_raw_rev(helion_persistence::PREFIX_AUDIT.as_bytes(), |data| {
                // Undecodable rows are skipped, as `verify_audit_log` does.
                let Ok(event) = serde_json::from_slice::<crate::event::Event>(data) else {
                    return true;
                };
                if let Ok(at) =
                    OffsetDateTime::from_unix_timestamp_nanos(i128::from(event.timestamp))
                {
                    days.insert(format_day(at.date()));
                }
                true
            })?;
        Ok(days)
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

    /// Checks every persisted daily root, oldest first: the chain link, the
    /// signature (when a signer is set) and the root rebuilt from the stored
    /// events. Stops at the first failure. Persists nothing.
    ///
    /// `allow_unsigned` accepts unsigned roots before the first signed one,
    /// for a log that began before signing did.
    ///
    /// The TTL an event was written with is not recorded, so whether a day's
    /// events have expired is decided from the current TTL. After the TTL is
    /// raised or set to 0, days that expired under the old value can therefore
    /// read as mismatched.
    pub fn verify_audit_log(&self, allow_unsigned: bool) -> Result<AuditVerifyReport> {
        let keys = self.signer().map(|s| s.public_keys());
        let mut report = AuditVerifyReport {
            signatures_checked: keys.is_some(),
            signatures_required: keys.is_some() && !allow_unsigned,
            ..Default::default()
        };

        // Read first, so every event a root counted is already committed when the scan starts.
        let roots = self.all_daily_roots()?;

        // One pass over the log: per UTC day, each event's timestamp and leaf.
        let mut days: BTreeMap<String, Vec<(i64, Vec<u8>)>> = BTreeMap::new();
        let mut encode_error = None;
        self.store()
            .scan_raw_rev(helion_persistence::PREFIX_AUDIT.as_bytes(), |data| {
                let Ok(event) = serde_json::from_slice::<crate::event::Event>(data) else {
                    return true;
                };
                let Ok(at) = OffsetDateTime::from_unix_timestamp_nanos(i128::from(event.timestamp))
                else {
                    return true;
                };
                match serde_json::to_vec(&event) {
                    Ok(bytes) => {
                        days.entry(format_day(at.date()))
                            .or_default()
                            .push((event.timestamp, sha256(&bytes)));
                        true
                    }
                    Err(e) => {
                        encode_error = Some(e);
                        false
                    }
                }
            })?;
        if let Some(e) = encode_error {
            return Err(Error::Encode(e));
        }
        // The same order as `leaves_for_day`: newest first, then a stable sort.
        for events in days.values_mut() {
            events.sort_by_key(|(timestamp, _)| *timestamp);
        }
        // Taken after the scan, so an event that expired during it counts as expired.
        let now = crate::logger::now_nanos();

        report.last_root = roots.last().map(|dr| dr.date.clone());

        let today = format_day(
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(now))
                .expect("i64 nanos are in range")
                .date(),
        );
        let rooted: HashSet<&str> = roots.iter().map(|dr| dr.date.as_str()).collect();
        report.days_without_root = days
            .keys()
            .filter(|day| **day < today && !rooted.contains(day.as_str()))
            .cloned()
            .collect();

        report.late_days = roots
            .iter()
            .filter(|dr| dr.late_written_at.is_some())
            .map(|dr| dr.date.clone())
            .collect();

        let mut prev_root = String::new();
        let mut signed_seen = false;
        for dr in &roots {
            if dr.previous_root_hash != prev_root {
                return Ok(report.broken(
                    &dr.date,
                    "previous_root_hash does not match prior day's root \
                     (a root is missing or was changed)"
                        .to_string(),
                ));
            }
            match keys {
                Some(keys) if dr.signature.is_some() => {
                    if let Err(e) = verify_root_signature(dr, keys) {
                        return Ok(
                            report.broken(&dr.date, format!("signature does not verify: {e}"))
                        );
                    }
                    signed_seen = true;
                }
                Some(_) if report.signatures_required => {
                    return Ok(
                        report.broken(&dr.date, "unsigned root, signatures required".to_string())
                    );
                }
                Some(_) if signed_seen => {
                    return Ok(
                        report.broken(&dr.date, "unsigned root after signing began".to_string())
                    );
                }
                _ => {
                    if dr.signature.is_none() {
                        report.unsigned_days += 1;
                    }
                }
            }
            let Ok(date) = parse_day(&dr.date) else {
                return Ok(report.broken(&dr.date, "root has an invalid date".to_string()));
            };

            let day = format_day(date);
            let mut leaves: Vec<Vec<u8>> = days
                .get(&day)
                .map(|events| events.iter().map(|(_, leaf)| leaf.clone()).collect())
                .unwrap_or_default();
            let stored = leaves.len();
            if leaves.is_empty() {
                leaves.push(sha256(day.as_bytes()));
            }
            // The count is compared too: `merkle_root` repeats the last node of an odd layer,
            // so a copy of the last event can give the same root.
            if stored != dr.event_count || hex::encode(merkle_root(&leaves)?) != dr.root {
                // Fewer events than the root counted, on a day old enough for one to expire.
                let may_have_expired = stored < dr.event_count
                    && self.ttl().is_some_and(|ttl| {
                        let ttl = i64::try_from(ttl.as_nanos()).unwrap_or(i64::MAX);
                        day_bounds_nanos(date).0.saturating_add(ttl) <= now
                    });
                if !may_have_expired {
                    return Ok(report.broken(
                        &dr.date,
                        format!(
                            "events do not match the root ({stored} stored, root counted {})",
                            dr.event_count
                        ),
                    ));
                }
                report.expired_days.push(dr.date.clone());
            }

            report.days_checked += 1;
            prev_root = dr.root.clone();
        }
        report.valid = true;
        Ok(report)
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

/// The next instant of the form midnight + [`SETTLE_DELAY`] strictly after `now`.
fn next_run_after(now: OffsetDateTime) -> OffsetDateTime {
    let today = now.date().midnight().assume_utc() + SETTLE_DELAY;
    if now < today {
        today
    } else {
        today + TimeDuration::days(1)
    }
}

/// How long the loop sleeps after a pass that ended at `now`.
fn wait_after(now: OffsetDateTime, failed: bool) -> Duration {
    let mut wait = (next_run_after(now) - now).unsigned_abs();
    if failed {
        wait = wait.min(RETRY_AFTER);
    }
    wait
}

/// Writes the missing daily roots at start, then [`SETTLE_DELAY`] after each UTC
/// midnight, until `shutdown` resolves. The start-up pass catches up days the
/// coordinator was not running to close. Days are filled oldest first, and only
/// those newer than the newest root (see
/// [`Logger::write_missing_daily_roots`]). A failed pass is retried after
/// [`RETRY_AFTER`], or at the next scheduled run if that is sooner. Each pass
/// reads the whole audit log, so it runs on a blocking thread.
pub async fn run_daily_root_loop(
    logger: &Arc<Logger>,
    shutdown: tokio::sync::oneshot::Receiver<()>,
) {
    let logger = Arc::clone(logger);
    let pass = move || {
        logger
            .write_missing_daily_roots(OffsetDateTime::now_utc())
            .map(drop)
    };
    run_passes(pass, shutdown).await;
}

/// The schedule of [`run_daily_root_loop`] around any `pass`. `shutdown` also
/// ends the wait for a pass in progress; that pass is left to finish on its
/// blocking thread.
async fn run_passes<F>(pass: F, mut shutdown: tokio::sync::oneshot::Receiver<()>)
where
    F: Fn() -> Result<()> + Send + Sync + 'static,
{
    let pass = Arc::new(pass);
    loop {
        let run = Arc::clone(&pass);
        let task = tokio::task::spawn_blocking(move || run());
        let joined = tokio::select! {
            joined = task => joined,
            _ = &mut shutdown => return,
        };
        let failed = match joined {
            Ok(Ok(())) => false,
            Ok(Err(err)) => {
                tracing::error!(error = %err, "audit daily root computation failed");
                true
            }
            Err(err) => {
                tracing::error!(error = %err, "audit daily root computation failed");
                true
            }
        };

        tokio::select! {
            _ = tokio::time::sleep(wait_after(OffsetDateTime::now_utc(), failed)) => {}
            _ = &mut shutdown => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use helion_persistence::Store;
    use helion_pqcrypto::paramset::PqcDsa;
    use time::macros::{date, datetime};

    use crate::event::Event;
    use crate::event_type::EventType;
    use crate::signing::AuditSigner;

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

    /// Stores an event stamped `at`, under the key the logger would give it.
    fn put_event(logger: &Logger, at: OffsetDateTime, id: &str) -> Event {
        let event = Event {
            id: id.to_string(),
            timestamp: at.unix_timestamp_nanos() as i64,
            event_type: EventType::JobSubmit,
            actor: "actor".to_string(),
            principal: None,
            principal_kind: None,
            details: serde_json::Value::Null,
        };
        store_event(logger, &event);
        event
    }

    fn store_event(logger: &Logger, event: &Event) {
        let key = helion_persistence::audit_key(event.timestamp, &event.id);
        logger
            .store()
            .put_raw(&key, &serde_json::to_vec(event).unwrap())
            .unwrap();
    }

    fn delete_event(logger: &Logger, event: &Event) {
        let key = helion_persistence::audit_key(event.timestamp, &event.id);
        logger.store().delete(&key).unwrap();
    }

    fn dates(roots: &[DailyRoot]) -> Vec<&str> {
        roots.iter().map(|dr| dr.date.as_str()).collect()
    }

    /// Three events on each of 2026-01-05, -06 and -07, with the three roots
    /// written on the 8th. Returns the events day by day.
    fn three_rooted_days(logger: &Logger) -> Vec<Vec<Event>> {
        let events = [5, 6, 7]
            .into_iter()
            .map(|d| {
                let midnight = date!(2026 - 1 - 1)
                    .replace_day(d)
                    .unwrap()
                    .midnight()
                    .assume_utc();
                (1..=3)
                    .map(|h| {
                        put_event(
                            logger,
                            midnight + TimeDuration::hours(h),
                            &format!("{d}-{h}"),
                        )
                    })
                    .collect()
            })
            .collect();
        let written = logger
            .write_missing_daily_roots(datetime!(2026-01-08 12:00 UTC))
            .unwrap();
        assert_eq!(dates(&written), ["2026-01-05", "2026-01-06", "2026-01-07"]);
        events
    }

    #[test]
    fn missed_days_are_filled_oldest_first_and_marked_late() {
        let (_dir, logger) = open_temp();
        for at in [
            datetime!(2026-01-05 10:00 UTC),
            datetime!(2026-01-06 10:00 UTC),
            datetime!(2026-01-07 10:00 UTC),
        ] {
            put_event(&logger, at, &at.day().to_string());
        }
        let now = datetime!(2026-01-09 12:00 UTC);

        logger.write_missing_daily_roots(now).unwrap();

        let roots = logger.all_daily_roots().unwrap();
        assert_eq!(
            dates(&roots),
            ["2026-01-05", "2026-01-06", "2026-01-07", "2026-01-08"]
        );
        let indexes: Vec<usize> = roots.iter().map(|dr| dr.chain_index).collect();
        assert_eq!(indexes, [0, 1, 2, 3]);
        let late = Some(now.unix_timestamp_nanos() as i64);
        assert!(roots.iter().all(|dr| dr.late_written_at == late));
        assert!(logger.verify_root_chain(true).unwrap().valid);
    }

    #[test]
    fn day_older_than_the_newest_root_is_not_filled() {
        let (_dir, logger) = open_temp();
        put_event(&logger, datetime!(2026-01-05 10:00 UTC), "a");
        put_event(&logger, datetime!(2026-01-06 10:00 UTC), "b");
        logger
            .compute_daily_root(datetime!(2026-01-06 00:00 UTC))
            .unwrap();
        let key = daily_root_key("2026-01-06");
        let before = logger.store().get_raw(&key).unwrap();

        let written = logger
            .write_missing_daily_roots(datetime!(2026-01-08 12:00 UTC))
            .unwrap();

        assert_eq!(dates(&written), ["2026-01-07"]);
        assert_eq!(
            dates(&logger.all_daily_roots().unwrap()),
            ["2026-01-06", "2026-01-07"]
        );
        assert_eq!(logger.store().get_raw(&key).unwrap(), before);
    }

    #[test]
    fn undecodable_root_record_is_not_overwritten() {
        let (_dir, logger) = open_temp();
        logger
            .compute_daily_root(datetime!(2026-01-05 00:00 UTC))
            .unwrap();
        let key = daily_root_key("2026-01-06");
        logger.store().put_raw(&key, b"not a root").unwrap();
        put_event(&logger, datetime!(2026-01-06 10:00 UTC), "a");

        let written = logger
            .write_missing_daily_roots(datetime!(2026-01-07 12:00 UTC))
            .unwrap();

        assert_eq!(logger.store().get_raw(&key).unwrap(), b"not a root");
        assert!(written.is_empty(), "{written:?}");
    }

    #[test]
    fn day_still_settling_is_not_written() {
        let (_dir, logger) = open_temp();
        put_event(&logger, datetime!(2026-01-05 10:00 UTC), "a");
        put_event(&logger, datetime!(2026-01-06 10:00 UTC), "b");

        let written = logger
            .write_missing_daily_roots(datetime!(2026-01-07 00:00:30 UTC))
            .unwrap();

        assert_eq!(dates(&written), ["2026-01-05"]);
    }

    #[test]
    fn editing_or_removing_the_late_mark_fails_signature_verification() {
        let (_dir, logger) = open_temp();
        let signer = AuditSigner::generate(PqcDsa::MlDsa65).unwrap();
        let keys = signer.public_keys().clone();
        let logger = logger.with_signer(Some(Arc::new(signer)));
        let root = logger
            .compute_daily_root_at(
                datetime!(2026-01-05 00:00 UTC),
                datetime!(2026-01-08 12:00 UTC),
            )
            .unwrap();
        let at = root.late_written_at.expect("written late");
        assert!(logger.verify_signed_roots(&keys, true).unwrap().valid);

        for mark in [Some(at - 1), None] {
            let mut edited = root.clone();
            edited.late_written_at = mark;
            let data = serde_json::to_vec(&edited).unwrap();
            logger
                .store()
                .put_raw(&daily_root_key(&edited.date), &data)
                .unwrap();

            let res = logger.verify_signed_roots(&keys, true).unwrap();
            assert!(!res.valid, "mark {mark:?}: {res:?}");
            assert!(res.reason.unwrap().contains("signature does not verify"));
        }
    }

    #[test]
    fn audit_log_of_several_clean_days_verifies() {
        let (_dir, logger) = open_temp();
        three_rooted_days(&logger);

        let report = logger.verify_audit_log(false).unwrap();

        assert!(report.valid, "{report:?}");
        assert_eq!(report.days_checked, 3);
        assert!(report.expired_days.is_empty(), "{report:?}");
    }

    #[test]
    fn audit_log_with_an_edited_event_fails() {
        let (_dir, logger) = open_temp();
        let mut event = three_rooted_days(&logger)[1][0].clone();
        event.actor = "someone else".to_string();
        store_event(&logger, &event);

        let report = logger.verify_audit_log(false).unwrap();

        assert!(!report.valid, "{report:?}");
        assert_eq!(report.broken_at.as_deref(), Some("2026-01-06"));
        assert!(report.reason.unwrap().contains("events do not match"));
    }

    #[test]
    fn audit_log_with_a_copied_last_event_fails() {
        let (_dir, logger) = open_temp();
        let last = three_rooted_days(&logger)[1][2].clone();
        // The same bytes under a second key; three leaves and that copy hash to
        // the same Merkle root.
        let key = helion_persistence::audit_key(last.timestamp, "copy");
        logger
            .store()
            .put_raw(&key, &serde_json::to_vec(&last).unwrap())
            .unwrap();

        let report = logger.verify_audit_log(false).unwrap();

        assert!(!report.valid, "{report:?}");
        assert_eq!(report.broken_at.as_deref(), Some("2026-01-06"));
    }

    #[test]
    fn audit_log_with_a_deleted_middle_root_fails() {
        let (_dir, logger) = open_temp();
        three_rooted_days(&logger);
        logger
            .store()
            .delete(&daily_root_key("2026-01-06"))
            .unwrap();

        let report = logger.verify_audit_log(false).unwrap();

        assert!(!report.valid, "{report:?}");
        assert_eq!(report.broken_at.as_deref(), Some("2026-01-07"));
    }

    #[test]
    fn missing_event_is_accepted_only_where_it_may_have_expired() {
        let (_dir, logger) = open_temp();
        let events = three_rooted_days(&logger);
        delete_event(&logger, &events[1][0]);

        let short_ttl = Logger::new(logger.store().clone(), Some(Duration::from_nanos(1)));
        let report = short_ttl.verify_audit_log(false).unwrap();
        assert!(report.valid, "{report:?}");
        assert_eq!(report.expired_days, ["2026-01-06"]);

        let report = logger.verify_audit_log(false).unwrap();
        assert!(!report.valid, "{report:?}");
        assert_eq!(report.broken_at.as_deref(), Some("2026-01-06"));
    }

    #[test]
    fn failed_pass_is_retried_before_the_next_run() {
        let noon = datetime!(2026-01-05 12:00 UTC);

        assert_eq!(wait_after(noon, true), RETRY_AFTER);
        assert_eq!(wait_after(noon, false), Duration::from_secs(12 * 3600 + 60));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pass_does_not_run_on_the_async_thread() {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (got_tx, mut got_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let go_rx = Mutex::new(go_rx);
        let pass = move || {
            started_tx.send(()).unwrap();
            let got = go_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
            got_tx.send(got.is_ok()).unwrap();
            Ok(())
        };
        let task = tokio::spawn(run_passes(pass, stop_rx));

        started_rx.recv().await.unwrap();
        // Reached while the pass is still blocked only if this thread is free.
        go_tx.send(()).unwrap();

        assert_eq!(got_rx.recv().await, Some(true));
        stop_tx.send(()).unwrap();
        task.await.unwrap();
    }
}
