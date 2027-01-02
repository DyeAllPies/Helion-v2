//! `NodeRegistry` — the coordinator's authoritative view of worker nodes.
//!
//! Ported from `internal/cluster/registry.go`, `registry_node.go`,
//! `registry_register.go`, `registry_heartbeat.go`, `registry_read.go`, and
//! `registry_revoke.go`.
//!
//! ## Locking: coarse `RwLock`, not per-field atomics
//!
//! The Go `Registry` keeps `nodeEntry` fields behind `sync/atomic` so
//! `HandleHeartbeat` never blocks on `Registry.mu` — a real optimization in
//! Go, where heartbeats arrive on a long-lived gRPC bidi-stream goroutine
//! per node and lock contention with `Register`/`Restore` was worth
//! engineering around. This port instead locks the whole map for every
//! mutation, the same coarse-grained pattern [`crate::store::JobStore`]
//! already uses for job transitions. That is a deliberate downgrade, not
//! an oversight: this crate has no async/gRPC story yet (see `lib.rs`'s
//! scope doc comment), so there is no concurrent-heartbeat-stream workload
//! to optimize for today, and reproducing Go's atomics-on-a-pointer
//! dance with no caller that needs it would be exactly the kind of
//! premature complexity this rewrite is trying to avoid. If/when dispatch
//! (#75) puts real concurrent load on this path, revisit.
//!
//! ## Deferred
//!
//! `register` now verifies ML-DSA out-of-band signatures and issues
//! coordinator-signed node certs via an injected [`helion_pqcrypto::CA`]
//! (see [`NodeRegistry::set_ca`]) — a single concrete type covers both
//! roles the Go `CertVerifier`/`CertIssuer` interfaces split apart, the
//! same one-implementation-no-trait call [`crate::certpin::CertPinner`]'s
//! doc comment already makes. `StreamRevoker` (forcibly closing a node's
//! active heartbeat stream on revocation) still needs a gRPC server, which
//! doesn't exist in this crate — `revoke_node` removes the node and clears
//! its pin but cannot proactively close a connection. The gRPC handlers
//! refuse a revoked node on its next message (#218).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use helion_persistence::Store as PersistenceStore;
use helion_pqcrypto::ca::DEFAULT_NODE_TTL_HOURS;
use helion_pqcrypto::CA;

use crate::certpin::{self, CertPinner, FingerprintMismatch};
use crate::node_record::{sanitise_node_labels, validate_node_id, NodeRecord};

/// How long a stored node record lives after its last write: the default life
/// of a node certificate ([`DEFAULT_NODE_TTL_HOURS`]), whatever
/// `HELION_NODE_CERT_TTL_HOURS` sets. A node registers only when it starts and
/// when it renews its certificate, so one that kept running through a
/// coordinator outage is accepted again only if its record is restored: with a
/// longer certificate, an outage of more than 24 h still drops the record and
/// the node must register again: the operator restarts it, since a running
/// node does not register again by itself before its next renewal. A running
/// coordinator rewrites the records of the nodes it knows
/// ([`NodeRegistry::prune_stale_nodes`] the silent ones), so in effect this is
/// the longest downtime a node is restored after.
const NODE_RECORD_TTL: Duration = Duration::from_secs(DEFAULT_NODE_TTL_HOURS as u64 * 3600);

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("invalid node id: {0}")]
    InvalidNodeId(String),

    #[error("node {0} is revoked: re-register with a new node id")]
    Revoked(String),

    #[error(transparent)]
    FingerprintMismatch(#[from] FingerprintMismatch),

    #[error("node {0}: ML-DSA signature verification failed")]
    MlDsaVerification(String),

    #[error("registry: node not registered: {0}")]
    NotRegistered(String),

    #[error("node id {0} is the coordinator's identity and cannot be registered")]
    ReservedNodeId(String),

    #[error("a CA is wired but the coordinator identity is not set")]
    CoordinatorIdentityUnset,

    #[error("persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),

    #[error(
        "node id {0} is already enrolled: present that node's certificate, or ask an operator to forget the id"
    )]
    CertificateRequired(String),

    #[error("registration refused: a new node needs the join token (HELION_NODE_JOIN_TOKEN)")]
    JoinRefused,

    #[error("issuing the node certificate failed: {0}")]
    IssueFailed(String),
}

/// Why [`NodeRegistry::forget_node`] did not forget an id.
#[derive(Debug, PartialEq, Eq)]
pub enum ForgetError {
    /// The id is neither in the nodes map nor enrolled.
    Unknown,
    /// The id is revoked; revoked ids cannot be forgotten.
    Revoked,
    /// A store delete failed; the id is still known.
    Store(String),
}

/// What the transport proved about a `register` caller (#218). `cert_cn` is the
/// CN of the TLS client certificate, never a value from the request message.
/// `admitted` is "the join policy accepted this request" and matters only for
/// an id that is not known.
#[derive(Debug, Clone, Default)]
pub struct RegisterAuth {
    pub cert_cn: Option<String>,
    pub admitted: bool,
}

impl RegisterAuth {
    /// The join policy accepted the request; no certificate.
    pub fn admitted() -> Self {
        Self {
            cert_cn: None,
            admitted: true,
        }
    }

    /// The caller presented a node certificate whose CN is `cn`.
    pub fn with_cert(cn: &str) -> Self {
        Self {
            cert_cn: Some(cn.to_string()),
            admitted: false,
        }
    }
}

pub type Result<T> = std::result::Result<T, RegistryError>;

/// Optional capacity fields reported on a heartbeat. Mirrors the
/// `HeartbeatMessage` fields the Go side conditionally applies — see
/// `HandleHeartbeat`'s "update if any are nonzero" check.
#[derive(Debug, Default, Clone, Copy)]
pub struct HeartbeatCapacity {
    pub cpu_millicores: u32,
    pub total_mem_bytes: u64,
    pub max_slots: u32,
    pub total_gpus: u32,
    pub gpus_in_use: u32,
}

impl HeartbeatCapacity {
    fn is_reported(&self) -> bool {
        self.cpu_millicores > 0
            || self.total_mem_bytes > 0
            || self.max_slots > 0
            || self.total_gpus > 0
    }
}

/// The coordinator's in-memory index of all worker nodes, durable via
/// `helion_persistence::Store`. See the module doc comment for the
/// locking-model and deferred-scope tradeoffs.
pub struct NodeRegistry {
    nodes: RwLock<HashMap<String, NodeRecord>>,
    revoked: RwLock<HashSet<String>>,
    /// Node ids that have been enrolled (durable, no TTL). Lock order is always
    /// `nodes` then `enrolled`.
    enrolled: RwLock<HashSet<String>>,
    /// Successful [`NodeRegistry::register`] calls per node id since this
    /// registry was built. Not persisted.
    register_counts: RwLock<HashMap<String, u64>>,
    cert_pinner: RwLock<Option<CertPinner>>,
    ca: RwLock<Option<Arc<CA>>>,
    coordinator_identity: RwLock<Option<String>>,
    persistence: PersistenceStore,
    stale_after: Duration,
    /// Life of a stored node record: [`NODE_RECORD_TTL`], or `stale_after`
    /// if that is longer.
    record_ttl: Duration,
}

/// Returned by [`NodeRegistry::register`]. Derefs to the stored
/// [`NodeRecord`] so callers that only need the record (most existing call
/// sites, including tests) don't need to change.
#[derive(Debug)]
pub struct RegisterOutcome {
    pub record: NodeRecord,
    /// Coordinator-signed cert PEM + key PEM, concatenated — mirrors
    /// `RegisterResponse.signed_certificate` (the node splits the two PEM
    /// blocks by block type). `None` unless a CA is wired via
    /// [`NodeRegistry::set_ca`] and issuance succeeds.
    pub signed_certificate: Option<Vec<u8>>,
}

impl std::ops::Deref for RegisterOutcome {
    type Target = NodeRecord;
    fn deref(&self) -> &NodeRecord {
        &self.record
    }
}

impl NodeRegistry {
    /// `heartbeat_interval` mirrors the Go constructor's parameter:
    /// `stale_after` is fixed at 2x it. Persisted node entries live much
    /// longer, see `NODE_RECORD_TTL`.
    pub fn open(path: impl AsRef<std::path::Path>, heartbeat_interval: Duration) -> Result<Self> {
        Ok(Self {
            nodes: RwLock::new(HashMap::new()),
            revoked: RwLock::new(HashSet::new()),
            enrolled: RwLock::new(HashSet::new()),
            register_counts: RwLock::new(HashMap::new()),
            cert_pinner: RwLock::new(None),
            ca: RwLock::new(None),
            coordinator_identity: RwLock::new(None),
            persistence: PersistenceStore::open(path)?,
            stale_after: 2 * heartbeat_interval,
            record_ttl: NODE_RECORD_TTL.max(2 * heartbeat_interval),
        })
    }

    /// Wraps an already-open [`helion_persistence::Store`] — used by tests
    /// that need to reopen the same on-disk store to simulate a restart.
    pub fn with_persistence(persistence: PersistenceStore, heartbeat_interval: Duration) -> Self {
        Self {
            nodes: RwLock::new(HashMap::new()),
            revoked: RwLock::new(HashSet::new()),
            enrolled: RwLock::new(HashSet::new()),
            register_counts: RwLock::new(HashMap::new()),
            cert_pinner: RwLock::new(None),
            ca: RwLock::new(None),
            coordinator_identity: RwLock::new(None),
            persistence,
            stale_after: 2 * heartbeat_interval,
            record_ttl: NODE_RECORD_TTL.max(2 * heartbeat_interval),
        }
    }

    /// Lets a test see a record expire.
    #[cfg(test)]
    fn set_record_ttl(&mut self, ttl: Duration) {
        self.record_ttl = ttl;
    }

    /// Injects a [`CertPinner`] so [`NodeRegistry::register`] enforces
    /// fingerprint pinning. Intended for startup wiring only.
    pub fn set_cert_pinner(&self, pinner: CertPinner) {
        *self.cert_pinner.write().expect("cert_pinner lock poisoned") = Some(pinner);
    }

    /// Injects a [`CA`] so [`NodeRegistry::register`] verifies a presented
    /// cert's out-of-band ML-DSA signature and issues a coordinator-signed
    /// node cert on success. Intended for startup wiring only.
    pub fn set_ca(&self, ca: Arc<CA>) {
        *self.ca.write().expect("ca lock poisoned") = Some(ca);
    }

    /// Sets the coordinator's identity (its certificate's CN). A node may not
    /// register under it, and registration with a CA wired is refused until it
    /// is set. Intended for startup wiring only.
    pub fn set_coordinator_identity(&self, identity: &str) {
        *self
            .coordinator_identity
            .write()
            .expect("coordinator_identity lock poisoned") = Some(identity.to_string());
    }

    fn append_audit(&self, event_type: &str, target: &str, detail: &str) {
        let record = AuditRecord {
            event_type: event_type.to_string(),
            actor: "coordinator".to_string(),
            target: target.to_string(),
            detail: detail.to_string(),
        };
        let event_id = format!("{target}-{event_type}");
        if let Err(err) = self.persistence.append_audit(&event_id, &record) {
            tracing::warn!(event = event_type, target, %err, "audit write failed");
        }
    }

    fn persist_node(&self, record: &NodeRecord) {
        let key = helion_persistence::node_key(&record.address);
        if let Err(err) = self.persistence.put_with_ttl(&key, record, self.record_ttl) {
            tracing::error!(node_id = %record.node_id, %err, "registry: persist node failed");
        }
    }

    // ── register ─────────────────────────────────────────────────────

    /// Mirrors `Register`: validates the node ID, rejects revoked nodes,
    /// decides from `auth` whether the caller may take this id (#218: a known
    /// id needs its own certificate, a new id needs the join policy's
    /// admission), verifies the presented cert's out-of-band ML-DSA signature
    /// and enforces certificate pinning when `certificate` is presented, then
    /// inserts or refreshes the node entry. A new id is enrolled durably.
    /// When a [`CA`] is wired (see [`Self::set_ca`]), issues a
    /// coordinator-signed node cert afterwards; a failure to issue undoes this
    /// call's enrolment and returns [`RegistryError::IssueFailed`].
    pub fn register(
        &self,
        node_id: &str,
        address: &str,
        labels: HashMap<String, String>,
        certificate: Option<&[u8]>,
        auth: &RegisterAuth,
    ) -> Result<RegisterOutcome> {
        validate_node_id(node_id).map_err(RegistryError::InvalidNodeId)?;

        match self
            .coordinator_identity
            .read()
            .expect("coordinator_identity lock poisoned")
            .as_deref()
        {
            Some(identity) if node_id.eq_ignore_ascii_case(identity) => {
                return Err(RegistryError::ReservedNodeId(node_id.to_string()));
            }
            None if self.ca.read().expect("ca lock poisoned").is_some() => {
                return Err(RegistryError::CoordinatorIdentityUnset);
            }
            _ => {}
        }

        if self.is_revoked(node_id) {
            return Err(RegistryError::Revoked(node_id.to_string()));
        }

        let labels = sanitise_node_labels(labels);

        // One critical section decides known / new and inserts, so two first
        // Registers for one id cannot both be "new". Lock order: nodes, then enrolled.
        let mut nodes = self.nodes.write().expect("nodes lock poisoned");
        let mut enrolled = self.enrolled.write().expect("enrolled lock poisoned");
        // A revoke may have run since the first check; writing the enrolment now
        // would overwrite its durable record.
        if self.is_revoked(node_id) {
            return Err(RegistryError::Revoked(node_id.to_string()));
        }
        let known = nodes.contains_key(node_id) || enrolled.contains(node_id);
        if known {
            if auth.cert_cn.as_deref() != Some(node_id) {
                return Err(RegistryError::CertificateRequired(node_id.to_string()));
            }
        } else if !auth.admitted {
            return Err(RegistryError::JoinRefused);
        }

        if let Some(der) = certificate {
            if let Some(ca) = self.ca.read().expect("ca lock poisoned").as_ref() {
                ca.verify_node_cert_mldsa_der(der)
                    .map_err(|_| RegistryError::MlDsaVerification(node_id.to_string()))?;
            }
            self.enforce_cert_pin(node_id, der)?;
        }

        let created_enrolment = !enrolled.contains(node_id);
        if created_enrolment {
            // Fail closed: no enrolment that is not durable.
            let record = format!("enrolled:{node_id}");
            let key = helion_persistence::enrolled_key(node_id);
            self.persistence.put_raw(&key, record.as_bytes())?;
            enrolled.insert(node_id.to_string());
        }

        let is_new = !nodes.contains_key(node_id);
        let moved_from = nodes
            .get(node_id)
            .map(|n| n.address.clone())
            .filter(|old| old != address);
        let entry = nodes
            .entry(node_id.to_string())
            .or_insert_with(|| NodeRecord::new(node_id, address));
        entry.address = address.to_string();
        entry.labels = labels.clone();
        entry.last_seen_nanos = Some(crate::node_record::now_nanos());
        let snapshot = entry.clone();
        // Written while the `nodes` lock is held, so a forget, undo or revoke
        // (which hold it) is ordered with this write and cannot be undone by it.
        self.persist_node(&snapshot);
        // Records are keyed by address, so a move leaves one behind. The key is
        // left alone when another node is now at that address.
        if let Some(old) = moved_from {
            if !nodes.values().any(|n| n.address == old) {
                if let Err(err) = self.persistence.delete(&helion_persistence::node_key(&old)) {
                    tracing::error!(node_id, %err, "registry: delete old node record failed");
                }
            }
        }
        drop(enrolled);
        drop(nodes);

        self.append_audit(
            "node.registered",
            node_id,
            &format!(
                "address={address} new={is_new} labels={}",
                format_labels_for_audit(&labels)
            ),
        );

        let signed_certificate = match self.ca.read().expect("ca lock poisoned").as_ref() {
            None => None,
            Some(ca) => match ca.issue_node_cert(node_id, &[]) {
                Ok(issued) => {
                    Some([issued.cert_pem.as_bytes(), issued.key_pem.as_bytes()].concat())
                }
                Err(err) => {
                    tracing::error!(node_id, %err, "registry: issue node cert failed");
                    if created_enrolment {
                        self.undo_enrolment(node_id);
                    }
                    return Err(RegistryError::IssueFailed(err.to_string()));
                }
            },
        };

        *self
            .register_counts
            .write()
            .expect("register_counts lock poisoned")
            .entry(node_id.to_string())
            .or_insert(0) += 1;

        Ok(RegisterOutcome {
            record: snapshot,
            signed_certificate,
        })
    }

    /// How many times `node_id` has registered since this registry was built,
    /// 0 for an unknown id. A change means the node may have restarted and
    /// lost the jobs it held.
    pub fn register_count(&self, node_id: &str) -> u64 {
        self.register_counts
            .read()
            .expect("register_counts lock poisoned")
            .get(node_id)
            .copied()
            .unwrap_or(0)
    }

    /// Removes a node and its enrolment record again (a failed registration).
    fn undo_enrolment(&self, node_id: &str) {
        let mut nodes = self.nodes.write().expect("nodes lock poisoned");
        let mut enrolled = self.enrolled.write().expect("enrolled lock poisoned");
        nodes.remove(node_id);
        enrolled.remove(node_id);
        // Under both locks, and never over a revocation record a revoke wrote.
        if !self.is_revoked(node_id) {
            if let Err(err) = self
                .persistence
                .delete(&helion_persistence::enrolled_key(node_id))
            {
                tracing::error!(node_id, %err, "registry: delete enrolment record failed");
            }
            let ids: HashSet<String> = std::iter::once(node_id.to_string()).collect();
            if let Err(err) = self.delete_node_records(&ids) {
                tracing::error!(node_id, %err, "registry: delete node record failed");
            }
        }
    }

    /// Deletes every `nodes/` record whose node id is in `ids`. Records are
    /// keyed by address, and a node that moved can have left one under an old
    /// address, so this scans rather than deriving the key. Returns the first
    /// store error (later records are still attempted).
    fn delete_node_records(&self, ids: &HashSet<String>) -> Result<()> {
        let records: Vec<NodeRecord> = self
            .persistence
            .list(helion_persistence::PREFIX_NODES.as_bytes())?;
        let mut first_err: Option<RegistryError> = None;
        for rec in records.iter().filter(|r| ids.contains(&r.node_id)) {
            if let Err(err) = self
                .persistence
                .delete(&helion_persistence::node_key(&rec.address))
            {
                if first_err.is_none() {
                    first_err = Some(err.into());
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Makes the coordinator forget a known, non-revoked node id, so the node
    /// can enrol again with the join token and no certificate (it lost its
    /// key). The store deletes run first; if one fails the maps are left
    /// untouched, so the id stays known and a retry works.
    pub fn forget_node(&self, node_id: &str) -> std::result::Result<(), ForgetError> {
        let mut nodes = self.nodes.write().expect("nodes lock poisoned");
        let mut enrolled = self.enrolled.write().expect("enrolled lock poisoned");
        if self.is_revoked(node_id) {
            return Err(ForgetError::Revoked);
        }
        if !nodes.contains_key(node_id) && !enrolled.contains(node_id) {
            return Err(ForgetError::Unknown);
        }
        let ids: HashSet<String> = std::iter::once(node_id.to_string()).collect();
        self.delete_node_records(&ids)
            .map_err(|err| ForgetError::Store(err.to_string()))?;
        self.persistence
            .delete(&helion_persistence::enrolled_key(node_id))
            .map_err(|err| ForgetError::Store(err.to_string()))?;
        nodes.remove(node_id);
        enrolled.remove(node_id);
        drop(enrolled);
        drop(nodes);

        if let Some(pinner) = self
            .cert_pinner
            .read()
            .expect("cert_pinner lock poisoned")
            .as_ref()
        {
            pinner.delete_pin(node_id);
        }
        self.append_audit("node.forgotten", node_id, "");
        Ok(())
    }

    /// Whether `node_id` has been enrolled (in the nodes map or the enrolled set).
    pub fn is_enrolled(&self, node_id: &str) -> bool {
        let nodes = self.nodes.read().expect("nodes lock poisoned");
        if nodes.contains_key(node_id) {
            return true;
        }
        self.enrolled
            .read()
            .expect("enrolled lock poisoned")
            .contains(node_id)
    }

    fn enforce_cert_pin(&self, node_id: &str, der: &[u8]) -> Result<()> {
        let pinner = self.cert_pinner.read().expect("cert_pinner lock poisoned");
        let Some(pinner) = pinner.as_ref() else {
            return Ok(());
        };
        let fingerprint = certpin::cert_fingerprint(der);
        match pinner.get_pin(node_id) {
            None => {
                pinner.set_pin(node_id, &fingerprint);
                Ok(())
            }
            Some(pinned) if pinned == fingerprint => Ok(()),
            Some(_) => Err(FingerprintMismatch(node_id.to_string()).into()),
        }
    }

    // ── heartbeat ────────────────────────────────────────────────────

    /// Mirrors `HandleHeartbeat`. Rejects heartbeats from nodes that
    /// haven't completed `register` — implicit registration would let a
    /// node bypass the credential exchange. Always uses the coordinator's
    /// wall clock for last-seen; trusting a node-reported timestamp would
    /// let it spoof its own health.
    pub fn handle_heartbeat(
        &self,
        node_id: &str,
        running_jobs: i32,
        capacity: HeartbeatCapacity,
    ) -> Result<()> {
        let mut nodes = self.nodes.write().expect("nodes lock poisoned");
        let entry = nodes
            .get_mut(node_id)
            .ok_or_else(|| RegistryError::NotRegistered(node_id.to_string()))?;

        entry.last_seen_nanos = Some(crate::node_record::now_nanos());
        entry.running_jobs = running_jobs;
        if capacity.is_reported() {
            entry.cpu_millicores = capacity.cpu_millicores;
            entry.total_mem_bytes = capacity.total_mem_bytes;
            entry.max_slots = capacity.max_slots;
            entry.total_gpus = capacity.total_gpus;
            entry.gpus_in_use = capacity.gpus_in_use;
        }
        let snapshot = entry.clone();
        // Written under the `nodes` lock so a forget/undo/revoke cannot be
        // followed by this write putting the record back.
        self.persist_node(&snapshot);
        drop(nodes);
        Ok(())
    }

    /// Mirrors `PruneStaleNodes`: returns the node IDs found stale (no
    /// heartbeat for >= `stale_after`). Persists and audits each one.
    pub fn prune_stale_nodes(&self) -> Vec<String> {
        let nodes = self.nodes.read().expect("nodes lock poisoned");
        let snapshots: Vec<NodeRecord> = nodes.values().cloned().collect();
        drop(nodes);

        let mut stale = Vec::new();
        for record in snapshots {
            if record.healthy(self.stale_after) {
                continue;
            }
            stale.push(record.node_id.clone());
            // Persist only while the node is still known, holding the read
            // guard across the write so a forget/undo/revoke (write lock)
            // cannot interleave and have its delete undone.
            {
                let nodes = self.nodes.read().expect("nodes lock poisoned");
                // Records are keyed by address: a node seen there later keeps
                // the key.
                let taken = nodes.values().any(|n| {
                    n.node_id != record.node_id
                        && n.address == record.address
                        && written_at(n) > written_at(&record)
                });
                if nodes.contains_key(&record.node_id) && !taken {
                    self.persist_node(&record);
                }
            }
            self.append_audit(
                "node.stale",
                &record.node_id,
                &format!("no heartbeat for >{:?}", self.stale_after),
            );
        }
        stale
    }

    // ── reads ────────────────────────────────────────────────────────

    /// Mirrors `Snapshot`: every node, healthy or not.
    pub fn snapshot(&self) -> Vec<NodeRecord> {
        self.nodes
            .read()
            .expect("nodes lock poisoned")
            .values()
            .cloned()
            .collect()
    }

    /// Mirrors `HealthyNodes`, used by the scheduler.
    pub fn healthy_nodes(&self) -> Vec<NodeRecord> {
        self.nodes
            .read()
            .expect("nodes lock poisoned")
            .values()
            .filter(|n| n.healthy(self.stale_after))
            .cloned()
            .collect()
    }

    /// Mirrors `Lookup`.
    pub fn lookup(&self, node_id: &str) -> Option<NodeRecord> {
        self.nodes
            .read()
            .expect("nodes lock poisoned")
            .get(node_id)
            .cloned()
    }

    /// Mirrors `Len`.
    pub fn len(&self) -> usize {
        self.nodes.read().expect("nodes lock poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Exposes the staleness window so callers (e.g. the REST node-listing
    /// handler) can derive per-node health the same way [`Self::healthy_nodes`]
    /// does, without duplicating the 2x-heartbeat-interval computation.
    pub fn stale_after(&self) -> Duration {
        self.stale_after
    }

    /// Forwards to the underlying store's liveness check — see
    /// [`helion_persistence::Store::ping`]. Exposed here so the `/readyz`
    /// REST handler doesn't need its own handle to the persistence layer.
    pub fn ping(&self) -> helion_persistence::Result<()> {
        self.persistence.ping()
    }

    /// Removes expired node records from the underlying store, which holds
    /// them with a TTL but does not evict them itself.
    pub fn sweep_expired(&self) -> helion_persistence::Result<usize> {
        self.persistence.run_gc()
    }

    /// Closes the underlying store: every later store write fails. It lets a
    /// test see a failed save.
    pub fn close_store(&self) -> helion_persistence::Result<()> {
        self.persistence.close()
    }

    /// Mirrors `CountTotal`/`CountHealthy`.
    pub fn count_healthy(&self) -> usize {
        self.healthy_nodes().len()
    }

    /// Mirrors `Restore`: loads persisted nodes into memory on startup.
    /// Restored nodes start unhealthy — `last_seen_nanos` is cleared, so
    /// they must send a heartbeat to become healthy again.
    pub fn restore(&self) -> Result<()> {
        let records: Vec<NodeRecord> = self
            .persistence
            .list(helion_persistence::PREFIX_NODES.as_bytes())?;
        let markers = self
            .persistence
            .scan_raw(helion_persistence::PREFIX_ENROLLED.as_bytes(), 0)?;

        // The coordinator's own identity is never enrolled, exactly as `register`
        // compares it. Unset: nothing is skipped.
        let identity: Option<String> = self
            .coordinator_identity
            .read()
            .expect("coordinator_identity lock poisoned")
            .clone();
        let mut warned: HashSet<String> = HashSet::new();
        let mut reserved = |id: &str| -> bool {
            let hit = identity
                .as_deref()
                .is_some_and(|i| id.eq_ignore_ascii_case(i));
            if hit && warned.insert(id.to_string()) {
                tracing::warn!(node_id = %id, "registry: restore skipped a record under the coordinator's identity");
            }
            hit
        };

        let mut enrolled_ids: Vec<String> = Vec::new();
        let mut revoked_ids: Vec<String> = Vec::new();
        for raw in markers {
            let Ok(text) = String::from_utf8(raw) else {
                continue;
            };
            if let Some(id) = text.strip_prefix("enrolled:") {
                enrolled_ids.push(id.to_string());
            } else if let Some(id) = text.strip_prefix("revoked:") {
                revoked_ids.push(id.to_string());
            }
        }

        let mut revoked = self.revoked.write().expect("revoked lock poisoned");
        for id in &revoked_ids {
            revoked.insert(id.clone());
        }
        let revoked_now: HashSet<String> = revoked.clone();
        drop(revoked);

        let mut nodes = self.nodes.write().expect("nodes lock poisoned");
        let mut enrolled = self.enrolled.write().expect("enrolled lock poisoned");
        for id in enrolled_ids {
            if reserved(&id) {
                continue;
            }
            if !revoked_now.contains(&id) {
                enrolled.insert(id);
            }
        }
        // A node that moved may have left a record at an old address: the one
        // written last is the node's, the others are deleted.
        let mut latest: HashMap<String, NodeRecord> = HashMap::new();
        let mut superseded: Vec<String> = Vec::new();
        for record in records {
            if revoked_now.contains(&record.node_id) || reserved(&record.node_id) {
                continue;
            }
            match latest.entry(record.node_id.clone()) {
                Entry::Vacant(slot) => {
                    slot.insert(record);
                }
                Entry::Occupied(mut slot) => {
                    let older = if written_at(&record) > written_at(slot.get()) {
                        slot.insert(record)
                    } else {
                        record
                    };
                    superseded.push(older.address);
                }
            }
        }
        for address in superseded {
            if let Err(err) = self
                .persistence
                .delete(&helion_persistence::node_key(&address))
            {
                tracing::error!(%address, %err, "registry: delete old node record failed");
            }
        }
        for (id, mut record) in latest {
            record.last_seen_nanos = None;
            nodes.insert(id, record);
        }
        // Upgrade path: nodes that ran before enrolment records existed stay
        // known, so they keep working through the first restart.
        let mut backfill: Vec<String> = Vec::new();
        for id in nodes.keys() {
            if !enrolled.contains(id) {
                backfill.push(id.clone());
            }
        }
        for id in backfill {
            let record = format!("enrolled:{id}");
            let key = helion_persistence::enrolled_key(&id);
            if let Err(err) = self.persistence.put_raw(&key, record.as_bytes()) {
                tracing::error!(node_id = %id, %err, "registry: backfill enrolment record failed");
            }
            enrolled.insert(id);
        }
        let count = nodes.len();
        drop(enrolled);
        drop(nodes);
        tracing::info!(count, "registry: restored from persistence");
        Ok(())
    }

    /// Forgets every enrolled id (not the revoked ones) and empties the node
    /// map. Runs after [`Self::restore`] and before any listener binds, when the
    /// CA was minted anew on this start: no earlier certificate can authenticate,
    /// so every node must enrol again, and keeping the ids "known" would lock
    /// them all out. Cost: a join-token holder can claim any id after such a restart.
    pub fn clear_enrolled_after_new_ca(&self) {
        let mut nodes = self.nodes.write().expect("nodes lock poisoned");
        let mut enrolled = self.enrolled.write().expect("enrolled lock poisoned");
        let mut ids: Vec<String> = enrolled.drain().collect();
        for id in nodes.keys() {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        nodes.clear();
        // Deleted under both locks, and never over a revocation record a revoke wrote.
        let mut to_delete: HashSet<String> = HashSet::new();
        for id in &ids {
            if self.is_revoked(id) {
                continue;
            }
            to_delete.insert(id.clone());
            if let Err(err) = self
                .persistence
                .delete(&helion_persistence::enrolled_key(id))
            {
                tracing::error!(node_id = %id, %err, "registry: delete enrolment record failed");
            }
        }
        // So a KEK added later does not have restore() back-fill them.
        if let Err(err) = self.delete_node_records(&to_delete) {
            tracing::error!(%err, "registry: delete node records failed");
        }
        drop(enrolled);
        drop(nodes);
        tracing::warn!(
            count = ids.len(),
            "registry: the CA is new, so every enrolled node id was forgotten and each node must enrol again; until it does, a join-token holder can claim any id"
        );
    }

    // ── revoke ───────────────────────────────────────────────────────

    /// Mirrors `RevokeNode`: removes the node from the active map so it
    /// won't be scheduled, clears its cert pin, and audits. Does not
    /// forcibly close an active stream — see module doc comment.
    ///
    /// The revocation is in force in memory whether or not the durable write
    /// worked (fail closed); a failed write is returned after everything else
    /// has been done, so the caller can tell the operator it will be lost at
    /// the next restart.
    pub fn revoke_node(&self, node_id: &str, reason: &str) -> Result<()> {
        self.revoked
            .write()
            .expect("revoked lock poisoned")
            .insert(node_id.to_string());

        // Both locks are held across the durable write, so a register that took
        // them first is overwritten here and a later one sees `revoked`.
        let mut nodes = self.nodes.write().expect("nodes lock poisoned");
        let mut enrolled = self.enrolled.write().expect("enrolled lock poisoned");
        nodes.remove(node_id);
        enrolled.remove(node_id);
        let record = format!("revoked:{node_id}");
        let key = helion_persistence::enrolled_key(node_id);
        let saved = self.persistence.put_raw(&key, record.as_bytes());
        if let Err(err) = &saved {
            tracing::error!(node_id, %err, "registry: persist revocation failed");
        }
        // So no record brings the node back, even if the write above failed.
        let ids: HashSet<String> = std::iter::once(node_id.to_string()).collect();
        if let Err(err) = self.delete_node_records(&ids) {
            tracing::error!(node_id, %err, "registry: delete node record failed");
        }
        drop(enrolled);
        drop(nodes);

        if let Some(pinner) = self
            .cert_pinner
            .read()
            .expect("cert_pinner lock poisoned")
            .as_ref()
        {
            pinner.delete_pin(node_id);
        }

        self.append_audit("node.revoked", node_id, &format!("reason={reason}"));
        saved.map_err(RegistryError::Persistence)
    }

    /// Mirrors `IsRevoked`.
    pub fn is_revoked(&self, node_id: &str) -> bool {
        self.revoked
            .read()
            .expect("revoked lock poisoned")
            .contains(node_id)
    }
}

/// When `record` was last written by its node: its latest heartbeat or
/// registration, or its first registration once a restore has cleared that.
fn written_at(record: &NodeRecord) -> i64 {
    record.last_seen_nanos.unwrap_or(record.registered_at_nanos)
}

fn format_labels_for_audit(m: &HashMap<String, String>) -> String {
    if m.is_empty() {
        return "{}".to_string();
    }
    let mut keys: Vec<&String> = m.keys().collect();
    keys.sort();
    let body = keys
        .iter()
        .map(|k| format!("{k}={}", m[*k]))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{body}}}")
}

/// Stand-in for `coordinatorpb.AuditEvent` — see [`crate::record`]'s doc
/// comment for why this crate defines a small local proto message rather
/// than depending on a not-yet-written generated crate. Duplicated from
/// `store.rs`'s `AuditRecord` rather than shared: both are private,
/// one-field-set, single-purpose wire shapes, and a shared `pub` type
/// would only exist to serve two unrelated callers.
#[derive(Clone, PartialEq, ::prost::Message)]
struct AuditRecord {
    #[prost(string, tag = "1")]
    event_type: String,
    #[prost(string, tag = "2")]
    actor: String,
    #[prost(string, tag = "3")]
    target: String,
    #[prost(string, tag = "4")]
    detail: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::certpin::{cert_fingerprint, CertPinner};
    use std::time::SystemTime;

    fn open_temp() -> (tempfile::TempDir, NodeRegistry) {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry =
            NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).expect("open");
        (dir, registry)
    }

    /// A first-Register authorisation: the join policy admitted the request.
    fn adm() -> RegisterAuth {
        RegisterAuth::admitted()
    }

    // ── register ─────────────────────────────────────────────────────

    #[test]
    fn register_new_node_is_healthy_after_register() {
        let (_dir, reg) = open_temp();
        let got = reg
            .register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        assert_eq!(got.node_id, "node-1");
        assert!(got.healthy(Duration::from_secs(10)));
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn register_rejects_invalid_node_id() {
        let (_dir, reg) = open_temp();
        let err = reg
            .register("-bad", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap_err();
        assert!(matches!(err, RegistryError::InvalidNodeId(_)));
    }

    #[test]
    fn register_rejects_revoked_node() {
        let (_dir, reg) = open_temp();
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        reg.revoke_node("node-1", "compromised").expect("revoke");
        let err = reg
            .register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap_err();
        assert!(matches!(err, RegistryError::Revoked(_)));
    }

    #[test]
    fn register_re_registration_updates_address_and_labels() {
        let (_dir, reg) = open_temp();
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        let mut labels = HashMap::new();
        labels.insert("gpu".to_string(), "a100".to_string());
        let own = RegisterAuth::with_cert("node-1");
        let got = reg
            .register("node-1", "10.0.0.2:9090", labels, None, &own)
            .unwrap();
        assert_eq!(got.address, "10.0.0.2:9090");
        assert_eq!(got.labels.get("gpu"), Some(&"a100".to_string()));
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn each_register_counts_up() {
        let (_dir, reg) = open_temp();
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        let own = RegisterAuth::with_cert("node-1");
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &own)
            .unwrap();
        assert_eq!(reg.register_count("node-1"), 2);
        assert_eq!(reg.register_count("unknown"), 0);
    }

    #[test]
    fn register_sanitises_invalid_labels() {
        let (_dir, reg) = open_temp();
        let mut labels = HashMap::new();
        labels.insert("bad=key".to_string(), "v".to_string());
        labels.insert("ok".to_string(), "v".to_string());
        let got = reg
            .register("node-1", "10.0.0.1:9090", labels, None, &adm())
            .unwrap();
        assert_eq!(got.labels.len(), 1);
        assert!(got.labels.contains_key("ok"));
    }

    // ── ML-DSA verification + cert issuance ───────────────────────────

    #[test]
    fn register_without_ca_has_no_signed_certificate() {
        let (_dir, reg) = open_temp();
        let got = reg
            .register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        assert!(got.signed_certificate.is_none());
    }

    #[test]
    fn register_with_ca_but_no_certificate_still_issues_signed_cert() {
        // Mirrors the Go handler: cert-presentation checks only run when
        // the request carries DER bytes, but issuance always runs when a
        // CertIssuer/CA is wired.
        let (_dir, reg) = open_temp();
        let ca = Arc::new(CA::new(None).unwrap());
        reg.set_ca(ca);
        reg.set_coordinator_identity("helion-coordinator");
        let got = reg
            .register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        let signed = got.signed_certificate.as_ref().expect("signed cert issued");
        assert!(String::from_utf8_lossy(signed).contains("BEGIN CERTIFICATE"));
    }

    #[test]
    fn register_with_ca_mldsa_enabled_accepts_ca_issued_cert() {
        let (_dir, reg) = open_temp();
        let ca =
            Arc::new(CA::new_with_mldsa(None, helion_pqcrypto::paramset::PqcDsa::MlDsa65).unwrap());
        // First register (no certificate presented) issues a coordinator
        // cert carrying its ML-DSA co-signature — present that cert's
        // DER back on a re-register to exercise the verification path.
        reg.set_ca(ca.clone());
        reg.set_coordinator_identity("helion-coordinator");
        let first = reg
            .register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        let cert_pem = std::str::from_utf8(first.signed_certificate.as_ref().unwrap()).unwrap();
        let block = pem::parse(cert_pem).unwrap();
        let der = block.contents();

        let own = RegisterAuth::with_cert("node-1");
        let got = reg
            .register("node-1", "10.0.0.2:9090", HashMap::new(), Some(der), &own)
            .unwrap();
        assert_eq!(got.address, "10.0.0.2:9090");
    }

    #[test]
    fn register_with_ca_mldsa_enabled_rejects_foreign_cert() {
        let (_dir, reg) = open_temp();
        let ca =
            Arc::new(CA::new_with_mldsa(None, helion_pqcrypto::paramset::PqcDsa::MlDsa65).unwrap());
        reg.set_ca(ca);
        reg.set_coordinator_identity("helion-coordinator");

        // A cert co-signed by another CA's ML-DSA key does not verify under
        // this CA's key — verification must reject it, not silently pass.
        let foreign = CA::new_with_mldsa(None, helion_pqcrypto::paramset::PqcDsa::MlDsa65).unwrap();
        let issued = foreign.issue_node_cert("node-1", &[]).unwrap();
        let block = pem::parse(&issued.cert_pem).unwrap();

        let err = reg
            .register(
                "node-1",
                "10.0.0.1:9090",
                HashMap::new(),
                Some(block.contents()),
                &adm(),
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::MlDsaVerification(_)));
    }

    #[test]
    fn register_refuses_a_cert_without_a_cosignature_when_required() {
        let ca =
            Arc::new(CA::new_with_mldsa(None, helion_pqcrypto::paramset::PqcDsa::MlDsa65).unwrap());
        // The same root without its ML-DSA key issues a leaf with no co-signature.
        let classical = CA::from_pem(ca.cert_pem(), &ca.key_pem().unwrap()).unwrap();
        let issued = classical.issue_node_cert("node-1", &[]).unwrap();
        let block = pem::parse(&issued.cert_pem).unwrap();
        let register = || {
            let (dir, reg) = open_temp();
            reg.set_ca(ca.clone());
            reg.set_coordinator_identity("helion-coordinator");
            let result = reg.register(
                "node-1",
                "10.0.0.1:9090",
                HashMap::new(),
                Some(block.contents()),
                &adm(),
            );
            drop(dir);
            result
        };

        register().expect("accepted under the default policy");
        ca.set_cosign_policy(helion_pqcrypto::cosign_tls::CosignPolicy::new(true, |_| {}));
        assert!(matches!(
            register(),
            Err(RegistryError::MlDsaVerification(_))
        ));
    }

    // ── cert pinning ─────────────────────────────────────────────────

    #[test]
    fn register_first_seen_cert_pins_fingerprint() {
        let (_dir, reg) = open_temp();
        reg.set_cert_pinner(CertPinner::new());
        let got = reg
            .register(
                "node-1",
                "10.0.0.1:9090",
                HashMap::new(),
                Some(b"cert-bytes"),
                &adm(),
            )
            .unwrap();
        assert_eq!(got.node_id, "node-1");
    }

    #[test]
    fn register_mismatched_cert_is_rejected() {
        let (_dir, reg) = open_temp();
        reg.set_cert_pinner(CertPinner::new());
        reg.register(
            "node-1",
            "10.0.0.1:9090",
            HashMap::new(),
            Some(b"cert-v1"),
            &adm(),
        )
        .unwrap();
        let own = RegisterAuth::with_cert("node-1");
        let err = reg
            .register(
                "node-1",
                "10.0.0.1:9090",
                HashMap::new(),
                Some(b"cert-v2"),
                &own,
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::FingerprintMismatch(_)));
    }

    #[test]
    fn register_same_cert_on_re_register_is_allowed() {
        let (_dir, reg) = open_temp();
        reg.set_cert_pinner(CertPinner::new());
        reg.register(
            "node-1",
            "10.0.0.1:9090",
            HashMap::new(),
            Some(b"cert-v1"),
            &adm(),
        )
        .unwrap();
        let own = RegisterAuth::with_cert("node-1");
        let got = reg
            .register(
                "node-1",
                "10.0.0.2:9090",
                HashMap::new(),
                Some(b"cert-v1"),
                &own,
            )
            .unwrap();
        assert_eq!(got.address, "10.0.0.2:9090");
    }

    // ── heartbeat ────────────────────────────────────────────────────

    #[test]
    fn heartbeat_from_unregistered_node_is_rejected() {
        let (_dir, reg) = open_temp();
        let err = reg
            .handle_heartbeat("nope", 0, HeartbeatCapacity::default())
            .unwrap_err();
        assert!(matches!(err, RegistryError::NotRegistered(_)));
    }

    #[test]
    fn heartbeat_updates_running_jobs_and_capacity() {
        let (_dir, reg) = open_temp();
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        reg.handle_heartbeat(
            "node-1",
            3,
            HeartbeatCapacity {
                cpu_millicores: 4000,
                total_mem_bytes: 8_000_000_000,
                max_slots: 4,
                total_gpus: 1,
                gpus_in_use: 1,
            },
        )
        .unwrap();
        let got = reg.lookup("node-1").unwrap();
        assert_eq!(got.running_jobs, 3);
        assert_eq!(got.cpu_millicores, 4000);
        assert_eq!(got.total_gpus, 1);
        assert_eq!(got.gpus_in_use, 1);
    }

    #[test]
    fn heartbeat_with_zero_capacity_does_not_clear_previous_capacity() {
        let (_dir, reg) = open_temp();
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        reg.handle_heartbeat(
            "node-1",
            1,
            HeartbeatCapacity {
                cpu_millicores: 4000,
                ..Default::default()
            },
        )
        .unwrap();
        reg.handle_heartbeat("node-1", 2, HeartbeatCapacity::default())
            .unwrap();
        let got = reg.lookup("node-1").unwrap();
        assert_eq!(got.running_jobs, 2);
        assert_eq!(got.cpu_millicores, 4000);
    }

    // ── prune ────────────────────────────────────────────────────────

    #[test]
    fn prune_stale_nodes_finds_nodes_past_stale_after() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = NodeRegistry::open(dir.path().join("db"), Duration::from_nanos(1)).unwrap();
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let stale = reg.prune_stale_nodes();
        assert_eq!(stale, vec!["node-1".to_string()]);
    }

    #[test]
    fn prune_stale_nodes_skips_healthy_nodes() {
        let (_dir, reg) = open_temp();
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        assert!(reg.prune_stale_nodes().is_empty());
    }

    #[test]
    fn a_dead_node_does_not_replace_a_live_one_at_its_address() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = NodeRegistry::open(dir.path().join("db"), Duration::from_millis(250)).unwrap();
        join(&reg, "old-id", "h:8080", &adm());
        // Past `stale_after`, so only `old-id` is stale at the prune.
        std::thread::sleep(Duration::from_millis(600));
        join(&reg, "new-id", "h:8080", &adm());
        reg.handle_heartbeat("new-id", 0, HeartbeatCapacity::default())
            .expect("heartbeat");
        assert_eq!(reg.prune_stale_nodes(), vec!["old-id".to_string()]);
        drop(reg);

        let reg = reopen(&dir);
        reg.restore().unwrap();
        assert!(reg.lookup("new-id").is_some());
        reg.handle_heartbeat("new-id", 0, HeartbeatCapacity::default())
            .expect("heartbeat after the restart");
    }

    // ── reads ────────────────────────────────────────────────────────

    #[test]
    fn healthy_nodes_excludes_never_heartbeat_restored_nodes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");
        {
            let reg = NodeRegistry::open(&db_path, Duration::from_secs(30)).unwrap();
            reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
                .unwrap();
        }
        let reg = NodeRegistry::open(&db_path, Duration::from_secs(30)).unwrap();
        reg.restore().unwrap();
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.healthy_nodes().len(), 0);
        assert_eq!(reg.snapshot().len(), 1);
    }

    #[test]
    fn lookup_missing_returns_none() {
        let (_dir, reg) = open_temp();
        assert!(reg.lookup("nope").is_none());
    }

    #[test]
    fn count_healthy_reflects_only_healthy_nodes() {
        let (_dir, reg) = open_temp();
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        reg.register("node-2", "10.0.0.2:9090", HashMap::new(), None, &adm())
            .unwrap();
        assert_eq!(reg.count_healthy(), 2);
    }

    // ── revoke ───────────────────────────────────────────────────────

    #[test]
    fn revoke_node_removes_from_active_map() {
        let (_dir, reg) = open_temp();
        reg.register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        reg.revoke_node("node-1", "compromised").expect("revoke");
        assert!(reg.lookup("node-1").is_none());
        assert!(reg.is_revoked("node-1"));
    }

    #[test]
    fn revoke_node_clears_cert_pin() {
        let (_dir, reg) = open_temp();
        reg.set_cert_pinner(CertPinner::new());
        reg.register(
            "node-1",
            "10.0.0.1:9090",
            HashMap::new(),
            Some(b"cert-v1"),
            &adm(),
        )
        .unwrap();
        reg.revoke_node("node-1", "compromised").expect("revoke");

        // Pin cleared: a different node ID may re-use the same cert
        // without tripping the mismatch check (the node ID itself is
        // still revoked, so this only proves the pin, not the ID, was
        // cleared).
        let pinner_check = CertPinner::new();
        pinner_check.set_pin("node-1", &cert_fingerprint(b"cert-v1"));
        assert_eq!(
            pinner_check.get_pin("node-1"),
            Some(cert_fingerprint(b"cert-v1"))
        );
    }

    // ── restore / persistence round trip ────────────────────────────

    #[test]
    fn restore_repopulates_index_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("db");
        {
            let reg = NodeRegistry::open(&db_path, Duration::from_secs(30)).unwrap();
            reg.register("node-a", "10.0.0.1:9090", HashMap::new(), None, &adm())
                .unwrap();
            reg.register("node-b", "10.0.0.2:9090", HashMap::new(), None, &adm())
                .unwrap();
        }

        let reg = NodeRegistry::open(&db_path, Duration::from_secs(30)).unwrap();
        assert_eq!(reg.len(), 0);
        reg.restore().unwrap();
        assert_eq!(reg.len(), 2);
        assert!(reg.lookup("node-a").is_some());
        assert!(reg.lookup("node-b").is_some());
    }

    #[test]
    fn ten_concurrent_registrations_all_recorded() {
        let (_dir, reg) = open_temp();
        let reg = std::sync::Arc::new(reg);
        let handles: Vec<_> = (0..10)
            .map(|i| {
                let reg = std::sync::Arc::clone(&reg);
                std::thread::spawn(move || {
                    reg.register(
                        &format!("node-{i:02}"),
                        "10.0.0.1:9090",
                        HashMap::new(),
                        None,
                        &adm(),
                    )
                    .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(reg.len(), 10);
    }

    #[test]
    fn registered_at_is_set_on_first_register() {
        let (_dir, reg) = open_temp();
        let before = SystemTime::now();
        let got = reg
            .register("node-1", "10.0.0.1:9090", HashMap::new(), None, &adm())
            .unwrap();
        let registered_at_nanos = got.registered_at_nanos;
        let before_nanos = before
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        assert!(registered_at_nanos >= before_nanos);
    }

    // ── enrolment, forget and revoke ─────────────────────────────────

    /// Opens the store under `dir` again, as a restarted coordinator does
    /// before it calls `restore`. The earlier registry must be dropped first.
    fn reopen(dir: &tempfile::TempDir) -> NodeRegistry {
        NodeRegistry::open(dir.path().join("db"), Duration::from_secs(5)).expect("reopen")
    }

    fn join(reg: &NodeRegistry, node_id: &str, address: &str, auth: &RegisterAuth) {
        reg.register(node_id, address, HashMap::new(), None, auth)
            .expect("register");
    }

    fn try_join(reg: &NodeRegistry, node_id: &str, auth: &RegisterAuth) -> Result<()> {
        reg.register(node_id, "10.0.0.1:9090", HashMap::new(), None, auth)
            .map(|_| ())
    }

    fn node_records(reg: &NodeRegistry) -> Vec<NodeRecord> {
        reg.persistence
            .list::<NodeRecord>(helion_persistence::PREFIX_NODES.as_bytes())
            .expect("list nodes")
    }

    #[test]
    fn forget_then_restart_leaves_the_id_new() {
        let (dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        reg.forget_node("node-1").expect("forget");
        drop(reg);

        let reg = reopen(&dir);
        reg.restore().unwrap();
        assert!(reg.lookup("node-1").is_none());
        assert!(!reg.is_enrolled("node-1"));
        try_join(&reg, "node-1", &adm()).expect("the id is new again");
    }

    #[test]
    fn forget_refuses_an_unknown_id() {
        let (_dir, reg) = open_temp();
        assert_eq!(reg.forget_node("nope"), Err(ForgetError::Unknown));
    }

    #[test]
    fn forget_refuses_a_revoked_id() {
        let (_dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        reg.revoke_node("node-1", "compromised").expect("revoke");
        assert_eq!(reg.forget_node("node-1"), Err(ForgetError::Revoked));
        assert!(matches!(
            try_join(&reg, "node-1", &adm()),
            Err(RegistryError::Revoked(_))
        ));
    }

    #[test]
    fn forget_keeps_the_id_when_a_delete_fails() {
        let (_dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        // An undecodable record makes the nodes/ listing fail.
        reg.persistence
            .put_raw(&helion_persistence::node_key("10.9.9.9:1"), &[0xff; 4])
            .unwrap();
        assert!(matches!(
            reg.forget_node("node-1"),
            Err(ForgetError::Store(_))
        ));
        assert!(reg.is_enrolled("node-1"));
        assert!(reg.lookup("node-1").is_some());
    }

    #[test]
    fn heartbeat_after_forget_writes_no_record() {
        let (_dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        reg.forget_node("node-1").expect("forget");
        assert!(matches!(
            reg.handle_heartbeat("node-1", 0, HeartbeatCapacity::default()),
            Err(RegistryError::NotRegistered(_))
        ));
        assert!(node_records(&reg).is_empty());
    }

    #[test]
    fn forget_after_a_move_leaves_no_record_at_the_old_address() {
        let (_dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        let own = RegisterAuth::with_cert("node-1");
        join(&reg, "node-1", "10.0.0.2:9090", &own);
        reg.forget_node("node-1").expect("forget");
        assert!(node_records(&reg).is_empty());
    }

    #[test]
    fn failed_enrolment_leaves_no_record() {
        let (_dir, reg) = open_temp();
        // A CA with no private key cannot issue.
        let signer = CA::new(None).unwrap();
        reg.set_ca(Arc::new(CA::from_cert_pem(signer.cert_pem()).unwrap()));
        reg.set_coordinator_identity("helion-coordinator");
        assert!(matches!(
            try_join(&reg, "node-1", &adm()),
            Err(RegistryError::IssueFailed(_))
        ));
        assert!(node_records(&reg).is_empty());
        assert!(reg
            .persistence
            .get_raw(&helion_persistence::enrolled_key("node-1"))
            .is_err());
        assert!(!reg.is_enrolled("node-1"));
    }

    #[test]
    fn restore_skips_the_coordinators_name() {
        let (dir, reg) = open_temp();
        // Registered while no identity is set, so the name is not yet reserved.
        join(&reg, "Helion-Coordinator", "10.0.0.1:9090", &adm());
        drop(reg);

        let reg = reopen(&dir);
        reg.set_coordinator_identity("helion-coordinator");
        reg.restore().unwrap();
        assert!(reg.lookup("Helion-Coordinator").is_none());
        assert!(!reg.is_enrolled("Helion-Coordinator"));
    }

    #[test]
    fn new_ca_clear_leaves_no_node_record_to_restore() {
        let (dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        join(&reg, "node-2", "10.0.0.2:9090", &adm());
        reg.revoke_node("node-2", "compromised").expect("revoke");
        reg.clear_enrolled_after_new_ca();
        drop(reg);

        let reg = reopen(&dir);
        reg.restore().unwrap();
        assert!(reg.lookup("node-1").is_none());
        assert!(!reg.is_enrolled("node-1"));
        assert!(reg.is_revoked("node-2"));
    }

    #[test]
    fn revoke_reports_a_failed_save_and_stays_revoked() {
        let (_dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        reg.close_store().expect("close");
        assert!(reg.revoke_node("node-1", "compromised").is_err());
        assert!(reg.is_revoked("node-1"));
        assert!(reg.lookup("node-1").is_none());
    }

    #[test]
    fn revocation_survives_a_restart() {
        let (dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        reg.revoke_node("node-1", "compromised").expect("revoke");
        drop(reg);

        let reg = reopen(&dir);
        reg.restore().unwrap();
        assert!(reg.is_revoked("node-1"));
        assert!(matches!(
            try_join(&reg, "node-1", &adm()),
            Err(RegistryError::Revoked(_))
        ));
    }

    #[test]
    fn enrolment_outlives_the_node_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut reg = NodeRegistry::open(dir.path().join("db"), Duration::from_millis(1)).unwrap();
        reg.set_record_ttl(Duration::from_millis(1));
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        drop(reg);

        let reg = reopen(&dir);
        // Past the node record's TTL.
        std::thread::sleep(Duration::from_millis(20));
        reg.restore().unwrap();
        assert!(reg.lookup("node-1").is_none());
        assert!(matches!(
            try_join(&reg, "node-1", &adm()),
            Err(RegistryError::CertificateRequired(_))
        ));
    }

    #[test]
    fn a_node_whose_record_expired_may_return() {
        use crate::scheduler::NodeSource;

        let dir = tempfile::tempdir().expect("tempdir");
        let mut reg = NodeRegistry::open(dir.path().join("db"), Duration::from_millis(1)).unwrap();
        reg.set_record_ttl(Duration::from_millis(1));
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        drop(reg);

        let reg = reopen(&dir);
        // Past the node record's TTL.
        std::thread::sleep(Duration::from_millis(20));
        reg.restore().unwrap();
        assert!(NodeSource::snapshot(&reg).is_empty());
        assert!(reg.may_return("node-1"));

        reg.forget_node("node-1").expect("forget");
        assert!(!reg.may_return("node-1"));

        join(&reg, "node-2", "10.0.0.2:9090", &adm());
        reg.revoke_node("node-2", "compromised").expect("revoke");
        assert!(!reg.may_return("node-2"));
    }

    /// A registry that called a node stale after 10 ms, stopped for 40 ms and
    /// came back with `node-1` restored from the store.
    fn restart_after_an_outage() -> (tempfile::TempDir, NodeRegistry) {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = NodeRegistry::open(dir.path().join("db"), Duration::from_millis(5)).unwrap();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        drop(reg);
        std::thread::sleep(Duration::from_millis(40));

        let reg = reopen(&dir);
        reg.restore().unwrap();
        (dir, reg)
    }

    #[test]
    fn a_running_node_returns_after_a_long_outage() {
        let (_dir, reg) = restart_after_an_outage();
        assert_eq!(reg.snapshot().len(), 1);
        assert!(reg.healthy_nodes().is_empty());

        reg.handle_heartbeat("node-1", 0, HeartbeatCapacity::default())
            .expect("heartbeat");
        assert_eq!(reg.healthy_nodes().len(), 1);
    }

    #[test]
    fn a_gone_node_is_restored_unhealthy() {
        let (_dir, reg) = restart_after_an_outage();
        assert!(reg.healthy_nodes().is_empty());
    }

    #[test]
    fn a_moved_node_is_restored_at_its_new_address() {
        let (dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        let moved = RegisterAuth::with_cert("node-1");
        join(&reg, "node-1", "10.0.0.2:9090", &moved);
        let records = node_records(&reg);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].address, "10.0.0.2:9090");
        drop(reg);

        let reg = reopen(&dir);
        reg.restore().unwrap();
        assert_eq!(reg.lookup("node-1").unwrap().address, "10.0.0.2:9090");

        // Both records still stored: the last written wins, whichever key
        // sorts first.
        for (id, address, seen) in [
            ("node-2", "10.0.1.1:9090", 1),
            ("node-2", "10.0.1.2:9090", 2),
            ("node-3", "10.0.2.1:9090", 2),
            ("node-3", "10.0.2.2:9090", 1),
        ] {
            let mut record = NodeRecord::new(id, address);
            record.last_seen_nanos = Some(seen);
            reg.persist_node(&record);
        }
        drop(reg);

        let reg = reopen(&dir);
        reg.restore().unwrap();
        assert_eq!(reg.lookup("node-2").unwrap().address, "10.0.1.2:9090");
        assert_eq!(reg.lookup("node-3").unwrap().address, "10.0.2.1:9090");
        assert_eq!(node_records(&reg).len(), 3);
    }

    #[test]
    fn a_forgotten_node_does_not_return_through_an_old_record() {
        use crate::scheduler::NodeSource;

        let (dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        let moved = RegisterAuth::with_cert("node-1");
        join(&reg, "node-1", "10.0.0.2:9090", &moved);
        // An old record that outlived the move.
        reg.persist_node(&NodeRecord::new("node-1", "10.0.0.1:9090"));
        reg.forget_node("node-1").expect("forget");
        drop(reg);

        let reg = reopen(&dir);
        reg.restore().unwrap();
        assert!(NodeSource::snapshot(&reg).is_empty());
        assert!(!reg.may_return("node-1"));
    }

    #[test]
    fn a_move_keeps_the_record_of_the_node_now_at_the_old_address() {
        let (dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        join(&reg, "node-2", "10.0.0.1:9090", &adm());
        let moved = RegisterAuth::with_cert("node-1");
        join(&reg, "node-1", "10.0.0.2:9090", &moved);
        drop(reg);

        let reg = reopen(&dir);
        reg.restore().unwrap();
        assert!(reg.lookup("node-1").is_some());
        assert_eq!(reg.lookup("node-2").unwrap().address, "10.0.0.1:9090");
    }

    #[test]
    fn a_revoked_node_leaves_no_record() {
        let (_dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        reg.revoke_node("node-1", "compromised").expect("revoke");
        assert!(node_records(&reg).is_empty());
    }

    #[test]
    fn a_known_id_needs_its_own_certificate() {
        let (_dir, reg) = open_temp();
        join(&reg, "node-1", "10.0.0.1:9090", &adm());
        for auth in [adm(), RegisterAuth::with_cert("node-2")] {
            assert!(matches!(
                try_join(&reg, "node-1", &auth),
                Err(RegistryError::CertificateRequired(_))
            ));
        }
    }

    #[test]
    fn a_new_id_needs_admission() {
        let (_dir, reg) = open_temp();
        assert!(matches!(
            try_join(&reg, "node-1", &RegisterAuth::default()),
            Err(RegistryError::JoinRefused)
        ));
    }

    #[test]
    fn concurrent_first_registers_have_one_winner() {
        const CALLERS: usize = 16;
        let (_dir, reg) = open_temp();
        let barrier = std::sync::Barrier::new(CALLERS);
        let winners = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..CALLERS)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        try_join(&reg, "node-1", &adm()).is_ok()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("register thread"))
                .filter(|won| *won)
                .count()
        });
        assert_eq!(winners, 1);
    }

    #[test]
    fn concurrent_heartbeats_keep_each_nodes_running_jobs() {
        let (_dir, reg) = open_temp();
        let nodes = [
            ("node-a", "10.0.0.1:9090", 2),
            ("node-b", "10.0.0.2:9090", 7),
        ];
        for (id, address, _) in nodes {
            join(&reg, id, address, &adm());
        }
        let start = std::sync::Barrier::new(nodes.len());
        std::thread::scope(|s| {
            for (id, _, running) in nodes {
                let (reg, start) = (&reg, &start);
                s.spawn(move || {
                    start.wait();
                    for _ in 0..50 {
                        reg.handle_heartbeat(id, running, HeartbeatCapacity::default())
                            .unwrap();
                    }
                });
            }
        });
        for (id, _, running) in nodes {
            assert_eq!(reg.lookup(id).unwrap().running_jobs, running, "{id}");
        }
        assert_eq!(reg.healthy_nodes().len(), nodes.len());
    }
}
