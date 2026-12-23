// src/gpu.rs — per-node GPU device-index allocator. Ports
// internal/runtime/gpu_alloc.go's `GPUAllocator`/`VisibleDevicesEnv` plus
// `rust_client.go`'s `withCudaVisibleDevices` CUDA_VISIBLE_DEVICES policy.
//
// The scheduler already filters nodes by total-GPU capacity (see
// internal/cluster/scheduler.go's filterByGPU), so by the time a job
// reaches this allocator the node is known to have enough GPUs *in
// aggregate*. This allocator just tracks which specific indices are
// currently in use on this node: whole-device reservations only (no MIG
// slicing, no memory-fraction tracking), lowest-index-first allocation.
//
// Deviation from the Go reference: instead of a bare `Allocate`/`Release`
// pair relying on the caller's `defer`, `allocate` returns a `Lease` whose
// `Drop` releases the claimed indices. This makes "every allocation path
// releases on every exit" a type-system guarantee rather than a
// convention each call site has to uphold by hand.
//
// `Lease` holds an `Arc<GpuAllocator>` (not a borrowed reference) so it
// can be moved into a `'static` spawned task — needed for service jobs
// (#102), whose GPU claim must outlive the Dispatch RPC that created it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, thiserror::Error)]
#[error("gpu: insufficient free devices (want {want}, free {free}/{total})")]
pub struct InsufficientDevices {
    want: u32,
    free: u32,
    total: u32,
}

/// Tracks which device indices on this node are currently claimed by a
/// running job. Safe for concurrent use.
pub struct GpuAllocator {
    total: u32,
    busy: Mutex<HashMap<u32, String>>,
}

/// A claim on `n` device indices, held for the lifetime of the value.
/// Releasing happens automatically on drop, so a job's GPU claim cannot
/// outlive the scope that requested it. Owns an `Arc<GpuAllocator>`
/// rather than borrowing one so it can be moved into a `'static`
/// spawned task (service jobs run in the background past Dispatch
/// returning).
pub struct Lease {
    allocator: Arc<GpuAllocator>,
    job_id: String,
    indices: Vec<u32>,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease")
            .field("job_id", &self.job_id)
            .field("indices", &self.indices)
            .finish()
    }
}

impl Lease {
    pub fn indices(&self) -> &[u32] {
        &self.indices
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.allocator.release(&self.job_id);
    }
}

impl GpuAllocator {
    /// Returns an allocator for a node with `total` whole GPUs. A total
    /// of 0 is legal (CPU-only node); callers that request GPUs on such
    /// an allocator get an error, never a partial allocation.
    pub fn new(total: u32) -> Self {
        Self {
            total,
            busy: Mutex::new(HashMap::with_capacity(total as usize)),
        }
    }

    /// Claims `n` whole GPUs for `job_id` and returns a `Lease` holding
    /// the selected device indices in ascending order. The caller sets
    /// `CUDA_VISIBLE_DEVICES=<csv of indices>` on the subprocess env via
    /// [`visible_devices_env`].
    ///
    /// If fewer than `n` devices are free, returns an error and no
    /// partial allocation is recorded. Requesting 0 devices returns
    /// `None` — callers that never request GPUs can skip the allocator
    /// entirely.
    pub fn allocate(
        self: &Arc<Self>,
        job_id: &str,
        n: u32,
    ) -> Result<Option<Lease>, InsufficientDevices> {
        if n == 0 {
            return Ok(None);
        }
        let mut busy = self.busy.lock().unwrap();

        let in_use = busy.len() as u32;
        if in_use + n > self.total {
            return Err(InsufficientDevices {
                want: n,
                free: self.total - in_use,
                total: self.total,
            });
        }

        let mut picked = Vec::with_capacity(n as usize);
        let mut idx = 0u32;
        while idx < self.total && (picked.len() as u32) < n {
            if let std::collections::hash_map::Entry::Vacant(e) = busy.entry(idx) {
                e.insert(job_id.to_string());
                picked.push(idx);
            }
            idx += 1;
        }
        drop(busy);

        Ok(Some(Lease {
            allocator: self.clone(),
            job_id: job_id.to_string(),
            indices: picked,
        }))
    }

    fn release(&self, job_id: &str) {
        self.busy.lock().unwrap().retain(|_, owner| owner != job_id);
    }

    /// Current count of claimed devices. Reported on every heartbeat as
    /// `gpus_in_use` so the coordinator can expose per-node GPU
    /// utilization without a separate node-local /metrics surface.
    pub fn in_use(&self) -> usize {
        self.busy.lock().unwrap().len()
    }

    /// Total whole GPUs this allocator was constructed with. Constant
    /// for the allocator's lifetime.
    pub fn capacity(&self) -> u32 {
        self.total
    }
}

/// Formats device indices as the comma-separated form
/// `CUDA_VISIBLE_DEVICES` expects. Empty input returns the empty string
/// so the caller can decide whether to set the env var at all (unset
/// means "see every GPU", which we want to avoid for CPU jobs — that
/// decision lives at the call site, see [`with_cuda_visible_devices`]).
pub fn visible_devices_env(indices: &[u32]) -> String {
    indices
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Returns a copy of `base` with `CUDA_VISIBLE_DEVICES` set to `value`,
/// unconditionally overriding any user-supplied value. Pass an empty
/// string for the "hide all GPUs from this CPU job" case — the value is
/// preserved verbatim, so the subprocess sees `CUDA_VISIBLE_DEVICES=""`,
/// which the CUDA runtime treats as "no devices visible."
pub fn with_cuda_visible_devices(
    base: &HashMap<String, String>,
    value: &str,
) -> HashMap<String, String> {
    let mut out = base.clone();
    out.insert("CUDA_VISIBLE_DEVICES".to_string(), value.to_string());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_request_is_noop() {
        let a = Arc::new(GpuAllocator::new(4));
        let lease = a.allocate("job-1", 0).unwrap();
        assert!(lease.is_none());
        assert_eq!(a.in_use(), 0);
    }

    #[test]
    fn single_allocation_lowest_index_first() {
        let a = Arc::new(GpuAllocator::new(4));
        let lease = a.allocate("job-1", 2).unwrap().unwrap();
        assert_eq!(lease.indices(), &[0, 1]);
    }

    #[test]
    fn release_frees_devices_on_drop() {
        let a = Arc::new(GpuAllocator::new(4));
        let lease = a.allocate("job-1", 2).unwrap();
        assert_eq!(a.in_use(), 2);
        drop(lease);
        assert_eq!(a.in_use(), 0);
    }

    #[test]
    fn insufficient_returns_error_without_leaking() {
        let a = Arc::new(GpuAllocator::new(2));
        let _greedy = a.allocate("greedy", 2).unwrap();
        let err = a.allocate("starving", 1).unwrap_err();
        assert!(err.to_string().contains("insufficient"));
        assert_eq!(a.in_use(), 2);
    }

    #[test]
    fn release_unknown_job_is_noop() {
        let a = Arc::new(GpuAllocator::new(2));
        let _real = a.allocate("real", 1).unwrap();
        a.release("never-existed");
        assert_eq!(a.in_use(), 1);
    }

    #[test]
    fn reuse_after_release() {
        let a = Arc::new(GpuAllocator::new(2));
        let first = a.allocate("job-1", 2).unwrap().unwrap();
        let first_indices = first.indices().to_vec();
        drop(first);
        let second = a.allocate("job-2", 2).unwrap().unwrap();
        assert_eq!(second.indices(), first_indices.as_slice());
    }

    #[test]
    fn zero_total_request_fails() {
        let a = Arc::new(GpuAllocator::new(0));
        assert!(a.allocate("job", 1).is_err());
    }

    #[test]
    fn concurrent_allocations_are_distinct() {
        use std::thread;

        let a = Arc::new(GpuAllocator::new(16));
        // Leases must stay alive for the duration of the assertions below
        // — dropping one early would release its indices back to the free
        // pool and defeat the "no two concurrently-held leases overlap"
        // check this test exists for.
        let leases: Vec<Lease> = thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let a = a.clone();
                    scope.spawn(move || a.allocate(&format!("concurrent-{i}"), 2).unwrap().unwrap())
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let mut seen = std::collections::HashSet::new();
        for lease in &leases {
            for &idx in lease.indices() {
                assert!(seen.insert(idx), "index {idx} claimed twice");
            }
        }
        assert_eq!(seen.len(), 16);
    }

    #[test]
    fn visible_devices_env_formats_csv() {
        assert_eq!(visible_devices_env(&[]), "");
        assert_eq!(visible_devices_env(&[0]), "0");
        assert_eq!(visible_devices_env(&[3, 7]), "3,7");
        assert_eq!(visible_devices_env(&[1, 2, 3, 4]), "1,2,3,4");
    }

    #[test]
    fn with_cuda_visible_devices_does_not_mutate_base() {
        let mut base = HashMap::new();
        base.insert("PATH".to_string(), "/usr/bin".to_string());
        let out = with_cuda_visible_devices(&base, "0,1");
        assert_eq!(
            out.get("CUDA_VISIBLE_DEVICES").map(String::as_str),
            Some("0,1")
        );
        assert_eq!(out.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert!(!base.contains_key("CUDA_VISIBLE_DEVICES"));
    }
}
