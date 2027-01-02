//! Audit event types.
//!
//! The Go original (`internal/audit/logger.go`) keeps these as a flat block
//! of `string` constants — a closed Rust `enum` instead makes "is this a
//! known event type" a compile-time question for every call site that
//! constructs one, and `Display`/`serde` give the exact wire string back
//! out for compatibility with existing consumers (the dashboard, the `GET
//! /audit` filter).

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    NodeRegister,
    NodeRevoke,
    NodeForget,
    JobSubmit,
    JobStateTransition,
    AuthFailure,
    RateLimitHit,
    CoordinatorStart,
    CoordinatorStop,
    SecurityViolation,
    StaleNodeReport,
    JobDryRun,
    JobPriorityEdit,
    JobNodeCancel,
    WorkflowSubmit,
    WorkflowDryRun,
    #[serde(rename = "dataset.registered")]
    DatasetRegister,
    #[serde(rename = "dataset.dry_run")]
    DatasetDryRun,
    #[serde(rename = "model.registered")]
    ModelRegister,
    #[serde(rename = "model.dry_run")]
    ModelDryRun,
    #[serde(rename = "dataset.deleted")]
    DatasetDeleted,
    #[serde(rename = "model.deleted")]
    ModelDeleted,
    EnvDenylistReject,
    EnvDenylistOverride,
    SecretRevealed,
    SecretRevealReject,
    OperatorCertIssued,
    OperatorCertReject,
    OperatorCertMissing,
    OperatorCertRevoked,
    OperatorCertRevokedUsed,
    AuthzDeny,
    GroupCreated,
    GroupDeleted,
    GroupMemberAdded,
    GroupMemberRemoved,
    ResourceShared,
    ResourceShareRevoked,
    WebhookCreated,
    WebhookDeleted,
    SecretstoreRotate,
    TokenCertCnMismatch,
    #[serde(rename = "token.issued")]
    TokenIssued,
    #[serde(rename = "token.revoked")]
    TokenRevoked,
    WebauthnRegistered,
    WebauthnRegisterReject,
    WebauthnAuthenticated,
    WebauthnLoginReject,
    WebauthnRevoked,
    WebauthnRequired,
    SecretPolicyCreated,
    SecretPolicyDeleted,
    SecretPolicyDeny,
    #[serde(rename = "service.ready")]
    ServiceReady,
    #[serde(rename = "service.unhealthy")]
    ServiceUnhealthy,
    #[serde(rename = "analytics.query")]
    AnalyticsQuery,
    #[serde(rename = "analytics.federation_export")]
    AnalyticsFederationExport,
    #[serde(rename = "federation.cluster_enrolled")]
    FederationClusterEnrolled,
    #[serde(rename = "federation.cluster_rotated")]
    FederationClusterRotated,
    #[serde(rename = "federation.cluster_removed")]
    FederationClusterRemoved,
    #[serde(rename = "federation.cluster_rejected")]
    FederationClusterRejected,
    #[serde(rename = "datasets.upload_url_issued")]
    DatasetUploadUrlIssued,
    #[serde(rename = "datasets.upload_proxy_put")]
    DatasetUploadProxyPut,
    #[serde(rename = "datasets.multipart_init")]
    DatasetMultipartInit,
    #[serde(rename = "datasets.multipart_complete")]
    DatasetMultipartComplete,
    #[serde(rename = "datasets.multipart_abort")]
    DatasetMultipartAbort,
}

impl EventType {
    /// The exact wire string, matching the Go constants byte-for-byte.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NodeRegister => "node_register",
            Self::NodeRevoke => "node_revoke",
            Self::NodeForget => "node_forget",
            Self::JobSubmit => "job_submit",
            Self::JobStateTransition => "job_state_transition",
            Self::AuthFailure => "auth_failure",
            Self::RateLimitHit => "rate_limit_hit",
            Self::CoordinatorStart => "coordinator_start",
            Self::CoordinatorStop => "coordinator_stop",
            Self::SecurityViolation => "security_violation",
            Self::StaleNodeReport => "stale_node_report",
            Self::JobDryRun => "job_dry_run",
            Self::JobPriorityEdit => "job_priority_edit",
            Self::JobNodeCancel => "job_node_cancel",
            Self::WorkflowSubmit => "workflow_submit",
            Self::WorkflowDryRun => "workflow_dry_run",
            Self::DatasetRegister => "dataset.registered",
            Self::DatasetDryRun => "dataset.dry_run",
            Self::ModelRegister => "model.registered",
            Self::ModelDryRun => "model.dry_run",
            Self::DatasetDeleted => "dataset.deleted",
            Self::ModelDeleted => "model.deleted",
            Self::EnvDenylistReject => "env_denylist_reject",
            Self::EnvDenylistOverride => "env_denylist_override",
            Self::SecretRevealed => "secret_revealed",
            Self::SecretRevealReject => "secret_reveal_reject",
            Self::OperatorCertIssued => "operator_cert_issued",
            Self::OperatorCertReject => "operator_cert_reject",
            Self::OperatorCertMissing => "operator_cert_missing",
            Self::OperatorCertRevoked => "operator_cert_revoked",
            Self::OperatorCertRevokedUsed => "operator_cert_revoked_used",
            Self::AuthzDeny => "authz_deny",
            Self::GroupCreated => "group_created",
            Self::GroupDeleted => "group_deleted",
            Self::GroupMemberAdded => "group_member_added",
            Self::GroupMemberRemoved => "group_member_removed",
            Self::ResourceShared => "resource_shared",
            Self::ResourceShareRevoked => "resource_share_revoked",
            Self::WebhookCreated => "webhook_created",
            Self::WebhookDeleted => "webhook_deleted",
            Self::SecretstoreRotate => "secretstore_rotate",
            Self::TokenCertCnMismatch => "token_cert_cn_mismatch",
            Self::TokenIssued => "token.issued",
            Self::TokenRevoked => "token.revoked",
            Self::WebauthnRegistered => "webauthn_registered",
            Self::WebauthnRegisterReject => "webauthn_register_reject",
            Self::WebauthnAuthenticated => "webauthn_authenticated",
            Self::WebauthnLoginReject => "webauthn_login_reject",
            Self::WebauthnRevoked => "webauthn_revoked",
            Self::WebauthnRequired => "webauthn_required",
            Self::SecretPolicyCreated => "secret_policy_created",
            Self::SecretPolicyDeleted => "secret_policy_deleted",
            Self::SecretPolicyDeny => "secret_policy_deny",
            Self::ServiceReady => "service.ready",
            Self::ServiceUnhealthy => "service.unhealthy",
            Self::AnalyticsQuery => "analytics.query",
            Self::AnalyticsFederationExport => "analytics.federation_export",
            Self::FederationClusterEnrolled => "federation.cluster_enrolled",
            Self::FederationClusterRotated => "federation.cluster_rotated",
            Self::FederationClusterRemoved => "federation.cluster_removed",
            Self::FederationClusterRejected => "federation.cluster_rejected",
            Self::DatasetUploadUrlIssued => "datasets.upload_url_issued",
            Self::DatasetUploadProxyPut => "datasets.upload_proxy_put",
            Self::DatasetMultipartInit => "datasets.multipart_init",
            Self::DatasetMultipartComplete => "datasets.multipart_complete",
            Self::DatasetMultipartAbort => "datasets.multipart_abort",
        }
    }
}

impl fmt::Display for EventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_strings_match_go_constants() {
        assert_eq!(EventType::NodeRegister.as_str(), "node_register");
        assert_eq!(EventType::DatasetRegister.as_str(), "dataset.registered");
        assert_eq!(EventType::ServiceReady.as_str(), "service.ready");
        assert_eq!(EventType::AuthzDeny.as_str(), "authz_deny");
        assert_eq!(EventType::StaleNodeReport.as_str(), "stale_node_report");
        assert_eq!(
            EventType::FederationClusterRejected.as_str(),
            "federation.cluster_rejected"
        );
    }

    #[test]
    fn serde_round_trip_uses_wire_string() {
        let json = serde_json::to_string(&EventType::DatasetDryRun).unwrap();
        assert_eq!(json, "\"dataset.dry_run\"");
        let back: EventType = serde_json::from_str(&json).unwrap();
        assert_eq!(back, EventType::DatasetDryRun);
    }
}
