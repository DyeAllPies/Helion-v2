//! Per-subject token-bucket rate limiter — a Rust port of the Go
//! `rate.NewLimiter`-backed `analyticsQueryAllow`/`registryQueryAllow`
//! pattern in `internal/api/middleware.go` (#118). Each limiter owns one
//! bucket per subject, created lazily on first use, exactly like the Go
//! `map[string]*rate.Limiter` + mutex the two originals share.
//!
//! Not a port of the Go `globalRateLimitMiddleware`/`webauthnLoginAllow`
//! per-client-IP limiters — those wrap the whole router rather than gating
//! one handler module, and stay an unfiled gap distinct from this one.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

/// A per-subject token bucket: `rate` tokens/sec refill, capped at `burst`.
/// Mirrors `golang.org/x/time/rate.Limiter`'s `Allow()` semantics closely
/// enough for this use (single-token `Allow` checks, no `AllowN`/`Reserve`).
pub struct RateLimiter {
    rate: f64,
    burst: f64,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl RateLimiter {
    pub fn new(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Returns true if `subject` has a token available, consuming one if so.
    /// Creates a fresh, full bucket for a subject seen for the first time —
    /// same "first call always succeeds" behavior as `rate.NewLimiter`.
    pub fn allow(&self, subject: &str) -> bool {
        self.allow_at(subject, Instant::now())
    }

    /// [`RateLimiter::allow`] as of `now`.
    fn allow_at(&self, subject: &str, now: Instant) -> bool {
        let mut buckets = self.buckets.lock().unwrap();
        let bucket = buckets
            .entry(subject.to_string())
            .or_insert_with(|| Bucket {
                tokens: self.burst,
                last_refill: now,
            });

        let elapsed = now
            .saturating_duration_since(bucket.last_refill)
            .as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.rate).min(self.burst);
        bucket.last_refill = now;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn allows_up_to_burst_then_rejects() {
        let lim = RateLimiter::new(1.0, 3.0);
        assert!(lim.allow("alice"));
        assert!(lim.allow("alice"));
        assert!(lim.allow("alice"));
        assert!(!lim.allow("alice"));
    }

    #[test]
    fn subjects_have_independent_buckets() {
        let lim = RateLimiter::new(1.0, 1.0);
        assert!(lim.allow("alice"));
        assert!(!lim.allow("alice"));
        assert!(lim.allow("bob"));
    }

    #[test]
    fn refills_over_time() {
        let lim = RateLimiter::new(1000.0, 1.0);
        assert!(lim.allow("alice"));
        assert!(!lim.allow("alice"));
        std::thread::sleep(Duration::from_millis(5));
        assert!(lim.allow("alice"));
    }

    #[test]
    fn a_long_run_admits_burst_plus_rate() {
        let lim = RateLimiter::new(10.0, 10.0);
        let start = Instant::now();
        let admitted = (0..1000u32)
            .filter(|i| lim.allow_at("alice", start + Duration::from_millis(10) * *i))
            .count();
        // 10 of burst, then 10 a second over 9.99 s.
        assert!((108..=110).contains(&admitted), "admitted {admitted}");
    }

    #[test]
    fn concurrent_callers_share_one_bucket() {
        let lim = RateLimiter::new(0.001, 10.0);
        let admitted: usize = std::thread::scope(|s| {
            let callers: Vec<_> = (0..10)
                .map(|_| s.spawn(|| (0..10).filter(|_| lim.allow("alice")).count()))
                .collect();
            callers.into_iter().map(|c| c.join().unwrap()).sum()
        });
        assert_eq!(admitted, 10);
    }
}
