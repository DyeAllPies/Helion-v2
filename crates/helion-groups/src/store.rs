//! `GroupStore` — persistence-backed feature-38 group membership.
//! Ported from `internal/groups/badger.go`.
//!
//! ## Deviation from the Go original: no reverse index
//!
//! The Go `BadgerStore` maintains a second key per (group, member) pair
//! (`groups/members/{principal}/{group}`) so `GroupsFor` is an O(1)-ish
//! prefix scan, kept in lockstep with the forward record inside one Badger
//! transaction. `helion_persistence::Store` (`redb`-backed) exposes no
//! multi-key transaction — every `put`/`delete` here already commits its
//! own `redb` write transaction — so replicating that two-index dance would
//! buy consistency it can't actually guarantee (a crash between the two
//! `put` calls leaves them exactly as out-of-sync as the reverse index this
//! avoids). Group counts are small and admin-managed (see the crate doc
//! comment's "low-traffic" call-out shared with `helion-registry`), so
//! [`GroupStore::groups_for`] instead scans every group and filters by
//! membership — one index, trivially consistent, no meaningful cost at
//! this cardinality.

use std::path::Path;

use helion_persistence::Store as PersistenceStore;

use crate::record::{now_nanos, GroupRecord};
use crate::validate::{validate_name, validate_principal_id, ValidationError};

#[derive(Debug, thiserror::Error)]
pub enum GroupError {
    #[error("groups: group already exists")]
    AlreadyExists,
    #[error("groups: group not found")]
    NotFound,
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error("persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),
}

pub type Result<T> = std::result::Result<T, GroupError>;

/// A group as returned to callers — [`GroupRecord`] with nanosecond
/// timestamps decoded to [`std::time::SystemTime`].
#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub members: Vec<String>,
    pub created_at: std::time::SystemTime,
    pub created_by: String,
    pub updated_at: std::time::SystemTime,
}

fn nanos_to_time(nanos: i64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_nanos(nanos.max(0) as u64)
}

fn record_to_group(r: GroupRecord) -> Group {
    Group {
        name: r.name,
        members: r.members,
        created_at: nanos_to_time(r.created_at_nanos),
        created_by: r.created_by,
        updated_at: nanos_to_time(r.updated_at_nanos),
    }
}

pub struct GroupStore {
    persistence: PersistenceStore,
}

impl GroupStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            persistence: PersistenceStore::open(path)?,
        })
    }

    pub fn with_persistence(persistence: PersistenceStore) -> Self {
        Self { persistence }
    }

    fn load(&self, name: &str) -> Result<GroupRecord> {
        self.persistence
            .get::<GroupRecord>(&helion_persistence::group_key(name))
            .map_err(|err| match err {
                helion_persistence::Error::NotFound => GroupError::NotFound,
                other => GroupError::Persistence(other),
            })
    }

    /// Mirrors `Create`: fails closed on a duplicate name or malformed
    /// input. `created_by` is the calling admin's principal ID.
    pub fn create(&self, name: &str, members: &[String], created_by: &str) -> Result<Group> {
        validate_name(name)?;
        for m in members {
            validate_principal_id(m)?;
        }
        let key = helion_persistence::group_key(name);
        if self.persistence.get::<GroupRecord>(&key).is_ok() {
            return Err(GroupError::AlreadyExists);
        }
        let now = now_nanos();
        let record = GroupRecord {
            name: name.to_string(),
            members: members.to_vec(),
            created_at_nanos: now,
            created_by: created_by.to_string(),
            updated_at_nanos: now,
        };
        self.persistence.put(&key, &record)?;
        Ok(record_to_group(record))
    }

    /// Mirrors `Get`.
    pub fn get(&self, name: &str) -> Result<Group> {
        validate_name(name)?;
        Ok(record_to_group(self.load(name)?))
    }

    /// Mirrors `List`: every group, newest first.
    pub fn list(&self) -> Result<Vec<Group>> {
        let mut records = self
            .persistence
            .list::<GroupRecord>(helion_persistence::PREFIX_GROUPS.as_bytes())?;
        records.sort_by_key(|r| std::cmp::Reverse(r.created_at_nanos));
        Ok(records.into_iter().map(record_to_group).collect())
    }

    /// Mirrors `AddMember`: idempotent, no-op if already a member.
    pub fn add_member(&self, name: &str, principal_id: &str) -> Result<()> {
        validate_name(name)?;
        validate_principal_id(principal_id)?;
        let mut record = self.load(name)?;
        if record.members.iter().any(|m| m == principal_id) {
            return Ok(());
        }
        record.members.push(principal_id.to_string());
        record.updated_at_nanos = now_nanos();
        self.persistence
            .put(&helion_persistence::group_key(name), &record)?;
        Ok(())
    }

    /// Mirrors `RemoveMember`: idempotent, no-op if absent.
    pub fn remove_member(&self, name: &str, principal_id: &str) -> Result<()> {
        validate_name(name)?;
        validate_principal_id(principal_id)?;
        let mut record = self.load(name)?;
        let before = record.members.len();
        record.members.retain(|m| m != principal_id);
        if record.members.len() == before {
            return Ok(());
        }
        record.updated_at_nanos = now_nanos();
        self.persistence
            .put(&helion_persistence::group_key(name), &record)?;
        Ok(())
    }

    /// Mirrors `Delete`: removes the group record. No reverse index to
    /// sweep — see the module doc comment.
    pub fn delete(&self, name: &str) -> Result<()> {
        validate_name(name)?;
        self.load(name)?; // NotFound on a missing group, matching the Go original.
        self.persistence
            .delete(&helion_persistence::group_key(name))?;
        Ok(())
    }

    /// Mirrors `GroupsFor`: every group name `principal_id` belongs to,
    /// sorted. Unknown/absent principals return an empty list. See the
    /// module doc comment for why this scans rather than using a reverse
    /// index.
    pub fn groups_for(&self, principal_id: &str) -> Result<Vec<String>> {
        validate_principal_id(principal_id)?;
        let mut names: Vec<String> = self
            .list()?
            .into_iter()
            .filter(|g| g.members.iter().any(|m| m == principal_id))
            .map(|g| g.name)
            .collect();
        names.sort();
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn open() -> (tempfile::TempDir, GroupStore) {
        let dir = tempdir().unwrap();
        let store = GroupStore::open(dir.path().join("groups")).unwrap();
        (dir, store)
    }

    #[test]
    fn create_then_get_round_trips() {
        let (_dir, store) = open();
        let g = store
            .create("ml-team", &["user:bob".into()], "user:admin")
            .unwrap();
        assert_eq!(g.members, vec!["user:bob".to_string()]);

        let got = store.get("ml-team").unwrap();
        assert_eq!(got.name, "ml-team");
        assert_eq!(got.created_by, "user:admin");
    }

    #[test]
    fn create_rejects_duplicate_name() {
        let (_dir, store) = open();
        store.create("ml-team", &[], "user:admin").unwrap();
        assert!(matches!(
            store.create("ml-team", &[], "user:admin").unwrap_err(),
            GroupError::AlreadyExists
        ));
    }

    #[test]
    fn create_rejects_invalid_name_and_member() {
        let (_dir, store) = open();
        assert!(matches!(
            store.create("bad/name", &[], "user:admin").unwrap_err(),
            GroupError::Validation(_)
        ));
        assert!(matches!(
            store
                .create("ml-team", &["bob".into()], "user:admin")
                .unwrap_err(),
            GroupError::Validation(_)
        ));
    }

    #[test]
    fn get_unknown_group_not_found() {
        let (_dir, store) = open();
        assert!(matches!(
            store.get("nope").unwrap_err(),
            GroupError::NotFound
        ));
    }

    #[test]
    fn add_member_is_idempotent() {
        let (_dir, store) = open();
        store.create("ml-team", &[], "user:admin").unwrap();
        store.add_member("ml-team", "user:bob").unwrap();
        store.add_member("ml-team", "user:bob").unwrap();
        assert_eq!(
            store.get("ml-team").unwrap().members,
            vec!["user:bob".to_string()]
        );
    }

    #[test]
    fn add_member_unknown_group_not_found() {
        let (_dir, store) = open();
        assert!(matches!(
            store.add_member("nope", "user:bob").unwrap_err(),
            GroupError::NotFound
        ));
    }

    #[test]
    fn remove_member_is_idempotent() {
        let (_dir, store) = open();
        store
            .create("ml-team", &["user:bob".into()], "user:admin")
            .unwrap();
        store.remove_member("ml-team", "user:bob").unwrap();
        store.remove_member("ml-team", "user:bob").unwrap();
        assert!(store.get("ml-team").unwrap().members.is_empty());
    }

    #[test]
    fn delete_removes_group() {
        let (_dir, store) = open();
        store.create("ml-team", &[], "user:admin").unwrap();
        store.delete("ml-team").unwrap();
        assert!(matches!(
            store.get("ml-team").unwrap_err(),
            GroupError::NotFound
        ));
    }

    #[test]
    fn delete_unknown_group_not_found() {
        let (_dir, store) = open();
        assert!(matches!(
            store.delete("nope").unwrap_err(),
            GroupError::NotFound
        ));
    }

    #[test]
    fn list_is_newest_first() {
        let (_dir, store) = open();
        store.create("a", &[], "user:admin").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        store.create("b", &[], "user:admin").unwrap();
        let names: Vec<_> = store.list().unwrap().into_iter().map(|g| g.name).collect();
        assert_eq!(names, vec!["b".to_string(), "a".to_string()]);
    }

    #[test]
    fn groups_for_returns_sorted_membership() {
        let (_dir, store) = open();
        store
            .create("z-team", &["user:bob".into()], "user:admin")
            .unwrap();
        store
            .create("a-team", &["user:bob".into()], "user:admin")
            .unwrap();
        store
            .create("other", &["user:alice".into()], "user:admin")
            .unwrap();

        assert_eq!(
            store.groups_for("user:bob").unwrap(),
            vec!["a-team".to_string(), "z-team".to_string()]
        );
        assert_eq!(
            store.groups_for("user:nobody").unwrap(),
            Vec::<String>::new()
        );
    }
}
