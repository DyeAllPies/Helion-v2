//! Priority calculation. Ported from `internal/cluster/priority.go`'s pure
//! half — [`effective_priority`] only. `PendingByPriority` itself is a
//! `JobStore` method (it needs the private `jobs` map), so it lives on
//! [`crate::store::JobStore`] instead, same boundary `shares.go`'s
//! `UpdateShares` methods already respect in this crate's module layout.
//!
//! Jobs are dispatched in order of effective priority (descending), then
//! `created_at_nanos` (ascending, FIFO within same priority). The
//! age-based boost is +1 per minute pending, capped at 100, preventing
//! low-priority jobs from starving indefinitely.

use crate::record::JobRecord;

fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// Returns `job`'s priority boosted by age. Mirrors `EffectivePriority`.
pub fn effective_priority(job: &JobRecord) -> u32 {
    let base = if job.priority == 0 { 50 } else { job.priority };

    let age_nanos = now_nanos().saturating_sub(job.created_at_nanos).max(0);
    let boost = (age_nanos / 1_000_000_000 / 60) as u32;

    base.saturating_add(boost).min(100)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job_with(priority: u32, created_at_nanos: i64) -> JobRecord {
        let mut j = JobRecord::new("j1");
        j.priority = priority;
        j.created_at_nanos = created_at_nanos;
        j
    }

    #[test]
    fn zero_priority_defaults_to_fifty() {
        let j = job_with(0, now_nanos());
        assert_eq!(effective_priority(&j), 50);
    }

    #[test]
    fn fresh_job_has_no_age_boost() {
        let j = job_with(60, now_nanos());
        assert_eq!(effective_priority(&j), 60);
    }

    #[test]
    fn old_job_gets_age_boost() {
        let ten_minutes_ago = now_nanos() - 10 * 60 * 1_000_000_000;
        let j = job_with(50, ten_minutes_ago);
        assert_eq!(effective_priority(&j), 60);
    }

    #[test]
    fn boost_is_capped_at_one_hundred() {
        let two_hours_ago = now_nanos() - 2 * 60 * 60 * 1_000_000_000;
        let j = job_with(90, two_hours_ago);
        assert_eq!(effective_priority(&j), 100);
    }
}
