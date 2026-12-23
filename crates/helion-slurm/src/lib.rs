//! Slurm compute backend (#61): runs a Helion job as a Slurm batch job
//! through slurmrestd's JSON API.
//!
//! The adapter has not been run against a real slurmrestd. Its JSON key names,
//! state words and URL shapes come from reading the Slurm source.

mod config;
mod script;
mod state;

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use helion_scheduler::backend::{attempt_key, job_id_digest, BackendStatus, ComputeBackend};
use helion_scheduler::record::{JobRecord, JobSpec};
use reqwest::header::HeaderValue;
use reqwest::Method;
use serde_json::{json, Value};

pub use config::{SlurmConfig, TokenSource};
pub use script::{build_script, shell_quote};
pub use state::map_state;

/// Longest error text taken from a response body, in bytes.
const MAX_ERROR_TEXT: usize = 200;

/// Per-request timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// slurmctld's error number for an unknown job id.
const ERR_UNKNOWN_JOB: i64 = 2017;

/// Environment given to a job that sets no `PATH`: slurmctld refuses a batch
/// job with an empty environment.
const DEFAULT_PATH: &str = "PATH=/usr/local/bin:/usr/bin:/bin";

/// A [`ComputeBackend`] over slurmrestd.
///
/// The trait is synchronous, so each method runs its request with
/// `Handle::block_on`. That is sound only on a thread that is not a runtime
/// worker: every caller (dispatch submit and poll, the cancel handlers, the
/// orphan-cancel paths) is already inside `tokio::task::spawn_blocking`. Never
/// call these methods from an async task, where `block_on` panics.
///
/// The target is not run through the webhook egress filter: it blocks
/// loopback and private ranges, and a cluster endpoint is chosen by the
/// operator and is usually on a private network.
pub struct SlurmBackend {
    cfg: SlurmConfig,
    rt: tokio::runtime::Handle,
    client: reqwest::Client,
}

/// Status and parsed body of one slurmrestd answer. `json` is `None` for an
/// empty body, and for a non-2xx body that is not JSON.
struct Reply {
    status: u16,
    json: Option<Value>,
}

impl Reply {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// An unknown job id: HTTP 404 carrying error number 2017. A 404 without
    /// it is an unknown URL, which a wrong API version also gives.
    fn is_unknown_job(&self) -> bool {
        self.status == 404
            && self
                .json
                .as_ref()
                .and_then(|j| j.get("errors"))
                .and_then(Value::as_array)
                .is_some_and(|errs| {
                    errs.iter().any(|e| {
                        e.get("error_number").and_then(Value::as_i64) == Some(ERR_UNKNOWN_JOB)
                    })
                })
    }

    /// The body reports errors: `errors` is there and is not empty. slurmrestd
    /// can answer 2xx and still have failed.
    fn has_errors(&self) -> bool {
        match self.json.as_ref().and_then(|j| j.get("errors")) {
            None | Some(Value::Null) => false,
            Some(Value::Array(a)) => !a.is_empty(),
            Some(_) => true,
        }
    }

    /// The first `errors[].error` text, else the status.
    fn error_text(&self) -> String {
        let first = self
            .json
            .as_ref()
            .and_then(|j| j.get("errors"))
            .and_then(Value::as_array)
            .and_then(|errs| {
                errs.iter()
                    .find_map(|e| e.get("error").and_then(Value::as_str))
            });
        match first {
            Some(t) if !t.is_empty() => {
                format!("slurm refused the request: {}", cut(t, MAX_ERROR_TEXT))
            }
            _ => format!("slurm answered HTTP {}", self.status),
        }
    }
}

/// `s` cut to at most `max` bytes on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A reqwest failure as short text. The URL is dropped and no header is read.
fn net_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    if e.is_timeout() {
        "slurm request timed out".to_string()
    } else if e.is_connect() {
        "slurm connection failed".to_string()
    } else {
        "slurm request failed".to_string()
    }
}

/// `^[0-9]{1,12}$`: the handle goes into a URL path.
fn valid_handle(h: &str) -> bool {
    !h.is_empty() && h.len() <= 12 && h.bytes().all(|b| b.is_ascii_digit())
}

/// The Slurm job name of a Helion job. A plain id is kept as it is, so runs
/// already submitted are still found. Any other id (a workflow job's holds
/// `/`) is digested; `+` is not a plain byte, so the two forms never collide.
fn slurm_job_name(job_id: &str) -> String {
    if config::is_plain_name(job_id) {
        format!("helion-{job_id}")
    } else {
        format!("helion+{}", job_id_digest(job_id))
    }
}

fn valid_env_key(k: &str) -> bool {
    let mut bytes = k.bytes();
    match bytes.next() {
        Some(b) if b.is_ascii_alphabetic() || b == b'_' => {}
        _ => return false,
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A positive integer job id out of a JSON value, as the handle string.
fn handle_from(v: &Value) -> Option<String> {
    v.as_u64().filter(|n| *n > 0).map(|n| n.to_string())
}

/// The state words of a job entry: an array of strings, or one string.
fn state_words(v: Option<&Value>) -> Result<Vec<String>, String> {
    match v {
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        Some(Value::Array(a)) => a
            .iter()
            .map(|w| {
                w.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "slurm job state is not text".to_string())
            })
            .collect(),
        _ => Err("slurm job state is missing".to_string()),
    }
}

/// The JSON body of a submit. Every key that depends on the Slurm API version
/// is here. Resources are JSON keys because slurmrestd never reads `#SBATCH`
/// lines, and the environment is `job.environment` only.
fn build_submit_body(
    cfg: &SlurmConfig,
    job_id: &str,
    attempt: &str,
    spec: &JobSpec,
    script: &str,
) -> Result<Value, String> {
    let mut env: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, v) in &spec.env {
        if !valid_env_key(k) {
            return Err(format!("env key {k:?} is not a valid variable name"));
        }
        if v.contains('\0') {
            return Err(format!("env value of key {k} contains NUL"));
        }
        env.insert(k.as_str(), v.as_str());
    }
    let mut environment: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    if !env.contains_key("PATH") {
        environment.push(DEFAULT_PATH.to_string());
    }

    let work_dir = if spec.working_dir.is_empty() {
        cfg.work_dir.as_str()
    } else {
        spec.working_dir.as_str()
    };
    if work_dir.contains('\0') {
        return Err("working_dir contains NUL".to_string());
    }

    let mut job = serde_json::Map::new();
    job.insert("name".into(), json!(slurm_job_name(job_id)));
    job.insert("comment".into(), json!(format!("helion:{attempt}")));
    if let Some(p) = &cfg.partition {
        job.insert("partition".into(), json!(p));
    }
    job.insert("current_working_directory".into(), json!(work_dir));
    job.insert("environment".into(), json!(environment));
    // Helion owns retries: a run Slurm restarts itself would run beside one.
    job.insert("requeue".into(), json!(false));
    job.insert("tasks".into(), json!(1));

    if let Some(r) = spec.resources.as_ref() {
        if r.cpu_millicores > 0 {
            let cpus = u64::from(r.cpu_millicores).div_ceil(1000);
            if cpus > 65535 {
                return Err("cpu request is over 65535 CPUs".to_string());
            }
            job.insert("cpus_per_task".into(), json!(cpus));
            job.insert("minimum_cpus".into(), json!(cpus));
        }
        if r.memory_bytes > 0 {
            const MB: u64 = 1_048_576;
            let mb = r.memory_bytes / MB + u64::from(r.memory_bytes % MB != 0);
            job.insert(
                "memory_per_node".into(),
                json!({ "set": true, "infinite": false, "number": mb }),
            );
        }
        if r.gpus > 0 {
            job.insert(
                "tres_per_node".into(),
                json!(format!("gres/gpu:{}", r.gpus)),
            );
        }
    }

    Ok(json!({ "script": script, "job": Value::Object(job) }))
}

impl SlurmBackend {
    /// Builds the HTTP client. A CA file that cannot be read or holds no
    /// certificate is an error.
    pub fn new(cfg: SlurmConfig, rt: tokio::runtime::Handle, pqc_required: bool) -> Result<Self> {
        let tls = match &cfg.ca_file {
            None => helion_pqcrypto::outbound::client_config(pqc_required),
            Some(path) => {
                let bytes = std::fs::read(path).with_context(|| "read HELION_SLURM_CA_FILE")?;
                let pems = pem::parse_many(&bytes)
                    .map_err(|_| anyhow!("HELION_SLURM_CA_FILE is not valid PEM"))?;
                let mut roots = rustls::RootCertStore {
                    roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
                };
                let mut added = 0usize;
                for p in pems.into_iter().filter(|p| p.tag() == "CERTIFICATE") {
                    roots
                        .add(rustls_pki_types::CertificateDer::from(p.into_contents()))
                        .map_err(|_| {
                            anyhow!("HELION_SLURM_CA_FILE holds a certificate rustls rejects")
                        })?;
                    added += 1;
                }
                if added == 0 {
                    return Err(anyhow!("HELION_SLURM_CA_FILE holds no certificate"));
                }
                helion_pqcrypto::outbound::client_config_with_roots(pqc_required, roots)
            }
        }
        .map_err(|e| anyhow!("slurm TLS config: {e}"))?;

        if let Some(dir) = &cfg.stage_dir {
            if !dir.is_dir() {
                return Err(anyhow!(
                    "HELION_SLURM_STAGE_DIR is not an existing directory"
                ));
            }
        }

        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .use_preconfigured_tls(tls);
        // An environment proxy would get the token of a loopback endpoint.
        if config::is_loopback_http(&cfg.url) {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| anyhow!("slurm HTTP client: {}", net_error(e)))?;
        Ok(Self { cfg, rt, client })
    }

    /// The token, read afresh: Slurm JWTs expire and the operator renews the
    /// file. The text never names the file or holds the token.
    fn read_token(&self) -> Result<String, String> {
        let unavailable = || "slurm token unavailable".to_string();
        let raw = match &self.cfg.token {
            TokenSource::File(p) => std::fs::read_to_string(p).map_err(|_| unavailable())?,
            TokenSource::Inline(t) => t.clone(),
        };
        let token = raw.trim();
        if token.is_empty() {
            return Err(unavailable());
        }
        Ok(token.to_string())
    }

    /// One request. `path` starts with `/slurm/` or `/slurmdb/` and is built
    /// from the pinned version and a validated handle only.
    fn request(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Reply, String> {
        let token = self.read_token()?;
        let mut token_value =
            HeaderValue::from_str(&token).map_err(|_| "slurm token unavailable".to_string())?;
        token_value.set_sensitive(true);
        let user_value = HeaderValue::from_str(&self.cfg.user)
            .map_err(|_| "slurm user is not a valid header".to_string())?;

        let mut req = self
            .client
            .request(method, format!("{}{}", self.cfg.url, path))
            .header("X-SLURM-USER-NAME", user_value)
            .header("X-SLURM-USER-TOKEN", token_value);
        if let Some(b) = body {
            req = req.json(b);
        }
        self.rt.block_on(async move {
            let resp = req.send().await.map_err(net_error)?;
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await.map_err(net_error)?;
            let json = if bytes.iter().all(u8::is_ascii_whitespace) {
                None
            } else {
                match serde_json::from_slice::<Value>(&bytes) {
                    Ok(v) => Some(v),
                    Err(_) if !(200..300).contains(&status) => None,
                    Err(_) => return Err("slurm answer is not JSON".to_string()),
                }
            };
            Ok(Reply { status, json })
        })
    }

    fn path(&self, family: &str, rest: &str) -> String {
        format!("/{family}/{}/{rest}", self.cfg.api_version)
    }

    /// The handle of a live run of `job_id` that a submit must not repeat:
    /// this attempt's own run in any state, or an earlier run still pending or
    /// running. Only the configured user's jobs count. A failed listing is an
    /// error, so nothing is submitted blind, and so is an answer with no
    /// `jobs` array (an empty queue is `"jobs": []`). Only jobs slurmctld
    /// still lists are found.
    fn lookup_live_by_name(&self, job_id: &str, attempt: &str) -> Result<Option<String>, String> {
        let reply = self.request(Method::GET, &self.path("slurm", "jobs/"), None)?;
        if !reply.ok() {
            return Err(reply.error_text());
        }
        let Some(json) = reply.json else {
            return Err("slurm listing has no jobs list".to_string());
        };
        let Some(jobs) = json.get("jobs").and_then(Value::as_array) else {
            return Err("slurm listing has no jobs list".to_string());
        };
        let name = slurm_job_name(job_id);
        let comment = format!("helion:{attempt}");
        let mine: Vec<&Value> = jobs
            .iter()
            .filter(|j| {
                j.get("user_name").and_then(Value::as_str) == Some(self.cfg.user.as_str())
                    && j.get("name").and_then(Value::as_str) == Some(name.as_str())
            })
            .collect();

        for j in &mine {
            if j.get("comment").and_then(Value::as_str) == Some(comment.as_str()) {
                return j
                    .get("job_id")
                    .and_then(handle_from)
                    .map(Some)
                    .ok_or_else(|| "slurm listed a job with no job_id".to_string());
            }
        }
        for j in &mine {
            let status = map_state(&state_words(j.get("job_state"))?)?;
            if matches!(status, BackendStatus::Pending | BackendStatus::Running) {
                return j
                    .get("job_id")
                    .and_then(handle_from)
                    .map(Some)
                    .ok_or_else(|| "slurm listed a job with no job_id".to_string());
            }
        }
        Ok(None)
    }

    /// The state of the run, `None` when no endpoint lists it. The accounting
    /// endpoint is asked only when `HELION_SLURM_ACCOUNTING` is on.
    fn job_state(&self, handle: &str) -> Result<Option<BackendStatus>, String> {
        let live = self.request(
            Method::GET,
            &self.path("slurm", &format!("job/{handle}")),
            None,
        )?;
        if let Some(first) = Self::first_job(&live)? {
            return map_state(&state_words(first.get("job_state"))?).map(Some);
        }
        if !self.cfg.accounting {
            return Ok(None);
        }
        let acct = self.request(
            Method::GET,
            &self.path("slurmdb", &format!("job/{handle}")),
            None,
        )?;
        match Self::first_job(&acct)? {
            Some(first) => map_state(&state_words(
                first.get("state").and_then(|s| s.get("current")),
            )?)
            .map(Some),
            None => Ok(None),
        }
    }

    /// `jobs[0]` of an answer; `None` for an absent job; an error for any
    /// other failure, so that an answer reporting errors or holding no `jobs`
    /// list is never read as a job that is gone.
    fn first_job(reply: &Reply) -> Result<Option<&Value>, String> {
        if reply.is_unknown_job() {
            return Ok(None);
        }
        if !reply.ok() || reply.has_errors() {
            return Err(reply.error_text());
        }
        let jobs = reply
            .json
            .as_ref()
            .and_then(|j| j.get("jobs"))
            .and_then(Value::as_array)
            .ok_or_else(|| "slurm answer has no jobs list".to_string())?;
        Ok(jobs.first())
    }
}

impl ComputeBackend for SlurmBackend {
    fn stage_dirs(&self) -> Option<helion_scheduler::backend::StageDirs> {
        let local = self.cfg.stage_dir.clone()?;
        let remote = self
            .cfg
            .stage_dir_remote
            .clone()
            .unwrap_or_else(|| local.clone());
        Some(helion_scheduler::backend::StageDirs {
            coordinator: local,
            backend: remote,
        })
    }

    fn submit(&self, job: &JobRecord) -> Result<String, String> {
        let spec = job
            .spec
            .as_ref()
            .ok_or_else(|| "job has no spec".to_string())?;
        if !spec.secret_keys.is_empty() {
            return Err("secret_keys is not supported by the slurm backend".to_string());
        }
        if spec.command.is_empty() {
            return Err("command is empty".to_string());
        }
        let attempt = attempt_key(job);
        let script = build_script(spec)?;
        let body = build_submit_body(&self.cfg, &job.id, &attempt, spec, &script)?;

        if let Some(handle) = self.lookup_live_by_name(&job.id, &attempt)? {
            tracing::info!(job_id = %job.id, handle = %handle, "slurm job already exists, not submitting again");
            return Ok(handle);
        }

        let reply = self.request(Method::POST, &self.path("slurm", "job/submit"), Some(&body))?;
        if !reply.ok() {
            return Err(reply.error_text());
        }
        let json = reply
            .json
            .as_ref()
            .ok_or_else(|| "slurm accepted the job but returned no job id".to_string())?;
        let id = json
            .get("job_id")
            .and_then(handle_from)
            .or_else(|| {
                let result = json.get("result")?;
                let obj = if result.is_array() {
                    result.get(0)?
                } else {
                    result
                };
                obj.get("job_id").and_then(handle_from)
            })
            .ok_or_else(|| "slurm accepted the job but returned no job id".to_string())?;
        tracing::info!(job_id = %job.id, handle = %id, "slurm job submitted");
        Ok(id)
    }

    fn poll(&self, handle: &str) -> Result<BackendStatus, String> {
        if !valid_handle(handle) {
            return Err("invalid slurm job handle".to_string());
        }
        // A job no endpoint lists was purged or never existed; it is never read as done.
        self.job_state(handle)?
            .ok_or_else(|| "slurm job not found; may have been purged".to_string())
    }

    fn cancel(&self, handle: &str) -> Result<(), String> {
        if !valid_handle(handle) {
            return Err("invalid slurm job handle".to_string());
        }
        let failure = match self.request(
            Method::DELETE,
            &self.path("slurm", &format!("job/{handle}")),
            None,
        ) {
            Ok(r) if r.is_unknown_job() || (r.ok() && !r.has_errors()) => return Ok(()),
            Ok(r) => r.error_text(),
            Err(e) => e,
        };
        // The cancel failed; it still counts as done when the job is gone or finished.
        match self.job_state(handle) {
            Ok(None) => Ok(()),
            Ok(Some(BackendStatus::Pending | BackendStatus::Running)) | Err(_) => Err(failure),
            Ok(Some(_)) => Ok(()),
        }
    }
}
