//! Maps Slurm job-state words to [`BackendStatus`].
//!
//! `job_state` and `state.current` are arrays: one base state plus flags.
//! Any word outside the lists below is an error, which the dispatch loop
//! retries as a failed poll; it never reads as Pending or Succeeded.

use helion_scheduler::backend::BackendStatus;

/// Flags after which Slurm will run or hold the job again.
const REQUEUE_FLAGS: [&str; 5] = [
    "REQUEUED",
    "REQUEUE_HOLD",
    "REQUEUE_FED",
    "SPECIAL_EXIT",
    "EXPEDITING",
];

/// Flags that do not change what the base state means.
const NEUTRAL_FLAGS: [&str; 11] = [
    "LAUNCH_FAILED",
    "UPDATE_DB",
    "RESIZING",
    "CONFIGURING",
    "COMPLETING",
    "STOPPED",
    "RECONFIG_FAIL",
    "POWER_UP_NODE",
    "RESV_DEL_HOLD",
    "SIGNALING",
    "STAGE_OUT",
];

const FAILED_BASES: [&str; 7] = [
    "FAILED",
    "TIMEOUT",
    "NODE_FAIL",
    "PREEMPTED",
    "BOOT_FAIL",
    "DEADLINE",
    "OUT_OF_MEMORY",
];

const OTHER_BASES: [&str; 5] = ["PENDING", "RUNNING", "SUSPENDED", "COMPLETED", "CANCELLED"];

fn is_base(word: &str) -> bool {
    OTHER_BASES.contains(&word) || FAILED_BASES.contains(&word)
}

/// Reads the state words of one job. Exactly one base state is required.
pub fn map_state(words: &[String]) -> Result<BackendStatus, String> {
    let upper: Vec<String> = words.iter().map(|w| w.to_ascii_uppercase()).collect();
    let mut base: Option<&str> = None;
    let mut requeued = false;
    let mut revoked = false;
    for w in &upper {
        let w = w.as_str();
        if is_base(w) {
            if base.is_some() {
                return Err("slurm job state has more than one base state".to_string());
            }
            base = Some(w);
        } else if REQUEUE_FLAGS.contains(&w) {
            requeued = true;
        } else if w == "REVOKED" {
            revoked = true;
        } else if !NEUTRAL_FLAGS.contains(&w) {
            return Err("unknown slurm job state word".to_string());
        }
    }
    let Some(base) = base else {
        return Err("slurm job state has no base state".to_string());
    };
    if requeued {
        return Ok(BackendStatus::Pending);
    }
    if revoked {
        return Ok(BackendStatus::Cancelled);
    }
    Ok(match base {
        "PENDING" => BackendStatus::Pending,
        "RUNNING" | "SUSPENDED" => BackendStatus::Running,
        "COMPLETED" => BackendStatus::Succeeded,
        "CANCELLED" => BackendStatus::Cancelled,
        other => BackendStatus::Failed(format!("slurm state {other}")),
    })
}
