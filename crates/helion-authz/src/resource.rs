//! Actions, resource kinds, and the `Resource` shape `Allow` decides on.

use crate::share::Share;

/// What is being attempted on a [`Resource`]. A new variant is a policy
/// change — it requires an entry in `rules.rs`'s per-kind tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// GET a single resource.
    Read,
    /// GET a list of resources; handlers filter with a per-row
    /// `Allow(Read)` before returning the window.
    List,
    /// POST a new resource (create).
    Write,
    /// A user-initiated abort of a running resource.
    Cancel,
    /// Hard-delete of a registry entry.
    Delete,
    /// The admin-only secret-reveal endpoint. Distinct from `Read` so
    /// service principals can read redacted jobs but never plaintext.
    Reveal,
    /// System-wide admin endpoints (token issue/revoke, node revoke,
    /// operator-cert issue). Evaluated against [`ResourceKind::System`].
    Admin,
}

/// The kind of resource passed into `Allow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceKind {
    Job,
    Workflow,
    Dataset,
    Model,
    Service,
    /// Marker for coordinator-wide actions. Has no owner; `Action::Admin`
    /// is the only valid pairing.
    System,
}

/// What is being accessed. Handlers construct this after loading the
/// resource from the store, since `Allow` needs `owner_principal` to
/// decide.
#[derive(Debug, Clone)]
pub struct Resource {
    pub kind: ResourceKind,
    /// Identifies the specific instance. Empty for `ResourceKind::System`.
    /// Used purely for audit detail — `Allow` decides on `kind` +
    /// `owner_principal`.
    pub id: String,
    /// The ownership stamp. Empty for `ResourceKind::System`; otherwise
    /// required — an empty owner on a non-system resource is treated the
    /// same as the legacy sentinel (admin-only).
    pub owner_principal: String,
    /// Populated only on `ResourceKind::Job` resources that belong to a
    /// workflow. Empty for standalone jobs.
    pub workflow_id: String,
    /// The feature-38 grant list attached to this resource. Always empty
    /// on `ResourceKind::System` (system resources are admin-only by
    /// construction).
    pub shares: Vec<Share>,
}

impl Resource {
    /// The singleton resource for coordinator-wide admin actions.
    pub fn system() -> Self {
        Self {
            kind: ResourceKind::System,
            id: String::new(),
            owner_principal: String::new(),
            workflow_id: String::new(),
            shares: Vec::new(),
        }
    }

    pub fn job(
        id: impl Into<String>,
        owner: impl Into<String>,
        workflow_id: impl Into<String>,
    ) -> Self {
        Self {
            kind: ResourceKind::Job,
            id: id.into(),
            owner_principal: owner.into(),
            workflow_id: workflow_id.into(),
            shares: Vec::new(),
        }
    }

    pub fn workflow(id: impl Into<String>, owner: impl Into<String>) -> Self {
        Self::owned(ResourceKind::Workflow, id, owner)
    }

    pub fn dataset(id: impl Into<String>, owner: impl Into<String>) -> Self {
        Self::owned(ResourceKind::Dataset, id, owner)
    }

    pub fn model(id: impl Into<String>, owner: impl Into<String>) -> Self {
        Self::owned(ResourceKind::Model, id, owner)
    }

    /// `owner` is the owning job's `owner_principal` — services inherit
    /// shares from the owning job at the handler layer, not here.
    pub fn service(id: impl Into<String>, owner: impl Into<String>) -> Self {
        Self::owned(ResourceKind::Service, id, owner)
    }

    fn owned(kind: ResourceKind, id: impl Into<String>, owner: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
            owner_principal: owner.into(),
            workflow_id: String::new(),
            shares: Vec::new(),
        }
    }

    pub fn with_shares(mut self, shares: Vec<Share>) -> Self {
        self.shares = shares;
        self
    }
}

/// The only non-`Ok` return shape from `Allow`. `code` is a stable
/// machine-readable string a dashboard can key off; `reason` is free-form
/// for logs.
#[derive(Debug, Clone, thiserror::Error)]
#[error("authz: {code}: {reason}")]
pub struct DenyError {
    pub code: DenyCode,
    pub reason: String,
    pub action: Action,
    /// The kind name of the principal that was denied. Empty for the
    /// nil-principal case (there's no `Option<Principal>` plumbed through
    /// `Allow` — a missing principal never reaches `Allow` at all in this
    /// port, see [`crate::allow`]'s doc comment).
    pub principal_kind: &'static str,
    pub resource_kind: ResourceKind,
}

/// Deny codes. A new code requires a test case and matching handling in
/// the dashboard's error banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyCode {
    Anonymous,
    NotOwner,
    LegacyOwnerAdminOnly,
    NodeNotAllowed,
    ServiceNotAllowed,
    JobScopeMismatch,
    AdminRequired,
}

impl std::fmt::Display for DenyCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            DenyCode::Anonymous => "anonymous_denied",
            DenyCode::NotOwner => "not_owner",
            DenyCode::LegacyOwnerAdminOnly => "legacy_owner_admin_only",
            DenyCode::NodeNotAllowed => "node_not_allowed",
            DenyCode::ServiceNotAllowed => "service_not_allowed",
            DenyCode::JobScopeMismatch => "job_scope_mismatch",
            DenyCode::AdminRequired => "admin_required",
        };
        f.write_str(s)
    }
}
