//! Pull-based cluster collector. Mirrors `internal/metrics/prometheus.go`'s
//! `Collector`.
//!
//! All values are computed fresh on each scrape from the live state behind
//! [`JobCounter`]/[`NodeCounter`]/[`DurationSource`] — no background task,
//! same as the Go side.

use crate::provider::{GpuUsageSource, JobCounter, JobStatusKind, NodeCounter};
use prometheus::core::{Collector, Desc};
use prometheus::proto::MetricFamily;
use prometheus::{CounterVec, GaugeVec, Histogram, HistogramOpts, HistogramVec, IntGauge, Opts};
use std::sync::Arc;

/// One terminal job's reported usage. A `None` field was not reported (no
/// cgroup v2, old agent, old record) and adds no observation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JobUsageSample {
    /// The job's priority as stored (0 means the default, 50).
    pub priority: u32,
    pub peak_memory_bytes: Option<u64>,
    pub cpu_time_seconds: Option<f64>,
}

/// Usage of all terminal jobs that reported any. A trait for the same
/// reason as [`DurationSource`].
pub trait UsageSource: Sync + Send {
    fn terminal_job_usage(&self) -> Vec<JobUsageSample>;
}

/// Priority tier label for the usage histograms. Bounded to three values so
/// the families carry no job or node ID. The split is an inference from the
/// default priority 50 (`effective_priority`) and the 0-100 range, not an
/// owner-stated tiering: 0 (default 50) and 50..=79 are "normal", 1..=49
/// "low", 80 and up "high".
pub fn priority_tier(priority: u32) -> &'static str {
    match priority {
        0 => "normal",
        1..=49 => "low",
        50..=79 => "normal",
        _ => "high",
    }
}

/// Upper bounds in bytes for `helion_job_peak_memory_bytes`: 16 MiB doubling
/// to 64 GiB.
pub const MEMORY_BUCKETS: &[f64] = &[
    16_777_216.0,
    33_554_432.0,
    67_108_864.0,
    134_217_728.0,
    268_435_456.0,
    536_870_912.0,
    1_073_741_824.0,
    2_147_483_648.0,
    4_294_967_296.0,
    8_589_934_592.0,
    17_179_869_184.0,
    34_359_738_368.0,
    68_719_476_736.0,
];

/// Upper bounds in seconds for `helion_job_cpu_seconds`.
pub const CPU_BUCKETS: &[f64] = &[
    0.01, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0, 1800.0, 7200.0,
];

/// Elapsed durations (seconds) of all terminal jobs. See [`JobCounter`]
/// for why this is a trait rather than a concrete dependency.
pub trait DurationSource: Sync + Send {
    fn terminal_job_durations(&self) -> Vec<f64>;
}

/// Dataset/model counts. Optional on [`ClusterCollector`] — a `None`
/// means "registry not enabled on this coordinator," mirroring the Go
/// side's nil-counter convention (`helion-registry` doesn't exist yet as
/// of this crate landing).
pub trait RegistryCounter: Sync + Send {
    fn count_datasets(&self) -> usize;
    fn count_models(&self) -> usize;
}

/// Live inference-service endpoint count (feature 17). Optional, same
/// nil-means-disabled convention as [`RegistryCounter`].
pub trait ServiceCounter: Sync + Send {
    fn count(&self) -> usize;
}

/// Counts of job statuses [`JobStatusKind`] doesn't cover (TIMEOUT, LOST,
/// CANCELLED, SKIPPED, RETRYING, SCHEDULED), keyed by the same uppercase
/// strings the Go side used. A trait (rather than a closure type) so it
/// can be held behind `Arc` alongside the other collector inputs, all of
/// which need `'static` to satisfy `prometheus::core::Collector: Sync +
/// Send` for registry registration.
pub trait ExtraJobStatusCounts: Sync + Send {
    fn count(&self, status: &str) -> usize;
}

const TERMINAL_STATUSES: &[(&str, JobStatusKind)] = &[
    ("COMPLETED", JobStatusKind::Completed),
    ("FAILED", JobStatusKind::Failed),
];

/// Implements `prometheus::core::Collector` for Helion cluster metrics.
/// Construct once, register on a [`prometheus::Registry`]; values are
/// recomputed on every scrape.
pub struct ClusterCollector {
    jobs: Arc<dyn JobCounter>,
    extra_job_status_counts: Arc<dyn ExtraJobStatusCounts>,
    nodes: Arc<dyn NodeCounter>,
    durations: Option<Arc<dyn DurationSource>>,
    registry: Option<Arc<dyn RegistryCounter>>,
    services: Option<Arc<dyn ServiceCounter>>,
    gpu_usage: Option<Arc<dyn GpuUsageSource>>,
    usage: Option<Arc<dyn UsageSource>>,
    descs: Vec<Desc>,
}

/// Upper bounds for `helion_job_duration_seconds`. Matches the Go side's
/// `buckets`.
pub const DURATION_BUCKETS: &[f64] = &[0.01, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 300.0];

impl ClusterCollector {
    pub fn new(
        jobs: Arc<dyn JobCounter>,
        extra_job_status_counts: Arc<dyn ExtraJobStatusCounts>,
        nodes: Arc<dyn NodeCounter>,
    ) -> Self {
        let descs = vec![
            Desc::new(
                "helion_jobs_total".into(),
                "Total number of terminal jobs by status.".into(),
                vec!["status".into()],
                Default::default(),
            ),
            Desc::new(
                "helion_running_jobs".into(),
                "Number of jobs currently running.".into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_pending_jobs".into(),
                "Number of jobs currently pending.".into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_healthy_nodes".into(),
                "Number of healthy node agents.".into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_total_nodes".into(),
                "Total number of registered node agents.".into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_job_duration_seconds".into(),
                "Histogram of completed/failed job durations in seconds.".into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_retrying_jobs".into(),
                "Number of jobs currently in retrying state.".into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_scheduled_jobs".into(),
                "Number of jobs currently in scheduled state.".into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_datasets_total".into(),
                "Number of datasets currently registered in the registry.".into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_models_total".into(),
                "Number of models currently registered in the registry.".into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_services_total".into(),
                "Number of live inference-service endpoints currently tracked by the coordinator."
                    .into(),
                vec![],
                Default::default(),
            ),
            Desc::new(
                "helion_node_gpus_in_use".into(),
                "Whole GPUs currently claimed by running jobs on this node, per last heartbeat."
                    .into(),
                vec!["node_id".into()],
                Default::default(),
            ),
            Desc::new(
                "helion_job_peak_memory_bytes".into(),
                "Histogram of peak memory in bytes of terminal jobs, by priority tier.".into(),
                vec!["priority_tier".into()],
                Default::default(),
            ),
            Desc::new(
                "helion_job_cpu_seconds".into(),
                "Histogram of CPU seconds used by terminal jobs, by priority tier.".into(),
                vec!["priority_tier".into()],
                Default::default(),
            ),
        ]
        .into_iter()
        .map(|d| d.expect("static collector descriptors are well-formed"))
        .collect();

        Self {
            jobs,
            extra_job_status_counts,
            nodes,
            durations: None,
            registry: None,
            services: None,
            gpu_usage: None,
            usage: None,
            descs,
        }
    }

    pub fn with_usage_source(mut self, source: Arc<dyn UsageSource>) -> Self {
        self.usage = Some(source);
        self
    }

    pub fn with_duration_source(mut self, source: Arc<dyn DurationSource>) -> Self {
        self.durations = Some(source);
        self
    }

    pub fn with_registry_counter(mut self, counter: Arc<dyn RegistryCounter>) -> Self {
        self.registry = Some(counter);
        self
    }

    pub fn with_service_counter(mut self, counter: Arc<dyn ServiceCounter>) -> Self {
        self.services = Some(counter);
        self
    }

    pub fn with_gpu_usage_source(mut self, source: Arc<dyn GpuUsageSource>) -> Self {
        self.gpu_usage = Some(source);
        self
    }
}

impl Collector for ClusterCollector {
    fn desc(&self) -> Vec<&Desc> {
        self.descs.iter().collect()
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let mut out = Vec::new();

        let jobs_total = CounterVec::new(
            Opts::new(
                "helion_jobs_total",
                "Total number of terminal jobs by status.",
            ),
            &["status"],
        )
        .expect("static opts are well-formed");
        for (status, kind) in TERMINAL_STATUSES {
            let n = self.jobs.count_by_status(*kind);
            jobs_total.with_label_values(&[status]).inc_by(n as f64);
        }
        for status in ["TIMEOUT", "LOST", "CANCELLED", "SKIPPED"] {
            let n = self.extra_job_status_counts.count(status);
            jobs_total.with_label_values(&[status]).inc_by(n as f64);
        }
        out.extend(jobs_total.collect());

        let running = IntGauge::new("helion_running_jobs", "Number of jobs currently running.")
            .expect("static opts are well-formed");
        running.set(self.jobs.count_by_status(JobStatusKind::Running) as i64);
        out.extend(running.collect());

        let pending = IntGauge::new("helion_pending_jobs", "Number of jobs currently pending.")
            .expect("static opts are well-formed");
        pending.set(self.jobs.count_by_status(JobStatusKind::Pending) as i64);
        out.extend(pending.collect());

        let retrying = IntGauge::new(
            "helion_retrying_jobs",
            "Number of jobs currently in retrying state.",
        )
        .expect("static opts are well-formed");
        retrying.set(self.extra_job_status_counts.count("RETRYING") as i64);
        out.extend(retrying.collect());

        let scheduled = IntGauge::new(
            "helion_scheduled_jobs",
            "Number of jobs currently in scheduled state.",
        )
        .expect("static opts are well-formed");
        scheduled.set(self.extra_job_status_counts.count("SCHEDULED") as i64);
        out.extend(scheduled.collect());

        let healthy_nodes = IntGauge::new("helion_healthy_nodes", "Number of healthy node agents.")
            .expect("static opts are well-formed");
        healthy_nodes.set(self.nodes.count_healthy() as i64);
        out.extend(healthy_nodes.collect());

        let total_nodes = IntGauge::new(
            "helion_total_nodes",
            "Total number of registered node agents.",
        )
        .expect("static opts are well-formed");
        total_nodes.set(self.nodes.count_total() as i64);
        out.extend(total_nodes.collect());

        if let Some(durations) = &self.durations {
            let durs = durations.terminal_job_durations();
            if !durs.is_empty() {
                let hist = Histogram::with_opts(
                    HistogramOpts::new(
                        "helion_job_duration_seconds",
                        "Histogram of completed/failed job durations in seconds.",
                    )
                    .buckets(DURATION_BUCKETS.to_vec()),
                )
                .expect("static opts are well-formed");
                for d in durs {
                    hist.observe(d);
                }
                out.extend(hist.collect());
            }
        }

        if let Some(registry) = &self.registry {
            let datasets = IntGauge::new(
                "helion_datasets_total",
                "Number of datasets currently registered in the registry.",
            )
            .expect("static opts are well-formed");
            datasets.set(registry.count_datasets() as i64);
            out.extend(datasets.collect());

            let models = IntGauge::new(
                "helion_models_total",
                "Number of models currently registered in the registry.",
            )
            .expect("static opts are well-formed");
            models.set(registry.count_models() as i64);
            out.extend(models.collect());
        }

        if let Some(services) = &self.services {
            let services_total = IntGauge::new(
                "helion_services_total",
                "Number of live inference-service endpoints currently tracked by the coordinator.",
            )
            .expect("static opts are well-formed");
            services_total.set(services.count() as i64);
            out.extend(services_total.collect());
        }

        if let Some(gpu_usage) = &self.gpu_usage {
            let gpus_in_use = GaugeVec::new(
                Opts::new(
                    "helion_node_gpus_in_use",
                    "Whole GPUs currently claimed by running jobs on this node, per last heartbeat.",
                ),
                &["node_id"],
            )
            .expect("static opts are well-formed");
            for (node_id, in_use, _total) in gpu_usage.gpu_usage_by_node() {
                gpus_in_use
                    .with_label_values(&[&node_id])
                    .set(in_use as f64);
            }
            out.extend(gpus_in_use.collect());
        }

        if let Some(usage) = &self.usage {
            // One label only: no job or node ID, so cardinality is bounded
            // by the three tiers.
            let memory = HistogramVec::new(
                HistogramOpts::new(
                    "helion_job_peak_memory_bytes",
                    "Histogram of peak memory in bytes of terminal jobs, by priority tier.",
                )
                .buckets(MEMORY_BUCKETS.to_vec()),
                &["priority_tier"],
            )
            .expect("static opts are well-formed");
            let cpu = HistogramVec::new(
                HistogramOpts::new(
                    "helion_job_cpu_seconds",
                    "Histogram of CPU seconds used by terminal jobs, by priority tier.",
                )
                .buckets(CPU_BUCKETS.to_vec()),
                &["priority_tier"],
            )
            .expect("static opts are well-formed");
            for s in usage.terminal_job_usage() {
                let tier = priority_tier(s.priority);
                if let Some(bytes) = s.peak_memory_bytes {
                    memory.with_label_values(&[tier]).observe(bytes as f64);
                }
                if let Some(secs) = s.cpu_time_seconds {
                    cpu.with_label_values(&[tier]).observe(secs);
                }
            }
            out.extend(memory.collect());
            out.extend(cpu.collect());
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::Registry;
    use std::collections::HashMap;

    struct MockJobs(HashMap<JobStatusKind, usize>, usize);
    impl JobCounter for MockJobs {
        fn count_by_status(&self, status: JobStatusKind) -> usize {
            *self.0.get(&status).unwrap_or(&0)
        }
        fn count_total(&self) -> usize {
            self.1
        }
    }

    struct MockNodes {
        total: usize,
        healthy: usize,
    }
    impl NodeCounter for MockNodes {
        fn count_total(&self) -> usize {
            self.total
        }
        fn count_healthy(&self) -> usize {
            self.healthy
        }
    }

    struct MockDurations(Vec<f64>);
    impl DurationSource for MockDurations {
        fn terminal_job_durations(&self) -> Vec<f64> {
            self.0.clone()
        }
    }

    struct MockExtra(HashMap<&'static str, usize>);
    impl ExtraJobStatusCounts for MockExtra {
        fn count(&self, status: &str) -> usize {
            *self.0.get(status).unwrap_or(&0)
        }
    }

    struct MockGpuUsage(Vec<(String, u32, u32)>);
    impl GpuUsageSource for MockGpuUsage {
        fn gpu_usage_by_node(&self) -> Vec<(String, u32, u32)> {
            self.0.clone()
        }
    }

    #[test]
    fn collect_emits_base_gauges_and_counters() {
        let jobs = Arc::new(MockJobs(
            HashMap::from([
                (JobStatusKind::Running, 3),
                (JobStatusKind::Pending, 1),
                (JobStatusKind::Completed, 10),
                (JobStatusKind::Failed, 2),
            ]),
            16,
        ));
        let nodes = Arc::new(MockNodes {
            total: 5,
            healthy: 4,
        });
        let extra = Arc::new(MockExtra(HashMap::from([("TIMEOUT", 1)])));
        let collector = ClusterCollector::new(jobs, extra, nodes);

        let registry = Registry::new();
        registry.register(Box::new(collector)).unwrap();
        let families = registry.gather();
        let names: Vec<&str> = families.iter().map(|f| f.name()).collect();

        assert!(names.contains(&"helion_jobs_total"));
        assert!(names.contains(&"helion_running_jobs"));
        assert!(names.contains(&"helion_healthy_nodes"));
        // Optional metrics are omitted entirely when their source isn't wired.
        assert!(!names.contains(&"helion_job_duration_seconds"));
        assert!(!names.contains(&"helion_datasets_total"));
        assert!(!names.contains(&"helion_node_gpus_in_use"));
    }

    #[test]
    fn collect_includes_per_node_gpu_gauge_when_wired() {
        let jobs = Arc::new(MockJobs(HashMap::new(), 0));
        let nodes = Arc::new(MockNodes {
            total: 0,
            healthy: 0,
        });
        let extra = Arc::new(MockExtra(HashMap::new()));
        let gpu_usage = Arc::new(MockGpuUsage(vec![
            ("node-1".to_string(), 2, 4),
            ("node-2".to_string(), 0, 0),
        ]));
        let collector = ClusterCollector::new(jobs, extra, nodes).with_gpu_usage_source(gpu_usage);

        let registry = Registry::new();
        registry.register(Box::new(collector)).unwrap();
        let families = registry.gather();
        let gauge = families
            .iter()
            .find(|f| f.name() == "helion_node_gpus_in_use")
            .expect("gauge present");
        let node_1 = gauge
            .get_metric()
            .iter()
            .find(|m| m.get_label().iter().any(|l| l.value() == "node-1"))
            .expect("node-1 series present");
        assert_eq!(node_1.get_gauge().value(), 2.0);
    }

    #[test]
    fn collect_includes_duration_histogram_when_wired() {
        let jobs = Arc::new(MockJobs(HashMap::new(), 0));
        let nodes = Arc::new(MockNodes {
            total: 0,
            healthy: 0,
        });
        let extra = Arc::new(MockExtra(HashMap::new()));
        let durations = Arc::new(MockDurations(vec![0.2, 1.5, 12.0]));
        let collector = ClusterCollector::new(jobs, extra, nodes).with_duration_source(durations);

        let registry = Registry::new();
        registry.register(Box::new(collector)).unwrap();
        let families = registry.gather();
        let hist = families
            .iter()
            .find(|f| f.name() == "helion_job_duration_seconds")
            .expect("histogram present");
        assert_eq!(hist.get_metric()[0].get_histogram().get_sample_count(), 3);
    }
}
