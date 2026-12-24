//! Retry policy evaluation and backoff delay calculation.
//!
//! Ported from `internal/cluster/retry.go`'s pure functions. The
//! `JobStore`-coupled half (`RetryIfEligible`, which actually mutates a
//! job back to `Pending`) is out of scope here — see this crate's
//! `lib.rs` doc comment for what's deferred to a follow-up issue.

use std::time::Duration;

/// POSIX exit codes that signal the command itself is broken (not found,
/// not executable) rather than a transient runtime fault — retrying can
/// never turn these into success.
fn is_permanent_exit_code(exit_code: i32) -> bool {
    matches!(exit_code, 126 | 127)
}

/// Mirrors `IsPermanentFailure`.
pub fn is_permanent_failure(exit_code: i32) -> bool {
    is_permanent_exit_code(exit_code)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backoff {
    None,
    Linear,
    Exponential,
}

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Total number of attempts (not retries). A value of 3 means 1
    /// initial attempt + 2 retries.
    pub max_attempts: u32,
    pub backoff: Backoff,
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
    pub jitter: bool,
}

impl Default for RetryPolicy {
    /// Mirrors `DefaultRetryPolicy`: a sensible default for workflows that
    /// don't specify one per-job.
    fn default() -> Self {
        Self {
            max_attempts: 1,
            backoff: Backoff::Exponential,
            initial_delay_ms: 1000,
            max_delay_ms: 60000,
            jitter: true,
        }
    }
}

/// The minimal job-state view `should_retry` needs — narrower than the
/// full `Job` typestate so this function stays pure and callable from
/// any lifecycle stage without depending on `crate::job`.
pub struct RetryContext {
    pub status_is_failed: bool,
    pub attempt: u32,
    pub exit_code: i32,
    pub retry_policy: Option<RetryPolicy>,
}

/// Mirrors `ShouldRetry`. Permanent-exit-code classification only applies
/// when the job actually ran and exited (`status_is_failed`); a timeout
/// never carries a meaningful exit code and is always transient.
pub fn should_retry(ctx: &RetryContext) -> bool {
    let Some(policy) = ctx.retry_policy else {
        return false;
    };
    if ctx.status_is_failed && is_permanent_failure(ctx.exit_code) {
        return false;
    }
    ctx.attempt < policy.max_attempts
}

/// Mirrors `NextRetryDelay`. `attempt` is the attempt number that just
/// failed (1-indexed). `jitter_fraction`, if `policy.jitter` is set, must
/// be in `[0.0, 1.0)` — callers inject it (rather than this function
/// calling into an RNG) so tests stay deterministic, mirroring the Go
/// version's pattern of taking jitter as an explicit input.
pub fn next_retry_delay(
    policy: Option<&RetryPolicy>,
    attempt: u32,
    jitter_fraction: f64,
) -> Duration {
    let Some(policy) = policy else {
        return Duration::ZERO;
    };

    let initial_delay_ms = if policy.initial_delay_ms == 0 {
        1000
    } else {
        policy.initial_delay_ms
    };
    let max_delay_ms = if policy.max_delay_ms == 0 {
        60000
    } else {
        policy.max_delay_ms
    };

    let base = Duration::from_millis(initial_delay_ms);
    // Saturating: the delays accept any u64 and attempts reach 100, and an
    // overflow here would panic before the cap below could apply.
    let mut delay = match policy.backoff {
        Backoff::Linear => base.saturating_mul(attempt),
        Backoff::Exponential => base.saturating_mul(
            1u32.checked_shl(attempt.saturating_sub(1))
                .unwrap_or(u32::MAX),
        ),
        Backoff::None => base,
    };

    let cap = Duration::from_millis(max_delay_ms);
    if delay > cap {
        delay = cap;
    }

    if policy.jitter && delay > Duration::ZERO {
        // 0-25% jitter to prevent thundering herd; jitter_fraction in
        // [0.0, 1.0) maps onto that range like Go's rand.Int63n(delay/4).
        let jitter = delay.mul_f64(0.25 * jitter_fraction.clamp(0.0, 1.0));
        delay = delay.saturating_add(jitter);
    }

    delay
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(attempt: u32, policy: Option<RetryPolicy>) -> RetryContext {
        RetryContext {
            status_is_failed: false,
            attempt,
            exit_code: 0,
            retry_policy: policy,
        }
    }

    #[test]
    fn should_retry_no_policy() {
        assert!(!should_retry(&ctx(1, None)));
    }

    #[test]
    fn should_retry_attempts_remaining() {
        let policy = RetryPolicy {
            max_attempts: 3,
            ..Default::default()
        };
        assert!(should_retry(&ctx(1, Some(policy))));
    }

    #[test]
    fn should_retry_attempts_exhausted() {
        let policy = RetryPolicy {
            max_attempts: 3,
            ..Default::default()
        };
        assert!(!should_retry(&ctx(3, Some(policy))));
    }

    #[test]
    fn should_retry_permanent_exit_code_not_found() {
        let mut c = ctx(
            1,
            Some(RetryPolicy {
                max_attempts: 3,
                ..Default::default()
            }),
        );
        c.status_is_failed = true;
        c.exit_code = 127;
        assert!(!should_retry(&c));
    }

    #[test]
    fn should_retry_permanent_exit_code_permission_denied() {
        let mut c = ctx(
            1,
            Some(RetryPolicy {
                max_attempts: 3,
                ..Default::default()
            }),
        );
        c.status_is_failed = true;
        c.exit_code = 126;
        assert!(!should_retry(&c));
    }

    #[test]
    fn should_retry_unknown_nonzero_exit_code_still_retries() {
        let mut c = ctx(
            1,
            Some(RetryPolicy {
                max_attempts: 3,
                ..Default::default()
            }),
        );
        c.status_is_failed = true;
        c.exit_code = 1;
        assert!(should_retry(&c));
    }

    #[test]
    fn should_retry_timeout_with_permanent_looking_exit_code_still_retries() {
        // status_is_failed = false models JobStatusTimeout: classification
        // only applies to JobStatusFailed.
        let mut c = ctx(
            1,
            Some(RetryPolicy {
                max_attempts: 3,
                ..Default::default()
            }),
        );
        c.exit_code = 127;
        assert!(should_retry(&c));
    }

    #[test]
    fn is_permanent_failure_table() {
        assert!(!is_permanent_failure(0));
        assert!(!is_permanent_failure(1));
        assert!(is_permanent_failure(126));
        assert!(is_permanent_failure(127));
    }

    #[test]
    fn next_retry_delay_nil_policy() {
        assert_eq!(next_retry_delay(None, 1, 0.0), Duration::ZERO);
    }

    #[test]
    fn next_retry_delay_backoff_none() {
        let p = RetryPolicy {
            backoff: Backoff::None,
            initial_delay_ms: 2000,
            max_delay_ms: 60000,
            jitter: false,
            ..Default::default()
        };
        assert_eq!(next_retry_delay(Some(&p), 1, 0.0), Duration::from_secs(2));
        assert_eq!(next_retry_delay(Some(&p), 3, 0.0), Duration::from_secs(2));
    }

    #[test]
    fn next_retry_delay_backoff_linear() {
        let p = RetryPolicy {
            backoff: Backoff::Linear,
            initial_delay_ms: 1000,
            max_delay_ms: 60000,
            jitter: false,
            ..Default::default()
        };
        assert_eq!(next_retry_delay(Some(&p), 1, 0.0), Duration::from_secs(1));
        assert_eq!(next_retry_delay(Some(&p), 3, 0.0), Duration::from_secs(3));
    }

    #[test]
    fn next_retry_delay_backoff_exponential() {
        let p = RetryPolicy {
            backoff: Backoff::Exponential,
            initial_delay_ms: 1000,
            max_delay_ms: 60000,
            jitter: false,
            ..Default::default()
        };
        assert_eq!(next_retry_delay(Some(&p), 1, 0.0), Duration::from_secs(1));
        assert_eq!(next_retry_delay(Some(&p), 2, 0.0), Duration::from_secs(2));
        assert_eq!(next_retry_delay(Some(&p), 4, 0.0), Duration::from_secs(8));
    }

    #[test]
    fn next_retry_delay_capped_at_max() {
        let p = RetryPolicy {
            backoff: Backoff::Exponential,
            initial_delay_ms: 10000,
            max_delay_ms: 15000,
            jitter: false,
            ..Default::default()
        };
        // 10s * 16 = 160s, capped at 15s.
        assert_eq!(next_retry_delay(Some(&p), 5, 0.0), Duration::from_secs(15));
    }

    #[test]
    fn next_retry_delay_never_overflows() {
        let cap = Duration::from_secs(60);
        let mut p = RetryPolicy {
            backoff: Backoff::Exponential,
            initial_delay_ms: u64::MAX,
            max_delay_ms: 60000,
            jitter: false,
            ..Default::default()
        };
        for attempt in [2, 33, 34, 100] {
            assert_eq!(next_retry_delay(Some(&p), attempt, 0.0), cap);
        }
        p.backoff = Backoff::Linear;
        assert_eq!(next_retry_delay(Some(&p), 100, 0.0), cap);

        p.backoff = Backoff::Exponential;
        p.initial_delay_ms = 1000;
        for attempt in [33, 100] {
            assert_eq!(next_retry_delay(Some(&p), attempt, 0.0), cap);
        }
    }

    #[test]
    fn next_retry_delay_default_values() {
        let p = RetryPolicy {
            backoff: Backoff::None,
            jitter: false,
            ..Default::default()
        };
        assert_eq!(next_retry_delay(Some(&p), 1, 0.0), Duration::from_secs(1));
    }

    #[test]
    fn next_retry_delay_with_jitter() {
        let p = RetryPolicy {
            backoff: Backoff::None,
            initial_delay_ms: 4000,
            max_delay_ms: 60000,
            jitter: true,
            ..Default::default()
        };
        // Base 4s, jitter adds 0-25% -> range [4s, 5s).
        let d_min = next_retry_delay(Some(&p), 1, 0.0);
        let d_max = next_retry_delay(Some(&p), 1, 0.999999);
        assert_eq!(d_min, Duration::from_secs(4));
        assert!(d_max >= Duration::from_secs(4) && d_max < Duration::from_secs(5));
    }

    #[test]
    fn default_retry_policy() {
        let p = RetryPolicy::default();
        assert_eq!(p.max_attempts, 1);
        assert_eq!(p.backoff, Backoff::Exponential);
        assert!(p.jitter);
    }

    proptest::proptest! {
        #[test]
        fn next_retry_delay_never_exceeds_max(
            initial_ms in 1u64..20000,
            max_ms in 1u64..20000,
            attempt in 1u32..10,
        ) {
            let p = RetryPolicy {
                backoff: Backoff::Exponential,
                initial_delay_ms: initial_ms,
                max_delay_ms: max_ms,
                jitter: false,
                ..Default::default()
            };
            let d = next_retry_delay(Some(&p), attempt, 0.0);
            proptest::prop_assert!(d <= Duration::from_millis(max_ms));
        }
    }
}
