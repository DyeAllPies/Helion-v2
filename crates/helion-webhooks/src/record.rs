//! The persisted shape of a [`WebhookRecord`] — stands in for
//! `coordinatorpb.Webhook` the same way `helion_groups::record::GroupRecord`
//! does; see that module's doc comment for why a hand-rolled
//! `prost::Message` struct, not a generated one.

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct WebhookRecord {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub url: String,
    #[prost(string, repeated, tag = "3")]
    pub topics: Vec<String>,
    #[prost(string, tag = "4")]
    pub secret: String,
    #[prost(bool, tag = "5")]
    pub enabled: bool,
    #[prost(int32, tag = "6")]
    pub consecutive_failures: i32,
    /// 0 means "never delivered" (mirrors Go's zero `time.Time`).
    #[prost(int64, tag = "7")]
    pub last_delivery_at_nanos: i64,
    #[prost(string, tag = "8")]
    pub last_error: String,
    #[prost(int64, tag = "9")]
    pub created_at_nanos: i64,
    #[prost(string, tag = "10")]
    pub created_by: String,
    #[prost(int64, tag = "11")]
    pub updated_at_nanos: i64,
    /// The signing secret sealed under the secretstore keyring. When set,
    /// `secret` is empty.
    #[prost(message, optional, tag = "12")]
    pub sealed_secret: Option<helion_secretstore::EncryptedEnvValue>,
}

pub(crate) fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos() as i64
}
