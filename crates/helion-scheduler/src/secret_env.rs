//! Persistence-boundary envelope encryption for `JobSpec::env` values named
//! in `JobSpec::secret_keys` (feature 30, #148 — replaces
//! `internal/cluster/persistence_encrypt.go`).
//!
//! Persistence-boundary encryption is deliberately narrow: `JobStore`/
//! `WorkflowStore` keep holding plaintext `env` in memory, so every reader
//! (dispatch, reveal-secret, log-scrub, response-redaction) works
//! unchanged. The crypto seam lives ONLY at the `helion_persistence::Store`
//! read/write boundary — see [`on_disk_job`]/[`in_memory_job`] and their
//! workflow counterparts.
//!
//! `JobSpec` is shared verbatim between [`crate::record::JobRecord`] and
//! [`crate::workflow::WorkflowJob`] (see `record.rs`'s doc comment on
//! `JobSpec`), so unlike Go's separate `jobOnDiskCopy`/`workflowOnDiskCopy`
//! pair, this module has exactly one spec-level transform
//! ([`on_disk_spec`]/[`in_memory_spec`]) that both the job and workflow
//! wrappers below reuse.
//!
//! ## Failure policy
//!
//! A save-time encrypt failure blocks the write — the record never lands on
//! disk. A load-time decrypt failure also blocks the load, and a record
//! with both `env[k]` and `encrypted_env[k]` populated is a contract
//! violation that fails closed rather than silently preferring one side —
//! same three rules as the Go original.

use std::borrow::Cow;
use std::collections::HashMap;

use helion_secretstore::{EncryptedEnvValue, KeyRing};

use crate::record::{JobRecord, JobSpec};
use crate::workflow::{Workflow, WorkflowJob};

/// Errors from the persistence-boundary encrypt/decrypt transform. Distinct
/// from [`helion_secretstore::Error`] because "no keyring configured but the
/// record demands one" and "both env forms present" aren't keyring-internal
/// failures.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("secret_env: {0}")]
    Secretstore(#[from] helion_secretstore::Error),

    #[error(
        "secret_env: record has encrypted_env but no keyring configured — cannot recover secrets"
    )]
    NoKeyring,

    #[error(
        "secret_env: record has both env[{0:?}] and encrypted_env[{0:?}] — refusing to pick one"
    )]
    BothFormsPresent(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Encrypts every `secret_keys` entry present in `env`, removing it from
/// `env` and returning it in the result map. A missing key is silently
/// skipped (declared as a secret but never actually set). Bails before any
/// mutation if any single encrypt fails.
fn encrypt_secrets_in_place(
    env: &mut HashMap<String, String>,
    secret_keys: &[String],
    ring: &KeyRing,
) -> Result<HashMap<String, EncryptedEnvValue>> {
    let mut encrypted = HashMap::with_capacity(secret_keys.len());
    for k in secret_keys {
        let Some(v) = env.get(k) else { continue };
        let blob = ring.encrypt(v.as_bytes())?;
        encrypted.insert(k.clone(), blob);
    }
    for k in encrypted.keys() {
        env.remove(k);
    }
    Ok(encrypted)
}

/// Rehydrates plaintext values from `encrypted` back into `env`. A key
/// present in both maps is a contract violation and fails closed.
fn decrypt_secrets_into(
    env: &mut HashMap<String, String>,
    encrypted: &HashMap<String, EncryptedEnvValue>,
    ring: &KeyRing,
) -> Result<()> {
    let mut plaintexts = HashMap::with_capacity(encrypted.len());
    for (k, blob) in encrypted {
        if env.contains_key(k) {
            return Err(Error::BothFormsPresent(k.clone()));
        }
        let pt = ring.decrypt(blob)?;
        plaintexts.insert(k.clone(), String::from_utf8_lossy(&pt).into_owned());
    }
    env.extend(plaintexts);
    Ok(())
}

/// Returns the on-disk form of `spec`: a shallow copy with secret `env`
/// values moved into `encrypted_env`, or `None` when nothing needed
/// encrypting (no ring, no `secret_keys`, empty `env`, or every declared
/// secret key was absent from `env`) — the caller should persist the
/// original `spec` unchanged in that case.
fn on_disk_spec(spec: &JobSpec, ring: Option<&KeyRing>) -> Result<Option<JobSpec>> {
    let Some(ring) = ring else { return Ok(None) };
    if spec.secret_keys.is_empty() || spec.env.is_empty() {
        return Ok(None);
    }
    let mut new_spec = spec.clone();
    let encrypted = encrypt_secrets_in_place(&mut new_spec.env, &spec.secret_keys, ring)?;
    if encrypted.is_empty() {
        return Ok(None);
    }
    new_spec.encrypted_env = encrypted;
    Ok(Some(new_spec))
}

/// Reverses [`on_disk_spec`] in place. No-op on a spec with no
/// `encrypted_env` (legacy / pre-feature-30 records, or records that never
/// declared secrets).
fn in_memory_spec(spec: &mut JobSpec, ring: Option<&KeyRing>) -> Result<()> {
    if spec.encrypted_env.is_empty() {
        return Ok(());
    }
    let ring = ring.ok_or(Error::NoKeyring)?;
    decrypt_secrets_into(&mut spec.env, &spec.encrypted_env, ring)?;
    spec.encrypted_env.clear();
    Ok(())
}

/// The `JobRecord`-level counterpart to [`on_disk_spec`]. Returns a
/// borrowed `Cow` (no allocation) when there's nothing to encrypt, mirroring
/// Go's `jobOnDiskCopy` returning the input `*Job` unchanged.
pub fn on_disk_job<'a>(job: &'a JobRecord, ring: Option<&KeyRing>) -> Result<Cow<'a, JobRecord>> {
    let Some(spec) = &job.spec else {
        return Ok(Cow::Borrowed(job));
    };
    match on_disk_spec(spec, ring)? {
        None => Ok(Cow::Borrowed(job)),
        Some(new_spec) => {
            let mut on_disk = job.clone();
            on_disk.spec = Some(new_spec);
            Ok(Cow::Owned(on_disk))
        }
    }
}

/// The `JobRecord`-level counterpart to [`in_memory_spec`]. Mutates `job` in
/// place.
pub fn in_memory_job(job: &mut JobRecord, ring: Option<&KeyRing>) -> Result<()> {
    let Some(spec) = &mut job.spec else {
        return Ok(());
    };
    in_memory_spec(spec, ring)
}

/// The `Workflow`-level counterpart to [`on_disk_job`]: each child
/// [`WorkflowJob`] is encrypted independently, since secret keys are
/// declared per child, not per workflow. Returns a borrowed `Cow` when no
/// child needed encrypting.
pub fn on_disk_workflow<'a>(wf: &'a Workflow, ring: Option<&KeyRing>) -> Result<Cow<'a, Workflow>> {
    let Some(ring) = ring else {
        return Ok(Cow::Borrowed(wf));
    };
    let mut new_jobs: Option<Vec<WorkflowJob>> = None;
    for (i, child) in wf.jobs.iter().enumerate() {
        let Some(spec) = &child.spec else { continue };
        if let Some(new_spec) = on_disk_spec(spec, Some(ring))? {
            let jobs = new_jobs.get_or_insert_with(|| wf.jobs.clone());
            jobs[i].spec = Some(new_spec);
        }
    }
    match new_jobs {
        None => Ok(Cow::Borrowed(wf)),
        Some(jobs) => {
            let mut on_disk = wf.clone();
            on_disk.jobs = jobs;
            Ok(Cow::Owned(on_disk))
        }
    }
}

/// The `Workflow`-level counterpart to [`in_memory_job`]. Mutates `wf` in
/// place.
pub fn in_memory_workflow(wf: &mut Workflow, ring: Option<&KeyRing>) -> Result<()> {
    for child in &mut wf.jobs {
        let Some(spec) = &mut child.spec else {
            continue;
        };
        in_memory_spec(spec, ring)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::JobData;
    use crate::status::JobStatus;
    use std::num::NonZeroU32;

    fn ring() -> KeyRing {
        KeyRing::new(
            NonZeroU32::new(1).unwrap(),
            &[7u8; helion_secretstore::KEK_SIZE],
        )
        .unwrap()
    }

    fn job_with_secret() -> JobRecord {
        let mut env = HashMap::new();
        env.insert("WANDB_API_KEY".to_string(), "topsecret".to_string());
        env.insert("PLAIN".to_string(), "visible".to_string());
        let spec = JobSpec {
            env,
            secret_keys: vec!["WANDB_API_KEY".to_string()],
            ..Default::default()
        };
        JobRecord::from_data(JobData::new("job-1"), JobStatus::Pending, 1, 50, None).with_spec(spec)
    }

    #[test]
    fn no_ring_is_no_op() {
        let job = job_with_secret();
        let on_disk = on_disk_job(&job, None).unwrap();
        assert!(matches!(on_disk, Cow::Borrowed(_)));
        assert_eq!(
            on_disk.spec.as_ref().unwrap().env.get("WANDB_API_KEY"),
            Some(&"topsecret".to_string())
        );
    }

    #[test]
    fn round_trips_through_encrypt_decrypt() {
        let ring = ring();
        let job = job_with_secret();

        let on_disk = on_disk_job(&job, Some(&ring)).unwrap().into_owned();
        assert!(!on_disk
            .spec
            .as_ref()
            .unwrap()
            .env
            .contains_key("WANDB_API_KEY"));
        assert_eq!(
            on_disk.spec.as_ref().unwrap().env.get("PLAIN"),
            Some(&"visible".to_string())
        );
        assert_eq!(on_disk.spec.as_ref().unwrap().encrypted_env.len(), 1);

        let mut restored = on_disk;
        in_memory_job(&mut restored, Some(&ring)).unwrap();
        assert_eq!(
            restored.spec.as_ref().unwrap().env,
            job.spec.as_ref().unwrap().env
        );
        assert!(restored.spec.as_ref().unwrap().encrypted_env.is_empty());
    }

    #[test]
    fn no_secret_keys_is_no_op_copy() {
        let ring = ring();
        let spec = JobSpec {
            env: [("A".to_string(), "b".to_string())].into(),
            ..Default::default()
        };
        let job = JobRecord::from_data(JobData::new("job-2"), JobStatus::Pending, 1, 50, None)
            .with_spec(spec);
        let on_disk = on_disk_job(&job, Some(&ring)).unwrap();
        assert!(matches!(on_disk, Cow::Borrowed(_)));
    }

    #[test]
    fn missing_declared_key_is_not_an_error() {
        let ring = ring();
        let spec = JobSpec {
            env: [("PLAIN".to_string(), "visible".to_string())].into(),
            secret_keys: vec!["NEVER_SET".to_string()],
            ..Default::default()
        };
        let job = JobRecord::from_data(JobData::new("job-3"), JobStatus::Pending, 1, 50, None)
            .with_spec(spec);
        let on_disk = on_disk_job(&job, Some(&ring)).unwrap();
        assert!(matches!(on_disk, Cow::Borrowed(_)));
    }

    #[test]
    fn decrypt_without_keyring_fails_closed() {
        let ring = ring();
        let job = job_with_secret();
        let mut on_disk = on_disk_job(&job, Some(&ring)).unwrap().into_owned();
        let err = in_memory_job(&mut on_disk, None).unwrap_err();
        assert!(matches!(err, Error::NoKeyring));
    }

    #[test]
    fn both_forms_present_fails_closed() {
        let ring = ring();
        let job = job_with_secret();
        let mut on_disk = on_disk_job(&job, Some(&ring)).unwrap().into_owned();
        // Simulate a corrupt record: re-insert the plaintext alongside the
        // envelope that's supposed to be its only home.
        on_disk
            .spec
            .as_mut()
            .unwrap()
            .env
            .insert("WANDB_API_KEY".to_string(), "topsecret".to_string());
        let err = in_memory_job(&mut on_disk, Some(&ring)).unwrap_err();
        assert!(matches!(err, Error::BothFormsPresent(_)));
    }

    #[test]
    fn workflow_child_secrets_round_trip() {
        let ring = ring();
        let mut env = HashMap::new();
        env.insert("TOKEN".to_string(), "s3cr3t".to_string());
        let spec = JobSpec {
            env,
            secret_keys: vec!["TOKEN".to_string()],
            ..Default::default()
        };
        let wf = Workflow::new(
            "wf-1",
            "name",
            "owner",
            50,
            vec![WorkflowJob::new("child").with_spec(spec)],
        );

        let on_disk = on_disk_workflow(&wf, Some(&ring)).unwrap().into_owned();
        assert!(!on_disk.jobs[0]
            .spec
            .as_ref()
            .unwrap()
            .env
            .contains_key("TOKEN"));
        assert_eq!(
            on_disk.jobs[0].spec.as_ref().unwrap().encrypted_env.len(),
            1
        );

        let mut restored = on_disk;
        in_memory_workflow(&mut restored, Some(&ring)).unwrap();
        assert_eq!(
            restored.jobs[0].spec.as_ref().unwrap().env.get("TOKEN"),
            Some(&"s3cr3t".to_string())
        );
    }

    #[test]
    fn workflow_with_no_secrets_is_no_op_copy() {
        let ring = ring();
        let wf = Workflow::new("wf-2", "name", "owner", 50, vec![WorkflowJob::new("child")]);
        let on_disk = on_disk_workflow(&wf, Some(&ring)).unwrap();
        assert!(matches!(on_disk, Cow::Borrowed(_)));
    }
}
