//! The persisted shape of a [`GroupRecord`]. Stands in for
//! `coordinatorpb.Group` the same way `helion_registry::record::Dataset`
//! does — see that module's doc comment for why a hand-rolled
//! `prost::Message` struct, not a generated one.

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct GroupRecord {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, repeated, tag = "2")]
    pub members: Vec<String>,
    #[prost(int64, tag = "3")]
    pub created_at_nanos: i64,
    #[prost(string, tag = "4")]
    pub created_by: String,
    #[prost(int64, tag = "5")]
    pub updated_at_nanos: i64,
}

pub(crate) fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos() as i64
}
