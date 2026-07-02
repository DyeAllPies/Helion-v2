//! The persisted shape of a secret-policy [`PolicyRuleRecord`]. Stands in
//! for `coordinatorpb.SecretPolicyRule` the same way
//! `helion_groups::record::GroupRecord` does — see that module's doc
//! comment for why a hand-rolled `prost::Message` struct, not a generated
//! one.

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PolicyRuleRecord {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub action: String,
    #[prost(string, tag = "3")]
    pub key_pattern: String,
    #[prost(string, tag = "4")]
    pub group: String,
    #[prost(int64, tag = "5")]
    pub created_at_nanos: i64,
    #[prost(string, tag = "6")]
    pub created_by: String,
}

pub(crate) fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos() as i64
}
