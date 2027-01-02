//! `S3Store` against a real S3-compatible endpoint (MinIO). Every test is
//! ignored by default; `scripts/run-e2e.sh` runs them with
//! `cargo test -p helion-artifacts --test s3_live -- --ignored`.
//!
//! Reads `MINIO_TEST_ENDPOINT` (required), `_BUCKET`, `_ACCESS`, `_SECRET`
//! and `_SSL` (`1` for TLS).

use std::io::Cursor;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use helion_artifacts::{get_and_verify_to, open, verify_store, ArtifactError, Config, Store, Uri};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

fn live_config() -> Config {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let endpoint = var("MINIO_TEST_ENDPOINT");
    assert!(!endpoint.is_empty(), "MINIO_TEST_ENDPOINT is not set");
    Config {
        backend: "s3".into(),
        local_path: String::new(),
        s3_endpoint: endpoint,
        s3_bucket: var("MINIO_TEST_BUCKET"),
        s3_region: String::new(),
        s3_access_key: var("MINIO_TEST_ACCESS"),
        s3_secret_key: var("MINIO_TEST_SECRET"),
        s3_use_ssl: var("MINIO_TEST_SSL") == "1",
    }
}

async fn live_store() -> Arc<dyn Store> {
    Arc::from(open(&live_config()).await.expect("open s3 store"))
}

/// Unique per run, so reruns and parallel runs do not collide.
fn unique(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}-{}-{nanos}", std::process::id())
}

/// Deletes the object on drop, so a failed assertion leaves nothing behind.
/// Needs the multi-thread runtime.
struct DeleteOnDrop {
    store: Arc<dyn Store>,
    uri: Uri,
}

impl Drop for DeleteOnDrop {
    fn drop(&mut self) {
        tokio::task::block_in_place(|| {
            // Already deleted by the test is fine.
            let _ = tokio::runtime::Handle::current().block_on(self.store.delete(&self.uri));
        });
    }
}

async fn put(store: &Arc<dyn Store>, key: &str, payload: &[u8]) -> DeleteOnDrop {
    let mut reader = Cursor::new(payload.to_vec());
    let uri = store
        .put(key, &mut reader, Some(payload.len() as u64))
        .await
        .expect("put");
    DeleteOnDrop {
        store: Arc::clone(store),
        uri,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Put, then check stat's size and digest and the bytes get returns.
async fn assert_round_trip(store: &Arc<dyn Store>, key: &str, payload: &[u8]) -> DeleteOnDrop {
    let object = put(store, key, payload).await;

    let md = store.stat(&object.uri).await.expect("stat");
    assert_eq!(md.size, payload.len() as u64);
    assert_eq!(md.sha256, sha256_hex(payload));

    let mut got = Vec::new();
    let mut src = store.get(&object.uri).await.expect("get");
    src.read_to_end(&mut got).await.expect("read");
    assert_eq!(got.len(), payload.len());
    assert!(got == payload, "content mismatch");
    object
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live MinIO"]
async fn live_s3_round_trip() {
    let store = live_store().await;
    let payload = b"helion-live-s3-".repeat(512);
    let object = assert_round_trip(&store, &unique("integration/roundtrip"), &payload).await;

    store.delete(&object.uri).await.expect("delete");
    assert!(matches!(
        store.stat(&object.uri).await,
        Err(ArtifactError::NotFound)
    ));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live MinIO"]
async fn live_s3_verify_store_passes_and_a_wrong_bucket_fails() {
    let store = live_store().await;
    verify_store(store.as_ref()).await.expect("verify_store");

    let mut bad = live_config();
    bad.s3_bucket = unique("no-such-bucket");
    let bad_store = open(&bad).await.expect("open does not check the bucket");
    assert!(verify_store(bad_store.as_ref()).await.is_err());
}

// 10 MiB on purpose: a size well past the SDK's streaming chunks, where a
// truncated length or an early-closed reader would show. Ignored by default.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live MinIO"]
async fn live_s3_ten_mib_round_trip() {
    let store = live_store().await;
    let payload: Vec<u8> = (0..10 << 20).map(|i| i as u8).collect();
    assert_round_trip(&store, &unique("integration/large"), &payload).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a live MinIO"]
async fn live_s3_get_and_verify_to_rejects_a_wrong_digest() {
    let store = live_store().await;
    let payload = vec![b'A'; 1 << 20];
    let object = put(&store, &unique("integration/stream"), &payload).await;
    let want = sha256_hex(&payload);
    let max = Some(payload.len() as u64 + 1024);

    let mut sink = Vec::new();
    let n = get_and_verify_to(store.as_ref(), &object.uri, &want, max, &mut sink)
        .await
        .expect("matching digest");
    assert_eq!(n, payload.len() as u64);
    assert!(sink == payload, "content mismatch");

    let wrong = format!("deadbeef{}", &want[8..]);
    let mut sink = Vec::new();
    let result = get_and_verify_to(store.as_ref(), &object.uri, &wrong, max, &mut sink).await;
    assert!(
        matches!(result, Err(ArtifactError::ChecksumMismatch)),
        "got {result:?}"
    );
}
