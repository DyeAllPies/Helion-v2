use std::ops::Bound;
use std::path::Path;
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost::Message;
use redb::{Database, ReadableTable, TableDefinition};

use crate::error::{Error, Result};

const TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("kv");

/// Removals per write transaction in [`Store::run_gc`]: `redb` has one writer
/// at a time, so a large backlog is split to let appends in between.
const GC_BATCH: usize = 500;

/// A thin, typed wrapper around an embedded `redb` database.
///
/// `redb` (unlike BadgerDB) has no built-in TTL, so entries are encoded with
/// a leading tag byte: `0` for a permanent value, `1` followed by an 8-byte
/// big-endian expiry (unix nanos) for a value written via [`Store::put_with_ttl`].
/// Expiry is enforced at read time, mirroring the Go store's BadgerDB
/// contract; [`Store::run_gc`] reclaims expired entries that nobody has read
/// since they expired.
pub struct Store {
    db: RwLock<Option<Database>>,
}

impl Store {
    /// Opens (or creates) a database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db = Database::create(path.as_ref()).map_err(Box::new)?;
        Ok(Self {
            db: RwLock::new(Some(db)),
        })
    }

    /// Flushes and closes the database. Subsequent calls to any other method
    /// return [`Error::Closed`].
    pub fn close(&self) -> Result<()> {
        let mut guard = self.db.write().expect("store lock poisoned");
        *guard = None;
        Ok(())
    }

    fn with_db<R>(&self, f: impl FnOnce(&Database) -> Result<R>) -> Result<R> {
        let guard = self.db.read().expect("store lock poisoned");
        let db = guard.as_ref().ok_or(Error::Closed)?;
        f(db)
    }

    /// Liveness check for the `/readyz` handler: confirms the database is
    /// open and can begin a read transaction, mirroring the Go store's
    /// `Ping` (a BadgerDB no-op transaction).
    pub fn ping(&self) -> Result<()> {
        self.with_db(|db| db.begin_read().map(|_| ()).map_err(|e| Box::new(e).into()))
    }

    /// Serializes `value` and writes it under `key` with no expiry.
    pub fn put<T: Message>(&self, key: &[u8], value: &T) -> Result<()> {
        self.write_entry(key, value.encode_to_vec(), None)
    }

    /// Identical to [`Store::put`] except the entry expires after `ttl`.
    ///
    /// Use this for `nodes/` entries (ttl = the node registry's record life,
    /// 24 h by default) and
    /// `tokens/` entries (ttl = remaining token lifetime).
    pub fn put_with_ttl<T: Message>(&self, key: &[u8], value: &T, ttl: Duration) -> Result<()> {
        let expires_at = now_nanos() + ttl.as_nanos() as i64;
        self.write_entry(key, value.encode_to_vec(), Some(expires_at))
    }

    fn write_entry(&self, key: &[u8], payload: Vec<u8>, expires_at: Option<i64>) -> Result<()> {
        let encoded = encode_entry(expires_at, &payload);
        self.with_db(|db| {
            let txn = db.begin_write().map_err(Box::new)?;
            {
                let mut table = txn.open_table(TABLE).map_err(Box::new)?;
                table.insert(key, encoded.as_slice()).map_err(Box::new)?;
            }
            txn.commit().map_err(Box::new)?;
            Ok(())
        })
    }

    /// Deserializes the value stored at `key`.
    ///
    /// Returns [`Error::NotFound`] if the key does not exist or has expired.
    pub fn get<T: Message + Default>(&self, key: &[u8]) -> Result<T> {
        let payload = self.read_payload(key)?;
        Ok(T::decode(payload.as_slice())?)
    }

    fn read_payload(&self, key: &[u8]) -> Result<Vec<u8>> {
        self.with_db(|db| {
            let txn = db.begin_read().map_err(Box::new)?;
            let table = match txn.open_table(TABLE) {
                Ok(t) => t,
                Err(redb::TableError::TableDoesNotExist(_)) => return Err(Error::NotFound),
                Err(e) => return Err(Box::new(e).into()),
            };
            let Some(guard) = table.get(key).map_err(Box::new)? else {
                return Err(Error::NotFound);
            };
            let (expires_at, payload) = decode_entry(guard.value());
            if is_expired(expires_at) {
                return Err(Error::NotFound);
            }
            Ok(payload.to_vec())
        })
    }

    /// Removes `key`. Not an error if the key does not exist.
    pub fn delete(&self, key: &[u8]) -> Result<()> {
        self.with_db(|db| {
            let txn = db.begin_write().map_err(Box::new)?;
            {
                let mut table = txn.open_table(TABLE).map_err(Box::new)?;
                table.remove(key).map_err(Box::new)?;
            }
            txn.commit().map_err(Box::new)?;
            Ok(())
        })
    }

    /// Returns all values whose keys begin with `prefix`, in key order.
    pub fn list<T: Message + Default>(&self, prefix: &[u8]) -> Result<Vec<T>> {
        self.with_db(|db| {
            let txn = db.begin_read().map_err(Box::new)?;
            let table = match txn.open_table(TABLE) {
                Ok(t) => t,
                Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
                Err(e) => return Err(Box::new(e).into()),
            };

            let mut results = Vec::new();
            for entry in table.iter().map_err(Box::new)? {
                let (key, value) = entry.map_err(Box::new)?;
                if !key.value().starts_with(prefix) {
                    continue;
                }
                let (expires_at, payload) = decode_entry(value.value());
                if is_expired(expires_at) {
                    continue;
                }
                results.push(T::decode(payload)?);
            }
            Ok(results)
        })
    }

    /// Returns the raw, non-proto-decoded values whose keys begin with
    /// `prefix`, in key order, skipping expired entries. `limit` of `0`
    /// means no limit. Used by `helion-audit`, whose events are JSON (not
    /// proto) and whose retrieval needs raw bytes rather than [`Store::list`]'s
    /// proto decode.
    pub fn scan_raw(&self, prefix: &[u8], limit: usize) -> Result<Vec<Vec<u8>>> {
        self.with_db(|db| {
            let txn = db.begin_read().map_err(Box::new)?;
            let table = match txn.open_table(TABLE) {
                Ok(t) => t,
                Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
                Err(e) => return Err(Box::new(e).into()),
            };

            let mut results = Vec::new();
            for entry in table.iter().map_err(Box::new)? {
                let (key, value) = entry.map_err(Box::new)?;
                if !key.value().starts_with(prefix) {
                    continue;
                }
                let (expires_at, payload) = decode_entry(value.value());
                if is_expired(expires_at) {
                    continue;
                }
                results.push(payload.to_vec());
                if limit > 0 && results.len() >= limit {
                    break;
                }
            }
            Ok(results)
        })
    }

    /// Calls `visit` with each live value whose key begins with `prefix`, last key first,
    /// until `visit` returns `false`. Reads only the prefix's key range and holds one value
    /// at a time.
    pub fn scan_raw_rev(&self, prefix: &[u8], mut visit: impl FnMut(&[u8]) -> bool) -> Result<()> {
        self.with_db(|db| {
            let txn = db.begin_read().map_err(Box::new)?;
            let table = match txn.open_table(TABLE) {
                Ok(t) => t,
                Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
                Err(e) => return Err(Box::new(e).into()),
            };

            let end = prefix_end(prefix);
            let upper = match &end {
                Some(end) => Bound::Excluded(end.as_slice()),
                None => Bound::Unbounded,
            };
            let range = table
                .range::<&[u8]>((Bound::Included(prefix), upper))
                .map_err(Box::new)?;
            for entry in range.rev() {
                let (_, value) = entry.map_err(Box::new)?;
                let (expires_at, payload) = decode_entry(value.value());
                if is_expired(expires_at) {
                    continue;
                }
                if !visit(payload) {
                    break;
                }
            }
            Ok(())
        })
    }

    /// Writes raw, non-proto bytes under `key` (used for X.509 DER bytes).
    pub fn put_raw(&self, key: &[u8], value: &[u8]) -> Result<()> {
        self.write_entry(key, value.to_vec(), None)
    }

    /// Identical to [`Store::put_raw`] except the entry expires after `ttl`
    /// (used for JTI revocation records, whose TTL matches token expiry).
    pub fn put_raw_with_ttl(&self, key: &[u8], value: &[u8], ttl: Duration) -> Result<()> {
        let expires_at = now_nanos() + ttl.as_nanos() as i64;
        self.write_entry(key, value.to_vec(), Some(expires_at))
    }

    /// Reads raw bytes stored at `key`. Returns [`Error::NotFound`] if absent.
    pub fn get_raw(&self, key: &[u8]) -> Result<Vec<u8>> {
        self.read_payload(key)
    }

    /// Writes `event` as an append-only audit entry keyed by the current
    /// wall-clock time and `event_id`. Audit entries never carry a TTL.
    pub fn append_audit<T: Message>(&self, event_id: &str, event: &T) -> Result<()> {
        let key = crate::keys::audit_key(now_nanos(), event_id);
        self.put(&key, event)
    }

    /// Sweeps and removes entries whose TTL has elapsed, returning how many
    /// it removed.
    ///
    /// `redb` does not auto-evict expired entries the way BadgerDB's value-log
    /// GC does, so this performs the sweep directly rather than tuning a
    /// discard ratio. It runs on a timer beside live writers, so the scan uses
    /// a read transaction, and a write transaction is taken only when there is
    /// something to remove, for at most `GC_BATCH` keys at a time.
    pub fn run_gc(&self) -> Result<usize> {
        self.with_db(|db| {
            let expired: Vec<Vec<u8>> = {
                let txn = db.begin_read().map_err(Box::new)?;
                let table = match txn.open_table(TABLE) {
                    Ok(t) => t,
                    Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
                    Err(e) => return Err(Box::new(e).into()),
                };
                let mut keys = Vec::new();
                for entry in table.iter().map_err(Box::new)? {
                    let (key, value) = entry.map_err(Box::new)?;
                    if is_expired(decode_entry(value.value()).0) {
                        keys.push(key.value().to_vec());
                    }
                }
                keys
            };

            let mut removed = 0;
            for batch in expired.chunks(GC_BATCH) {
                let txn = db.begin_write().map_err(Box::new)?;
                {
                    let mut table = txn.open_table(TABLE).map_err(Box::new)?;
                    for key in batch {
                        // The key may have been rewritten since the read.
                        let still_expired = table
                            .get(key.as_slice())
                            .map_err(Box::new)?
                            .is_some_and(|v| is_expired(decode_entry(v.value()).0));
                        if still_expired {
                            table.remove(key.as_slice()).map_err(Box::new)?;
                            removed += 1;
                        }
                    }
                }
                txn.commit().map_err(Box::new)?;
            }
            Ok(removed)
        })
    }
}

/// The first key after every key that begins with `prefix`; `None` if there is none.
fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < u8::MAX {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos() as i64
}

fn is_expired(expires_at: Option<i64>) -> bool {
    matches!(expires_at, Some(t) if t <= now_nanos())
}

fn encode_entry(expires_at: Option<i64>, payload: &[u8]) -> Vec<u8> {
    match expires_at {
        None => {
            let mut out = Vec::with_capacity(1 + payload.len());
            out.push(0u8);
            out.extend_from_slice(payload);
            out
        }
        Some(t) => {
            let mut out = Vec::with_capacity(9 + payload.len());
            out.push(1u8);
            out.extend_from_slice(&t.to_be_bytes());
            out.extend_from_slice(payload);
            out
        }
    }
}

fn decode_entry(bytes: &[u8]) -> (Option<i64>, &[u8]) {
    match bytes.first() {
        Some(1) => {
            let expires_at = i64::from_be_bytes(bytes[1..9].try_into().expect("entry truncated"));
            (Some(expires_at), &bytes[9..])
        }
        _ => (None, &bytes[1..]),
    }
}
