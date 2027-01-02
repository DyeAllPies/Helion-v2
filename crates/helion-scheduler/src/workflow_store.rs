//! `WorkflowStore` — workflow-level orchestration on top of [`crate::store::JobStore`].
//!
//! Ported from `internal/cluster/workflow_submit.go`, `workflow_lifecycle.go`,
//! `workflow_read.go`, and `workflow_retry.go`. See [`crate::workflow`]'s
//! module doc comment for the data model and what's deferred
//! (`workflow_params.go`, `workflow_resolve.go`, `workflow_lineage.go`).
//!
//! ## Persistence model
//!
//! Same choice as [`crate::store::JobStore`]: Go's `WorkflowPersister`
//! interface exists to swap BadgerDB for a `MemWorkflowPersister` in tests;
//! Rust has exactly one persister (`helion_persistence::Store`), so
//! `WorkflowStore` owns it directly rather than going through a
//! trait-for-one-impl.
//!
//! ## Live event-bus publishing (#111)
//!
//! Same shape as `JobStore` (see that module's doc comment): `WorkflowStore`
//! holds an optional [`helion_events::EventBus`] (attached via
//! [`WorkflowStore::with_event_bus`]); every place the Go code does
//! `eventBus.Publish(...)` alongside `persister.SaveWorkflow`, this port now
//! does the persist, the synchronous audit write, and a non-blocking
//! `EventBus::publish` — mirroring `OnJobCompleted`'s
//! `workflow.completed`/`workflow.failed` emits.
//!
//! Deviation from Go's `WorkflowCompletedWithCounts`/`WorkflowFailedWithCounts`:
//! those also carry `started_at`/`finished_at` as RFC3339 strings and a
//! derived `duration_ms`. This crate has no `time`-formatting dependency
//! (see `store.rs`'s `job.retrying` doc note for the same tradeoff), so the
//! payload carries the raw `*_at_nanos` fields `Workflow` already stores
//! instead — same instant, subscriber formats client-side. `duration_ms` is
//! still computed server-side since it's cheap arithmetic, not a format.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use helion_dag::DependencyCondition;
use helion_events::{topics, Event, EventBus};
use helion_persistence::Store as PersistenceStore;
use helion_secretstore::KeyRing;
use serde_json::json;

use crate::record::JobSpec;
use crate::secret_env;
use crate::status::JobStatus;
use crate::store::JobStore;
use crate::workflow::{now_nanos, Result, Workflow, WorkflowError, WorkflowStatus};
use crate::workflow_params::{substitute_params, substitute_params_map, substitute_params_slice};

/// The coordinator's in-memory index of all workflows, durable via
/// `helion_persistence::Store`.
pub struct WorkflowStore {
    workflows: RwLock<HashMap<String, Workflow>>,
    persistence: PersistenceStore,
    event_bus: Option<EventBus>,
    keyring: Option<Arc<KeyRing>>,
}

impl WorkflowStore {
    /// Opens (or creates) the durable store at `path` with an empty
    /// in-memory index. Call [`WorkflowStore::restore`] afterwards to
    /// repopulate the index from a previous run.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Ok(Self {
            workflows: RwLock::new(HashMap::new()),
            persistence: PersistenceStore::open(path)?,
            event_bus: None,
            keyring: None,
        })
    }

    /// Wraps an already-open [`helion_persistence::Store`] — used by tests
    /// that need to reopen the same on-disk store to simulate a restart.
    pub fn with_persistence(persistence: PersistenceStore) -> Self {
        Self {
            workflows: RwLock::new(HashMap::new()),
            persistence,
            event_bus: None,
            keyring: None,
        }
    }

    /// Attaches an [`EventBus`] so workflow-completion mutations also
    /// publish real-time events, not just audit-log entries. Mirrors Go's
    /// `WorkflowStore.eventBus` field.
    pub fn with_event_bus(mut self, bus: EventBus) -> Self {
        self.event_bus = Some(bus);
        self
    }

    /// Attaches a [`KeyRing`] so each child `WorkflowJob.spec.env`'s secret
    /// values are moved into `encrypted_env` at every persist and reversed
    /// on [`WorkflowStore::restore`] (feature 30, #148) — the
    /// `WorkflowStore` counterpart to [`crate::store::JobStore::with_keyring`].
    pub fn with_keyring(mut self, keyring: Option<Arc<KeyRing>>) -> Self {
        self.keyring = keyring;
        self
    }

    fn publish(&self, event: Event) {
        if let Some(bus) = &self.event_bus {
            bus.publish(event);
        }
    }

    fn append_audit(&self, event_type: &str, target: &str, detail: &str) {
        let record = AuditRecord {
            event_type: event_type.to_string(),
            actor: "coordinator".to_string(),
            target: target.to_string(),
            detail: detail.to_string(),
        };
        let event_id = format!("{target}-{event_type}");
        if let Err(err) = self.persistence.append_audit(&event_id, &record) {
            tracing::warn!(event = event_type, target, %err, "audit write failed");
        }
    }

    /// Writes `w`'s on-disk form (each child job's secret `env` values
    /// moved into `encrypted_env` when a keyring is attached) under its
    /// key. The in-memory `w` passed in is never mutated — see
    /// [`secret_env::on_disk_workflow`]'s doc comment.
    fn save(&self, w: &Workflow) -> Result<()> {
        let key = helion_persistence::workflow_key(&w.id);
        let on_disk = secret_env::on_disk_workflow(w, self.keyring.as_deref())?;
        self.persistence.put(&key, on_disk.as_ref())?;
        Ok(())
    }

    // ── submit / start ───────────────────────────────────────────────

    /// Mirrors `Submit`: validates the DAG, persists a new workflow in
    /// `Pending`. Does not create the individual jobs — that happens in
    /// [`WorkflowStore::start`].
    pub fn submit(&self, w: Workflow) -> Result<()> {
        if w.jobs.is_empty() {
            return Err(WorkflowError::Empty);
        }
        w.validate_dag()
            .map_err(|e| WorkflowError::InvalidDag(w.id.clone(), e))?;

        let mut workflows = self.workflows.write().expect("workflows lock poisoned");
        if workflows.contains_key(&w.id) {
            return Err(WorkflowError::AlreadyExists(w.id));
        }
        self.save(&w)?;
        let id = w.id.clone();
        let job_count = w.jobs.len();
        workflows.insert(id.clone(), w);
        drop(workflows);

        self.append_audit("workflow.submitted", &id, &format!("job_count={job_count}"));
        tracing::info!(workflow_id = id, job_count, "workflow submitted");
        Ok(())
    }

    /// Mirrors `Start`: materializes a real job in `jobs` for each
    /// `WorkflowJob` and transitions the workflow to `Running`. Per-job
    /// priority overrides fall back to the workflow's default priority.
    pub fn start(&self, workflow_id: &str, jobs: &JobStore) -> Result<()> {
        let mut workflows = self.workflows.write().expect("workflows lock poisoned");
        let w = workflows
            .get_mut(workflow_id)
            .ok_or_else(|| WorkflowError::NotFound(workflow_id.to_string()))?;

        if w.status() != WorkflowStatus::Pending {
            return Err(WorkflowError::CannotStart(
                workflow_id.to_string(),
                w.status(),
            ));
        }

        let default_priority = w.priority;
        let params = w.params.clone();
        for i in 0..w.jobs.len() {
            let name = w.jobs[i].name.clone();
            let job_id = format!("{workflow_id}/{name}");
            w.jobs[i].job_id = Some(job_id.clone());
            let priority = w.jobs[i].priority.unwrap_or(default_priority);

            // Without an owner the access check refuses everyone but an admin.
            let mut record =
                crate::record::JobRecord::new(job_id).with_owner(w.owner_principal.clone());
            record.priority = priority;
            // Materializes the `WorkflowJob` template's `JobSpec`
            // (`command`/`args`/`env`/...) into the real job, applying
            // `Workflow::params` substitution (#169; `workflow_params`'s
            // module doc comment already documented this as the intended
            // `Start()`-time wiring, but no caller existed until now — a
            // workflow submitted with `params` set and a `{{key}}`
            // placeholder in a job's `command`/`args`/`env` previously
            // shipped that placeholder to the node verbatim, and in fact
            // the template's `command`/`args`/`env` weren't copied over at
            // all pre-#169, only `workflow_id` was stamped). Also stamps
            // `workflow_id` so dependency-aware dispatch
            // (`helion-api::dispatch`'s `dispatch_pending`) can recognise
            // this job as workflow-gated rather than standalone-eligible —
            // see #111's event-driven-retrigger test for why that stamp
            // matters on its own.
            record.spec = Some(materialize_job_spec(
                w.jobs[i].spec.as_ref(),
                workflow_id,
                &params,
            ));

            if let Err(err) = jobs.submit_record(record) {
                w.set_status(WorkflowStatus::Failed);
                w.error = Some(format!("failed to create job {name:?}: {err}"));
                w.finished_at_nanos = Some(now_nanos());
                let _ = self.save(w);
                return Err(WorkflowError::JobOperationFailed {
                    workflow: workflow_id.to_string(),
                    job: name,
                    source: err,
                });
            }
        }

        w.set_status(WorkflowStatus::Running);
        w.started_at_nanos = Some(now_nanos());
        self.save(w)?;
        let job_count = w.jobs.len();
        drop(workflows);

        self.append_audit(
            "workflow.started",
            workflow_id,
            &format!("job_count={job_count}"),
        );
        tracing::info!(workflow_id, job_count, "workflow started");
        Ok(())
    }

    // ── lifecycle ────────────────────────────────────────────────────

    /// Mirrors `EligibleJobs`: job IDs from a running workflow whose
    /// upstream dependencies are all satisfied and which are still
    /// `Pending` themselves.
    pub fn eligible_jobs(&self, workflow_id: &str, jobs: &JobStore) -> Vec<String> {
        let by_name = {
            let workflows = self.workflows.read().expect("workflows lock poisoned");
            let Some(w) = workflows.get(workflow_id) else {
                return Vec::new();
            };
            if w.status() != WorkflowStatus::Running {
                return Vec::new();
            }
            w.jobs.clone()
        };
        let by_name: HashMap<&str, &crate::workflow::WorkflowJob> =
            by_name.iter().map(|wj| (wj.name.as_str(), wj)).collect();

        let mut eligible = Vec::new();
        for wj in by_name.values() {
            let Some(job_id) = &wj.job_id else { continue };
            let Ok(job) = jobs.get(job_id) else { continue };
            if job.status() != JobStatus::Pending {
                continue;
            }

            let all_satisfied = wj.depends_on.iter().all(|dep_name| {
                let Some(dep_wj) = by_name.get(dep_name.as_str()) else {
                    return false;
                };
                let Some(dep_job_id) = &dep_wj.job_id else {
                    return false;
                };
                let Ok(dep_job) = jobs.get(dep_job_id) else {
                    return false;
                };
                is_dependency_satisfied(dep_job.status(), wj.condition_value())
            });

            if all_satisfied {
                eligible.push(job_id.clone());
            }
        }
        eligible
    }

    /// Mirrors `OnJobCompleted`: skips the downstream jobs that a failure
    /// cascades to or that can no longer run, and marks the workflow
    /// `Completed`/`Failed` once every job reaches a terminal state.
    pub fn on_job_completed(&self, job_id: &str, job_status: JobStatus, jobs: &JobStore) {
        let mut workflows = self.workflows.write().expect("workflows lock poisoned");

        let Some((workflow_id, job_name)) = workflows.iter().find_map(|(id, w)| {
            if w.status() != WorkflowStatus::Running {
                return None;
            }
            w.jobs
                .iter()
                .find(|wj| wj.job_id.as_deref() == Some(job_id))
                .map(|wj| (id.clone(), wj.name.clone()))
        }) else {
            return;
        };

        let w = workflows.get_mut(&workflow_id).expect("just located by id");

        let dag_jobs = w.dag_jobs();
        let descendants = helion_dag::descendants(&dag_jobs, &job_name);
        if matches!(
            job_status,
            JobStatus::Failed | JobStatus::Timeout | JobStatus::Lost | JobStatus::Cancelled
        ) {
            for desc_name in &descendants {
                if let Some(wj) = w.jobs.iter().find(|wj| &wj.name == desc_name) {
                    if wj.condition_value() == DependencyCondition::OnSuccess {
                        if let Some(desc_job_id) = wj.job_id.clone() {
                            let _ = jobs.transition(
                                &desc_job_id,
                                JobStatus::Skipped,
                                crate::store::TransitionOptions {
                                    err_msg: Some(format!(
                                        "upstream job {job_name:?} {job_status:?}"
                                    )),
                                    ..Default::default()
                                },
                            );
                        }
                    }
                }
            }
        }
        skip_unreachable(w, &descendants, true, jobs);

        let mut all_terminal = true;
        let mut any_failed = false;
        let mut job_count = 0usize;
        let mut success_count = 0usize;
        let mut failed_count = 0usize;
        for wj in &w.jobs {
            job_count += 1;
            let Some(jid) = &wj.job_id else { continue };
            let Ok(j) = jobs.get(jid) else {
                all_terminal = false;
                continue;
            };
            if !j.status().is_terminal() {
                all_terminal = false;
                break;
            }
            match j.status() {
                JobStatus::Completed | JobStatus::ServeReady => success_count += 1,
                JobStatus::Failed | JobStatus::Timeout | JobStatus::Lost | JobStatus::Cancelled => {
                    any_failed = true;
                    failed_count += 1;
                }
                // Not a failure by itself: a cascade skip has a failed job above it.
                JobStatus::Skipped => failed_count += 1,
                _ => {}
            }
        }

        if all_terminal {
            if !any_failed {
                failed_count = 0;
            }
            if any_failed {
                w.set_status(WorkflowStatus::Failed);
            } else {
                w.set_status(WorkflowStatus::Completed);
            }
            w.finished_at_nanos = Some(now_nanos());
            let final_status = w.status();
            let _ = self.save(w);

            // Snapshot event-payload inputs before releasing the lock so
            // we publish a consistent view, mirroring the Go original's
            // "publish after unlock so subscribers never contend with us"
            // comment in `OnJobCompleted`.
            let owner_principal = w.owner_principal.clone();
            let tags = w.tags.clone();
            let started_at_nanos = w.started_at_nanos;
            let finished_at_nanos = w.finished_at_nanos;
            let failed_job_name = if any_failed {
                find_failed_job_name(w, &job_name, job_status, jobs)
            } else {
                None
            };
            drop(workflows);

            self.append_audit(
                "workflow.finished",
                &workflow_id,
                &format!("status={final_status:?} jobs={job_count} success={success_count} failed={failed_count}"),
            );
            tracing::info!(
                workflow_id,
                status = ?final_status,
                jobs = job_count,
                success = success_count,
                failed = failed_count,
                "workflow finished"
            );

            let duration_ms = started_at_nanos
                .zip(finished_at_nanos)
                .map(|(started, finished)| (finished - started).max(0) / 1_000_000);
            let topic = if any_failed {
                topics::WORKFLOW_FAILED
            } else {
                topics::WORKFLOW_COMPLETED
            };
            let mut payload = json!({
                "workflow_id": workflow_id,
                "job_count": job_count,
                "success_count": success_count,
                "failed_count": failed_count,
                "owner_principal": owner_principal,
                "tags": tags,
                "started_at_nanos": started_at_nanos,
                "finished_at_nanos": finished_at_nanos,
                "duration_ms": duration_ms,
            });
            if let Some(failed_job) = failed_job_name {
                payload["failed_job"] = json!(failed_job);
            }
            self.publish(Event::new(topic, payload));
        }
    }

    /// Mirrors `Cancel`: transitions a running workflow to `Cancelled` and
    /// marks all its non-terminal jobs lost.
    pub fn cancel(&self, workflow_id: &str, jobs: &JobStore) -> Result<()> {
        let mut workflows = self.workflows.write().expect("workflows lock poisoned");
        let w = workflows
            .get_mut(workflow_id)
            .ok_or_else(|| WorkflowError::NotFound(workflow_id.to_string()))?;
        if w.status().is_terminal() {
            return Err(WorkflowError::AlreadyTerminal(
                workflow_id.to_string(),
                w.status(),
            ));
        }

        for wj in &w.jobs {
            if let Some(job_id) = &wj.job_id {
                let _ = jobs.mark_lost(job_id, "workflow cancelled");
            }
        }

        w.set_status(WorkflowStatus::Cancelled);
        w.finished_at_nanos = Some(now_nanos());
        self.save(w)?;
        drop(workflows);

        self.append_audit("workflow.cancelled", workflow_id, "");
        tracing::info!(workflow_id, "workflow cancelled");
        Ok(())
    }

    // ── retry ────────────────────────────────────────────────────────

    /// Mirrors `RetryFromStep`: resets the named step and everything
    /// transitively downstream of it to `Pending`, leaving every other job
    /// at its prior terminal state.
    ///
    /// No job outside that set is reported again, so a named step whose own
    /// dependencies rule it out is refused with nothing changed, and a step
    /// behind it that can no longer run is `Skipped`.
    pub fn retry_from_step(
        &self,
        workflow_id: &str,
        from_step: &str,
        jobs: &JobStore,
    ) -> Result<()> {
        let (job_ids, rerun) = {
            let workflows = self.workflows.read().expect("workflows lock poisoned");
            let w = workflows
                .get(workflow_id)
                .ok_or_else(|| WorkflowError::NotFound(workflow_id.to_string()))?;
            if w.status() != WorkflowStatus::Failed {
                return Err(WorkflowError::NotFailed(
                    workflow_id.to_string(),
                    w.status(),
                ));
            }
            let Some(step) = w.jobs.iter().find(|wj| wj.name == from_step) else {
                return Err(WorkflowError::StepNotFound(from_step.to_string()));
            };
            // The graph has no cycles, so no dependency of this step is reset,
            // and in a failed workflow each one has ended for good.
            for dependency in &step.depends_on {
                let dep = w.jobs.iter().find(|wj| &wj.name == dependency);
                let status = dep
                    .and_then(|wj| jobs.get(wj.job_id.as_deref()?).ok())
                    .map(|j| j.status());
                if let Some(status) = status {
                    if !is_dependency_satisfied(status, step.condition_value()) {
                        return Err(WorkflowError::StepCannotRun {
                            step: from_step.to_string(),
                            dependency: dependency.clone(),
                            status,
                        });
                    }
                }
            }

            let dag_jobs = w.dag_jobs();
            let mut rerun = helion_dag::descendants(&dag_jobs, from_step);
            rerun.push(from_step.to_string());

            let job_ids = w
                .jobs
                .iter()
                .filter(|wj| rerun.contains(&wj.name))
                .filter_map(|wj| wj.job_id.clone())
                .collect::<Vec<_>>();
            (job_ids, rerun)
        };

        // Checked for every job before any is reset, so nothing is half reset.
        for job_id in &job_ids {
            if jobs.get(job_id).is_ok_and(|j| j.service_running()) {
                return Err(WorkflowError::JobOperationFailed {
                    workflow: workflow_id.to_string(),
                    job: job_id.clone(),
                    source: crate::store::JobStoreError::ServiceRunning(job_id.clone()),
                });
            }
        }

        for job_id in &job_ids {
            jobs.reset_for_rerun(job_id)
                .map_err(|source| WorkflowError::JobOperationFailed {
                    workflow: workflow_id.to_string(),
                    job: job_id.clone(),
                    source,
                })?;
        }

        let mut workflows = self.workflows.write().expect("workflows lock poisoned");
        let w = workflows.get_mut(workflow_id).expect("checked above");
        // Before `Running`, so that none of these is dispatched first.
        skip_unreachable(w, &rerun, false, jobs);
        let skipped = job_ids
            .iter()
            .filter(|id| jobs.get(id).is_ok_and(|j| j.status() == JobStatus::Skipped))
            .count();
        let reset = job_ids.len() - skipped;
        w.set_status(WorkflowStatus::Running);
        w.finished_at_nanos = None;
        w.error = None;
        self.save(w)?;
        drop(workflows);

        self.append_audit(
            "workflow.retried",
            workflow_id,
            &format!("from_step={from_step} reset_jobs={reset} skipped_jobs={skipped}"),
        );
        tracing::info!(
            workflow_id,
            from_step,
            reset_jobs = reset,
            skipped_jobs = skipped,
            "workflow retried from step"
        );
        Ok(())
    }

    // ── shares ───────────────────────────────────────────────────────

    /// Mirrors `shares.go`'s `WorkflowStore.UpdateShares` — same contract
    /// as [`crate::store::JobStore::update_shares`]: read-modify-write
    /// under the existing lock, persisted before unlock, only `Shares`
    /// changes.
    pub fn update_shares(&self, workflow_id: &str, shares: &[helion_authz::Share]) -> Result<()> {
        let mut workflows = self.workflows.write().expect("workflows lock poisoned");
        let w = workflows
            .get_mut(workflow_id)
            .ok_or_else(|| WorkflowError::NotFound(workflow_id.to_string()))?;

        let previous = w.shares.clone();
        w.set_shares(shares);

        if let Err(err) = self.save(w) {
            w.shares = previous;
            return Err(err);
        }
        Ok(())
    }

    // ── reads ────────────────────────────────────────────────────────

    /// Mirrors `Get`: a snapshot copy.
    pub fn get(&self, workflow_id: &str) -> Result<Workflow> {
        let workflows = self.workflows.read().expect("workflows lock poisoned");
        workflows
            .get(workflow_id)
            .cloned()
            .ok_or_else(|| WorkflowError::NotFound(workflow_id.to_string()))
    }

    /// Mirrors `List`.
    pub fn list(&self) -> Vec<Workflow> {
        let workflows = self.workflows.read().expect("workflows lock poisoned");
        workflows.values().cloned().collect()
    }

    /// Mirrors `RunningWorkflowIDs`.
    pub fn running_workflow_ids(&self) -> Vec<String> {
        let workflows = self.workflows.read().expect("workflows lock poisoned");
        workflows
            .values()
            .filter(|w| w.status() == WorkflowStatus::Running)
            .map(|w| w.id.clone())
            .collect()
    }

    /// Mirrors `Restore`: loads every persisted workflow into the
    /// in-memory index.
    pub fn restore(&self) -> Result<()> {
        let records: Vec<Workflow> = self
            .persistence
            .list(helion_persistence::PREFIX_WORKFLOWS.as_bytes())?;
        let mut workflows = self.workflows.write().expect("workflows lock poisoned");
        let total = records.len();
        for mut w in records {
            secret_env::in_memory_workflow(&mut w, self.keyring.as_deref())?;
            workflows.insert(w.id.clone(), w);
        }
        drop(workflows);

        tracing::info!(total, "workflow store restored from persistence");
        Ok(())
    }

    /// Mirrors `rewrapWorkflowRecord`'s sweep half of
    /// `internal/cluster/persistence_rotate.go` (feature 30, #149) — the
    /// `WorkflowStore` counterpart to [`crate::store::JobStore::rewrap_all`].
    /// Rereads every on-disk workflow, rewraps any child job's
    /// `encrypted_env` entry not already under
    /// [`helion_secretstore::KeyRing::active_version`], and rewrites the
    /// record when at least one envelope changed. Returns
    /// `(rewrapped_envelopes, scanned_records)`. A no-op when no keyring is
    /// configured.
    pub fn rewrap_all(&self) -> Result<(usize, usize)> {
        let Some(ring) = self.keyring.as_deref() else {
            return Ok((0, 0));
        };
        let active = ring.active_version().get();
        let records: Vec<Workflow> = self
            .persistence
            .list(helion_persistence::PREFIX_WORKFLOWS.as_bytes())?;

        let mut rewrapped = 0usize;
        let mut scanned = 0usize;
        for mut wf in records {
            let mut changed = 0usize;
            for child in &mut wf.jobs {
                let Some(spec) = child.spec.as_mut() else {
                    continue;
                };
                for blob in spec.encrypted_env.values_mut() {
                    if blob.kek_version == active {
                        continue;
                    }
                    *blob = ring.rewrap(blob).map_err(secret_env::Error::from)?;
                    changed += 1;
                }
            }
            if changed == 0 {
                continue;
            }
            let key = helion_persistence::workflow_key(&wf.id);
            self.persistence.put(&key, &wf)?;
            rewrapped += changed;
            scanned += 1;
        }
        Ok((rewrapped, scanned))
    }
}

/// Mirrors `substituteParamsMap`/`substituteParamsSlice`/`substituteParams`
/// applied to a workflow job template at `Start()` time: copies `template`
/// (a `WorkflowJob`'s own `JobSpec`, or an empty one if the job declared
/// none) and substitutes `Workflow::params` into `command`/`args`/`env`
/// only — `secret_keys`/`inputs`/`outputs`/`node_selector`/etc. pass
/// through verbatim, matching `substituteParamsMap`'s "keys are never
/// substituted" contract (the Go original only ever substitutes into these
/// three string-valued fields, never job metadata). `workflow_id` is
/// stamped afterward so it wins over anything (nothing) the template set.
fn materialize_job_spec(
    template: Option<&JobSpec>,
    workflow_id: &str,
    params: &HashMap<String, String>,
) -> JobSpec {
    let mut spec = template.cloned().unwrap_or_default();
    spec.command = substitute_params(&spec.command, params);
    spec.args = substitute_params_slice(&spec.args, params);
    spec.env = substitute_params_map(&spec.env, params);
    spec.workflow_id = Some(workflow_id.to_string());
    spec
}

/// Mirrors the failed-job attribution logic inlined in Go's
/// `OnJobCompleted`: use the job that triggered this call if it was the
/// failing one, otherwise scan for the first non-successful job.
fn find_failed_job_name(
    w: &Workflow,
    triggering_job_name: &str,
    triggering_status: JobStatus,
    jobs: &JobStore,
) -> Option<String> {
    if matches!(
        triggering_status,
        JobStatus::Failed | JobStatus::Timeout | JobStatus::Lost | JobStatus::Cancelled
    ) {
        return Some(triggering_job_name.to_string());
    }
    w.jobs.iter().find_map(|wj| {
        let job_id = wj.job_id.as_deref()?;
        let j = jobs.get(job_id).ok()?;
        matches!(
            j.status(),
            JobStatus::Failed | JobStatus::Timeout | JobStatus::Lost | JobStatus::Cancelled
        )
        .then(|| wj.name.clone())
    })
}

/// Skips each pending job among `descendants` that has a dependency which ended
/// in a way that can never satisfy its condition: it would stay `Pending`, and
/// its workflow `Running`, for good. Repeats until nothing changes, as one skip
/// can strand another job. With `failed_may_retry`, a `Failed` or `Timeout`
/// dependency is passed over: it may yet be retried, and
/// [`WorkflowStore::on_job_completed`] cascades a final one when it is reported.
/// [`WorkflowStore::retry_from_step`] passes `false`: a job it does not reset
/// has ended for good.
fn skip_unreachable(w: &Workflow, descendants: &[String], failed_may_retry: bool, jobs: &JobStore) {
    let status_of = |name: &String| {
        let wj = w.jobs.iter().find(|wj| &wj.name == name)?;
        jobs.get(wj.job_id.as_deref()?).ok().map(|j| j.status())
    };
    let mut changed = true;
    while changed {
        changed = false;
        for wj in &w.jobs {
            if !descendants.contains(&wj.name) {
                continue;
            }
            let Some(job_id) = wj.job_id.as_deref() else {
                continue;
            };
            let unreachable = wj
                .depends_on
                .iter()
                .filter_map(status_of)
                .filter(|s| {
                    !(failed_may_retry && matches!(s, JobStatus::Failed | JobStatus::Timeout))
                })
                .any(|s| s.is_terminal() && !is_dependency_satisfied(s, wj.condition_value()));
            if unreachable
                && status_of(&wj.name) == Some(JobStatus::Pending)
                && jobs
                    .transition(
                        job_id,
                        JobStatus::Skipped,
                        crate::store::TransitionOptions {
                            err_msg: Some(
                                "its dependency condition can no longer hold".to_string(),
                            ),
                            ..Default::default()
                        },
                    )
                    .is_ok()
            {
                changed = true;
            }
        }
    }
}

/// Mirrors `isDependencySatisfied`.
fn is_dependency_satisfied(dep_status: JobStatus, condition: DependencyCondition) -> bool {
    match condition {
        DependencyCondition::OnSuccess => {
            matches!(dep_status, JobStatus::Completed | JobStatus::ServeReady)
        }
        DependencyCondition::OnFailure => {
            matches!(dep_status, JobStatus::Failed | JobStatus::Timeout)
        }
        DependencyCondition::OnComplete => dep_status.is_terminal(),
    }
}

/// Stand-in for `coordinatorpb.AuditEvent` — see `store.rs`'s identical
/// type for why this crate defines a small local proto message rather
/// than depending on a not-yet-written generated crate.
#[derive(Clone, PartialEq, ::prost::Message)]
struct AuditRecord {
    #[prost(string, tag = "1")]
    event_type: String,
    #[prost(string, tag = "2")]
    actor: String,
    #[prost(string, tag = "3")]
    target: String,
    #[prost(string, tag = "4")]
    detail: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::JobStore;
    use crate::workflow::{Workflow, WorkflowJob};

    fn open_temp() -> (tempfile::TempDir, WorkflowStore, JobStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let wf_store = WorkflowStore::open(dir.path().join("wf-db")).expect("open wf store");
        let job_store = JobStore::open(dir.path().join("job-db")).expect("open job store");
        (dir, wf_store, job_store)
    }

    fn linear_workflow(id: &str) -> Workflow {
        Workflow::new(
            id,
            "pipeline",
            "owner-1",
            50,
            vec![
                WorkflowJob::new("a"),
                WorkflowJob::new("b").depends_on(["a"]),
            ],
        )
    }

    // ── submit ───────────────────────────────────────────────────────

    #[test]
    fn submit_rejects_empty_workflow() {
        let (_dir, wf, _jobs) = open_temp();
        let w = Workflow::new("wf-empty", "x", "owner", 50, vec![]);
        assert!(matches!(wf.submit(w), Err(WorkflowError::Empty)));
    }

    #[test]
    fn submit_rejects_invalid_dag() {
        let (_dir, wf, _jobs) = open_temp();
        let w = Workflow::new(
            "wf-cycle",
            "x",
            "owner",
            50,
            vec![
                WorkflowJob::new("a").depends_on(["b"]),
                WorkflowJob::new("b").depends_on(["a"]),
            ],
        );
        assert!(matches!(wf.submit(w), Err(WorkflowError::InvalidDag(_, _))));
    }

    #[test]
    fn submit_duplicate_id_is_rejected() {
        let (_dir, wf, _jobs) = open_temp();
        wf.submit(linear_workflow("wf-dup")).unwrap();
        let err = wf.submit(linear_workflow("wf-dup")).unwrap_err();
        assert!(matches!(err, WorkflowError::AlreadyExists(_)));
    }

    #[test]
    fn submit_persists_pending_workflow() {
        let (_dir, wf, _jobs) = open_temp();
        wf.submit(linear_workflow("wf-1")).unwrap();
        let got = wf.get("wf-1").unwrap();
        assert_eq!(got.status(), WorkflowStatus::Pending);
    }

    // ── start ────────────────────────────────────────────────────────

    #[test]
    fn start_materializes_jobs_and_transitions_to_running() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-2")).unwrap();
        wf.start("wf-2", &jobs).unwrap();

        let got = wf.get("wf-2").unwrap();
        assert_eq!(got.status(), WorkflowStatus::Running);
        assert_eq!(got.jobs[0].job_id.as_deref(), Some("wf-2/a"));
        assert_eq!(got.jobs[1].job_id.as_deref(), Some("wf-2/b"));

        assert_eq!(jobs.get("wf-2/a").unwrap().status(), JobStatus::Pending);
        assert_eq!(jobs.get("wf-2/a").unwrap().priority, 50);
    }

    #[test]
    fn start_copies_job_template_spec_onto_the_materialized_job() {
        let (_dir, wf, jobs) = open_temp();
        let spec = JobSpec {
            command: "echo".to_string(),
            args: vec!["hi".to_string()],
            ..Default::default()
        };
        let w = Workflow::new(
            "wf-spec",
            "x",
            "owner",
            50,
            vec![WorkflowJob::new("a").with_spec(spec)],
        );
        wf.submit(w).unwrap();
        wf.start("wf-spec", &jobs).unwrap();

        let job = jobs.get("wf-spec/a").unwrap();
        let spec = job.spec.as_ref().unwrap();
        assert_eq!(spec.command, "echo");
        assert_eq!(spec.args, vec!["hi".to_string()]);
        assert_eq!(spec.workflow_id.as_deref(), Some("wf-spec"));
    }

    #[test]
    fn start_substitutes_workflow_params_into_command_args_and_env() {
        let (_dir, wf, jobs) = open_temp();
        let spec = JobSpec {
            command: "{{bin}}".to_string(),
            args: vec!["--in".to_string(), "{{dataset}}".to_string()],
            env: HashMap::from([("DATA".to_string(), "{{dataset}}".to_string())]),
            ..Default::default()
        };
        let mut w = Workflow::new(
            "wf-params",
            "x",
            "owner",
            50,
            vec![WorkflowJob::new("a").with_spec(spec)],
        );
        w.params = HashMap::from([
            ("bin".to_string(), "/usr/bin/train".to_string()),
            ("dataset".to_string(), "s3://bucket/data".to_string()),
        ]);
        wf.submit(w).unwrap();
        wf.start("wf-params", &jobs).unwrap();

        let job = jobs.get("wf-params/a").unwrap();
        let spec = job.spec.as_ref().unwrap();
        assert_eq!(spec.command, "/usr/bin/train");
        assert_eq!(
            spec.args,
            vec!["--in".to_string(), "s3://bucket/data".to_string()]
        );
        assert_eq!(spec.env.get("DATA"), Some(&"s3://bucket/data".to_string()));
    }

    #[test]
    fn start_leaves_unknown_placeholders_verbatim() {
        let (_dir, wf, jobs) = open_temp();
        let spec = JobSpec {
            command: "{{missing}}".to_string(),
            ..Default::default()
        };
        let w = Workflow::new(
            "wf-unknown",
            "x",
            "owner",
            50,
            vec![WorkflowJob::new("a").with_spec(spec)],
        );
        wf.submit(w).unwrap();
        wf.start("wf-unknown", &jobs).unwrap();

        let job = jobs.get("wf-unknown/a").unwrap();
        assert_eq!(job.spec.as_ref().unwrap().command, "{{missing}}");
    }

    #[test]
    fn start_gives_each_job_the_workflow_owner() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-own")).unwrap();
        let owner = wf.get("wf-own").unwrap().owner_principal;
        assert!(!owner.is_empty());

        wf.start("wf-own", &jobs).unwrap();

        for id in ["wf-own/a", "wf-own/b"] {
            assert_eq!(jobs.get(id).unwrap().owner_principal, owner, "{id}");
        }
    }

    #[test]
    fn start_uses_per_job_priority_override() {
        let (_dir, wf, jobs) = open_temp();
        let w = Workflow::new(
            "wf-prio",
            "x",
            "owner",
            50,
            vec![WorkflowJob::new("a").with_priority(90)],
        );
        wf.submit(w).unwrap();
        wf.start("wf-prio", &jobs).unwrap();
        assert_eq!(jobs.get("wf-prio/a").unwrap().priority, 90);
    }

    #[test]
    fn start_job_creation_failure_marks_workflow_failed() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-fail")).unwrap();
        // Pre-create the materialized job ID so JobStore::submit_record
        // collides with AlreadyExists, mirroring Go's
        // TestWorkflowStore_Start_JobCreationFails fixture.
        jobs.submit("wf-fail/a").unwrap();

        let err = wf.start("wf-fail", &jobs).unwrap_err();
        assert!(matches!(err, WorkflowError::JobOperationFailed { .. }));
        assert_eq!(wf.get("wf-fail").unwrap().status(), WorkflowStatus::Failed);
    }

    #[test]
    fn start_twice_is_rejected() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-3")).unwrap();
        wf.start("wf-3", &jobs).unwrap();
        let err = wf.start("wf-3", &jobs).unwrap_err();
        assert!(matches!(
            err,
            WorkflowError::CannotStart(_, WorkflowStatus::Running)
        ));
    }

    // ── eligible_jobs ────────────────────────────────────────────────

    #[test]
    fn eligible_jobs_only_returns_roots_initially() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-4")).unwrap();
        wf.start("wf-4", &jobs).unwrap();

        let eligible = wf.eligible_jobs("wf-4", &jobs);
        assert_eq!(eligible, vec!["wf-4/a".to_string()]);
    }

    #[test]
    fn eligible_jobs_unblocks_downstream_after_upstream_completes() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-5")).unwrap();
        wf.start("wf-5", &jobs).unwrap();

        jobs.transition("wf-5/a", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition("wf-5/a", JobStatus::Running, Default::default())
            .unwrap();
        jobs.transition("wf-5/a", JobStatus::Completed, Default::default())
            .unwrap();

        let eligible = wf.eligible_jobs("wf-5", &jobs);
        assert_eq!(eligible, vec!["wf-5/b".to_string()]);
    }

    #[test]
    fn eligible_jobs_blocked_by_running_dep() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-5b")).unwrap();
        wf.start("wf-5b", &jobs).unwrap();

        jobs.transition("wf-5b/a", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition("wf-5b/a", JobStatus::Running, Default::default())
            .unwrap();

        assert!(wf.eligible_jobs("wf-5b", &jobs).is_empty());
    }

    #[test]
    fn eligible_jobs_serve_ready_dependency_satisfies_on_success() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-5c")).unwrap();
        wf.start("wf-5c", &jobs).unwrap();

        jobs.transition("wf-5c/a", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition("wf-5c/a", JobStatus::Running, Default::default())
            .unwrap();
        jobs.transition("wf-5c/a", JobStatus::ServeReady, Default::default())
            .unwrap();

        assert_eq!(
            wf.eligible_jobs("wf-5c", &jobs),
            vec!["wf-5c/b".to_string()]
        );
    }

    #[test]
    fn eligible_jobs_on_failure_condition_unblocks_after_dep_fails() {
        let (_dir, wf, jobs) = open_temp();
        let w = Workflow::new(
            "wf-5d",
            "x",
            "owner",
            50,
            vec![
                WorkflowJob::new("a"),
                WorkflowJob::new("cleanup")
                    .depends_on(["a"])
                    .condition(DependencyCondition::OnFailure),
            ],
        );
        wf.submit(w).unwrap();
        wf.start("wf-5d", &jobs).unwrap();

        jobs.transition("wf-5d/a", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition("wf-5d/a", JobStatus::Failed, Default::default())
            .unwrap();

        assert_eq!(
            wf.eligible_jobs("wf-5d", &jobs),
            vec!["wf-5d/cleanup".to_string()]
        );
    }

    #[test]
    fn eligible_jobs_on_complete_condition_unblocks_on_either_outcome() {
        let (_dir, wf, jobs) = open_temp();
        let w = Workflow::new(
            "wf-5e",
            "x",
            "owner",
            50,
            vec![
                WorkflowJob::new("a"),
                WorkflowJob::new("audit")
                    .depends_on(["a"])
                    .condition(DependencyCondition::OnComplete),
            ],
        );
        wf.submit(w).unwrap();
        wf.start("wf-5e", &jobs).unwrap();

        jobs.transition("wf-5e/a", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition("wf-5e/a", JobStatus::Failed, Default::default())
            .unwrap();

        assert_eq!(
            wf.eligible_jobs("wf-5e", &jobs),
            vec!["wf-5e/audit".to_string()]
        );
    }

    // ── on_job_completed ─────────────────────────────────────────────

    #[test]
    fn on_job_completed_marks_workflow_completed_when_all_jobs_done() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-6")).unwrap();
        wf.start("wf-6", &jobs).unwrap();

        for id in ["wf-6/a", "wf-6/b"] {
            jobs.transition(id, JobStatus::Dispatching, Default::default())
                .unwrap();
            jobs.transition(id, JobStatus::Running, Default::default())
                .unwrap();
            jobs.transition(id, JobStatus::Completed, Default::default())
                .unwrap();
            wf.on_job_completed(id, JobStatus::Completed, &jobs);
        }

        assert_eq!(wf.get("wf-6").unwrap().status(), WorkflowStatus::Completed);
    }

    #[test]
    fn on_job_completed_marks_workflow_completed_via_serve_ready() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-6b")).unwrap();
        wf.start("wf-6b", &jobs).unwrap();

        jobs.transition("wf-6b/a", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition("wf-6b/a", JobStatus::Running, Default::default())
            .unwrap();
        jobs.transition("wf-6b/a", JobStatus::Completed, Default::default())
            .unwrap();
        wf.on_job_completed("wf-6b/a", JobStatus::Completed, &jobs);

        jobs.transition("wf-6b/b", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition("wf-6b/b", JobStatus::Running, Default::default())
            .unwrap();
        jobs.transition("wf-6b/b", JobStatus::ServeReady, Default::default())
            .unwrap();
        wf.on_job_completed("wf-6b/b", JobStatus::ServeReady, &jobs);

        assert_eq!(wf.get("wf-6b").unwrap().status(), WorkflowStatus::Completed);
    }

    #[test]
    fn on_job_completed_cascades_skip_and_marks_workflow_failed() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-7")).unwrap();
        wf.start("wf-7", &jobs).unwrap();

        jobs.transition("wf-7/a", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition(
            "wf-7/a",
            JobStatus::Failed,
            crate::store::TransitionOptions {
                err_msg: Some("boom".into()),
                ..Default::default()
            },
        )
        .unwrap();
        wf.on_job_completed("wf-7/a", JobStatus::Failed, &jobs);

        assert_eq!(jobs.get("wf-7/b").unwrap().status(), JobStatus::Skipped);
        assert_eq!(wf.get("wf-7").unwrap().status(), WorkflowStatus::Failed);
    }

    #[test]
    fn on_job_completed_ignores_jobs_outside_any_workflow() {
        let (_dir, wf, jobs) = open_temp();
        jobs.submit("standalone").unwrap();
        // Should not panic, and there's nothing to update.
        wf.on_job_completed("standalone", JobStatus::Completed, &jobs);
    }

    #[tokio::test]
    async fn on_job_completed_counts_a_cancelled_job_as_failed() {
        let (_dir, wf, jobs) = open_temp();
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe(["workflow.*"]);
        let wf = wf.with_event_bus(bus);
        wf.submit(Workflow::new(
            "wf-c",
            "x",
            "owner",
            50,
            vec![WorkflowJob::new("a"), WorkflowJob::new("b")],
        ))
        .unwrap();
        wf.start("wf-c", &jobs).unwrap();

        jobs.cancel_job("wf-c/a", "test").unwrap();
        wf.on_job_completed("wf-c/a", JobStatus::Cancelled, &jobs);
        for status in [
            JobStatus::Dispatching,
            JobStatus::Running,
            JobStatus::Completed,
        ] {
            jobs.transition("wf-c/b", status, Default::default())
                .unwrap();
        }
        wf.on_job_completed("wf-c/b", JobStatus::Completed, &jobs);

        assert_eq!(wf.get("wf-c").unwrap().status(), WorkflowStatus::Failed);
        // "b" triggered the end, so the name comes from the scan of all jobs.
        let evt = next_event(&mut sub).await;
        assert_eq!(evt.topic, "workflow.failed");
        assert_eq!(evt.data["failed_job"], "a");
    }

    #[tokio::test]
    async fn workflow_failed_event_names_the_cancelled_job() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe(["workflow.*"]);
        let wf = WorkflowStore::open(dir.path().join("wf-db"))
            .unwrap()
            .with_event_bus(bus);
        let jobs = JobStore::open(dir.path().join("job-db")).unwrap();
        wf.submit(linear_workflow("wf-evt-c")).unwrap();
        wf.start("wf-evt-c", &jobs).unwrap();

        jobs.cancel_job("wf-evt-c/a", "test").unwrap();
        wf.on_job_completed("wf-evt-c/a", JobStatus::Cancelled, &jobs);

        let evt = next_event(&mut sub).await;
        assert_eq!(evt.topic, "workflow.failed");
        assert_eq!(evt.data["failed_job"], "a");
    }

    #[test]
    fn cancelled_or_lost_job_leaves_no_dependant_pending_for_good() {
        for status in [JobStatus::Cancelled, JobStatus::Lost] {
            let (_dir, wf, jobs) = open_temp();
            let on_failure = |name: &str, dep: &str| {
                WorkflowJob::new(name)
                    .depends_on([dep])
                    .condition(DependencyCondition::OnFailure)
            };
            wf.submit(Workflow::new(
                "wf-d",
                "x",
                "owner",
                50,
                vec![
                    WorkflowJob::new("a"),
                    // Listed before "cleanup", which it is stranded by.
                    on_failure("second", "cleanup"),
                    on_failure("cleanup", "a"),
                    WorkflowJob::new("b").depends_on(["a"]),
                    on_failure("after-b", "b"),
                    WorkflowJob::new("audit")
                        .depends_on(["a"])
                        .condition(DependencyCondition::OnComplete),
                    // Only the cascade reaches this one: "audit" will run.
                    WorkflowJob::new("after-audit").depends_on(["audit"]),
                ],
            ))
            .unwrap();
            wf.start("wf-d", &jobs).unwrap();

            if status == JobStatus::Lost {
                jobs.mark_lost("wf-d/a", "test").unwrap();
            } else {
                jobs.cancel_job("wf-d/a", "test").unwrap();
            }
            wf.on_job_completed("wf-d/a", status, &jobs);

            for name in ["cleanup", "second", "b", "after-b", "after-audit"] {
                let got = jobs.get(&format!("wf-d/{name}")).unwrap().status();
                assert_eq!(got, JobStatus::Skipped, "{status:?}: {name}");
            }
            assert_eq!(
                wf.eligible_jobs("wf-d", &jobs),
                vec!["wf-d/audit".to_string()],
                "{status:?}"
            );
        }
    }

    /// The next event, failing the test rather than waiting for good.
    async fn next_event(sub: &mut helion_events::Subscription) -> Event {
        tokio::time::timeout(std::time::Duration::from_secs(5), sub.recv())
            .await
            .expect("no event in 5 s")
            .expect("bus closed")
    }

    fn step(name: &str, deps: &[&str], condition: DependencyCondition) -> WorkflowJob {
        WorkflowJob::new(name)
            .depends_on(deps.iter().copied())
            .condition(condition)
    }

    /// Runs a pending job to `end` and reports it.
    fn finish(wf: &WorkflowStore, jobs: &JobStore, id: &str, end: JobStatus) {
        for status in [JobStatus::Dispatching, JobStatus::Running, end] {
            jobs.transition(id, status, Default::default()).unwrap();
        }
        wf.on_job_completed(id, end, jobs);
    }

    /// Starts workflow "wf-u" with `steps` on a fresh store with an event bus.
    fn start_watched(
        steps: Vec<WorkflowJob>,
    ) -> (
        tempfile::TempDir,
        WorkflowStore,
        JobStore,
        helion_events::Subscription,
    ) {
        let (dir, wf, jobs) = open_temp();
        let bus = helion_events::EventBus::new(0);
        let sub = bus.subscribe(["workflow.*"]);
        let wf = wf.with_event_bus(bus);
        wf.submit(Workflow::new("wf-u", "x", "owner", 50, steps))
            .unwrap();
        wf.start("wf-u", &jobs).unwrap();
        (dir, wf, jobs, sub)
    }

    #[tokio::test]
    async fn unused_on_failure_step_is_skipped_and_the_workflow_completes() {
        let (_dir, wf, jobs, mut sub) = start_watched(vec![
            WorkflowJob::new("a"),
            step("cleanup", &["a"], DependencyCondition::OnFailure),
        ]);

        finish(&wf, &jobs, "wf-u/a", JobStatus::Completed);

        let cleanup = jobs.get("wf-u/cleanup").unwrap();
        assert_eq!(cleanup.status(), JobStatus::Skipped);
        assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Completed);
        let evt = next_event(&mut sub).await;
        assert_eq!(evt.topic, "workflow.completed");
        assert_eq!(evt.data["failed_count"], 0);
    }

    #[test]
    fn step_behind_an_unused_on_failure_step_is_skipped_too() {
        let (_dir, wf, jobs, _sub) = start_watched(vec![
            WorkflowJob::new("a"),
            step("cleanup", &["a"], DependencyCondition::OnFailure),
            step("notify", &["cleanup"], DependencyCondition::OnSuccess),
        ]);

        finish(&wf, &jobs, "wf-u/a", JobStatus::Completed);

        for id in ["wf-u/cleanup", "wf-u/notify"] {
            assert_eq!(jobs.get(id).unwrap().status(), JobStatus::Skipped, "{id}");
        }
        assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Completed);
    }

    #[tokio::test]
    async fn on_failure_step_behind_a_skipped_step_is_skipped_after_a_failure() {
        let (_dir, wf, jobs, mut sub) = start_watched(vec![
            WorkflowJob::new("a"),
            step("b", &["a"], DependencyCondition::OnSuccess),
            step("c", &["b"], DependencyCondition::OnFailure),
        ]);

        finish(&wf, &jobs, "wf-u/a", JobStatus::Failed);

        for id in ["wf-u/b", "wf-u/c"] {
            assert_eq!(jobs.get(id).unwrap().status(), JobStatus::Skipped, "{id}");
        }
        assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Failed);
        let evt = next_event(&mut sub).await;
        assert_eq!(evt.data["failed_count"], 3);
    }

    #[test]
    fn on_failure_step_is_skipped_when_one_of_its_dependencies_completes() {
        let (_dir, wf, jobs, _sub) = start_watched(vec![
            WorkflowJob::new("a"),
            WorkflowJob::new("b"),
            step("cleanup", &["a", "b"], DependencyCondition::OnFailure),
        ]);

        finish(&wf, &jobs, "wf-u/a", JobStatus::Failed);
        finish(&wf, &jobs, "wf-u/b", JobStatus::Completed);

        let cleanup = jobs.get("wf-u/cleanup").unwrap();
        assert_eq!(cleanup.status(), JobStatus::Skipped);
        assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Failed);
    }

    /// Existing behaviour: a cleanup that runs does not undo the failure.
    #[test]
    fn on_failure_step_that_runs_leaves_the_workflow_failed() {
        let (_dir, wf, jobs, _sub) = start_watched(vec![
            WorkflowJob::new("a"),
            step("cleanup", &["a"], DependencyCondition::OnFailure),
        ]);

        finish(&wf, &jobs, "wf-u/a", JobStatus::Failed);
        assert_eq!(wf.eligible_jobs("wf-u", &jobs), vec!["wf-u/cleanup"]);
        finish(&wf, &jobs, "wf-u/cleanup", JobStatus::Completed);

        assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Failed);
    }

    #[test]
    fn step_waits_while_a_failed_dependency_may_be_retried() {
        for end in [JobStatus::Failed, JobStatus::Timeout] {
            let (dir, wf, started, _sub) = start_watched(vec![
                WorkflowJob::new("a"),
                WorkflowJob::new("b"),
                step("c", &["a", "b"], DependencyCondition::OnSuccess),
            ]);
            // `start` sets no retry policy and the store edits none, so the
            // started records move to a second store, "a" with one added.
            let jobs = JobStore::open(dir.path().join("retry-db")).unwrap();
            for id in ["wf-u/a", "wf-u/b", "wf-u/c"] {
                let mut record = started.get(id).unwrap();
                if id == "wf-u/a" {
                    let policy = crate::retry::RetryPolicy {
                        max_attempts: 2,
                        ..Default::default()
                    };
                    record.retry_policy = Some(policy.into());
                }
                jobs.submit_record(record).unwrap();
            }

            // "a" has ended but is not reported yet when "b" is.
            for status in [JobStatus::Dispatching, JobStatus::Running, end] {
                jobs.transition("wf-u/a", status, Default::default())
                    .unwrap();
            }
            finish(&wf, &jobs, "wf-u/b", JobStatus::Completed);

            let c = jobs.get("wf-u/c").unwrap();
            assert_eq!(c.status(), JobStatus::Pending, "{end:?}");
            assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Running);

            assert!(jobs.retry_if_eligible("wf-u/a", 0.0), "{end:?}");
            finish(&wf, &jobs, "wf-u/a", JobStatus::Completed);

            assert_eq!(wf.eligible_jobs("wf-u", &jobs), vec!["wf-u/c"], "{end:?}");
        }
    }

    // ── cancel ───────────────────────────────────────────────────────

    #[test]
    fn cancel_marks_workflow_cancelled_and_jobs_lost() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-8")).unwrap();
        wf.start("wf-8", &jobs).unwrap();

        wf.cancel("wf-8", &jobs).unwrap();

        assert_eq!(wf.get("wf-8").unwrap().status(), WorkflowStatus::Cancelled);
        assert_eq!(jobs.get("wf-8/a").unwrap().status(), JobStatus::Lost);
        assert_eq!(jobs.get("wf-8/b").unwrap().status(), JobStatus::Lost);
    }

    #[test]
    fn cancel_already_terminal_errors() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-9")).unwrap();
        wf.start("wf-9", &jobs).unwrap();
        wf.cancel("wf-9", &jobs).unwrap();

        let err = wf.cancel("wf-9", &jobs).unwrap_err();
        assert!(matches!(
            err,
            WorkflowError::AlreadyTerminal(_, WorkflowStatus::Cancelled)
        ));
    }

    #[test]
    fn cancel_not_found_errors() {
        let (_dir, wf, jobs) = open_temp();
        let err = wf.cancel("nope", &jobs).unwrap_err();
        assert!(matches!(err, WorkflowError::NotFound(_)));
    }

    // ── retry_from_step ──────────────────────────────────────────────

    #[test]
    fn retry_from_step_resets_step_and_descendants() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-10")).unwrap();
        wf.start("wf-10", &jobs).unwrap();

        jobs.transition("wf-10/a", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition("wf-10/a", JobStatus::Running, Default::default())
            .unwrap();
        jobs.transition("wf-10/a", JobStatus::Completed, Default::default())
            .unwrap();
        jobs.mark_lost("wf-10/b", "node crashed").unwrap();
        wf.on_job_completed("wf-10/b", JobStatus::Lost, &jobs);
        assert_eq!(wf.get("wf-10").unwrap().status(), WorkflowStatus::Failed);

        wf.retry_from_step("wf-10", "b", &jobs).unwrap();

        assert_eq!(wf.get("wf-10").unwrap().status(), WorkflowStatus::Running);
        assert_eq!(jobs.get("wf-10/b").unwrap().status(), JobStatus::Pending);
        // "a" is upstream of the retried step, not downstream — it keeps
        // its prior successful terminal state untouched.
        assert_eq!(jobs.get("wf-10/a").unwrap().status(), JobStatus::Completed);
    }

    #[test]
    fn retry_from_step_over_a_running_service_resets_no_job() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(Workflow::new(
            "wf-svc",
            "pipeline",
            "owner-1",
            50,
            vec![
                WorkflowJob::new("a"),
                WorkflowJob::new("svc").depends_on(["a"]),
                WorkflowJob::new("other"),
            ],
        ))
        .unwrap();
        wf.start("wf-svc", &jobs).unwrap();

        let drive = |id: &str, last: JobStatus| {
            for status in [JobStatus::Dispatching, JobStatus::Running, last] {
                jobs.transition(id, status, Default::default()).unwrap();
            }
        };
        drive("wf-svc/a", JobStatus::Completed);
        drive("wf-svc/svc", JobStatus::ServeReady);
        jobs.mark_lost("wf-svc/other", "node crashed").unwrap();
        wf.on_job_completed("wf-svc/other", JobStatus::Lost, &jobs);
        assert_eq!(wf.get("wf-svc").unwrap().status(), WorkflowStatus::Failed);

        let err = wf.retry_from_step("wf-svc", "a", &jobs).unwrap_err();

        assert!(
            matches!(
                &err,
                WorkflowError::JobOperationFailed {
                    source: crate::store::JobStoreError::ServiceRunning(_),
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(jobs.get("wf-svc/a").unwrap().status(), JobStatus::Completed);
        assert_eq!(wf.get("wf-svc").unwrap().status(), WorkflowStatus::Failed);
    }

    #[test]
    fn retry_from_step_rejects_non_failed_workflow() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-11")).unwrap();
        wf.start("wf-11", &jobs).unwrap();

        let err = wf.retry_from_step("wf-11", "a", &jobs).unwrap_err();
        assert!(matches!(
            err,
            WorkflowError::NotFailed(_, WorkflowStatus::Running)
        ));
    }

    #[test]
    fn retry_from_step_unknown_step_errors() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-12")).unwrap();
        wf.start("wf-12", &jobs).unwrap();
        jobs.mark_lost("wf-12/a", "x").unwrap();
        wf.on_job_completed("wf-12/a", JobStatus::Lost, &jobs);

        let err = wf
            .retry_from_step("wf-12", "nonexistent", &jobs)
            .unwrap_err();
        assert!(matches!(err, WorkflowError::StepNotFound(_)));
    }

    #[test]
    fn retry_of_a_step_its_dependency_rules_out_is_refused_and_changes_nothing() {
        use DependencyCondition::{OnFailure, OnSuccess};
        for (condition, end, after) in [
            (OnSuccess, JobStatus::Failed, JobStatus::Skipped),
            (OnFailure, JobStatus::Completed, JobStatus::Skipped),
        ] {
            let (_dir, wf, jobs, _sub) = start_watched(vec![
                WorkflowJob::new("a"),
                step("b", &["a"], condition),
                WorkflowJob::new("other"),
            ]);
            finish(&wf, &jobs, "wf-u/a", end);
            finish(&wf, &jobs, "wf-u/other", JobStatus::Failed);
            let before = wf.get("wf-u").unwrap();
            assert_eq!(before.status(), WorkflowStatus::Failed);

            let err = wf.retry_from_step("wf-u", "b", &jobs).unwrap_err();

            assert!(
                matches!(
                    &err,
                    WorkflowError::StepCannotRun { step, dependency, status }
                        if step == "b" && dependency == "a" && *status == end
                ),
                "{err:?}"
            );
            assert_eq!(wf.get("wf-u").unwrap(), before);
            for (id, status) in [("a", end), ("b", after), ("other", JobStatus::Failed)] {
                let got = jobs.get(&format!("wf-u/{id}")).unwrap().status();
                assert_eq!(got, status, "{condition:?}: {id}");
            }
        }
    }

    #[test]
    fn retry_skips_the_steps_a_failed_dependency_outside_it_rules_out() {
        for end in [JobStatus::Failed, JobStatus::Timeout] {
            let (_dir, wf, jobs, _sub) = start_watched(vec![
                WorkflowJob::new("a"),
                WorkflowJob::new("b"),
                // Listed before "c", which it is stranded by.
                step("e", &["d"], DependencyCondition::OnSuccess),
                step("c", &["a", "b"], DependencyCondition::OnSuccess),
                step("d", &["c"], DependencyCondition::OnSuccess),
            ]);
            finish(&wf, &jobs, "wf-u/a", end);
            finish(&wf, &jobs, "wf-u/b", JobStatus::Failed);
            assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Failed);

            wf.retry_from_step("wf-u", "b", &jobs).unwrap();

            for id in ["wf-u/c", "wf-u/d", "wf-u/e"] {
                let got = jobs.get(id).unwrap().status();
                assert_eq!(got, JobStatus::Skipped, "{end:?}: {id}");
            }
            assert_eq!(jobs.get("wf-u/b").unwrap().status(), JobStatus::Pending);
            assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Running);

            finish(&wf, &jobs, "wf-u/b", JobStatus::Completed);
            assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Failed);
        }
    }

    #[test]
    fn retry_with_both_dependencies_satisfied_runs_to_completed() {
        let (_dir, wf, jobs, _sub) = start_watched(vec![
            WorkflowJob::new("a"),
            WorkflowJob::new("b"),
            step("c", &["a", "b"], DependencyCondition::OnSuccess),
        ]);
        finish(&wf, &jobs, "wf-u/a", JobStatus::Completed);
        finish(&wf, &jobs, "wf-u/b", JobStatus::Completed);
        finish(&wf, &jobs, "wf-u/c", JobStatus::Failed);
        assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Failed);

        wf.retry_from_step("wf-u", "c", &jobs).unwrap();

        assert_eq!(wf.eligible_jobs("wf-u", &jobs), vec!["wf-u/c"]);
        finish(&wf, &jobs, "wf-u/c", JobStatus::Completed);
        assert_eq!(wf.get("wf-u").unwrap().status(), WorkflowStatus::Completed);
    }

    // ── reads ────────────────────────────────────────────────────────

    #[test]
    fn running_workflow_ids_only_includes_running() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-13")).unwrap();
        wf.submit(linear_workflow("wf-14")).unwrap();
        wf.start("wf-13", &jobs).unwrap();

        assert_eq!(wf.running_workflow_ids(), vec!["wf-13".to_string()]);
    }

    #[test]
    fn list_returns_all_workflows() {
        let (_dir, wf, _jobs) = open_temp();
        wf.submit(linear_workflow("wf-15")).unwrap();
        wf.submit(linear_workflow("wf-16")).unwrap();
        assert_eq!(wf.list().len(), 2);
    }

    // ── shares ───────────────────────────────────────────────────────

    #[test]
    fn update_shares_replaces_list_and_persists() {
        use helion_authz::{Action, Share};
        let (_dir, wf, _jobs) = open_temp();
        wf.submit(linear_workflow("wf-shares")).unwrap();

        let shares = vec![Share {
            grantee: "group:ml-team".to_string(),
            actions: vec![Action::Read, Action::Cancel],
            granted_by: "user:owner-1".to_string(),
            granted_at: std::time::SystemTime::now(),
        }];
        wf.update_shares("wf-shares", &shares).unwrap();

        let got = wf.get("wf-shares").unwrap();
        assert_eq!(got.shares().len(), 1);
        assert_eq!(got.shares()[0].grantee, "group:ml-team");
    }

    #[test]
    fn update_shares_empty_revokes_all() {
        use helion_authz::{Action, Share};
        let (_dir, wf, _jobs) = open_temp();
        wf.submit(linear_workflow("wf-revoke")).unwrap();
        wf.update_shares(
            "wf-revoke",
            &[Share {
                grantee: "user:bob".to_string(),
                actions: vec![Action::Read],
                granted_by: "user:owner-1".to_string(),
                granted_at: std::time::SystemTime::now(),
            }],
        )
        .unwrap();

        wf.update_shares("wf-revoke", &[]).unwrap();
        assert!(wf.get("wf-revoke").unwrap().shares().is_empty());
    }

    #[test]
    fn update_shares_unknown_workflow_errors() {
        let (_dir, wf, _jobs) = open_temp();
        let err = wf.update_shares("nope", &[]).unwrap_err();
        assert!(matches!(err, WorkflowError::NotFound(_)));
    }

    // ── event bus publishing (#111) ─────────────────────────────────

    #[tokio::test]
    async fn on_job_completed_publishes_workflow_completed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe(["workflow.*"]);
        let wf = WorkflowStore::open(dir.path().join("wf-db"))
            .unwrap()
            .with_event_bus(bus);
        let jobs = JobStore::open(dir.path().join("job-db")).unwrap();

        wf.submit(linear_workflow("wf-evt")).unwrap();
        wf.start("wf-evt", &jobs).unwrap();

        for id in ["wf-evt/a", "wf-evt/b"] {
            jobs.transition(id, JobStatus::Dispatching, Default::default())
                .unwrap();
            jobs.transition(id, JobStatus::Running, Default::default())
                .unwrap();
            jobs.transition(id, JobStatus::Completed, Default::default())
                .unwrap();
            wf.on_job_completed(id, JobStatus::Completed, &jobs);
        }

        let evt = sub.recv().await.expect("expected workflow.completed");
        assert_eq!(evt.topic, "workflow.completed");
        assert_eq!(evt.data["workflow_id"], "wf-evt");
        assert_eq!(evt.data["job_count"], 2);
        assert_eq!(evt.data["success_count"], 2);
    }

    #[tokio::test]
    async fn on_job_completed_publishes_workflow_failed_with_attribution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bus = helion_events::EventBus::new(0);
        let mut sub = bus.subscribe(["workflow.*"]);
        let wf = WorkflowStore::open(dir.path().join("wf-db"))
            .unwrap()
            .with_event_bus(bus);
        let jobs = JobStore::open(dir.path().join("job-db")).unwrap();

        wf.submit(linear_workflow("wf-evt-fail")).unwrap();
        wf.start("wf-evt-fail", &jobs).unwrap();

        jobs.transition("wf-evt-fail/a", JobStatus::Dispatching, Default::default())
            .unwrap();
        jobs.transition(
            "wf-evt-fail/a",
            JobStatus::Failed,
            crate::store::TransitionOptions {
                err_msg: Some("boom".into()),
                ..Default::default()
            },
        )
        .unwrap();
        wf.on_job_completed("wf-evt-fail/a", JobStatus::Failed, &jobs);

        let evt = sub.recv().await.expect("expected workflow.failed");
        assert_eq!(evt.topic, "workflow.failed");
        assert_eq!(evt.data["workflow_id"], "wf-evt-fail");
        assert_eq!(evt.data["failed_job"], "a");
    }

    #[test]
    fn no_event_bus_attached_does_not_panic() {
        let (_dir, wf, jobs) = open_temp();
        wf.submit(linear_workflow("wf-no-bus")).unwrap();
        wf.start("wf-no-bus", &jobs).unwrap();
        for id in ["wf-no-bus/a", "wf-no-bus/b"] {
            jobs.transition(id, JobStatus::Dispatching, Default::default())
                .unwrap();
            jobs.transition(id, JobStatus::Running, Default::default())
                .unwrap();
            jobs.transition(id, JobStatus::Completed, Default::default())
                .unwrap();
            wf.on_job_completed(id, JobStatus::Completed, &jobs);
        }
        assert_eq!(
            wf.get("wf-no-bus").unwrap().status(),
            WorkflowStatus::Completed
        );
    }

    // ── restore / persistence round trip ────────────────────────────

    #[test]
    fn restore_repopulates_index_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wf_path = dir.path().join("wf-db");
        let job_path = dir.path().join("job-db");

        {
            let wf = WorkflowStore::open(&wf_path).unwrap();
            let jobs = JobStore::open(&job_path).unwrap();
            wf.submit(linear_workflow("wf-restore")).unwrap();
            wf.start("wf-restore", &jobs).unwrap();
        }

        let wf = WorkflowStore::open(&wf_path).unwrap();
        assert!(wf.list().is_empty());
        wf.restore().unwrap();

        let got = wf.get("wf-restore").unwrap();
        assert_eq!(got.status(), WorkflowStatus::Running);
        assert_eq!(got.jobs[0].job_id.as_deref(), Some("wf-restore/a"));
    }

    // ── rewrap_all (feature 30, #149) ────────────────────────────────

    fn keyring_v1() -> Arc<helion_secretstore::KeyRing> {
        Arc::new(
            helion_secretstore::KeyRing::new(
                std::num::NonZeroU32::new(1).unwrap(),
                &[7u8; helion_secretstore::KEK_SIZE],
            )
            .unwrap(),
        )
    }

    fn workflow_with_secret(id: &str) -> Workflow {
        let mut env = HashMap::new();
        env.insert("TOKEN".to_string(), "s3cr3t".to_string());
        let spec = crate::record::JobSpec {
            env,
            secret_keys: vec!["TOKEN".to_string()],
            ..Default::default()
        };
        Workflow::new(
            id,
            "name",
            "owner",
            50,
            vec![crate::workflow::WorkflowJob::new("child").with_spec(spec)],
        )
    }

    #[test]
    fn rewrap_all_with_no_keyring_is_noop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wf = WorkflowStore::open(dir.path().join("wf-db")).unwrap();
        wf.submit(workflow_with_secret("wf-a")).unwrap();
        assert_eq!(wf.rewrap_all().unwrap(), (0, 0));
    }

    #[test]
    fn rewrap_all_advances_stale_envelopes_to_the_active_kek() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ring = keyring_v1();
        let wf_path = dir.path().join("wf-db");

        {
            let wf = WorkflowStore::open(&wf_path)
                .unwrap()
                .with_keyring(Some(ring.clone()));
            wf.submit(workflow_with_secret("wf-secret")).unwrap();

            let v2 = std::num::NonZeroU32::new(2).unwrap();
            ring.add_kek(v2, &[9u8; helion_secretstore::KEK_SIZE])
                .unwrap();
            ring.set_active(v2).unwrap();

            let (rewrapped, scanned) = wf.rewrap_all().unwrap();
            assert_eq!(rewrapped, 1);
            assert_eq!(scanned, 1);
            assert_eq!(wf.rewrap_all().unwrap(), (0, 0));
        }

        let wf = WorkflowStore::open(&wf_path)
            .unwrap()
            .with_keyring(Some(ring));
        wf.restore().unwrap();
        assert_eq!(
            wf.get("wf-secret").unwrap().jobs[0]
                .spec
                .as_ref()
                .unwrap()
                .env
                .get("TOKEN"),
            Some(&"s3cr3t".to_string())
        );
    }

    // ── `from` references at submit (#231) ───────────────────────────

    fn binding(name: &str, from: Option<&str>) -> crate::record::ArtifactBindingRecord {
        crate::record::ArtifactBindingRecord {
            name: name.to_string(),
            from: from.map(str::to_string),
            ..Default::default()
        }
    }

    /// `a` declares output `OUT`; `b` takes one input from `from`, and
    /// depends on `a` when `b_depends_on_a`.
    fn from_workflow(from: &str, b_depends_on_a: bool) -> Workflow {
        let a = WorkflowJob::new("a").with_spec(crate::record::JobSpec {
            outputs: vec![binding("OUT", None)],
            ..Default::default()
        });
        let mut b = WorkflowJob::new("b").with_spec(crate::record::JobSpec {
            inputs: vec![binding("IN", Some(from))],
            ..Default::default()
        });
        if b_depends_on_a {
            b = b.depends_on(["a"]);
        }
        Workflow::new("wf-from", "x", "owner", 50, vec![a, b])
    }

    fn assert_invalid_dag(w: Workflow) {
        let (_dir, wf, _jobs) = open_temp();
        let got = wf.submit(w);
        assert!(
            matches!(got, Err(WorkflowError::InvalidDag(_, _))),
            "got {got:?}"
        );
    }

    #[test]
    fn submit_accepts_from_an_ancestor_output() {
        let (_dir, wf, _jobs) = open_temp();
        wf.submit(from_workflow("a.OUT", true)).unwrap();
    }

    #[test]
    fn submit_rejects_from_a_non_ancestor() {
        assert_invalid_dag(from_workflow("a.OUT", false));
    }

    #[test]
    fn submit_rejects_from_an_undeclared_output() {
        assert_invalid_dag(from_workflow("a.OTHER", true));
    }

    #[test]
    fn submit_rejects_from_an_unknown_job() {
        assert_invalid_dag(from_workflow("ghost.OUT", true));
    }
}
