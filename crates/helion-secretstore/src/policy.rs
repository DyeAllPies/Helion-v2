//! Per-key secret-ACL policy rules (replaces `internal/secretpolicy`,
//! issue #48 / part 2 of #27's key-level-ACL breakdown).
//!
//! ## Grammar
//!
//! A [`PolicyRule`] says: "only members of `group` may perform `action` on
//! any key matching `key_pattern`." `key_pattern` is either an exact env-var
//! name or a prefix glob ending in `*` — no other wildcard position or
//! regex syntax, so the match stays O(1) and immune to ReDoS.
//!
//! ## Default-allow when unmatched
//!
//! Unlike `helion-authz`'s fail-closed stance (every action needs an
//! explicit allow), this module is default-ALLOW when no rule matches:
//! most keys never get an ACL rule, and the caller's own
//! admin-role/declared-secret-key checks already gate access. A rule only
//! NARROWS access for the specific keys an operator chose to restrict.
//!
//! ## No admin bypass once a rule matches
//!
//! `helion-authz`'s "admin is the only break-glass" rule governs ownership
//! authorization — it does not apply here. The motivating case is a
//! sub-admin restriction ("only `sre` may reveal `AWS_SECRET_ACCESS_KEY`");
//! `reveal` is already gated to admin at the HTTP layer, so exempting admin
//! here would make a matching rule unable to narrow anything. Once a rule
//! matches, every principal — admin or not — must additionally be a member
//! of the rule's group.

use std::path::Path;

use helion_persistence::Store as PersistenceStore;

use crate::policy_record::{now_nanos, PolicyRuleRecord};

/// The verb a [`PolicyRule`] governs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyAction {
    /// Governs declaring a key as secret at job/workflow submit time (the
    /// `secret_keys` list).
    Set,
    /// Governs the admin reveal-secret surface.
    Reveal,
}

impl PolicyAction {
    fn as_str(self) -> &'static str {
        match self {
            PolicyAction::Set => "set",
            PolicyAction::Reveal => "reveal",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "set" => Ok(PolicyAction::Set),
            "reveal" => Ok(PolicyAction::Reveal),
            other => Err(PolicyError::InvalidAction(other.to_string())),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("secretpolicy: invalid action: {0:?}")]
    InvalidAction(String),
    #[error("secretpolicy: invalid key pattern: {0}")]
    InvalidKeyPattern(String),
    #[error("secretpolicy: invalid group: {0}")]
    InvalidGroup(#[from] helion_groups::ValidationError),
    #[error("secretpolicy: rule not found")]
    NotFound,
    #[error("persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),
}

pub type Result<T> = std::result::Result<T, PolicyError>;

/// A policy rule as returned to callers — [`PolicyRuleRecord`] with the
/// action decoded and the timestamp as a [`std::time::SystemTime`].
#[derive(Debug, Clone)]
pub struct PolicyRule {
    pub id: String,
    pub action: PolicyAction,
    pub key_pattern: String,
    pub group: String,
    pub created_at: std::time::SystemTime,
    pub created_by: String,
}

fn nanos_to_time(nanos: i64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_nanos(nanos.max(0) as u64)
}

fn record_to_rule(r: PolicyRuleRecord) -> Result<PolicyRule> {
    Ok(PolicyRule {
        id: r.id,
        action: PolicyAction::parse(&r.action)?,
        key_pattern: r.key_pattern,
        group: r.group,
        created_at: nanos_to_time(r.created_at_nanos),
        created_by: r.created_by,
    })
}

/// Checks `pattern` is a bare env-var-style name optionally ending in a
/// single trailing `*`. The charset matches the env-var key validation used
/// at the job-submit boundary, so a rule's pattern can never describe a key
/// shape the submit path wouldn't otherwise accept.
pub fn validate_key_pattern(pattern: &str) -> Result<()> {
    if pattern.is_empty() {
        return Err(PolicyError::InvalidKeyPattern("empty".into()));
    }
    if pattern.len() > 256 {
        return Err(PolicyError::InvalidKeyPattern("over 256 chars".into()));
    }
    let body = pattern.strip_suffix('*').unwrap_or(pattern);
    if pattern.ends_with('*') && body.is_empty() {
        return Err(PolicyError::InvalidKeyPattern(
            "bare '*' matches every key, which is not a narrowing rule".into(),
        ));
    }
    if !body.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return Err(PolicyError::InvalidKeyPattern(format!(
            "{pattern:?} contains a disallowed char"
        )));
    }
    Ok(())
}

/// Reports whether `pattern` matches `key`: an exact match, or — if
/// `pattern` ends in `*` — a prefix match against everything before the
/// `*`.
pub fn match_key(pattern: &str, key: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => key.starts_with(prefix),
        None => pattern == key,
    }
}

fn validate_rule(action: PolicyAction, key_pattern: &str, group: &str) -> Result<()> {
    let _ = action; // PolicyAction is already a closed enum; nothing further to validate.
    validate_key_pattern(key_pattern)?;
    helion_groups::validate_name(group)?;
    Ok(())
}

fn new_rule_id() -> String {
    use rand::RngCore;
    let mut buf = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

pub struct PolicyStore {
    persistence: PersistenceStore,
}

impl PolicyStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            persistence: PersistenceStore::open(path)?,
        })
    }

    pub fn with_persistence(persistence: PersistenceStore) -> Self {
        Self { persistence }
    }

    /// Mirrors `Create`: assigns a fresh ID, rejects malformed input.
    pub fn create(
        &self,
        action: PolicyAction,
        key_pattern: &str,
        group: &str,
        created_by: &str,
    ) -> Result<PolicyRule> {
        validate_rule(action, key_pattern, group)?;
        let record = PolicyRuleRecord {
            id: new_rule_id(),
            action: action.as_str().to_string(),
            key_pattern: key_pattern.to_string(),
            group: group.to_string(),
            created_at_nanos: now_nanos(),
            created_by: created_by.to_string(),
        };
        self.persistence
            .put(&helion_persistence::secret_policy_key(&record.id), &record)?;
        record_to_rule(record)
    }

    /// Mirrors `Get`.
    pub fn get(&self, id: &str) -> Result<PolicyRule> {
        let record = self
            .persistence
            .get::<PolicyRuleRecord>(&helion_persistence::secret_policy_key(id))
            .map_err(|err| match err {
                helion_persistence::Error::NotFound => PolicyError::NotFound,
                other => PolicyError::Persistence(other),
            })?;
        record_to_rule(record)
    }

    /// Mirrors `List`: every rule, newest first.
    pub fn list(&self) -> Result<Vec<PolicyRule>> {
        let mut records = self
            .persistence
            .list::<PolicyRuleRecord>(helion_persistence::PREFIX_SECRET_POLICY.as_bytes())?;
        records.sort_by_key(|r| std::cmp::Reverse(r.created_at_nanos));
        records.into_iter().map(record_to_rule).collect()
    }

    /// Mirrors `Delete`.
    pub fn delete(&self, id: &str) -> Result<()> {
        self.persistence
            .get::<PolicyRuleRecord>(&helion_persistence::secret_policy_key(id))
            .map_err(|err| match err {
                helion_persistence::Error::NotFound => PolicyError::NotFound,
                other => PolicyError::Persistence(other),
            })?;
        self.persistence
            .delete(&helion_persistence::secret_policy_key(id))?;
        Ok(())
    }

    /// Mirrors `RulesFor`: every rule whose action matches `action` and
    /// whose `key_pattern` matches `key`, longest-pattern-first (any match
    /// suffices for [`check`]; the ordering only matters to a caller
    /// inspecting the matched-rule list, e.g. for audit-detail
    /// enrichment).
    pub fn rules_for(&self, action: PolicyAction, key: &str) -> Result<Vec<PolicyRule>> {
        let mut out: Vec<PolicyRule> = self
            .list()?
            .into_iter()
            .filter(|r| r.action == action && match_key(&r.key_pattern, key))
            .collect();
        out.sort_by_key(|r| std::cmp::Reverse(r.key_pattern.len()));
        Ok(out)
    }
}

/// Decides whether a principal with `groups` may perform `action` on `key`,
/// consulting `store` for matching rules. See the module doc comment for
/// the default-allow / no-admin-bypass semantics.
///
/// `store: None` means no policy is configured at all — every call is
/// allowed, preserving pre-#48 behaviour for deployments that haven't
/// opted into key-level ACLs.
pub fn check(
    store: Option<&PolicyStore>,
    action: PolicyAction,
    key: &str,
    groups: &[String],
) -> Result<bool> {
    let Some(store) = store else {
        return Ok(true);
    };
    let rules = store.rules_for(action, key)?;
    if rules.is_empty() {
        return Ok(true);
    }
    Ok(rules
        .iter()
        .any(|rule| groups.iter().any(|g| g == &rule.group)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn open() -> (tempfile::TempDir, PolicyStore) {
        let dir = tempdir().unwrap();
        let store = PolicyStore::open(dir.path().join("secretpolicy")).unwrap();
        (dir, store)
    }

    #[test]
    fn create_then_get_round_trips() {
        let (_dir, store) = open();
        let rule = store
            .create(PolicyAction::Set, "AWS_*", "sre", "user:admin")
            .unwrap();
        assert_eq!(rule.group, "sre");
        let got = store.get(&rule.id).unwrap();
        assert_eq!(got.key_pattern, "AWS_*");
        assert_eq!(got.action, PolicyAction::Set);
    }

    #[test]
    fn create_rejects_bad_pattern_and_group() {
        let (_dir, store) = open();
        assert!(matches!(
            store
                .create(PolicyAction::Set, "", "sre", "user:admin")
                .unwrap_err(),
            PolicyError::InvalidKeyPattern(_)
        ));
        assert!(matches!(
            store
                .create(PolicyAction::Set, "*", "sre", "user:admin")
                .unwrap_err(),
            PolicyError::InvalidKeyPattern(_)
        ));
        assert!(matches!(
            store
                .create(PolicyAction::Set, "AWS_*", "bad/name", "user:admin")
                .unwrap_err(),
            PolicyError::InvalidGroup(_)
        ));
    }

    #[test]
    fn get_unknown_rule_not_found() {
        let (_dir, store) = open();
        assert!(matches!(
            store.get("nope").unwrap_err(),
            PolicyError::NotFound
        ));
    }

    #[test]
    fn delete_removes_rule() {
        let (_dir, store) = open();
        let rule = store
            .create(PolicyAction::Reveal, "TOKEN", "sre", "user:admin")
            .unwrap();
        store.delete(&rule.id).unwrap();
        assert!(matches!(
            store.get(&rule.id).unwrap_err(),
            PolicyError::NotFound
        ));
    }

    #[test]
    fn delete_unknown_rule_not_found() {
        let (_dir, store) = open();
        assert!(matches!(
            store.delete("nope").unwrap_err(),
            PolicyError::NotFound
        ));
    }

    #[test]
    fn list_is_newest_first() {
        let (_dir, store) = open();
        store
            .create(PolicyAction::Set, "A_KEY", "sre", "user:admin")
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .create(PolicyAction::Set, "B_KEY", "sre", "user:admin")
            .unwrap();
        let patterns: Vec<_> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.key_pattern)
            .collect();
        assert_eq!(patterns, vec!["B_KEY".to_string(), "A_KEY".to_string()]);
    }

    #[test]
    fn match_key_exact_and_prefix() {
        assert!(match_key("AWS_SECRET_ACCESS_KEY", "AWS_SECRET_ACCESS_KEY"));
        assert!(!match_key("AWS_SECRET_ACCESS_KEY", "AWS_OTHER"));
        assert!(match_key("AWS_*", "AWS_SECRET_ACCESS_KEY"));
        assert!(!match_key("AWS_*", "GCP_TOKEN"));
    }

    #[test]
    fn check_default_allows_when_no_rule_configured() {
        assert!(check(None, PolicyAction::Set, "ANY_KEY", &[]).unwrap());
    }

    #[test]
    fn check_default_allows_unmatched_key() {
        let (_dir, store) = open();
        store
            .create(PolicyAction::Set, "AWS_*", "sre", "user:admin")
            .unwrap();
        assert!(check(Some(&store), PolicyAction::Set, "OTHER_KEY", &[]).unwrap());
    }

    #[test]
    fn check_denies_non_member_and_allows_member() {
        let (_dir, store) = open();
        store
            .create(
                PolicyAction::Reveal,
                "AWS_SECRET_ACCESS_KEY",
                "sre",
                "user:admin",
            )
            .unwrap();

        assert!(!check(
            Some(&store),
            PolicyAction::Reveal,
            "AWS_SECRET_ACCESS_KEY",
            &["ml-team".to_string()]
        )
        .unwrap());
        assert!(check(
            Some(&store),
            PolicyAction::Reveal,
            "AWS_SECRET_ACCESS_KEY",
            &["sre".to_string()]
        )
        .unwrap());
    }

    #[test]
    fn check_matches_only_the_governed_action() {
        let (_dir, store) = open();
        store
            .create(PolicyAction::Set, "TOKEN", "sre", "user:admin")
            .unwrap();
        // "reveal" is ungoverned for this key, so it stays default-allow
        // even though "set" is restricted.
        assert!(check(Some(&store), PolicyAction::Reveal, "TOKEN", &[]).unwrap());
        assert!(!check(Some(&store), PolicyAction::Set, "TOKEN", &[]).unwrap());
    }

    #[test]
    fn check_admin_group_membership_still_required_once_a_rule_matches() {
        // No admin bypass: a principal not in the rule's group is denied
        // even when the caller has already gated the surface to admins at
        // the HTTP layer (that gate happens above `check`, not inside it).
        let (_dir, store) = open();
        store
            .create(PolicyAction::Reveal, "TOKEN", "sre", "user:admin")
            .unwrap();
        assert!(!check(Some(&store), PolicyAction::Reveal, "TOKEN", &[]).unwrap());
    }
}
