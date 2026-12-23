//! The authorization decision (replaces `internal/authz/authz.go`'s
//! `Allow`).
//!
//! Pure function: no I/O, no persistence, no locks. `allow` is a
//! deterministic function of `(principal, action, resource)`. A policy bug
//! is a code change plus a code review, never a runtime configuration
//! surprise.
//!
//! Fail closed: every unmatched principal/resource/action combination
//! denies. There is no default-allow anywhere in this module. Two of the
//! Go original's fail-closed cases — nil principal, nil resource, unknown
//! principal kind — are eliminated entirely by the type system here:
//! `allow` takes `&Principal`/`&Resource` rather than pointers that could
//! be nil, and `PrincipalKind`'s `match` below is exhaustive, so there is
//! no "unknown kind" arm to reach in the first place.

use crate::principal::{Principal, PrincipalKind};
use crate::resource::{Action, DenyCode, DenyError, Resource, ResourceKind};
use crate::rules::{node_allowed, service_allowed};
use crate::share::matches_grantee;

fn deny(
    code: DenyCode,
    action: Action,
    p: &Principal,
    res: &Resource,
    reason: String,
) -> DenyError {
    DenyError {
        code,
        reason,
        action,
        principal_kind: p.kind_name(),
        resource_kind: res.kind,
    }
}

/// Returns `Ok(())` iff `p` is permitted to perform `action` on `res`.
///
/// Rule precedence:
///  1. `User`/`Operator` with `role == "admin"` → allow (break-glass).
///  2. `Anonymous` → deny.
///  3. `ResourceKind::System` (non-admin) → deny, admin required.
///  4. Legacy-owner-sentinel resource → deny, admin only.
///  5. `Node` → deny on every REST action (the node-internal allow-list is
///     for the gRPC surface, evaluated elsewhere).
///  6. `Service` → per-service allow-list.
///  7. `Job` → scope check against `res.workflow_id`; read/list only.
///  8. `User`/`Operator` (non-admin) → allow iff owner, else consult shares.
pub fn allow(p: &Principal, action: Action, res: &Resource) -> Result<(), DenyError> {
    if p.is_admin() {
        return Ok(());
    }

    if matches!(p.kind(), PrincipalKind::Anonymous) {
        return Err(deny(
            DenyCode::Anonymous,
            action,
            p,
            res,
            "anonymous principals are denied every action".into(),
        ));
    }

    if res.kind == ResourceKind::System {
        return Err(deny(
            DenyCode::AdminRequired,
            action,
            p,
            res,
            format!("action {action:?} on system resource requires admin"),
        ));
    }

    if res.owner_principal == crate::principal::LEGACY_OWNER_ID {
        return Err(deny(
            DenyCode::LegacyOwnerAdminOnly,
            action,
            p,
            res,
            format!(
                "resource {:?}/{} has legacy owner sentinel; admin-only",
                res.kind, res.id
            ),
        ));
    }

    match p.kind() {
        PrincipalKind::Node { .. } => {
            if node_allowed(action, res.kind) {
                Ok(())
            } else {
                Err(deny(
                    DenyCode::NodeNotAllowed,
                    action,
                    p,
                    res,
                    format!(
                        "node principals cannot perform {action:?} on {:?}",
                        res.kind
                    ),
                ))
            }
        }

        PrincipalKind::Service { name } => {
            if service_allowed(name, action, res.kind) {
                Ok(())
            } else {
                Err(deny(
                    DenyCode::ServiceNotAllowed,
                    action,
                    p,
                    res,
                    format!(
                        "service {name:?} cannot perform {action:?} on {:?}",
                        res.kind
                    ),
                ))
            }
        }

        PrincipalKind::Job { workflow_id } => {
            if res.kind != ResourceKind::Job {
                return Err(deny(
                    DenyCode::JobScopeMismatch,
                    action,
                    p,
                    res,
                    format!("job-scoped token cannot act on {:?} resources", res.kind),
                ));
            }
            if res.workflow_id.is_empty() || res.workflow_id != *workflow_id {
                return Err(deny(
                    DenyCode::JobScopeMismatch,
                    action,
                    p,
                    res,
                    format!(
                        "job-scoped token for workflow {workflow_id:?} cannot act on job in workflow {:?}",
                        res.workflow_id
                    ),
                ));
            }
            if !matches!(action, Action::Read | Action::List) {
                return Err(deny(
                    DenyCode::JobScopeMismatch,
                    action,
                    p,
                    res,
                    format!("job-scoped token cannot perform {action:?}"),
                ));
            }
            Ok(())
        }

        PrincipalKind::User { .. } | PrincipalKind::Operator { .. } => {
            if res.owner_principal.is_empty() {
                return Err(deny(
                    DenyCode::NotOwner,
                    action,
                    p,
                    res,
                    format!(
                        "resource {:?}/{} has empty owner; refusing",
                        res.kind, res.id
                    ),
                ));
            }
            if p.id() == res.owner_principal {
                return Ok(());
            }
            for sh in &res.shares {
                if matches_grantee(p, &sh.grantee) && sh.actions.contains(&action) {
                    return Ok(());
                }
            }
            Err(deny(
                DenyCode::NotOwner,
                action,
                p,
                res,
                format!(
                    "principal {:?} is not owner of {:?}/{} (owner={:?})",
                    p.id(),
                    res.kind,
                    res.id,
                    res.owner_principal
                ),
            ))
        }

        PrincipalKind::Anonymous => unreachable!("handled above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::Share;
    use std::time::SystemTime;

    #[test]
    fn admin_short_circuits_everything() {
        let admin = Principal::user("alice", "admin");
        assert!(allow(&admin, Action::Delete, &Resource::system()).is_ok());
        assert!(allow(&admin, Action::Reveal, &Resource::job("j1", "user:bob", "")).is_ok());
    }

    #[test]
    fn anonymous_denied_everywhere() {
        let anon = Principal::anonymous();
        assert!(allow(&anon, Action::Read, &Resource::job("j1", "user:bob", "")).is_err());
    }

    #[test]
    fn non_admin_denied_on_system_resource() {
        let user = Principal::user("alice", "user");
        let err = allow(&user, Action::Admin, &Resource::system()).unwrap_err();
        assert_eq!(err.code, DenyCode::AdminRequired);
    }

    #[test]
    fn legacy_owner_is_admin_only_even_for_owner_shaped_id() {
        let user = Principal::user("alice", "user");
        let res = Resource::job("j1", crate::principal::LEGACY_OWNER_ID, "");
        let err = allow(&user, Action::Read, &res).unwrap_err();
        assert_eq!(err.code, DenyCode::LegacyOwnerAdminOnly);
    }

    #[test]
    fn node_denied_on_every_rest_action() {
        let node = Principal::node("gpu-01");
        let res = Resource::job("j1", "user:bob", "");
        assert!(allow(&node, Action::Read, &res).is_err());
    }

    #[test]
    fn service_allow_list_is_narrow() {
        let dispatcher = crate::principal::service::dispatcher();
        let job = Resource::job("j1", "user:bob", "");
        assert!(allow(&dispatcher, Action::Read, &job).is_ok());
        assert!(allow(&dispatcher, Action::Delete, &job).is_err());

        let retention = crate::principal::service::retention();
        assert!(allow(&retention, Action::Read, &job).is_err());
    }

    #[test]
    fn job_scoped_token_is_read_only_within_its_workflow() {
        let job_principal = Principal::job("wf-1");
        let in_scope = Resource::job("j1", "user:bob", "wf-1");
        let out_of_scope = Resource::job("j2", "user:bob", "wf-2");
        let workflow = Resource::workflow("wf-1", "user:bob");

        assert!(allow(&job_principal, Action::Read, &in_scope).is_ok());
        assert!(allow(&job_principal, Action::List, &in_scope).is_ok());
        assert!(allow(&job_principal, Action::Write, &in_scope).is_err());
        assert!(allow(&job_principal, Action::Read, &out_of_scope).is_err());
        assert!(allow(&job_principal, Action::Read, &workflow).is_err());
    }

    #[test]
    fn owner_check_for_user_and_operator() {
        let alice = Principal::user("alice", "user");
        let owned = Resource::workflow("wf-1", "user:alice");
        let not_owned = Resource::workflow("wf-2", "user:bob");

        assert!(allow(&alice, Action::Read, &owned).is_ok());
        assert!(allow(&alice, Action::Read, &not_owned).is_err());
    }

    #[test]
    fn empty_owner_on_non_system_non_legacy_resource_fails_closed() {
        let alice = Principal::user("alice", "user");
        let res = Resource::workflow("wf-1", "");
        let err = allow(&alice, Action::Read, &res).unwrap_err();
        assert_eq!(err.code, DenyCode::NotOwner);
    }

    #[test]
    fn share_grant_widens_access_without_ownership() {
        let bob = Principal::user("bob", "user");
        let share = Share {
            grantee: "user:bob".into(),
            actions: vec![Action::Read],
            granted_by: "user:alice".into(),
            granted_at: SystemTime::now(),
        };
        let res = Resource::workflow("wf-1", "user:alice").with_shares(vec![share]);

        assert!(allow(&bob, Action::Read, &res).is_ok());
        assert!(allow(&bob, Action::Write, &res).is_err());
    }

    #[test]
    fn group_share_grant() {
        let bob = Principal::user("bob", "user").with_groups(vec!["ml-team".into()]);
        let share = Share {
            grantee: "group:ml-team".into(),
            actions: vec![Action::Read],
            granted_by: "user:alice".into(),
            granted_at: SystemTime::now(),
        };
        let res = Resource::workflow("wf-1", "user:alice").with_shares(vec![share]);
        assert!(allow(&bob, Action::Read, &res).is_ok());
    }
}
