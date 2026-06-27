//! Coordinator-side in-use resource tracking — the pure half only.
//!
//! Ported from `internal/cluster/usage.go`. `ComputeNodeUsage` (aggregating
//! per-node resource claims from non-terminal *jobs*) is **not** ported
//! here: it walks each job's `Resources.{CpuMillicores,MemoryBytes,GPUs}`,
//! and [`crate::record::JobRecord`] has no resource-request fields yet —
//! those land with the full `coordinatorpb.Job` proto in Phase 4
//! (`helion-api`), same gap `lib.rs`'s scope doc comment already calls out
//! for `node_selector`/`Inputs`/`WorkflowID`. [`NodeUsage`] and
//! [`apply_usage`] don't depend on that shape (they take an already-built
//! usage map), so they port cleanly today; a Phase-4 follow-up wires a real
//! `compute_node_usage` once `JobRecord` carries resource requests.

use std::collections::HashMap;

use crate::node_record::NodeRecord;

/// Resources currently claimed on a node by jobs dispatched there but not
/// yet terminal. Mirrors Go's `NodeUsage`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NodeUsage {
    pub cpu_millicores: u32,
    pub memory_bytes: u64,
    pub gpus: u32,
}

/// Returns `nodes` with `cpu_millicores`, `total_mem_bytes`, and
/// `total_gpus` reduced by `usage`, so policies and the GPU-capacity filter
/// see resources actually free for new work rather than raw heartbeat
/// totals. Nodes with no usage entry pass through unmodified. Mirrors
/// `applyUsage`.
pub fn apply_usage(nodes: &[NodeRecord], usage: Option<&HashMap<String, NodeUsage>>) -> Vec<NodeRecord> {
    let Some(usage) = usage else {
        return nodes.to_vec();
    };
    if usage.is_empty() {
        return nodes.to_vec();
    }
    nodes
        .iter()
        .map(|n| match usage.get(&n.node_id) {
            None => n.clone(),
            Some(u) => {
                let mut adj = n.clone();
                adj.cpu_millicores = sat_sub_u32(n.cpu_millicores, u.cpu_millicores);
                adj.total_mem_bytes = sat_sub_u64(n.total_mem_bytes, u.memory_bytes);
                adj.total_gpus = sat_sub_u32(n.total_gpus, u.gpus);
                adj
            }
        })
        .collect()
}

/// Subtracts without underflow — usage can briefly exceed a node's
/// last-reported total (e.g. a stale heartbeat), in which case "0 free" is
/// the correct answer. Mirrors `satSub32`.
fn sat_sub_u32(a: u32, b: u32) -> u32 {
    a.saturating_sub(b)
}

/// Mirrors `satSub64`.
fn sat_sub_u64(a: u64, b: u64) -> u64 {
    a.saturating_sub(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, cpu: u32, mem: u64, gpus: u32) -> NodeRecord {
        let mut n = NodeRecord::new(id, "10.0.0.1:9090");
        n.cpu_millicores = cpu;
        n.total_mem_bytes = mem;
        n.total_gpus = gpus;
        n
    }

    #[test]
    fn no_usage_map_passes_through_unmodified() {
        let nodes = vec![node("n1", 4000, 8_000_000_000, 2)];
        let out = apply_usage(&nodes, None);
        assert_eq!(out[0].cpu_millicores, 4000);
    }

    #[test]
    fn empty_usage_map_passes_through_unmodified() {
        let nodes = vec![node("n1", 4000, 8_000_000_000, 2)];
        let out = apply_usage(&nodes, Some(&HashMap::new()));
        assert_eq!(out[0].cpu_millicores, 4000);
    }

    #[test]
    fn subtracts_claimed_resources() {
        let nodes = vec![node("n1", 4000, 8_000_000_000, 2)];
        let mut usage = HashMap::new();
        usage.insert("n1".to_string(), NodeUsage { cpu_millicores: 1000, memory_bytes: 2_000_000_000, gpus: 1 });
        let out = apply_usage(&nodes, Some(&usage));
        assert_eq!(out[0].cpu_millicores, 3000);
        assert_eq!(out[0].total_mem_bytes, 6_000_000_000);
        assert_eq!(out[0].total_gpus, 1);
    }

    #[test]
    fn saturates_at_zero_when_usage_exceeds_total() {
        let nodes = vec![node("n1", 1000, 1_000, 1)];
        let mut usage = HashMap::new();
        usage.insert("n1".to_string(), NodeUsage { cpu_millicores: 5000, memory_bytes: 5_000, gpus: 9 });
        let out = apply_usage(&nodes, Some(&usage));
        assert_eq!(out[0].cpu_millicores, 0);
        assert_eq!(out[0].total_mem_bytes, 0);
        assert_eq!(out[0].total_gpus, 0);
    }

    #[test]
    fn node_without_usage_entry_passes_through() {
        let nodes = vec![node("n1", 4000, 0, 0), node("n2", 2000, 0, 0)];
        let mut usage = HashMap::new();
        usage.insert("n1".to_string(), NodeUsage { cpu_millicores: 1000, ..Default::default() });
        let out = apply_usage(&nodes, Some(&usage));
        assert_eq!(out[1].cpu_millicores, 2000);
    }
}
