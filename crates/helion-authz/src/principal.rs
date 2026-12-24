//! Unified identity model (replaces `internal/principal`).
//!
//! The Go original encodes "what kind of actor is this" as a `Kind` string
//! field plus an ad-hoc `prefix:suffix` ID convention, because Go has no
//! sum type to fall back on. `PrincipalKind` makes that an actual enum: a
//! `Node` variant simply has no `role` field to misuse, instead of an
//! always-present `Role string` that's meaningless for nodes/services.

/// The family of a [`Principal`] — how the coordinator learned about the
/// identity, not what authority it has. `role` only exists on the variants
/// where Go's original carried a meaningful JWT role claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrincipalKind {
    /// A human operator authenticated via JWT alone.
    User { subject: String, role: String },
    /// A human operator authenticated via a verified client certificate.
    /// Always also carries a JWT role for authz/audit context.
    Operator { cn: String, role: String },
    /// A registered worker node authenticated via mTLS. The node ID is
    /// trusted only because the caller already verified the node's
    /// certificate chain before constructing this — never build a `Node`
    /// principal from unverified input.
    Node { id: String },
    /// A coordinator-internal actor (dispatch loop, workflow runner, retry
    /// loop, log ingester, retention cron, ...). Authority is scoped by
    /// name in `helion-authz`'s rules table.
    Service { name: String },
    /// A token with role `job`, minted on request. Where authz is checked, it
    /// can only act on jobs of the workflow its subject names.
    Job { workflow_id: String },
    /// The dev-mode fallback when auth is disabled. Denied on every
    /// non-trivial action by [`crate::allow`].
    Anonymous,
}

/// The unified identity carried through a request after resolution at the
/// edge (REST auth middleware, gRPC node/operator cert check, or a
/// coordinator-internal loop stamping itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    kind: PrincipalKind,
    /// Group memberships (feature 38 share grants). Empty for every kind
    /// except `User`/`Operator`, where the resolving middleware may
    /// populate it after construction via [`Principal::with_groups`].
    groups: Vec<String>,
}

impl Principal {
    pub fn user(subject: impl Into<String>, role: impl Into<String>) -> Self {
        Self::from_kind(PrincipalKind::User {
            subject: subject.into(),
            role: role.into(),
        })
    }

    pub fn operator(cn: impl Into<String>, role: impl Into<String>) -> Self {
        Self::from_kind(PrincipalKind::Operator {
            cn: cn.into(),
            role: role.into(),
        })
    }

    /// `node_id` must already be verified against the coordinator's CA —
    /// see [`PrincipalKind::Node`].
    pub fn node(node_id: impl Into<String>) -> Self {
        Self::from_kind(PrincipalKind::Node { id: node_id.into() })
    }

    pub fn service(name: impl Into<String>) -> Self {
        Self::from_kind(PrincipalKind::Service { name: name.into() })
    }

    /// `subject` is the JWT subject, conventionally the workflow ID.
    pub fn job(subject: impl Into<String>) -> Self {
        Self::from_kind(PrincipalKind::Job {
            workflow_id: subject.into(),
        })
    }

    pub fn anonymous() -> Self {
        Self::from_kind(PrincipalKind::Anonymous)
    }

    fn from_kind(kind: PrincipalKind) -> Self {
        Self {
            kind,
            groups: Vec::new(),
        }
    }

    pub fn with_groups(mut self, groups: Vec<String>) -> Self {
        self.groups = groups;
        self
    }

    pub fn kind(&self) -> &PrincipalKind {
        &self.kind
    }

    pub fn groups(&self) -> &[String] {
        &self.groups
    }

    /// The globally-unique, prefix-qualified handle (`"user:alice"`,
    /// `"node:gpu-01"`, the literal `"anonymous"`, ...). Used for owner
    /// comparisons and audit detail.
    pub fn id(&self) -> String {
        match &self.kind {
            PrincipalKind::User { subject, .. } => format!("user:{subject}"),
            PrincipalKind::Operator { cn, .. } => format!("operator:{cn}"),
            PrincipalKind::Node { id } => format!("node:{id}"),
            PrincipalKind::Service { name } => format!("service:{name}"),
            PrincipalKind::Job { workflow_id } => format!("job:{workflow_id}"),
            PrincipalKind::Anonymous => "anonymous".to_string(),
        }
    }

    /// The raw human-friendly suffix (e.g. `"alice"`, `"gpu-01"`). UI-only;
    /// never used for identity decisions.
    pub fn display_name(&self) -> &str {
        match &self.kind {
            PrincipalKind::User { subject, .. } => subject,
            PrincipalKind::Operator { cn, .. } => cn,
            PrincipalKind::Node { id } => id,
            PrincipalKind::Service { name } => name,
            PrincipalKind::Job { workflow_id } => workflow_id,
            PrincipalKind::Anonymous => "anonymous",
        }
    }

    /// The JWT role claim, for the kinds that carry one.
    pub fn role(&self) -> Option<&str> {
        match &self.kind {
            PrincipalKind::User { role, .. } | PrincipalKind::Operator { role, .. } => Some(role),
            PrincipalKind::Job { .. } => Some("job"),
            _ => None,
        }
    }

    /// The stable kind name used in audit events (`"user"`, `"node"`, ...).
    pub fn kind_name(&self) -> &'static str {
        match &self.kind {
            PrincipalKind::User { .. } => "user",
            PrincipalKind::Operator { .. } => "operator",
            PrincipalKind::Node { .. } => "node",
            PrincipalKind::Service { .. } => "service",
            PrincipalKind::Job { .. } => "job",
            PrincipalKind::Anonymous => "anonymous",
        }
    }

    /// True iff this principal is authorised for admin actions: a `User`
    /// or `Operator` with `role == "admin"`. Nothing else — in particular
    /// a `Node` or `Service` principal is never admin regardless of any
    /// role-shaped data it might carry, and `Job`/`Anonymous` have no path
    /// to admin at all.
    pub fn is_admin(&self) -> bool {
        matches!(
            &self.kind,
            PrincipalKind::User { role, .. } | PrincipalKind::Operator { role, .. }
            if role == "admin"
        )
    }
}

/// The sentinel `OwnerPrincipal` value for records that predate ownership
/// tracking and have no recoverable original owner. [`crate::allow`] treats
/// resources owned by this sentinel as admin-only.
pub const LEGACY_OWNER_ID: &str = "legacy:";

/// Synthesises an `OwnerPrincipal` ID for a record loaded from storage that
/// has no owner yet. `legacy_subject` is a bare pre-ownership-tracking JWT
/// subject (never empty in the live creation path — this is purely a
/// load-time backfill helper).
pub fn owner_from_legacy(legacy_subject: &str) -> String {
    if legacy_subject.is_empty() {
        LEGACY_OWNER_ID.to_string()
    } else {
        format!("user:{legacy_subject}")
    }
}

/// Package-level service principal constructors, mirroring the Go
/// original's `principal.ServiceXxx` package vars. Functions rather than
/// `static`s since `Principal` isn't `Copy` and there's no benefit to
/// sharing a single allocation across callers here.
pub mod service {
    use super::Principal;

    pub fn dispatcher() -> Principal {
        Principal::service("dispatcher")
    }
    pub fn workflow_runner() -> Principal {
        Principal::service("workflow_runner")
    }
    pub fn retry_loop() -> Principal {
        Principal::service("retry_loop")
    }
    pub fn log_ingester() -> Principal {
        Principal::service("log_ingester")
    }
    pub fn retention() -> Principal {
        Principal::service("retention")
    }
    pub fn log_reconciler() -> Principal {
        Principal::service("log_reconciler")
    }
    pub fn coordinator() -> Principal {
        Principal::service("coordinator")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_prefixed_and_distinct() {
        assert_eq!(Principal::user("alice", "admin").id(), "user:alice");
        assert_eq!(Principal::node("alice").id(), "node:alice");
        assert_ne!(
            Principal::user("alice", "admin").id(),
            Principal::node("alice").id()
        );
    }

    #[test]
    fn is_admin_only_for_user_operator_with_admin_role() {
        assert!(Principal::user("alice", "admin").is_admin());
        assert!(Principal::operator("alice@ops", "admin").is_admin());
        assert!(!Principal::user("alice", "user").is_admin());
        assert!(!Principal::node("gpu-01").is_admin());
        assert!(!Principal::service("dispatcher").is_admin());
        assert!(!Principal::job("wf-1").is_admin());
        assert!(!Principal::anonymous().is_admin());
    }

    #[test]
    fn owner_from_legacy_subject_present_vs_absent() {
        assert_eq!(owner_from_legacy("alice"), "user:alice");
        assert_eq!(owner_from_legacy(""), LEGACY_OWNER_ID);
    }
}
