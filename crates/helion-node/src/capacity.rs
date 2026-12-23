// Node capacity reported on every heartbeat, mirrors `cmd/helion-node/
// main.go`'s `grpcclient.NodeCapacity` detection: CPU millicores and max
// slots derive from the logical CPU count, total memory is a best-effort
// probe (0 when it can't be determined — the scheduler treats an
// all-zero capacity as "unknown", same as a node that never heartbeats
// capacity at all).

#[derive(Clone, Copy)]
pub struct NodeCapacity {
    pub cpu_millicores: u32,
    pub total_mem_bytes: u64,
    pub max_slots: u32,
}

pub fn detect() -> NodeCapacity {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1) as u32;
    NodeCapacity {
        cpu_millicores: cpus * 1000,
        total_mem_bytes: total_memory_bytes(),
        max_slots: cpus * 2,
    }
}

#[cfg(target_os = "linux")]
fn total_memory_bytes() -> u64 {
    let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: u64 = rest
                .trim()
                .trim_end_matches(" kB")
                .trim()
                .parse()
                .unwrap_or(0);
            return kb * 1024;
        }
    }
    0
}

#[cfg(not(target_os = "linux"))]
fn total_memory_bytes() -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_reports_nonzero_cpu_capacity() {
        let capacity = detect();
        assert!(capacity.cpu_millicores >= 1000);
        assert_eq!(capacity.max_slots, capacity.cpu_millicores / 500);
    }
}
