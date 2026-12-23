//! Job names (a workflow job's id holds `/`) and the reading of slurmrestd
//! replies, against an in-process fake. No real slurmrestd is involved.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use helion_scheduler::backend::ComputeBackend;
use helion_scheduler::record::{JobRecord, JobSpec};
use helion_slurm::{SlurmBackend, SlurmConfig};
use serde_json::{json, Value};

/// The fake's canned answers and the submit bodies it received.
#[derive(Clone)]
struct Fake {
    listing: Value,
    delete: (u16, Value),
    job: Value,
    posted: Arc<Mutex<Vec<Value>>>,
}

impl Default for Fake {
    fn default() -> Self {
        Fake {
            listing: json!({ "jobs": [], "errors": [] }),
            delete: (200, json!({ "errors": [] })),
            job: json!({ "jobs": [], "errors": [] }),
            posted: Arc::default(),
        }
    }
}

async fn answer(
    State(fake): State<Fake>,
    method: Method,
    uri: Uri,
    body: String,
) -> (StatusCode, String) {
    let (status, value) = if method == Method::POST {
        let sent = serde_json::from_str(&body).expect("submit body is JSON");
        fake.posted.lock().unwrap().push(sent);
        (200, json!({ "job_id": 42 }))
    } else if method == Method::DELETE {
        fake.delete.clone()
    } else if uri.path().ends_with("/jobs/") {
        (200, fake.listing.clone())
    } else {
        (200, fake.job.clone())
    };
    (StatusCode::from_u16(status).unwrap(), value.to_string())
}

async fn backend(fake: Fake) -> Arc<SlurmBackend> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(answer).with_state(fake);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let work_dir = std::env::current_dir().unwrap();
    let cfg = SlurmConfig::from_lookup(&|k| match k {
        "HELION_SLURM_URL" => Some(url.clone()),
        "HELION_SLURM_API_VERSION" => Some("v0.0.42".to_string()),
        "HELION_SLURM_USER" => Some("helion".to_string()),
        "HELION_SLURM_TOKEN" => Some("test-token".to_string()),
        "HELION_SLURM_WORK_DIR" => Some(work_dir.display().to_string()),
        _ => None,
    })
    .unwrap()
    .unwrap();
    let rt = tokio::runtime::Handle::current();
    Arc::new(SlurmBackend::new(cfg, rt, false).unwrap())
}

async fn submit(b: &Arc<SlurmBackend>, id: &str) -> Result<String, String> {
    let b = b.clone();
    let mut job = JobRecord::new(id);
    job.spec = Some(JobSpec {
        command: "true".to_string(),
        ..Default::default()
    });
    tokio::task::spawn_blocking(move || b.submit(&job))
        .await
        .unwrap()
}

async fn cancel(fake: Fake) -> Result<(), String> {
    let b = backend(fake).await;
    tokio::task::spawn_blocking(move || b.cancel("42"))
        .await
        .unwrap()
}

/// The job name of the `n`th submit the fake received.
fn posted_name(fake: &Fake, n: usize) -> String {
    fake.posted.lock().unwrap()[n]["job"]["name"]
        .as_str()
        .expect("submit has a job name")
        .to_string()
}

fn is_plain(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_job_id_is_submitted() {
    let fake = Fake::default();
    let b = backend(fake.clone()).await;

    assert_eq!(submit(&b, "wf-1/train").await, Ok("42".to_string()));

    let name = posted_name(&fake, 0);
    let rest = name.strip_prefix("helion+").expect("digest form");
    assert!(is_plain(rest), "{name}");
}

#[tokio::test(flavor = "multi_thread")]
async fn names_are_unique_per_job() {
    let fake = Fake::default();
    let b = backend(fake.clone()).await;

    for id in ["wf/a_b", "wf_a/b", "j1"] {
        submit(&b, id).await.unwrap();
    }

    assert_ne!(posted_name(&fake, 0), posted_name(&fake, 1));
    assert_eq!(posted_name(&fake, 2), "helion-j1");
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_job_is_not_submitted_twice() {
    let first = Fake::default();
    submit(&backend(first.clone()).await, "wf-1/train")
        .await
        .unwrap();

    let second = Fake {
        listing: json!({ "errors": [], "jobs": [{
            "job_id": 7,
            "user_name": "helion",
            "name": posted_name(&first, 0),
            "comment": "helion:another-attempt",
            "job_state": ["RUNNING"],
        }] }),
        ..Default::default()
    };
    let b = backend(second.clone()).await;

    assert_eq!(submit(&b, "wf-1/train").await, Ok("7".to_string()));
    assert!(second.posted.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_with_errors_on_a_running_job_fails() {
    let got = cancel(Fake {
        delete: (200, json!({ "errors": [{ "error": "nope" }] })),
        job: json!({ "jobs": [{ "job_state": ["RUNNING"] }], "errors": [] }),
        ..Default::default()
    })
    .await;
    assert!(got.is_err(), "{got:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_without_a_jobs_list_fails() {
    let got = cancel(Fake {
        delete: (500, json!({})),
        job: json!({}),
        ..Default::default()
    })
    .await;
    assert!(got.is_err(), "{got:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn lookup_with_errors_is_not_gone() {
    let got = cancel(Fake {
        delete: (500, json!({})),
        job: json!({ "jobs": [], "errors": [{ "error": "nope" }] }),
        ..Default::default()
    })
    .await;
    assert!(got.is_err(), "{got:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_of_a_gone_or_finished_job_succeeds() {
    let gone = Fake {
        delete: (500, json!({})),
        job: json!({ "jobs": [] }),
        ..Default::default()
    };
    assert_eq!(cancel(gone).await, Ok(()));

    assert_eq!(cancel(Fake::default()).await, Ok(()));

    let finished = Fake {
        delete: (200, json!({ "errors": [{ "error": "nope" }] })),
        job: json!({ "jobs": [{ "job_state": ["COMPLETED"] }], "errors": [] }),
        ..Default::default()
    };
    assert_eq!(cancel(finished).await, Ok(()));
}
