//! The stage-directory settings and the adapter's side of file staging,
//! against an in-process fake. No real slurmrestd is involved.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{Method, StatusCode};
use helion_scheduler::backend::{BackendStatus, ComputeBackend};
use helion_scheduler::record::{JobRecord, JobSpec};
use helion_slurm::{SlurmBackend, SlurmConfig};
use serde_json::{json, Value};

/// Where the settings point when no request is sent.
const UNUSED_URL: &str = "http://127.0.0.1:1";

/// The fake holds only the submit bodies it received.
#[derive(Clone, Default)]
struct Fake {
    posted: Arc<Mutex<Vec<Value>>>,
}

async fn answer(State(fake): State<Fake>, method: Method, body: String) -> (StatusCode, String) {
    let value = if method == Method::POST {
        let sent = serde_json::from_str(&body).expect("submit body is JSON");
        fake.posted.lock().unwrap().push(sent);
        json!({ "job_id": 42 })
    } else {
        json!({ "jobs": [], "errors": [] })
    };
    (StatusCode::OK, value.to_string())
}

/// The settings of a minimal Slurm backend at `url` plus the `extra` keys.
fn settings(url: &str, extra: &[(&str, &str)]) -> Result<SlurmConfig, String> {
    let work_dir = std::env::current_dir().unwrap().display().to_string();
    SlurmConfig::from_lookup(&|k| match k {
        "HELION_SLURM_URL" => Some(url.to_string()),
        "HELION_SLURM_API_VERSION" => Some("v0.0.42".to_string()),
        "HELION_SLURM_USER" => Some("helion".to_string()),
        "HELION_SLURM_TOKEN" => Some("test-token".to_string()),
        "HELION_SLURM_WORK_DIR" => Some(work_dir.clone()),
        _ => extra
            .iter()
            .find(|(key, _)| *key == k)
            .map(|(_, v)| v.to_string()),
    })
    .map(|cfg| cfg.expect("a URL is set, so there is a backend"))
    .map_err(|e| e.to_string())
}

/// A path that is absolute on this host; nothing creates it.
fn absolute(tail: &str) -> String {
    std::env::current_dir()
        .unwrap()
        .join(tail)
        .display()
        .to_string()
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

fn refusal(extra: &[(&str, &str)]) -> String {
    settings(UNUSED_URL, extra).expect_err("the settings are refused")
}

fn start(extra: &[(&str, &str)]) -> Result<SlurmBackend, String> {
    let cfg = settings(UNUSED_URL, extra).unwrap();
    let rt = tokio::runtime::Handle::current();
    SlurmBackend::new(cfg, rt, false).map_err(|e| e.to_string())
}

async fn backend(fake: Fake) -> Arc<SlurmBackend> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(answer).with_state(fake);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cfg = settings(&url, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();
    Arc::new(SlurmBackend::new(cfg, rt, false).unwrap())
}

/// Submits `spec` to a fresh fake and returns the body it received.
async fn submitted(spec: JobSpec) -> Value {
    let fake = Fake::default();
    let b = backend(fake.clone()).await;
    let mut job = JobRecord::new("job-1");
    job.spec = Some(spec);
    let handle = tokio::task::spawn_blocking(move || b.submit(&job))
        .await
        .unwrap();
    assert_eq!(handle, Ok("42".to_string()));
    let posted = fake.posted.lock().unwrap();
    assert_eq!(posted.len(), 1);
    posted[0].clone()
}

/// A record staged under `dir`: the job runs in that directory.
fn staged_spec(dir: &str) -> JobSpec {
    JobSpec {
        command: "true".to_string(),
        working_dir: dir.to_string(),
        ..Default::default()
    }
}

#[test]
fn relative_stage_dir_is_refused() {
    let err = refusal(&[("HELION_SLURM_STAGE_DIR", "shared/stage")]);
    assert!(
        err.contains("HELION_SLURM_STAGE_DIR must be an absolute path"),
        "{err}"
    );
}

#[test]
fn relative_remote_stage_dir_is_refused() {
    let local = absolute("stage");
    let err = refusal(&[
        ("HELION_SLURM_STAGE_DIR", &local),
        ("HELION_SLURM_STAGE_DIR_REMOTE", "shared/stage"),
    ]);
    assert!(
        err.contains("HELION_SLURM_STAGE_DIR_REMOTE must be an absolute path"),
        "{err}"
    );
}

#[test]
fn nul_in_a_stage_path_is_refused() {
    let good = absolute("stage");
    let bad = format!("{good}\0x");
    let as_local = settings(UNUSED_URL, &[("HELION_SLURM_STAGE_DIR", &bad)]);
    assert!(as_local.is_err(), "NUL in the stage dir was accepted");
    let as_remote = settings(
        UNUSED_URL,
        &[
            ("HELION_SLURM_STAGE_DIR", &good),
            ("HELION_SLURM_STAGE_DIR_REMOTE", &bad),
        ],
    );
    assert!(as_remote.is_err(), "NUL in the remote path was accepted");
}

#[test]
fn remote_without_stage_dir_is_refused() {
    let remote = absolute("remote");
    let err = refusal(&[("HELION_SLURM_STAGE_DIR_REMOTE", &remote)]);
    assert!(err.contains("needs HELION_SLURM_STAGE_DIR"), "{err}");
}

#[test]
fn empty_stage_dir_counts_as_unset() {
    let cfg = settings(
        UNUSED_URL,
        &[
            ("HELION_SLURM_STAGE_DIR", ""),
            ("HELION_SLURM_STAGE_DIR_REMOTE", ""),
        ],
    )
    .unwrap();
    assert_eq!(cfg.stage_dir, None);
    assert_eq!(cfg.stage_dir_remote, None);
}

#[test]
fn stage_settings_are_read() {
    let unset = settings(UNUSED_URL, &[]).unwrap();
    assert_eq!(unset.stage_dir, None);
    assert_eq!(unset.stage_dir_remote, None);

    let (local, remote) = (absolute("stage"), absolute("remote"));
    let set = settings(
        UNUSED_URL,
        &[
            ("HELION_SLURM_STAGE_DIR", &local),
            ("HELION_SLURM_STAGE_DIR_REMOTE", &remote),
        ],
    )
    .unwrap();
    assert_eq!(set.stage_dir, Some(PathBuf::from(local)));
    assert_eq!(set.stage_dir_remote, Some(PathBuf::from(remote)));
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_stage_dir_stops_startup() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = text(&tmp.path().join("missing"));
    let err = start(&[("HELION_SLURM_STAGE_DIR", &missing)])
        .err()
        .expect("a missing stage dir is refused");
    assert!(err.contains("HELION_SLURM_STAGE_DIR"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stage_dir_that_is_a_file_stops_startup() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("file");
    std::fs::write(&file, b"").unwrap();
    let err = start(&[("HELION_SLURM_STAGE_DIR", &text(&file))])
        .err()
        .expect("a file as stage dir is refused");
    assert!(err.contains("HELION_SLURM_STAGE_DIR"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_stage_dir_means_no_stage_dirs() {
    let b = start(&[]).unwrap();
    assert_eq!(b.stage_dirs(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn stage_dirs_default_the_backend_path_to_the_stage_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let b = start(&[("HELION_SLURM_STAGE_DIR", &text(tmp.path()))]).unwrap();
    let dirs = b.stage_dirs().expect("a stage dir is set");
    assert_eq!(dirs.coordinator, tmp.path());
    assert_eq!(dirs.backend, tmp.path());
}

#[tokio::test(flavor = "multi_thread")]
async fn stage_dirs_use_the_remote_path_for_the_backend() {
    let tmp = tempfile::tempdir().unwrap();
    // The path the compute nodes see need not exist on the coordinator.
    let remote = tmp.path().join("only-on-the-compute-nodes");
    let b = start(&[
        ("HELION_SLURM_STAGE_DIR", &text(tmp.path())),
        ("HELION_SLURM_STAGE_DIR_REMOTE", &text(&remote)),
    ])
    .unwrap();
    let dirs = b.stage_dirs().expect("a stage dir is set");
    assert_eq!(dirs.coordinator, tmp.path());
    assert_eq!(dirs.backend, remote);
}

#[tokio::test(flavor = "multi_thread")]
async fn staged_job_is_submitted_in_its_stage_directory() {
    let dir = absolute("job-1");
    let body = submitted(staged_spec(&dir)).await;
    assert_eq!(body["job"]["current_working_directory"], json!(dir));
}

#[tokio::test(flavor = "multi_thread")]
async fn staged_job_paths_go_to_the_environment_only() {
    let dir = absolute("job-1");
    let data = text(&Path::new(&dir).join("in").join("data"));
    let mut spec = staged_spec(&dir);
    spec.env
        .insert("HELION_INPUT_DATA".to_string(), data.clone());

    let body = submitted(spec).await;

    let environment = body["job"]["environment"]
        .as_array()
        .expect("submit has an environment");
    let entry = json!(format!("HELION_INPUT_DATA={data}"));
    assert!(environment.contains(&entry), "{environment:?}");
    let script = body["script"].as_str().expect("submit has a script");
    assert!(!script.contains("HELION_INPUT_DATA"), "{script}");
    assert!(!script.contains("job-1"), "{script}");
}

/// A backend that implements only what the trait requires.
struct Unstaged;

impl ComputeBackend for Unstaged {
    fn submit(&self, _: &JobRecord) -> Result<String, String> {
        Err("not used".to_string())
    }

    fn poll(&self, _: &str) -> Result<BackendStatus, String> {
        Err("not used".to_string())
    }

    fn cancel(&self, _: &str) -> Result<(), String> {
        Err("not used".to_string())
    }
}

#[test]
fn backend_without_stage_dirs_by_default() {
    assert_eq!(Unstaged.stage_dirs(), None);
}
