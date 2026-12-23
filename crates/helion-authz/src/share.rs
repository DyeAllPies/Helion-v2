//! Resource shares (replaces the share half of `internal/authz`'s
//! `share.go`) — a per-resource grant that widens the default
//! owner-or-admin policy to named principals or groups, for a specific
//! action set.
//!
//! Non-transitive: a grantee with `Read` cannot re-share onward. Resources
//! backfilled with the legacy owner sentinel are admin-only regardless of
//! their share list — `Allow` denies on the legacy check before shares are
//! ever consulted.

use std::time::SystemTime;

use crate::principal::Principal;
use crate::resource::Action;

/// Caps the share list per resource. Enforced at the HTTP layer; kept here
/// so the per-request `Allow` scan has a known upper bound.
pub const MAX_SHARES_PER_RESOURCE: usize = 32;

/// A single grant on one resource.
#[derive(Debug, Clone)]
pub struct Share {
    /// The full principal ID or a group reference: `"user:bob"`,
    /// `"operator:alice@ops"`, `"group:ml-team"`, `"service:..."`,
    /// `"job:..."`, or the literal `"anonymous"` (rejected by
    /// [`validate_share`] — an anonymous share is nonsensical, but kept
    /// expressible so an attempted grant logs an audit deny instead of a
    /// silent parse failure).
    pub grantee: String,
    /// Which actions the grantee may perform. Empty is rejected by
    /// [`validate_share`] — a zero-action share is pure storage bloat.
    pub actions: Vec<Action>,
    /// The principal ID of the caller that created the share. Audit-only;
    /// never consulted by `Allow`.
    pub granted_by: String,
    pub granted_at: SystemTime,
}

/// Returned by [`validate_share`] for any malformed [`Share`].
#[derive(Debug, Clone, thiserror::Error)]
#[error("authz: invalid share: {0}")]
pub struct ShareInvalid(String);

/// Checks `grantee`'s prefix and `actions`' shape. Does not check whether
/// the grantee actually exists — group resolution happens at `Allow` time;
/// a share on a non-existent group is inert but not invalid.
pub fn validate_share(s: &Share) -> Result<(), ShareInvalid> {
    if s.grantee.is_empty() {
        return Err(ShareInvalid("empty grantee".into()));
    }
    if s.grantee == "anonymous" {
        return Err(ShareInvalid(format!(
            "grantee {:?} is meaningless (anonymous denied everywhere)",
            s.grantee
        )));
    }
    let Some(colon) = s.grantee.find(':') else {
        return Err(ShareInvalid(format!(
            "grantee {:?} missing prefix or empty subject",
            s.grantee
        )));
    };
    if colon == s.grantee.len() - 1 {
        return Err(ShareInvalid(format!(
            "grantee {:?} missing prefix or empty subject",
            s.grantee
        )));
    }
    match &s.grantee[..colon] {
        "user" | "operator" | "group" | "service" | "job" => {}
        kind => {
            return Err(ShareInvalid(format!(
                "grantee {:?} has unknown kind {kind:?}",
                s.grantee
            )))
        }
    }
    if s.actions.is_empty() {
        return Err(ShareInvalid(format!(
            "share on {:?} has no actions",
            s.grantee
        )));
    }
    for &a in &s.actions {
        // ActionAdmin cannot be share-granted — admin is a kind-level
        // role, not a per-resource capability.
        if a == Action::Admin {
            return Err(ShareInvalid("Admin cannot be granted via share".into()));
        }
    }
    Ok(())
}

/// True iff `p` falls inside `grantee`'s namespace: an exact ID match, or
/// (for `group:...` grantees) `p`'s group list contains the named group.
pub(crate) fn matches_grantee(p: &Principal, grantee: &str) -> bool {
    if grantee.is_empty() {
        return false;
    }
    if p.id() == grantee {
        return true;
    }
    if let Some(name) = grantee.strip_prefix("group:") {
        return p.groups().iter().any(|g| g == name);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(grantee: &str, actions: Vec<Action>) -> Share {
        Share {
            grantee: grantee.to_string(),
            actions,
            granted_by: "user:owner".to_string(),
            granted_at: SystemTime::now(),
        }
    }

    #[test]
    fn rejects_empty_anonymous_unknown_kind_and_no_actions() {
        assert!(validate_share(&share("", vec![Action::Read])).is_err());
        assert!(validate_share(&share("anonymous", vec![Action::Read])).is_err());
        assert!(validate_share(&share("bogus:x", vec![Action::Read])).is_err());
        assert!(validate_share(&share("user:bob", vec![])).is_err());
    }

    #[test]
    fn rejects_admin_action_grant() {
        assert!(validate_share(&share("user:bob", vec![Action::Admin])).is_err());
    }

    #[test]
    fn accepts_well_formed_share() {
        assert!(validate_share(&share("user:bob", vec![Action::Read])).is_ok());
        assert!(
            validate_share(&share("group:ml-team", vec![Action::Read, Action::Cancel])).is_ok()
        );
    }

    #[test]
    fn matches_grantee_exact_and_group() {
        let bob = Principal::user("bob", "user");
        assert!(matches_grantee(&bob, "user:bob"));
        assert!(!matches_grantee(&bob, "user:alice"));

        let bob_in_team = Principal::user("bob", "user").with_groups(vec!["ml-team".into()]);
        assert!(matches_grantee(&bob_in_team, "group:ml-team"));
        assert!(!matches_grantee(&bob_in_team, "group:other-team"));
    }
}
