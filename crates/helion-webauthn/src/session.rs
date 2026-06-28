//! Short-lived begin/finish session state for WebAuthn ceremonies.
//!
//! Generic over the session payload type (`T`) rather than hardcoding
//! a port of go-webauthn's `SessionData` — Phase 4 hasn't picked a
//! ceremony crate yet, and that crate's session-state shape is exactly
//! the kind of pre-1.0 surface this rewrite's conventions say not to
//! guess at ahead of time. Whatever Phase 4 picks can plug its own
//! session-data type in as `T`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// Names the two begin/finish ceremonies a WebAuthn library runs. The
/// store keys on `(subject, purpose)` so a simultaneous register +
/// login from the same operator doesn't collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionPurpose {
    Register,
    Login,
}

struct Entry<T> {
    data: T,
    expires: Instant,
}

/// Holds short-lived ceremony session state between the begin and
/// finish halves of a WebAuthn flow. Entries TTL-expire; the handlers
/// treat a missing session as authoritative — "this was stale, start
/// over."
///
/// Thread-safe. Safe to share across a coordinator's entire request
/// surface.
pub struct SessionStore<T> {
    data: Mutex<HashMap<(String, SessionPurpose), Entry<T>>>,
    ttl: Duration,
}

impl<T> SessionStore<T> {
    /// `ttl` of zero falls back to 5 minutes — the spec-recommended
    /// upper bound for a registration ceremony.
    pub fn new(ttl: Duration) -> Self {
        let ttl = if ttl.is_zero() {
            Duration::from_secs(5 * 60)
        } else {
            ttl
        };
        Self {
            data: Mutex::new(HashMap::new()),
            ttl,
        }
    }

    /// Stores session data keyed by `(subject, purpose)`. Overwrites
    /// any prior entry — a re-begin for the same subject replaces the
    /// previous challenge so a hung client doesn't block retries.
    pub fn put(&self, subject: impl Into<String>, purpose: SessionPurpose, session: T) {
        let mut data = self.data.lock().expect("SessionStore lock poisoned");
        data.insert(
            (subject.into(), purpose),
            Entry {
                data: session,
                expires: Instant::now() + self.ttl,
            },
        );
    }

    /// Returns and removes the stored session for `(subject, purpose)`.
    /// Single-use: a replay of finish against the same challenge always
    /// fails. Returns [`Error::SessionNotFound`] if the entry is
    /// missing or expired.
    pub fn pop(&self, subject: &str, purpose: SessionPurpose) -> Result<T> {
        let mut data = self.data.lock().expect("SessionStore lock poisoned");
        let entry = data
            .remove(&(subject.to_string(), purpose))
            .ok_or(Error::SessionNotFound)?;
        if Instant::now() > entry.expires {
            return Err(Error::SessionNotFound);
        }
        Ok(entry.data)
    }

    /// Removes every expired entry. Callers run this from a background
    /// cron; `pop` also filters expired entries, so this is purely an
    /// optimisation.
    pub fn sweep(&self) {
        let mut data = self.data.lock().expect("SessionStore lock poisoned");
        let now = Instant::now();
        data.retain(|_, entry| entry.expires > now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_pop_round_trip() {
        let store = SessionStore::new(Duration::from_secs(60));
        store.put("alice", SessionPurpose::Login, "challenge-abc");
        let got = store.pop("alice", SessionPurpose::Login).unwrap();
        assert_eq!(got, "challenge-abc");
    }

    #[test]
    fn pop_is_single_use() {
        let store = SessionStore::new(Duration::from_secs(60));
        store.put("alice", SessionPurpose::Login, 1u32);
        assert!(store.pop("alice", SessionPurpose::Login).is_ok());
        assert!(matches!(
            store.pop("alice", SessionPurpose::Login),
            Err(Error::SessionNotFound)
        ));
    }

    #[test]
    fn pop_expired_returns_not_found() {
        let store = SessionStore::new(Duration::from_millis(10));
        store.put("alice", SessionPurpose::Login, "x");
        std::thread::sleep(Duration::from_millis(25));
        assert!(matches!(
            store.pop("alice", SessionPurpose::Login),
            Err(Error::SessionNotFound)
        ));
    }

    #[test]
    fn purposes_dont_collide() {
        let store = SessionStore::new(Duration::from_secs(60));
        store.put("alice", SessionPurpose::Register, "reg");
        store.put("alice", SessionPurpose::Login, "login");
        assert_eq!(store.pop("alice", SessionPurpose::Register).unwrap(), "reg");
        assert_eq!(store.pop("alice", SessionPurpose::Login).unwrap(), "login");
    }

    #[test]
    fn sweep_removes_expired() {
        let store = SessionStore::new(Duration::from_millis(10));
        store.put("a", SessionPurpose::Login, ());
        store.put("b", SessionPurpose::Register, ());
        std::thread::sleep(Duration::from_millis(25));
        store.sweep();
        assert!(matches!(
            store.pop("a", SessionPurpose::Login),
            Err(Error::SessionNotFound)
        ));
        assert!(matches!(
            store.pop("b", SessionPurpose::Register),
            Err(Error::SessionNotFound)
        ));
    }
}
