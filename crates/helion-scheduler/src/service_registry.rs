//! Coordinator-side registry of live inference-service endpoints.
//!
//! Ported from `internal/cluster/service_registry.go`. In-memory only, by
//! design — see that file's module doc comment: entries are live-state
//! signals, not historical records, and a coordinator restart is
//! self-healing within one probe cycle as nodes re-report.

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::SystemTime;

/// Mirrors `coordinatorpb.ServiceEndpoint`. Not persisted, so this is a
/// plain struct rather than a `prost::Message` — there is no wire/storage
/// round trip to support.
#[derive(Clone, Debug, PartialEq)]
pub struct ServiceEndpoint {
    pub job_id: String,
    pub node_id: String,
    pub address: String,
    pub port: u32,
    pub health_path: String,
    pub ready: bool,
    pub updated_at: SystemTime,
    /// Inherited from the job's `JobRecord::owner_principal` (feature 36)
    /// so `GET /api/services/{job_id}`'s authz can check the endpoint's
    /// owner against the job's owner.
    pub owner_principal: String,
}

/// Holds the current readiness map. Safe for concurrent use.
#[derive(Default)]
pub struct ServiceRegistry {
    endpoints: RwLock<HashMap<String, ServiceEndpoint>>,
}

impl ServiceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the latest readiness state for a service job. A blank
    /// `job_id` is silently ignored, mirroring `Upsert`'s guard.
    pub fn upsert(&self, mut endpoint: ServiceEndpoint) {
        if endpoint.job_id.is_empty() {
            return;
        }
        if endpoint.updated_at == SystemTime::UNIX_EPOCH {
            endpoint.updated_at = SystemTime::now();
        }
        self.endpoints
            .write()
            .expect("endpoints lock poisoned")
            .insert(endpoint.job_id.clone(), endpoint);
    }

    /// Returns the endpoint recorded for `job_id`, or `None` if no service
    /// has ever reported ready for this job. A non-ready entry is still
    /// returned — callers needing the "is currently ready" signal should
    /// check `endpoint.ready`.
    pub fn get(&self, job_id: &str) -> Option<ServiceEndpoint> {
        self.endpoints
            .read()
            .expect("endpoints lock poisoned")
            .get(job_id)
            .cloned()
    }

    /// Removes the entry for `job_id`. Call when the underlying service
    /// job reaches a terminal state so stale entries don't linger.
    pub fn delete(&self, job_id: &str) {
        self.endpoints
            .write()
            .expect("endpoints lock poisoned")
            .remove(job_id);
    }

    pub fn count(&self) -> usize {
        self.endpoints
            .read()
            .expect("endpoints lock poisoned")
            .len()
    }

    /// A defensive copy of every currently tracked endpoint.
    pub fn snapshot(&self) -> Vec<ServiceEndpoint> {
        self.endpoints
            .read()
            .expect("endpoints lock poisoned")
            .values()
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(job_id: &str, ready: bool) -> ServiceEndpoint {
        ServiceEndpoint {
            job_id: job_id.to_string(),
            node_id: "node-1".to_string(),
            address: "10.0.0.1".to_string(),
            port: 8080,
            health_path: "/healthz".to_string(),
            ready,
            updated_at: SystemTime::now(),
            owner_principal: String::new(),
        }
    }

    #[test]
    fn upsert_then_get_round_trips() {
        let reg = ServiceRegistry::new();
        reg.upsert(endpoint("job-1", true));
        let got = reg.get("job-1").unwrap();
        assert!(got.ready);
    }

    #[test]
    fn upsert_blank_job_id_is_ignored() {
        let reg = ServiceRegistry::new();
        reg.upsert(endpoint("", true));
        assert_eq!(reg.count(), 0);
    }

    #[test]
    fn upsert_overwrites_previous_state() {
        let reg = ServiceRegistry::new();
        reg.upsert(endpoint("job-1", false));
        reg.upsert(endpoint("job-1", true));
        assert!(reg.get("job-1").unwrap().ready);
        assert_eq!(reg.count(), 1);
    }

    #[test]
    fn delete_removes_entry() {
        let reg = ServiceRegistry::new();
        reg.upsert(endpoint("job-1", true));
        reg.delete("job-1");
        assert!(reg.get("job-1").is_none());
        assert_eq!(reg.count(), 0);
    }

    #[test]
    fn snapshot_returns_empty_vec_when_empty() {
        let reg = ServiceRegistry::new();
        assert_eq!(reg.snapshot(), Vec::new());
    }

    #[test]
    fn get_missing_returns_none() {
        let reg = ServiceRegistry::new();
        assert!(reg.get("nope").is_none());
    }
}
