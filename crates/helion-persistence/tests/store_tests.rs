//! Parity port of `internal/persistence`'s test suite (frozen on `v2`):
//! crud_test.go, ttl_test.go, list_test.go, audit_test.go, raw_test.go,
//! recovery_test.go, error_paths_test.go.
//!
//! A local `StringValue` proto message stands in for the real `helionpb`
//! messages, exactly as `wrapperspb.StringValue` did in the Go suite.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use helion_persistence::{Error, Store, Sweeper};

/// Stand-in proto message for tests — plays the role `wrapperspb.StringValue`
/// played in the Go suite (a real, fully-generated proto message, not a
/// hand-rolled mock), without pulling in the as-yet-unwritten `helionpb`
/// equivalents.
#[derive(Clone, PartialEq, ::prost::Message)]
struct StringValue {
    #[prost(string, tag = "1")]
    value: String,
}

fn sv(v: &str) -> StringValue {
    StringValue {
        value: v.to_string(),
    }
}

fn open_fresh() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path().join("db")).expect("open");
    (dir, store)
}

// ---- crud --------------------------------------------------------------

#[test]
fn put_get_round_trips() {
    let (_dir, s) = open_fresh();
    let want = sv("10.0.0.1:8080");
    let key = helion_persistence::node_key(&want.value);

    s.put(&key, &want).expect("put");
    let got: StringValue = s.get(&key).expect("get");
    assert_eq!(got, want);
}

#[test]
fn put_overwrites() {
    let (_dir, s) = open_fresh();
    let key = helion_persistence::node_key("10.0.0.1:8080");

    s.put(&key, &sv("first")).expect("put first");
    s.put(&key, &sv("second")).expect("put second");
    let got: StringValue = s.get(&key).expect("get");
    assert_eq!(got.value, "second");
}

#[test]
fn get_missing_key_returns_not_found() {
    let (_dir, s) = open_fresh();
    let key = helion_persistence::node_key("ghost:9999");
    let err = s.get::<StringValue>(&key).unwrap_err();
    assert!(matches!(err, Error::NotFound));
}

#[test]
fn delete_removes_key() {
    let (_dir, s) = open_fresh();
    let key = helion_persistence::node_key("10.0.0.2:8080");

    s.put(&key, &sv("alive")).expect("put");
    s.delete(&key).expect("delete");
    let err = s.get::<StringValue>(&key).unwrap_err();
    assert!(matches!(err, Error::NotFound));
}

#[test]
fn delete_nonexistent_is_not_an_error() {
    let (_dir, s) = open_fresh();
    let key = helion_persistence::node_key("nobody:0");
    s.delete(&key).expect("delete non-existent");
}

// ---- ttl ----------------------------------------------------------------

#[test]
fn put_with_ttl_expires() {
    let (_dir, s) = open_fresh();
    let key = helion_persistence::token_key("jti-ttl-test");

    // Expiry is set before the commit, so the live read needs a lifetime no
    // slow disk can use up.
    s.put_with_ttl(&key, &sv("ephemeral"), Duration::from_secs(3600))
        .expect("put_with_ttl live");

    let got: StringValue = s.get(&key).expect("get before expiry");
    assert_eq!(got.value, "ephemeral");

    s.put_with_ttl(&key, &sv("ephemeral"), Duration::from_millis(1))
        .expect("put_with_ttl short");
    std::thread::sleep(Duration::from_millis(20));

    let err = s.get::<StringValue>(&key).unwrap_err();
    assert!(matches!(err, Error::NotFound));
}

// ---- list -----------------------------------------------------------------

#[test]
fn list_returns_all_under_prefix() {
    let (_dir, s) = open_fresh();
    let addrs = ["10.0.0.1:8080", "10.0.0.2:8080", "10.0.0.3:8080"];
    for addr in addrs {
        s.put(&helion_persistence::node_key(addr), &sv(addr))
            .expect("put node");
    }
    // Noise: a job entry must NOT appear in the nodes scan.
    s.put(&helion_persistence::job_key("job-001"), &sv("job-001"))
        .expect("put job");

    let nodes: Vec<StringValue> = s
        .list(helion_persistence::PREFIX_NODES.as_bytes())
        .expect("list");
    assert_eq!(nodes.len(), addrs.len());
    let seen: Vec<&str> = nodes.iter().map(|n| n.value.as_str()).collect();
    for addr in addrs {
        assert!(seen.contains(&addr), "missing {addr}");
    }
}

#[test]
fn list_on_empty_prefix_is_empty() {
    let (_dir, s) = open_fresh();
    let nodes: Vec<StringValue> = s
        .list(helion_persistence::PREFIX_NODES.as_bytes())
        .expect("list");
    assert!(nodes.is_empty());
}

#[test]
fn list_prefix_isolation() {
    let (_dir, s) = open_fresh();
    s.put(&helion_persistence::node_key("n1"), &sv("n1"))
        .unwrap();
    s.put(&helion_persistence::job_key("j1"), &sv("j1"))
        .unwrap();
    s.put(&helion_persistence::job_key("j2"), &sv("j2"))
        .unwrap();

    let nodes: Vec<StringValue> = s.list(helion_persistence::PREFIX_NODES.as_bytes()).unwrap();
    assert_eq!(nodes.len(), 1);
    let jobs: Vec<StringValue> = s.list(helion_persistence::PREFIX_JOBS.as_bytes()).unwrap();
    assert_eq!(jobs.len(), 2);
}

#[test]
fn scan_raw_returns_raw_bytes_under_prefix_in_key_order() {
    let (_dir, s) = open_fresh();
    s.put_raw(&helion_persistence::node_key("n1"), b"first")
        .unwrap();
    s.put_raw(&helion_persistence::node_key("n2"), b"second")
        .unwrap();
    s.put_raw(&helion_persistence::job_key("j1"), b"noise")
        .unwrap();

    let values = s
        .scan_raw(helion_persistence::PREFIX_NODES.as_bytes(), 0)
        .unwrap();
    assert_eq!(values, vec![b"first".to_vec(), b"second".to_vec()]);
}

#[test]
fn scan_raw_respects_limit() {
    let (_dir, s) = open_fresh();
    s.put_raw(&helion_persistence::node_key("n1"), b"a")
        .unwrap();
    s.put_raw(&helion_persistence::node_key("n2"), b"b")
        .unwrap();
    s.put_raw(&helion_persistence::node_key("n3"), b"c")
        .unwrap();

    let values = s
        .scan_raw(helion_persistence::PREFIX_NODES.as_bytes(), 2)
        .unwrap();
    assert_eq!(values.len(), 2);
}

#[test]
fn scan_raw_skips_expired_entries() {
    let (_dir, s) = open_fresh();
    s.put_raw_with_ttl(
        &helion_persistence::node_key("n1"),
        b"expired",
        Duration::from_nanos(1),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(5));
    s.put_raw(&helion_persistence::node_key("n2"), b"alive")
        .unwrap();

    let values = s
        .scan_raw(helion_persistence::PREFIX_NODES.as_bytes(), 0)
        .unwrap();
    assert_eq!(values, vec![b"alive".to_vec()]);
}

#[test]
fn scan_raw_rev_visits_newest_key_first_and_stops() {
    let (_dir, store) = open_fresh();
    for key in ["a.", "a/1", "a/2", "a/3", "a0"] {
        store.put_raw(key.as_bytes(), key.as_bytes()).unwrap();
    }
    store
        .put_raw_with_ttl(b"a/4", b"a/4", Duration::from_secs(0))
        .unwrap();

    let mut seen = Vec::new();
    store
        .scan_raw_rev(b"a/", |v| {
            seen.push(v.to_vec());
            true
        })
        .unwrap();
    assert_eq!(seen, [b"a/3".to_vec(), b"a/2".to_vec(), b"a/1".to_vec()]);

    let mut seen = Vec::new();
    store
        .scan_raw_rev(b"a/", |v| {
            seen.push(v.to_vec());
            false
        })
        .unwrap();
    assert_eq!(seen, [b"a/3".to_vec()]);
}

// ---- audit ------------------------------------------------------------------

#[test]
fn append_audit_orders_by_time() {
    let (_dir, s) = open_fresh();
    s.append_audit("evt-1", &sv("node.registered")).unwrap();
    std::thread::sleep(Duration::from_millis(1));
    s.append_audit("evt-2", &sv("job.dispatched")).unwrap();

    let events: Vec<StringValue> = s.list(helion_persistence::PREFIX_AUDIT.as_bytes()).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].value, "node.registered");
    assert_eq!(events[1].value, "job.dispatched");
}

#[test]
fn audit_key_ordering() {
    let earlier = helion_persistence::audit_key(1_000_000_000, "a");
    let later = helion_persistence::audit_key(2_000_000_000, "b");
    assert!(earlier < later);
}

#[test]
fn audit_prefix_isolation() {
    let (_dir, s) = open_fresh();
    s.append_audit("evt", &sv("event")).unwrap();
    s.put(&helion_persistence::node_key("n1"), &sv("n1"))
        .unwrap();

    let nodes: Vec<StringValue> = s.list(helion_persistence::PREFIX_NODES.as_bytes()).unwrap();
    assert_eq!(nodes.len(), 1);
}

// ---- raw --------------------------------------------------------------------

#[test]
fn put_raw_get_raw_round_trips() {
    let (_dir, s) = open_fresh();
    let der = [0x30u8, 0x82, 0x01, 0x0A, 0x02, 0x82];
    let key = helion_persistence::cert_key("node-001");

    s.put_raw(&key, &der).expect("put_raw");
    let got = s.get_raw(&key).expect("get_raw");
    assert_eq!(got, der);
}

#[test]
fn get_raw_missing_returns_not_found() {
    let (_dir, s) = open_fresh();
    let key = helion_persistence::cert_key("nobody");
    let err = s.get_raw(&key).unwrap_err();
    assert!(matches!(err, Error::NotFound));
}

#[test]
fn raw_and_proto_coexist() {
    let (_dir, s) = open_fresh();
    let raw_key = helion_persistence::cert_key("node-raw");
    let proto_key = helion_persistence::node_key("10.0.0.1:8080");

    s.put_raw(&raw_key, b"cert-der").unwrap();
    s.put(&proto_key, &sv("10.0.0.1:8080")).unwrap();

    assert_eq!(s.get_raw(&raw_key).unwrap(), b"cert-der");
    let got: StringValue = s.get(&proto_key).unwrap();
    assert_eq!(got.value, "10.0.0.1:8080");
}

// ---- crash recovery -----------------------------------------------------

#[test]
fn crash_recovery_survives_close_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("db");

    {
        let s1 = Store::open(&path).expect("open A");
        for addr in ["10.0.0.1:8080", "10.0.0.2:8080", "10.0.0.3:8080"] {
            s1.put(&helion_persistence::node_key(addr), &sv(addr))
                .unwrap();
        }
        for id in ["job-running-1", "job-dispatching-2"] {
            s1.put(&helion_persistence::job_key(id), &sv(id)).unwrap();
        }
        s1.close().expect("close A");
    }

    let s2 = Store::open(&path).expect("open B");
    for addr in ["10.0.0.1:8080", "10.0.0.2:8080", "10.0.0.3:8080"] {
        let got: StringValue = s2.get(&helion_persistence::node_key(addr)).unwrap();
        assert_eq!(got.value, addr);
    }
    for id in ["job-running-1", "job-dispatching-2"] {
        let got: StringValue = s2.get(&helion_persistence::job_key(id)).unwrap();
        assert_eq!(got.value, id);
    }

    let nodes: Vec<StringValue> = s2
        .list(helion_persistence::PREFIX_NODES.as_bytes())
        .unwrap();
    assert_eq!(nodes.len(), 3);
    let jobs: Vec<StringValue> = s2.list(helion_persistence::PREFIX_JOBS.as_bytes()).unwrap();
    assert_eq!(jobs.len(), 2);
}

// ---- error paths --------------------------------------------------------

#[test]
fn open_invalid_path_returns_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    // A path under a nonexistent parent directory cannot be created.
    let bogus = dir.path().join("missing-parent").join("db");
    assert!(Store::open(&bogus).is_err());
}

#[test]
fn run_gc_on_idle_store_is_not_an_error() {
    let (_dir, s) = open_fresh();
    s.run_gc().expect("run_gc");
}

#[test]
fn run_gc_removes_only_expired_entries() {
    let (_dir, s) = open_fresh();
    s.put_raw(b"permanent", b"a").expect("put");
    s.put_raw_with_ttl(b"live", b"b", Duration::from_secs(3600))
        .expect("put live");
    s.put_raw_with_ttl(b"stale", b"c", Duration::from_millis(1))
        .expect("put stale");
    std::thread::sleep(Duration::from_millis(20));

    assert_eq!(s.run_gc().expect("first run_gc"), 1);
    assert_eq!(s.run_gc().expect("second run_gc"), 0);
    assert_eq!(s.get_raw(b"permanent").expect("permanent"), b"a");
    assert_eq!(s.get_raw(b"live").expect("live"), b"b");
}

#[test]
fn sweeper_sweeps_again_on_its_interval() {
    let (_dir, s) = open_fresh();
    let s = Arc::new(s);
    let (tx, rx) = mpsc::channel();
    let swept = s.clone();
    let _sweeper = Sweeper::spawn(Duration::from_millis(10), move || {
        let _ = tx.send(swept.run_gc().unwrap());
    });
    let limit = Duration::from_secs(5);
    rx.recv_timeout(limit).expect("first sweep");

    s.put_raw_with_ttl(b"stale", b"c", Duration::from_millis(1))
        .expect("put stale");

    let started = Instant::now();
    while rx.recv_timeout(limit).expect("a later sweep") != 1 {
        assert!(started.elapsed() < limit, "no sweep removed the entry");
    }
}

#[test]
fn get_on_closed_store_returns_non_not_found_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = Store::open(dir.path().join("db")).expect("open");
    s.close().unwrap();

    let err = s.get::<StringValue>(b"some-key").unwrap_err();
    assert!(matches!(err, Error::Closed));
}

#[test]
fn get_raw_on_closed_store_returns_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = Store::open(dir.path().join("db")).expect("open");
    s.close().unwrap();

    let err = s.get_raw(b"some-key").unwrap_err();
    assert!(matches!(err, Error::Closed));
}

#[test]
fn list_on_closed_store_returns_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = Store::open(dir.path().join("db")).expect("open");
    s.close().unwrap();

    let err = s.list::<StringValue>(b"some-prefix").unwrap_err();
    assert!(matches!(err, Error::Closed));
}
