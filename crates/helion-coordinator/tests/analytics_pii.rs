//! Actor hashing in the analytics database, checked against the built binary
//! and a live PostgreSQL: both the server's event sink and `analytics
//! backfill` must be handed the configured PII policy.
//!
//! `HELION_TEST_PG_DSN` is a `postgres://` URL of a role that may create
//! databases. Each test works in a database it creates and drops.

use std::fs::File;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sqlx::postgres::{PgPool, PgPoolOptions};
use tempfile::tempdir;

const NEEDS_PG: &str = "needs PostgreSQL: set HELION_TEST_PG_DSN";
const SALT: &str = "pepper";

/// Kills the child on every path, a panic included.
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn connect(dsn: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(2)
        .connect(dsn)
        .await
        .expect("connect to PostgreSQL")
}

/// `dsn` with its database replaced by `name`.
fn with_dbname(dsn: &str, name: &str) -> String {
    let (base, query) = match dsn.split_once('?') {
        Some((base, query)) => (base, format!("?{query}")),
        None => (dsn, String::new()),
    };
    let authority = base.find("://").expect("a postgres:// URL") + 3;
    let end = base[authority..]
        .find('/')
        .map_or(base.len(), |i| authority + i);
    format!("{}/{name}{query}", &base[..end])
}

/// Runs `body` on a fresh database and drops it afterwards, also when `body`
/// panics.
async fn on_fresh_database<F, Fut>(label: &str, body: F)
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let admin_dsn = std::env::var("HELION_TEST_PG_DSN")
        .ok()
        .filter(|v| !v.is_empty())
        .expect(NEEDS_PG);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("helion_pii_{label}_{}_{nanos}", std::process::id());
    let admin = connect(&admin_dsn).await;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await
        .expect("create database");

    let outcome = tokio::spawn(body(with_dbname(&admin_dsn, &name))).await;

    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&admin)
        .await
        .expect("drop database");
    if let Err(err) = outcome {
        std::panic::resume_unwind(err.into_panic());
    }
}

/// The hash the sink should store for `name`, computed by PostgreSQL.
async fn salted_hash(pool: &PgPool, name: &str) -> String {
    sqlx::query_scalar("SELECT encode(sha256(convert_to($1,'UTF8')),'hex')")
        .bind(format!("{SALT}{name}"))
        .fetch_one(pool)
        .await
        .expect("sha256")
}

/// The coordinator binary with analytics on and actor hashing configured,
/// logging to `log`.
fn coordinator(tmp: &Path, dsn: &str, http_addr: &str, log: &Path) -> Command {
    let log = File::create(log).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_helion-coordinator"));
    cmd.env_clear()
        .env("HELION_DB_PATH", tmp.join("db"))
        .env("HELION_TOKEN_FILE", tmp.join("root-token"))
        .env("HELION_CA_FILE", tmp.join("ca.pem"))
        .env("HELION_ARTIFACTS_PATH", tmp.join("artifacts"))
        .env("HELION_GRPC_ADDR", "127.0.0.1:0")
        .env("HELION_HTTP_ADDR", http_addr)
        .env("HELION_ROTATE_TOKEN", "false")
        .env("HELION_ANALYTICS_DSN", dsn)
        .env("HELION_ANALYTICS_PII_MODE", "hash_actor")
        .env("HELION_ANALYTICS_PII_SALT", SALT)
        .env("HELION_ANALYTICS_FLUSH_MS", "100")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    cmd
}

fn read_log(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
async fn the_server_stores_a_hashed_actor() {
    on_fresh_database("server", |dsn| async move {
        let tmp = tempdir().unwrap();
        let log = tmp.path().join("coordinator.log");
        // Free at the time of asking; the binary binds it just after.
        let http_addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let mut child = Guard(
            coordinator(tmp.path(), &dsn, &http_addr, &log)
                .spawn()
                .unwrap(),
        );

        let deadline = Instant::now() + Duration::from_secs(60);
        while !read_log(&log).contains("HTTP API listening") {
            assert!(
                child.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "coordinator did not listen:\n{}",
                read_log(&log)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let token = std::fs::read_to_string(tmp.path().join("root-token")).unwrap();
        let mut stream = TcpStream::connect(&http_addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        write!(
            stream,
            "GET /nodes HTTP/1.1\r\nHost: {http_addr}\r\n\
             Authorization: Bearer {}\r\nConnection: close\r\n\r\n",
            token.trim()
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");

        let pool = connect(&dsn).await;
        // The root token's subject.
        let subject = "root";
        let hash = salted_hash(&pool, subject).await;
        let deadline = Instant::now() + Duration::from_secs(30);
        let actors = loop {
            let actors: Vec<Option<String>> = sqlx::query_scalar("SELECT actor FROM auth_events")
                .fetch_all(&pool)
                .await
                .unwrap();
            if !actors.is_empty() {
                break actors;
            }
            assert!(
                Instant::now() < deadline,
                "no auth event stored:\n{}",
                read_log(&log)
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(
            actors.iter().all(|a| a.as_deref() != Some(subject)),
            "{actors:?}"
        );
        assert!(
            actors.iter().any(|a| a.as_deref() == Some(hash.as_str())),
            "{actors:?}"
        );
        pool.close().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
async fn backfill_stores_a_hashed_actor() {
    on_fresh_database("backfill", |dsn| async move {
        let tmp = tempdir().unwrap();
        let db = tmp.path().join("db");
        std::fs::create_dir_all(&db).unwrap();
        {
            let store = helion_persistence::Store::open(db.join("audit")).unwrap();
            helion_audit::Logger::new(Arc::new(store), None)
                .log_node_revoke("alice", "node-1", "retired")
                .unwrap();
        }

        let log = tmp.path().join("backfill.log");
        let mut child = Guard(
            coordinator(tmp.path(), &dsn, "127.0.0.1:0", &log)
                .args(["analytics", "backfill"])
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        let exit = loop {
            if let Some(exit) = child.0.try_wait().unwrap() {
                break exit;
            }
            assert!(
                Instant::now() < deadline,
                "backfill did not exit:\n{}",
                read_log(&log)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(exit.success(), "{}", read_log(&log));

        let pool = connect(&dsn).await;
        let hash = salted_hash(&pool, "alice").await;
        let actors: Vec<Option<String>> = sqlx::query_scalar("SELECT data->>'actor' FROM events")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(actors, [Some(hash)], "{}", read_log(&log));
        pool.close().await;
    })
    .await;
}
