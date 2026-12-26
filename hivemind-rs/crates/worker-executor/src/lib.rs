pub mod attempt_stop_fence;
pub mod benchmark;
pub mod cas_gc;
pub mod chunk_transport;
pub mod control_api;
pub mod device_auth;
pub mod executor;
pub mod grpc_server;
pub mod hardware_probe;
pub mod hcode_cache;
pub mod hcode_p2p;
pub mod idle;
pub mod maintenance;
mod memory_limit;
pub mod nodepool_client;
pub mod os_keyring;
pub mod output_agent;
pub mod resource_monitor;
pub mod resource_policy;
pub mod resource_settings;
pub mod runtime_admission;
pub mod sandbox;
pub mod sharing;

use anyhow::Result;
use attempt_stop_fence::AttemptStopFenceStore;
use hivemind_auth::worker_execution::WORKER_EXECUTION_TOKEN_LEEWAY_SECONDS;
use hivemind_config::HivemindConfig;
use hivemind_models::{Task, WorkerCapabilityReport};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopTaskOutcome {
    StopRequested,
    AlreadyStopping,
    StoppedBeforeStart,
    StopConfirmationUnavailable,
    NotRunning,
}

#[derive(Debug, thiserror::Error)]
#[error("Worker is not accepting new tasks under its sharing settings")]
pub(crate) struct SharingUnavailable;

#[derive(Debug, thiserror::Error)]
#[error("Worker reached its maximum concurrent task limit ({limit})")]
pub struct ConcurrencyLimitReached {
    pub limit: usize,
    pub active: usize,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "Worker has insufficient {resource}: required {required_mb} MiB, available {available_mb} MiB"
)]
pub struct InsufficientMemoryOrVram {
    pub resource: &'static str,
    pub required_mb: u64,
    pub available_mb: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ActiveTaskKey {
    task_id: String,
    attempt_id: String,
}

impl ActiveTaskKey {
    fn new(task_id: &str, attempt_id: &str) -> Self {
        Self {
            task_id: task_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
        }
    }
}

fn worker_stop_fence_expiry(token_expiry: usize) -> i64 {
    i64::try_from(token_expiry)
        .unwrap_or(i64::MAX)
        .saturating_add(i64::try_from(WORKER_EXECUTION_TOKEN_LEEWAY_SECONDS).unwrap_or(i64::MAX))
}

struct ActiveTaskEntry {
    cancellation_tx: watch::Sender<bool>,
    stop_requested: bool,
    result_rx: watch::Receiver<Option<TaskResultMessage>>,
}

#[derive(Default)]
struct ActiveTaskRegistry {
    running: HashMap<ActiveTaskKey, ActiveTaskEntry>,
    stopped: HashMap<ActiveTaskKey, i64>,
}

type ActiveTaskMap = Arc<Mutex<ActiveTaskRegistry>>;
type TaskResultMessage = Result<TaskResult, String>;
type TaskRunnerFuture = Pin<Box<dyn Future<Output = Result<TaskResult>> + Send>>;
type TaskRunner = dyn Fn(Task, watch::Receiver<bool>, bool, ExecutionAttemptContext) -> TaskRunnerFuture
    + Send
    + Sync;

const RESOURCE_SAMPLE_REFRESH_INTERVAL: chrono::Duration = chrono::Duration::seconds(10);
/// How long a probe that starts a process (fullscreen, temperatures) is reused.
const RESOURCE_PROBE_TTL_SECS: u64 = 10;

/// The readings a new executor starts with. This crate's own unit tests start from calm readings, so
/// their outcome does not depend on the machine they run on. Everywhere else the machine's readings
/// are used until a test sets its own.
fn initial_host_readings() -> Option<resource_policy::HostTelemetrySample> {
    cfg!(test).then(WorkerExecutor::calm_host_readings)
}

#[derive(Debug, Clone)]
pub struct ResourceSample {
    pub resources: SystemResources,
    pub sampled_at: chrono::DateTime<chrono::Utc>,
}

fn resource_sample_is_fresh(
    sampled_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    sampled_at <= now && now.signed_duration_since(sampled_at) <= RESOURCE_SAMPLE_REFRESH_INTERVAL
}

#[derive(Debug, Clone, Default)]
pub struct ExecutionAttemptContext {
    pub worker_id: Option<String>,
    pub transfer_generation: Option<i64>,
    pub hcode_artifact_access: Option<HcodeArtifactAccess>,
}

#[derive(Clone)]
pub struct HcodeArtifactAccess {
    pub token: String,
    pub authority: Arc<dyn grpc_server::TransferLeaseAuthority>,
    /// Set for p2p tasks. Chunks then come only from authorized peer sources.
    pub p2p: Option<P2pAccess>,
}

/// Control plane and peer reader for direct source downloads.
#[derive(Clone)]
pub struct P2pAccess {
    pub control: Arc<dyn hcode_p2p::P2pControlPlane>,
    pub peers: Arc<dyn hcode_p2p::P2pPeerReader>,
    /// Optional verified-chunk cache; see `hcode_cache`.
    pub cache: Option<Arc<hcode_cache::ChunkCache>>,
}

impl std::fmt::Debug for HcodeArtifactAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HcodeArtifactAccess")
            .finish_non_exhaustive()
    }
}

pub struct WorkerExecutor {
    active_tasks: ActiveTaskMap,
    max_concurrent_tasks: usize,
    stop_fences: AttemptStopFenceStore,
    latest_resource_sample: Arc<std::sync::RwLock<Option<ResourceSample>>>,
    resource_refresh_lock: Arc<Mutex<()>>,
    pub benchmark: Arc<benchmark::BenchmarkCoordinator>,
    pub sharing: sharing::SharingController,
    resource_settings: resource_settings::ResourceSettingsStore,
    /// Probes that start a process, reused briefly (see `host_telemetry`).
    resource_probe_cache:
        std::sync::Mutex<resource_monitor::TtlCache<resource_monitor::ProbeSnapshot>>,
    /// Host readings that replace the machine's own (see `set_resource_telemetry_for_test`).
    resource_telemetry_for_test: std::sync::Mutex<Option<resource_policy::HostTelemetrySample>>,
    model_host: std::sync::RwLock<Option<Arc<dyn resource_settings::ModelHostControl>>>,
    task_runner: Arc<TaskRunner>,
    dynamic_capability_report: WorkerCapabilityReport,
    runtime_admission: runtime_admission::WorkerRuntimeAdmission,
}

impl WorkerExecutor {
    pub fn new(config: HivemindConfig) -> Self {
        Self::try_new(config).expect("operator worker configuration must be valid")
    }

    pub fn try_new(config: HivemindConfig) -> Result<Self> {
        let max_concurrent_tasks = config.executor.max_concurrent_tasks.max(1);
        let runner_config = config.clone();
        #[cfg(test)]
        let stop_fences = AttemptStopFenceStore::in_memory();
        #[cfg(not(test))]
        let stop_fences = AttemptStopFenceStore::from_environment_or_default()?;
        let configured_admission = runtime_admission::WorkerRuntimeAdmission::from_environment()?;
        let admission = configured_admission;
        let dynamic_capability_report = admission.public_capability_report();
        let trusted_registration = admission.trusted_registration();
        // ReferenceDirect is a test-only backend. Production workers must never
        // load the Python reference executor from environment configuration.
        let reference_executor = {
            #[cfg(test)]
            {
                executor::reference_executor_from_environment(&admission)
            }
            #[cfg(not(test))]
            {
                None
            }
        };
        let cas_store = executor::cas_store_from_environment();
        if let Some(store) = cas_store.as_ref() {
            if let Err(error) = store.gc_transfer_metadata(
                general_compute_runtime::artifact::TRANSFER_METADATA_RETENTION,
            ) {
                tracing::warn!(error = %error, "general-compute CAS transfer metadata scavenging failed");
            }
        }
        let production_backends = executor::production_backends_from_environment()?;
        let managed_gpu_production_backends =
            executor::managed_gpu_production_backends_from_environment()?;
        let mut maintenance_roots = Vec::new();
        if let Some(backends) = production_backends.as_ref() {
            for backend in backends.registrations() {
                maintenance_roots.push(backend.bundle_root.clone());
                maintenance_roots.push(backend.artifact_root.clone());
            }
        }
        if let Some(backends) = managed_gpu_production_backends.as_ref() {
            for backend in backends.registrations() {
                maintenance_roots.push(backend.bundle_root.clone());
                maintenance_roots.push(backend.artifact_root.clone());
            }
        }
        for root in &maintenance_roots {
            if let Err(error) = maintenance::scavenge_operator_root(root) {
                tracing::warn!(
                    root = %root.display(),
                    error = %error,
                    "worker cleanup maintenance scavenger failed"
                );
            }
        }
        let capability_matrix = if admission.capability_matrix().backends.is_empty() {
            executor::runtime_capability_matrix_from_environment()
        } else {
            Some(Arc::new(admission.capability_matrix()))
        };
        let benchmark = benchmark::BenchmarkCoordinator::new(stop_fences.worker_state_root())?;
        let sharing = sharing::SharingController::new(
            config.worker_sharing.clone(),
            stop_fences.worker_state_root(),
        )?;
        let resource_settings =
            resource_settings::ResourceSettingsStore::load(stop_fences.worker_state_root())?;
        Ok(Self {
            benchmark,
            sharing,
            resource_settings,
            resource_probe_cache: std::sync::Mutex::new(resource_monitor::TtlCache::new(
                std::time::Duration::from_secs(RESOURCE_PROBE_TTL_SECS),
            )),
            resource_telemetry_for_test: std::sync::Mutex::new(initial_host_readings()),
            model_host: std::sync::RwLock::new(None),
            max_concurrent_tasks,
            active_tasks: Arc::new(Mutex::new(ActiveTaskRegistry {
                running: HashMap::new(),
                stopped: stop_fences.fences(),
            })),
            stop_fences,
            latest_resource_sample: Arc::new(std::sync::RwLock::new(None)),
            resource_refresh_lock: Arc::new(Mutex::new(())),
            task_runner: Arc::new(
                move |task, cancellation, _consensus_request, execution_context| {
                    let config = runner_config.clone();
                    let reference_executor = reference_executor.clone();
                    let cas_store = cas_store.clone();
                    let production_backends = production_backends.clone();
                    let managed_gpu_production_backends = managed_gpu_production_backends.clone();
                    let capability_matrix = capability_matrix.clone();
                    let trusted_registration = trusted_registration.clone();
                    Box::pin(async move {
                        if let Some(access) = execution_context.hcode_artifact_access {
                            return executor::run_hcode_artifact_task(task, cancellation, access)
                                .await;
                        }
                        executor::run_task_with_cancel_and_backends_and_trusted_registration_and_managed_gpu_with_context(
                        &task,
                        &config,
                        cancellation,
                        reference_executor,
                        cas_store,
                        production_backends,
                        managed_gpu_production_backends,
                        capability_matrix,
                        Some(trusted_registration),
                    )
                    .await
                    })
                },
            ),
            dynamic_capability_report,
            runtime_admission: admission,
        })
    }

    #[cfg(test)]
    fn new_with_task_runner<F, Fut>(config: HivemindConfig, task_runner: F) -> Self
    where
        F: Fn(Task, watch::Receiver<bool>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TaskResult>> + Send + 'static,
    {
        Self::new_with_task_runner_and_stop_fences(
            config,
            task_runner,
            AttemptStopFenceStore::in_memory(),
        )
    }

    #[cfg(test)]
    fn new_with_task_runner_and_stop_fences<F, Fut>(
        config: HivemindConfig,
        task_runner: F,
        stop_fences: AttemptStopFenceStore,
    ) -> Self
    where
        F: Fn(Task, watch::Receiver<bool>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TaskResult>> + Send + 'static,
    {
        let max_concurrent_tasks = config.executor.max_concurrent_tasks.max(1);
        Self {
            benchmark: benchmark::BenchmarkCoordinator::new(None).expect("test benchmark state"),
            sharing: sharing::SharingController::new(config.worker_sharing, None)
                .expect("test sharing settings"),
            resource_settings: resource_settings::ResourceSettingsStore::load(None)
                .expect("test resource settings"),
            resource_probe_cache: std::sync::Mutex::new(resource_monitor::TtlCache::new(
                std::time::Duration::from_secs(RESOURCE_PROBE_TTL_SECS),
            )),
            resource_telemetry_for_test: std::sync::Mutex::new(initial_host_readings()),
            model_host: std::sync::RwLock::new(None),
            max_concurrent_tasks,
            active_tasks: Arc::new(Mutex::new(ActiveTaskRegistry {
                running: HashMap::new(),
                stopped: stop_fences.fences(),
            })),
            stop_fences,
            latest_resource_sample: Arc::new(std::sync::RwLock::new(None)),
            resource_refresh_lock: Arc::new(Mutex::new(())),
            task_runner: Arc::new(
                move |task, cancellation, _consensus_request, _execution_context| {
                    Box::pin(task_runner(task, cancellation))
                },
            ),
            dynamic_capability_report: WorkerCapabilityReport::public_managed_dsl(),
            runtime_admission: runtime_admission::WorkerRuntimeAdmission::default(),
        }
    }

    /// Configured maximum number of concurrent tasks this Worker will run.
    #[must_use]
    pub fn max_concurrent_tasks(&self) -> usize {
        self.max_concurrent_tasks
    }

    /// Current number of active in-flight tasks on this Worker.
    #[must_use]
    pub fn active_task_count(&self) -> usize {
        self.active_tasks
            .lock()
            .map(|guard| guard.running.len())
            .unwrap_or(0)
    }

    /// Checks whether the host has enough available RAM and VRAM for a workload.
    pub fn check_memory_admission(
        &self,
        required_ram_mb: u64,
        required_vram_mb: u64,
    ) -> std::result::Result<(), InsufficientMemoryOrVram> {
        if required_ram_mb == 0 && required_vram_mb == 0 {
            return Ok(());
        }
        let resources = self.get_system_resources();
        check_resources_against(&resources, required_ram_mb, required_vram_mb)
    }

    pub async fn execute_task(&self, task: &Task) -> Result<TaskResult> {
        self.execute_task_with_attempt(task, "").await
    }

    pub async fn execute_task_with_attempt(
        &self,
        task: &Task,
        attempt_id: &str,
    ) -> Result<TaskResult> {
        self.execute_task_with_attempt_context(
            task,
            attempt_id,
            ExecutionAttemptContext::default(),
            false,
        )
        .await
    }

    pub async fn execute_task_with_attempt_context(
        &self,
        task: &Task,
        attempt_id: &str,
        execution_context: ExecutionAttemptContext,
        consensus_request: bool,
    ) -> Result<TaskResult> {
        self.execute_task_with_attempt_mode(task, attempt_id, consensus_request, execution_context)
            .await
    }

    /// Execute a managed task as a consensus replica. The request contract
    /// selects this route independently of the Worker rollout environment.
    pub async fn execute_task_with_consensus(
        &self,
        task: &Task,
        attempt_id: &str,
    ) -> Result<TaskResult> {
        self.execute_task_with_attempt_context(
            task,
            attempt_id,
            ExecutionAttemptContext::default(),
            true,
        )
        .await
    }

    async fn execute_task_with_attempt_mode(
        &self,
        task: &Task,
        attempt_id: &str,
        consensus_request: bool,
        execution_context: ExecutionAttemptContext,
    ) -> Result<TaskResult> {
        let (cancellation_tx, cancellation_rx) = watch::channel(false);
        let (result_tx, result_rx) = watch::channel(None);
        let active_task_key = ActiveTaskKey::new(&task.task_id, attempt_id);

        let required_ram_mb = u64::try_from(task.req_memory_gb)
            .unwrap_or(0)
            .saturating_mul(1024);
        let required_vram_mb = u64::try_from(task.req_gpu_memory_gb)
            .unwrap_or(0)
            .saturating_mul(1024);
        // Perform memory/VRAM admission before taking the active_tasks lock so we
        // never hold the mutex while refreshing system resource gauges.
        let should_check_memory = {
            let now = chrono::Utc::now().timestamp();
            let guard = self.active_tasks.lock().ok();
            let already_running = guard
                .as_ref()
                .is_some_and(|tasks| tasks.running.contains_key(&active_task_key));
            let already_stopped = guard.as_ref().is_some_and(|tasks| {
                tasks
                    .stopped
                    .get(&active_task_key)
                    .is_some_and(|expires_at| attempt_stop_fence::is_active(*expires_at, now))
            });
            !already_running
                && !already_stopped
                && self.sharing_status().accepts_tasks
                && (required_ram_mb > 0 || required_vram_mb > 0)
        };
        if should_check_memory {
            self.check_memory_admission(required_ram_mb, required_vram_mb)?;
        }

        let existing_result_rx = {
            let mut active_tasks = self
                .active_tasks
                .lock()
                .map_err(|_| anyhow::anyhow!("active task registry is unavailable"))?;
            let now = chrono::Utc::now().timestamp();
            active_tasks
                .stopped
                .retain(|_, expires_at| attempt_stop_fence::is_active(*expires_at, now));
            if active_tasks.stopped.contains_key(&active_task_key) {
                anyhow::bail!("task attempt was stopped before execution");
            }
            if let Some(active_task) = active_tasks.running.get(&active_task_key) {
                Some(active_task.result_rx.clone())
            } else {
                // Recheck at the admission boundary: an RPC may have awaited
                // authorization since its first sharing check. Existing attempts
                // still join above, and a later mode change never cancels them.
                let sharing = self.sharing_status();
                if !sharing.accepts_tasks {
                    return Err(SharingUnavailable.into());
                }
                // A warm computer takes half as many tasks at once, so it can cool down
                // before it reaches the pause temperature.
                let limit = if sharing.throttle_reason.is_some() {
                    (self.max_concurrent_tasks / 2).max(1)
                } else {
                    self.max_concurrent_tasks
                };
                if active_tasks.running.len() >= limit {
                    return Err(ConcurrencyLimitReached {
                        limit,
                        active: active_tasks.running.len(),
                    }
                    .into());
                }
                active_tasks.running.insert(
                    active_task_key.clone(),
                    ActiveTaskEntry {
                        cancellation_tx,
                        stop_requested: false,
                        result_rx: result_rx.clone(),
                    },
                );
                None
            }
        };

        if let Some(result_rx) = existing_result_rx {
            return Self::await_task_result(result_rx).await;
        }

        let task_runner = Arc::clone(&self.task_runner);
        let active_tasks = Arc::clone(&self.active_tasks);
        let task = task.clone();
        tokio::spawn(async move {
            let _active_task_guard = ActiveTaskGuard::new(active_tasks, active_task_key);
            let result = task_runner(task, cancellation_rx, consensus_request, execution_context)
                .await
                .map_err(|error| error.to_string());
            let _ = result_tx.send(Some(result));
        });

        Self::await_task_result(result_rx).await
    }

    pub(crate) fn is_execution_attempt_running(&self, task_id: &str, attempt_id: &str) -> bool {
        self.active_tasks.lock().is_ok_and(|tasks| {
            tasks
                .running
                .contains_key(&ActiveTaskKey::new(task_id, attempt_id))
        })
    }

    async fn await_task_result(
        mut result_rx: watch::Receiver<Option<TaskResultMessage>>,
    ) -> Result<TaskResult> {
        loop {
            if let Some(result) = result_rx.borrow().as_ref().cloned() {
                return result.map_err(anyhow::Error::msg);
            }
            result_rx
                .changed()
                .await
                .map_err(|_| anyhow::anyhow!("task supervisor ended before returning a result"))?;
        }
    }

    pub fn stop_task_execution(&self, task_id: &str) -> StopTaskOutcome {
        self.stop_task_execution_for_attempt(task_id, None)
    }

    pub fn stop_task_execution_for_attempt(
        &self,
        task_id: &str,
        attempt_id: Option<&str>,
    ) -> StopTaskOutcome {
        let mut active_tasks = self
            .active_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = ActiveTaskKey::new(task_id, attempt_id.unwrap_or_default());
        let Some(entry) = active_tasks.running.get_mut(&key) else {
            return StopTaskOutcome::NotRunning;
        };
        if entry.stop_requested {
            return StopTaskOutcome::AlreadyStopping;
        }
        entry.stop_requested = true;
        let _ = entry.cancellation_tx.send(true);
        StopTaskOutcome::StopRequested
    }

    pub async fn stop_task_execution_for_attempt_confirmed(
        &self,
        task_id: &str,
        attempt_id: &str,
        token_expiry: usize,
    ) -> StopTaskOutcome {
        if attempt_id.is_empty() {
            return StopTaskOutcome::NotRunning;
        }
        let key = ActiveTaskKey::new(task_id, attempt_id);
        let (mut result_rx, already_stopping, persistence_failed) = {
            let mut active_tasks = self
                .active_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let now = chrono::Utc::now().timestamp();
            active_tasks
                .stopped
                .retain(|_, expires_at| attempt_stop_fence::is_active(*expires_at, now));
            let requested_expiry = worker_stop_fence_expiry(token_expiry);
            let previous_expiry = active_tasks
                .stopped
                .get(&key)
                .copied()
                .filter(|expires_at| attempt_stop_fence::is_active(*expires_at, now))
                .unwrap_or(requested_expiry);
            let requested_expiry = requested_expiry.max(previous_expiry);
            let persistence = self
                .stop_fences
                .record_fence(task_id, attempt_id, requested_expiry);
            let effective_expiry = persistence
                .as_ref()
                .copied()
                .unwrap_or(requested_expiry)
                .max(previous_expiry);
            active_tasks.stopped.insert(key.clone(), effective_expiry);
            let persistence_failed = if let Err(error) = persistence {
                tracing::error!(
                    error = %error,
                    "confirmed Worker stop could not persist its attempt fence"
                );
                true
            } else {
                false
            };
            let Some(entry) = active_tasks.running.get_mut(&key) else {
                return if persistence_failed {
                    StopTaskOutcome::StopConfirmationUnavailable
                } else {
                    StopTaskOutcome::StoppedBeforeStart
                };
            };
            let already_stopping = entry.stop_requested;
            entry.stop_requested = true;
            let _ = entry.cancellation_tx.send(true);
            (
                entry.result_rx.clone(),
                already_stopping,
                persistence_failed,
            )
        };
        if persistence_failed {
            return StopTaskOutcome::StopConfirmationUnavailable;
        }
        while result_rx.borrow().is_none() {
            if result_rx.changed().await.is_err() {
                return StopTaskOutcome::StopConfirmationUnavailable;
            }
        }
        if already_stopping {
            StopTaskOutcome::AlreadyStopping
        } else {
            StopTaskOutcome::StopRequested
        }
    }

    pub fn get_system_resources(&self) -> SystemResources {
        let _refresh_guard = self
            .resource_refresh_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(sample) = self.latest_resource_sample() {
            if resource_sample_is_fresh(sample.sampled_at, chrono::Utc::now()) {
                return sample.resources;
            }
        }

        let resources = resource_monitor::collect_resources();
        *self
            .latest_resource_sample
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(ResourceSample {
            resources: resources.clone(),
            sampled_at: chrono::Utc::now(),
        });
        resources
    }

    #[must_use]
    pub fn latest_resource_sample(&self) -> Option<ResourceSample> {
        self.latest_resource_sample
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn set_resource_sample_for_test(&self, resources: SystemResources) {
        *self
            .latest_resource_sample
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(ResourceSample {
            resources,
            sampled_at: chrono::Utc::now(),
        });
    }

    pub fn get_resource_spec(&self) -> hivemind_models::ResourceSpec {
        resource_monitor::to_resource_spec(&self.get_system_resources())
    }
    pub fn get_resource_usage(&self) -> hivemind_models::ResourceUsage {
        resource_monitor::to_resource_usage(&self.get_system_resources())
    }

    /// Whether the Worker takes new work. The sharing settings decide first; the resource settings
    /// (schedule and power rules) can only pause the Worker further, and say why.
    pub fn sharing_status(&self) -> sharing::SharingStatus {
        let mut status = self.sharing.status(self.latest_resource_sample().as_ref());
        match self.resource_decision(status.idle_for_seconds.unwrap_or(0)) {
            resource_policy::SharingDecision::Pause { reason } => {
                status.accepts_tasks = false;
                status.paused_reason = Some(reason);
            }
            resource_policy::SharingDecision::Throttle { reason, .. } => {
                status.throttle_reason = Some(reason);
            }
            resource_policy::SharingDecision::Allow { .. } => {}
        }
        status
    }

    /// Connects the LLM host, so the Worker page can show and change the hosted models.
    pub fn set_model_host(&self, host: Arc<dyn resource_settings::ModelHostControl>) {
        *self
            .model_host
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(host);
    }

    fn model_host(&self) -> Option<Arc<dyn resource_settings::ModelHostControl>> {
        self.model_host
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn cpu_cores() -> usize {
        std::thread::available_parallelism()
            .map(|cores| cores.get())
            .unwrap_or(1)
    }

    /// The protection rules in force: the saved ones, or the ones derived from the running threads.
    fn effective_protection(&self) -> resource_policy::ResourceProtectionPolicy {
        match self.resource_settings.saved() {
            Some(saved) => saved.protection,
            None => {
                let threads = self.model_host().map(|host| host.threads()).unwrap_or(1);
                resource_settings::derived_settings(Vec::new(), threads, Self::cpu_cores())
                    .protection
            }
        }
    }

    /// The saved settings, or the settings the Worker runs with when nothing has been saved.
    pub fn effective_resource_settings(&self) -> resource_settings::ResourceSettings {
        if let Some(saved) = self.resource_settings.saved() {
            return saved;
        }
        match self.model_host() {
            Some(host) => {
                let hosted = host
                    .catalog()
                    .into_iter()
                    .filter(|model| model.hosted)
                    .map(|model| model.model_id)
                    .collect();
                resource_settings::derived_settings(hosted, host.threads(), Self::cpu_cores())
            }
            None => resource_settings::derived_settings(Vec::new(), 1, Self::cpu_cores()),
        }
    }

    /// What the schedule, power and temperature rules allow right now.
    fn resource_decision(&self, idle_secs: u64) -> resource_policy::SharingDecision {
        let protection = self.effective_protection();
        let sample = self.host_telemetry(idle_secs);
        resource_policy::evaluate_sharing_decision(&protection, &sample)
    }

    /// The host's readings for the protection rules. Readings set with
    /// `set_resource_telemetry_for_test` are used as they are. Otherwise process-based probes are
    /// reused for a few seconds: admission checks run often, and each probe starts PowerShell.
    fn host_telemetry(&self, idle_secs: u64) -> resource_policy::HostTelemetrySample {
        let overridden = self
            .resource_telemetry_for_test
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(mut sample) = overridden {
            sample.idle_secs = idle_secs;
            return sample;
        }
        use chrono::Timelike;
        let power = resource_settings::power_state();
        let resources = self.get_system_resources();
        let usage = resource_monitor::to_resource_usage(&resources);
        let probes = self
            .resource_probe_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_or_refresh(std::time::Instant::now(), resource_monitor::probe_snapshot);
        resource_policy::HostTelemetrySample {
            idle_secs,
            local_hour: u8::try_from(chrono::Local::now().hour()).unwrap_or(0),
            on_ac_power: power.on_ac_power,
            battery_pct: power.battery_pct,
            fullscreen_foreground: probes.fullscreen,
            external_gpu_util_pct: usage.gpu_percent.clamp(0.0, 100.0).round() as u8,
            cpu_temp_c: probes.cpu_temp_c,
            gpu_temp_c: resources
                .gpu_infos
                .first()
                .and_then(|gpu| gpu.temperature_c),
            battery_temp_c: probes.battery_temp_c,
            vram_used_percent: resources
                .vram_available_supported
                .then_some(usage.vram_percent),
        }
    }

    /// Test hook, for this crate's tests and for other crates' integration tests: the host readings
    /// the next admission check uses in place of the machine's own (a fullscreen game or a laptop on
    /// battery would otherwise change the outcome). Production code never calls it.
    #[doc(hidden)]
    pub fn set_resource_telemetry_for_test(&self, sample: resource_policy::HostTelemetrySample) {
        *self
            .resource_telemetry_for_test
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(sample);
    }

    /// Readings of a machine with nothing to hold back: plugged in, no foreground game, an idle GPU,
    /// and no temperature sensor. Tests pass them to `set_resource_telemetry_for_test`.
    #[doc(hidden)]
    pub fn calm_host_readings() -> resource_policy::HostTelemetrySample {
        resource_policy::HostTelemetrySample {
            idle_secs: 0,
            local_hour: 12,
            on_ac_power: true,
            battery_pct: None,
            fullscreen_foreground: false,
            external_gpu_util_pct: 0,
            cpu_temp_c: None,
            gpu_temp_c: None,
            battery_temp_c: None,
            vram_used_percent: None,
        }
    }

    /// What the Worker page shows: the settings, what the Worker is doing now, and the models.
    pub fn resource_settings_view(&self) -> resource_settings::ResourceSettingsView {
        let sharing = self.sharing_status();
        let host = self.model_host();
        let settings = self.effective_resource_settings();
        let readings = self.host_telemetry(sharing.idle_for_seconds.unwrap_or(0));
        resource_settings::ResourceSettingsView {
            success: true,
            settings,
            accepts_tasks: sharing.accepts_tasks,
            paused_reason: sharing.paused_reason,
            throttle_reason: sharing.throttle_reason,
            temperature_detected: readings.cpu_temp_c.is_some()
                || readings.gpu_temp_c.is_some()
                || readings.battery_temp_c.is_some(),
            gpu_present: !self.get_system_resources().gpu_infos.is_empty(),
            cpu_cores: Self::cpu_cores(),
            cpu_threads: host.as_ref().map(|host| host.threads()).unwrap_or(0),
            model_host_running: host.is_some(),
            models: host.as_ref().map(|host| host.catalog()).unwrap_or_default(),
            backend: host.as_ref().and_then(|host| host.backend()),
            unapplied_limits: resource_settings::unapplied_limits(
                host.is_some(),
                host.as_ref().is_some_and(|host| host.uses_gpu()),
            ),
        }
    }

    /// Saves the settings, then makes the hosted models match them. The file is written first, so a
    /// restart applies the same choice even if the models could not change just now.
    pub async fn apply_resource_settings(
        &self,
        settings: resource_settings::ResourceSettings,
    ) -> Result<(), resource_settings::ResourceSettingsError> {
        settings.validate().map_err(|error| {
            resource_settings::ResourceSettingsError::Invalid(error.to_string())
        })?;
        let host = self.model_host();
        let desired = match &host {
            Some(host) => Some(
                resource_settings::desired_hosting(&settings, &host.catalog(), Self::cpu_cores())
                    .map_err(resource_settings::ResourceSettingsError::Invalid)?,
            ),
            None => None,
        };
        self.resource_settings
            .save(&settings)
            .map_err(|error| resource_settings::ResourceSettingsError::Save(error.to_string()))?;
        if let (Some(host), Some((models, threads))) = (host, desired) {
            // Hosting a model can download it from peers, which takes minutes, so the change runs on its own
            // task and the caller does not wait for it. The Worker page shows each model's state while it runs,
            // and a model that fails shows its reason there. The task finishes even if the caller goes away, so
            // the hosted set is never left half-applied.
            let limits = resource_settings::host_limits(&settings);
            drop(tokio::spawn(host.apply(models, threads, limits)));
        }
        Ok(())
    }

    /// Applies the saved choice when the Worker starts. With nothing saved, the hosted models stay as
    /// they were started.
    pub async fn apply_saved_resource_settings(
        &self,
    ) -> Result<(), resource_settings::ResourceSettingsError> {
        match self.resource_settings.saved() {
            Some(saved) => self.apply_resource_settings(saved).await,
            None => Ok(()),
        }
    }

    /// The freshest presence-aware host observation, or `None` when no sample
    /// exists yet. Built from the resource monitor's own support flags so an
    /// absent gauge stays absent rather than a fabricated zero; Nodepool applies
    /// the observation's own TTL from `sampled_at`.
    pub fn resource_observation(
        &self,
    ) -> Option<hivemind_models::observations::ResourceObservation> {
        self.latest_resource_sample().map(|sample| {
            resource_monitor::to_resource_observation(&sample.resources, sample.sampled_at)
        })
    }

    #[must_use]
    pub fn dynamic_capability_report(&self) -> WorkerCapabilityReport {
        self.dynamic_capability_report.clone()
    }

    #[must_use]
    pub fn runtime_admission(&self) -> runtime_admission::WorkerRuntimeAdmission {
        self.runtime_admission.clone()
    }
}

/// Evaluates whether `resources` can satisfy a RAM + VRAM requirement.
pub fn check_resources_against(
    resources: &SystemResources,
    required_ram_mb: u64,
    required_vram_mb: u64,
) -> std::result::Result<(), InsufficientMemoryOrVram> {
    if required_ram_mb > 0 {
        let available_ram_mb = if resources.memory_supported {
            u64::try_from(resources.available_memory_gb)
                .unwrap_or(0)
                .saturating_mul(1024)
        } else {
            0
        };
        if available_ram_mb < required_ram_mb {
            return Err(InsufficientMemoryOrVram {
                resource: "RAM",
                required_mb: required_ram_mb,
                available_mb: available_ram_mb,
            });
        }
    }
    if required_vram_mb > 0 {
        let max_gpu_vram_mb = if resources.vram_available_supported {
            resources
                .gpu_infos
                .iter()
                .map(|gpu| u64::try_from(gpu.vram_available_mb).unwrap_or(0))
                .max()
                .unwrap_or(0)
        } else {
            0
        };
        if max_gpu_vram_mb < required_vram_mb {
            return Err(InsufficientMemoryOrVram {
                resource: "VRAM",
                required_mb: required_vram_mb,
                available_mb: max_gpu_vram_mb,
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TaskResult {
    pub task_id: String,
    pub success: bool,
    pub output: Option<String>,
    pub error: Option<String>,
    pub exit_code: i32,
    /// Measured task CPU time. Managed DSL does not yet measure this, so it
    /// stays `None` rather than reporting a fabricated zero.
    pub cpu_time_ms: Option<i64>,
    pub wall_time_ms: Option<i64>,
    /// Measured task peak memory. Managed DSL does not yet measure this, so it
    /// stays `None` rather than substituting whole-worker RSS or a zero.
    pub peak_memory_mb: Option<i64>,
    pub managed_executed_ops: i64,
    pub managed_output_bytes: i64,
    pub managed_receipt_json: Option<String>,
    /// Serialized typed result for `general-compute-v1alpha1`.
    /// Legacy managed-function results leave this unset.
    #[serde(default)]
    pub general_compute_result_json: Option<Vec<u8>>,
    /// Serialized typed result for `hcode-gpu`.
    /// GPU-v1 results never enter the legacy result-torrent route.
    #[serde(default)]
    pub managed_gpu_result_json: Option<Vec<u8>>,
    /// Tensors the program kept with `save_tensor`, already stored on this
    /// Worker. Sorted by name. Not part of the legacy result routes.
    #[serde(skip)]
    pub saved_outputs: Vec<hivemind_proto::OutputArtifactClaim>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SystemResources {
    pub cpu_cores: i32,
    pub total_memory_gb: i32,
    pub available_memory_gb: i32,
    pub cpu_usage_percent: f64,
    pub cpu_usage_supported: bool,
    pub memory_usage_percent: f64,
    pub memory_supported: bool,
    pub gpu_count: i32,
    pub gpu_infos: Vec<GpuInfo>,
    pub gpu_inventory_supported: bool,
    pub gpu_utilization_supported: bool,
    pub vram_total_supported: bool,
    pub vram_available_supported: bool,
    pub storage_supported: bool,
    pub storage_total_gb: i64,
    pub storage_available_gb: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GpuInfo {
    pub index: i32,
    pub name: String,
    pub vram_total_mb: i64,
    pub vram_used_mb: i64,
    pub vram_available_mb: i64,
    pub gpu_utilization_percent: f64,
    /// The GPU's current temperature in Celsius, when the platform reports one.
    pub temperature_c: Option<f32>,
}

struct ActiveTaskGuard {
    active_tasks: ActiveTaskMap,
    key: ActiveTaskKey,
}

impl ActiveTaskGuard {
    fn new(active_tasks: ActiveTaskMap, key: ActiveTaskKey) -> Self {
        Self { active_tasks, key }
    }
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        let mut active_tasks = self
            .active_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active_tasks.running.remove(&self.key);
    }
}

#[cfg(test)]
mod worker_executor_tests;
