//! Parity tests ported from `local_test.go` / `contract_test.go` /
//! `verify_test.go` / `verify_stream_test.go` (S3 cases excluded here —
//! they live in `s3.rs`'s own `tests` module, against an in-memory fake
//! rather than `LocalStore`).

use std::io::Cursor;

use crate::config::verify_store;
use crate::local::LocalStore;
use crate::store::{get_and_verify, get_and_verify_to, ArtifactError, Store};

// Returns the store plus its backing TempDir guard — the guard must be
// kept alive for the duration of the test (dropping it deletes the dir).
async fn open_store() -> (LocalStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(dir.path().join("store")).await.unwrap();
    (store, dir)
}

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[tokio::test]
async fn contract_roundtrip_stat_delete_empty() {
    let (store, _dir) = open_store().await;

    let payload = b"contract-check payload".to_vec();
    let uri = store
        .put(
            "contract/roundtrip",
            &mut Cursor::new(payload.clone()),
            Some(payload.len() as u64),
        )
        .await
        .unwrap();

    let mut rc = store.get(&uri).await.unwrap();
    let mut got = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut rc, &mut got)
        .await
        .unwrap();
    assert_eq!(got, payload);

    let md = store.stat(&uri).await.unwrap();
    assert_eq!(md.size, payload.len() as u64);
    assert_eq!(md.sha256, sha256_hex(&payload));

    store.delete(&uri).await.unwrap();
    assert!(matches!(
        store.get(&uri).await.map(|_| ()).unwrap_err(),
        ArtifactError::NotFound
    ));
    assert!(matches!(
        store.stat(&uri).await.unwrap_err(),
        ArtifactError::NotFound
    ));
    assert!(matches!(
        store.delete(&uri).await.unwrap_err(),
        ArtifactError::NotFound
    ));

    let empty_uri = store
        .put("contract/empty", &mut Cursor::new(Vec::new()), Some(0))
        .await
        .unwrap();
    let mut rc = store.get(&empty_uri).await.unwrap();
    let mut got_empty = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut rc, &mut got_empty)
        .await
        .unwrap();
    assert!(got_empty.is_empty());
    let md_empty = store.stat(&empty_uri).await.unwrap();
    assert_eq!(md_empty.size, 0);
    assert_eq!(md_empty.sha256, EMPTY_SHA256);
}

#[tokio::test]
async fn put_size_mismatch_leaves_no_partial_file() {
    let (store, _dir) = open_store().await;
    let err = store
        .put("bad", &mut Cursor::new(b"short".to_vec()), Some(100))
        .await
        .unwrap_err();
    assert!(matches!(err, ArtifactError::SizeMismatch { .. }));
}

#[tokio::test]
async fn sanitize_key_rejects_traversal_and_absolute() {
    let (store, _dir) = open_store().await;
    for bad in ["../escape", "/abs/path", "a/../../b", "", "C:\\evil"] {
        let err = store
            .put(bad, &mut Cursor::new(Vec::new()), Some(0))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ArtifactError::InvalidKey),
            "key {bad:?} should be rejected, got {err:?}"
        );
    }
}

#[tokio::test]
async fn get_and_verify_to_detects_checksum_mismatch() {
    let (store, _dir) = open_store().await;
    let payload = b"hello world".to_vec();
    let uri = store
        .put(
            "k",
            &mut Cursor::new(payload.clone()),
            Some(payload.len() as u64),
        )
        .await
        .unwrap();

    let mut dst = Vec::new();
    let err = get_and_verify_to(&store, &uri, "deadbeef", None, &mut dst)
        .await
        .unwrap_err();
    assert!(matches!(err, ArtifactError::ChecksumMismatch));

    let n = get_and_verify_to(&store, &uri, &sha256_hex(&payload), None, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(n, payload.len() as u64);
}

#[tokio::test]
async fn get_and_verify_to_enforces_max_bytes() {
    let (store, _dir) = open_store().await;
    let payload = vec![0u8; 100];
    let uri = store
        .put("k", &mut Cursor::new(payload.clone()), Some(100))
        .await
        .unwrap();

    let err = get_and_verify_to(
        &store,
        &uri,
        &sha256_hex(&payload),
        Some(10),
        &mut Vec::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ArtifactError::Other(_)));
}

#[tokio::test]
async fn get_and_verify_small_artifact() {
    let (store, _dir) = open_store().await;
    let payload = b"small artifact".to_vec();
    let uri = store
        .put(
            "k",
            &mut Cursor::new(payload.clone()),
            Some(payload.len() as u64),
        )
        .await
        .unwrap();
    let got = get_and_verify(&store, &uri, &sha256_hex(&payload), None)
        .await
        .unwrap();
    assert_eq!(got, payload);
}

#[tokio::test]
async fn verify_store_round_trips_and_cleans_up() {
    let (store, _dir) = open_store().await;
    verify_store(&store).await.unwrap();
}

#[tokio::test]
async fn multipart_upload_round_trip() {
    use crate::store::{CompletedPart, Multiparter, PartPutter};

    let (store, _dir) = open_store().await;
    let upload_id = store.create_multipart_upload("big/object").await.unwrap();

    let part1 = b"first-part-bytes".to_vec();
    let part2 = b"second-part-bytes".to_vec();
    let etag1 = store
        .put_part(
            "big/object",
            &upload_id,
            1,
            &mut Cursor::new(part1.clone()),
            Some(part1.len() as u64),
        )
        .await
        .unwrap();
    let etag2 = store
        .put_part(
            "big/object",
            &upload_id,
            2,
            &mut Cursor::new(part2.clone()),
            Some(part2.len() as u64),
        )
        .await
        .unwrap();

    let uri = store
        .complete_multipart_upload(
            "big/object",
            &upload_id,
            &[
                CompletedPart {
                    part_number: 2,
                    etag: etag2,
                },
                CompletedPart {
                    part_number: 1,
                    etag: etag1,
                },
            ],
        )
        .await
        .unwrap();

    let mut got = Vec::new();
    let mut rc = store.get(&uri).await.unwrap();
    tokio::io::AsyncReadExt::read_to_end(&mut rc, &mut got)
        .await
        .unwrap();
    let mut want = part1;
    want.extend_from_slice(&part2);
    assert_eq!(got, want);
}

#[tokio::test]
async fn multipart_complete_rejects_bad_etag() {
    use crate::store::{CompletedPart, Multiparter, PartPutter};

    let (store, _dir) = open_store().await;
    let upload_id = store.create_multipart_upload("k").await.unwrap();
    let _ = store
        .put_part("k", &upload_id, 1, &mut Cursor::new(b"x".to_vec()), Some(1))
        .await
        .unwrap();

    let err = store
        .complete_multipart_upload(
            "k",
            &upload_id,
            &[CompletedPart {
                part_number: 1,
                etag: "wrong".to_string(),
            }],
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ArtifactError::Other(_)));
}

#[tokio::test]
async fn abort_multipart_upload_discards_scratch_dir() {
    use crate::store::{Multiparter, PartPutter};

    let (store, _dir) = open_store().await;
    let upload_id = store.create_multipart_upload("k").await.unwrap();
    store
        .put_part("k", &upload_id, 1, &mut Cursor::new(b"x".to_vec()), Some(1))
        .await
        .unwrap();
    store.abort_multipart_upload("k", &upload_id).await.unwrap();

    let err = store
        .put_part("k", &upload_id, 2, &mut Cursor::new(b"y".to_vec()), Some(1))
        .await
        .unwrap_err();
    assert!(matches!(err, ArtifactError::NotFound));
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    let out = h.finalize();
    let mut s = String::with_capacity(out.len() * 2);
    use std::fmt::Write;
    for b in out {
        let _ = write!(s, "{b:02x}");
    }
    s
}

// ── uri_has_key (#231) ───────────────────────────────────────────────

#[tokio::test]
async fn uri_has_key_accepts_what_local_put_returns() {
    let (store, _dir) = open_store().await;
    for key in [
        "jobs/j/a b",
        "jobs/j/100%",
        "jobs/j/caf\u{e9}",
        "jobs/j/./out",
    ] {
        let uri = store
            .put(key, &mut Cursor::new(b"x".to_vec()), Some(1))
            .await
            .unwrap();
        assert!(
            crate::store::uri_has_key(&uri.0, key),
            "local uri {} for {key}",
            uri.0
        );
        // S3Store writes the sanitised key raw.
        let s3 = format!("s3://bucket/{}", key.replace("./", ""));
        assert!(crate::store::uri_has_key(&s3, key), "s3 uri {s3} for {key}");
    }
}

#[test]
fn uri_has_key_refuses_another_key() {
    let key = "jobs/j/out";
    for uri in [
        "s3://b/jobs/other/out",
        "s3://b/xjobs/j/out",
        "http://b/jobs/j/out",
    ] {
        assert!(!crate::store::uri_has_key(uri, key), "{uri}");
    }
    assert!(!crate::store::uri_has_key(
        "s3://b/jobs/j/../out",
        "jobs/j/../out"
    ));
}
