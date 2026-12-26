//! The hosted models: a backend module loaded from a verified package, the model files it runs, the
//! inference path, and the files this Worker offers to its peers.
//!
//! Startup verifies the signed catalog, chooses the backends this hardware can run, downloads the chosen
//! package from peers if it is not here, verifies it, and loads its module. Models are then fetched,
//! checked against the catalog and their own headers, planned against the memory the host can give them,
//! and loaded. A model that cannot start is reported with its reason and the others stay up.
//!
//! Each model runs a bounded number of requests at once, with a bounded line behind them; anything beyond
//! that is refused as busy.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use crate::backends::{candidate_backends, device_for};
use crate::config::HostConfig;
use crate::distribution::{
    fetch, file_matches, load_metainfo, spawn_announcer, Artifact, DistributionError,
    IdentitySource, Offer, SeedAddress, Sources, SwarmClient,
};
use crate::hardware::HardwareInventory;
use crate::package::{install_package, package_path, verified_install, verify_package_file};
use hivemind_llm_backend_abi::{
    AbiError, BackendModule, ChatTurn, GenerateRequest, LoadRequest, ModuleMemoryBudget,
    RenderRequest, ScoreRequest, ScoredAnswer,
};
use hivemind_llm_runtime::memory::{
    plan_context, usable_for_model, working_bytes, ContextPlan, PREFERRED_MIN_WINDOW,
};
use hivemind_llm_runtime::{
    file_type_label, read_summary, ChatMessage, GgufError, GgufSummary, IsolationPolicy,
    RuntimeError,
};
use hivemind_model_catalog::{
    parse_public_key_hex, BackendEntry, Catalog, CatalogError, DeviceClass, ModelEntry,
};
use hivemind_model_swarm::{SeedHub, DEFAULT_MAX_CONNECTIONS};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

/// The VRAM share hosted models may use until the Worker's settings say otherwise.
pub const DEFAULT_VRAM_CAP_PERCENT: u8 = 80;
/// How long a module may take to start one model's engine.
const LOAD_TIMEOUT_MS: u64 = 120_000;
/// Most catalog entries whose progress is kept. A catalog holds at most 64 models, so this is never reached
/// in practice; it bounds the map regardless.
const MAX_PROGRESS_ENTRIES: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("could not read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("catalog rejected: {0}")]
    Catalog(#[from] CatalogError),
    #[error("no backend can run here: {0}")]
    Backend(#[from] crate::backends::BackendSelectError),
    #[error("backend `{backend}` cannot be used: {reason}")]
    BackendUnavailable { backend: String, reason: String },
    #[error("model `{model_id}` cannot be hosted: {reason}")]
    Model { model_id: String, reason: String },
    #[error("model `{0}` is not hosted by this worker")]
    NotHosted(String),
    #[error("the model host was started without a catalog, so its models cannot change")]
    NotConfigured,
    #[error("this worker is busy: every slot and waiting place is taken")]
    Busy,
    #[error("the request is not accepted: {0}")]
    InvalidRequest(String),
    #[error("the model does not fit this computer: {0}")]
    InsufficientMemory(String),
    #[error("the backend refused the call: {0}")]
    Module(String),
    #[error("files: {0}")]
    Distribution(String),
    #[error("the inference task failed: {0}")]
    Task(String),
}

fn distribution_error(error: DistributionError) -> HostError {
    HostError::Distribution(error.to_string())
}

fn module_error(error: AbiError) -> HostError {
    match error {
        AbiError::Refused { kind, message } => match kind.as_str() {
            hivemind_llm_backend_abi::error_kind::INVALID_REQUEST => {
                HostError::InvalidRequest(message)
            }
            hivemind_llm_backend_abi::error_kind::INSUFFICIENT_MEMORY => {
                HostError::InsufficientMemory(message)
            }
            hivemind_llm_backend_abi::error_kind::NOT_LOADED => HostError::NotHosted(message),
            _ => HostError::Module(message),
        },
        other => HostError::Module(other.to_string()),
    }
}

fn runtime_error(model_id: &str, error: RuntimeError) -> HostError {
    match error {
        RuntimeError::InsufficientMemory(reason) => HostError::InsufficientMemory(reason),
        other => HostError::Model {
            model_id: model_id.to_owned(),
            reason: other.to_string(),
        },
    }
}

fn model_error(model_id: &str, reason: impl Into<String>) -> HostError {
    HostError::Model {
        model_id: model_id.to_owned(),
        reason: reason.into(),
    }
}

/// One catalog file on this computer, as the disk limit sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedModelFile {
    pub file_name: String,
    pub size_bytes: u64,
    pub last_used: SystemTime,
}

/// The files to delete, least recently used first, so that what is left fits `budget_bytes`. Files in
/// `keep` are never deleted, even when they alone are over the budget.
pub fn plan_disk_evictions(
    files: &[CachedModelFile],
    keep: &BTreeSet<String>,
    budget_bytes: u64,
) -> Vec<String> {
    let mut total: u64 = files.iter().map(|file| file.size_bytes).sum();
    let mut candidates: Vec<&CachedModelFile> = files
        .iter()
        .filter(|file| !keep.contains(&file.file_name))
        .collect();
    candidates.sort_by(|a, b| {
        a.last_used
            .cmp(&b.last_used)
            .then_with(|| a.file_name.cmp(&b.file_name))
    });
    let mut evict = Vec::new();
    for file in candidates {
        if total <= budget_bytes {
            break;
        }
        total = total.saturating_sub(file.size_bytes);
        evict.push(file.file_name.clone());
    }
    evict
}

/// Deletes the least recently used catalog model files that are not kept, until the catalog files on disk fit
/// `budget_bytes`. A file that cannot be deleted is logged and left in place.
fn enforce_disk_budget(
    models_dir: &Path,
    catalog_files: &[String],
    keep: &BTreeSet<String>,
    budget_bytes: u64,
    last_used: &HashMap<String, SystemTime>,
) -> Vec<String> {
    let files: Vec<CachedModelFile> = catalog_files
        .iter()
        .filter_map(|name| {
            let metadata = std::fs::metadata(models_dir.join(name)).ok()?;
            if !metadata.is_file() {
                return None;
            }
            let last_used = last_used
                .get(name)
                .copied()
                .or_else(|| metadata.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some(CachedModelFile {
                file_name: name.clone(),
                size_bytes: metadata.len(),
                last_used,
            })
        })
        .collect();
    let kept_bytes: u64 = files
        .iter()
        .filter(|file| keep.contains(&file.file_name))
        .map(|file| file.size_bytes)
        .sum();
    if kept_bytes > budget_bytes {
        tracing::warn!(
            kept_bytes,
            budget_bytes,
            "the hosted models alone are over the disk limit; no more files can be removed"
        );
    }
    let mut removed = Vec::new();
    for name in plan_disk_evictions(&files, keep, budget_bytes) {
        match std::fs::remove_file(models_dir.join(&name)) {
            Ok(()) => {
                tracing::info!(file = %name, "model file removed to keep within the disk limit");
                removed.push(name);
            }
            Err(error) => {
                tracing::warn!(file = %name, %error, "model file could not be removed for the disk limit");
            }
        }
    }
    removed
}

/// Admits requests to one model. `slots` run at once, and at most `max_queued` more wait for a slot. Beyond
/// that a request is refused at once instead of waiting.
pub struct RequestGate {
    slots: Arc<Semaphore>,
    waiting: std::sync::atomic::AtomicUsize,
    max_queued: usize,
}

impl RequestGate {
    pub fn new(slots: usize, max_queued: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(slots.max(1))),
            waiting: std::sync::atomic::AtomicUsize::new(0),
            max_queued,
        }
    }

    /// Takes a slot, waiting in line when none is free. Refuses without waiting when the line is already full.
    pub async fn enter(&self) -> Result<OwnedSemaphorePermit, HostError> {
        use std::sync::atomic::Ordering;
        if let Ok(permit) = Arc::clone(&self.slots).try_acquire_owned() {
            return Ok(permit);
        }
        if self.waiting.fetch_add(1, Ordering::SeqCst) >= self.max_queued {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return Err(HostError::Busy);
        }
        let permit = Arc::clone(&self.slots).acquire_owned().await;
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        permit.map_err(|_| HostError::Busy)
    }
}

/// A model this host has loaded.
struct HostedModel {
    entry: ModelEntry,
    handle: u64,
    module: Arc<BackendModule>,
    gate: RequestGate,
    /// Tokens each slot may hold, after the memory plan.
    context_size: u32,
    /// The most output a request may ask for on this host.
    max_output_tokens: u32,
    /// Memory this model holds, as its plan counted it: weights, working memory and KV cache.
    required_bytes: u64,
    threads: u32,
    backend_id: String,
    device_class: DeviceClass,
}

impl Drop for HostedModel {
    fn drop(&mut self) {
        // A request still running keeps its own reference, so the model unloads after it.
        self.module.unload(self.handle);
    }
}

/// The backend this host uses. Chosen when the host starts.
struct ActiveBackend {
    entry: BackendEntry,
    device_class: DeviceClass,
    device_id: String,
    module: Arc<BackendModule>,
    engine_binary: PathBuf,
}

/// The state of one piece of work, for the Worker page.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Progress {
    state: &'static str,
    detail: String,
}

/// How the host reaches Nodepool for peers and announces: Nodepool's address, read each time, and the
/// Worker's identity once it has registered.
#[derive(Clone)]
pub struct NodepoolLink {
    pub endpoint: Arc<Mutex<String>>,
    pub identity: IdentitySource,
    /// Reaches addresses on the overlay. Without it they are used as they are.
    pub dialer: Option<crate::layers::LayerDialer>,
    /// Where peers fetch this Worker's files, unless the settings name an address.
    pub seed_address: Option<SeedAddress>,
}

/// What the Worker page may change while the host runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLimits {
    /// Most disk the catalog model files may use, in bytes. `None` is no limit.
    pub disk_budget_bytes: Option<u64>,
    /// The share of GPU memory the models may plan around, in percent (1 to 100).
    pub vram_cap_percent: u8,
    /// Most bytes per second this Worker serves to peers. `None` is no limit.
    pub upload_bytes_per_sec: Option<u64>,
    /// Most bytes per second this Worker takes from peers. `None` is no limit.
    pub download_bytes_per_sec: Option<u64>,
}

impl Default for HostLimits {
    fn default() -> Self {
        Self {
            disk_budget_bytes: None,
            vram_cap_percent: DEFAULT_VRAM_CAP_PERCENT,
            upload_bytes_per_sec: None,
            download_bytes_per_sec: None,
        }
    }
}

/// One catalog entry as the Worker sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModelSummary {
    pub model_id: String,
    /// The model this size belongs to. A host runs one size of each model.
    pub family: String,
    pub display_name: String,
    pub quantization: String,
    pub artifact_format: String,
    pub context_length: u32,
    pub size_mb: u64,
    pub ram_mb: u64,
    /// Successful requests for this model across the network in the last week.
    pub recent_demand: u32,
    /// The most output a request may ask for on this host, once the model is planned.
    pub max_output_tokens: Option<u32>,
    /// The context window this host gives the model, once it is hosted.
    pub context_size: Option<u32>,
    /// Whether the model file is on this computer.
    pub available: bool,
    pub hosted: bool,
    /// `not_downloaded`, `downloading`, `loading`, `hosted`, or `failed`.
    pub state: String,
    /// The reason when `state` is `failed`.
    pub state_detail: String,
}

/// The backend this host uses, for the Worker page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendSummary {
    pub backend_id: String,
    pub display_name: String,
    pub engine: String,
    pub engine_version: String,
    pub device_class: String,
}

/// One hosted model, as Nodepool is told about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedReport {
    pub model_id: String,
    pub quantization: String,
    pub max_output_tokens: u32,
    pub context_size: u32,
    pub backend_id: String,
    pub device_class: DeviceClass,
    pub max_concurrent: usize,
}

/// One inference input: chat turns rendered by the model's template, or a raw prompt.
#[derive(Debug)]
pub enum InferInput {
    Messages(Vec<ChatMessage>),
    Prompt(String),
}

/// Sampling parameters forwarded from Nodepool to the hosted model.
#[derive(Debug, Clone, PartialEq)]
pub struct SamplingParams {
    pub max_new_tokens: u32,
    pub temperature: f32,
    pub top_p: Option<f32>,
    pub stop: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferenceOutput {
    pub content: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// `eos` when the model stopped on its own, `limit` when it hit the token limit.
    pub stop_type: String,
}

/// One piece of a streamed answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// Text generated since the previous event.
    Delta(String),
    /// The answer is complete. The counts are final.
    Done {
        prompt_tokens: u64,
        completion_tokens: u64,
        stop_type: String,
    },
}

/// Every model this Worker hosts, each in a backend module. The set can change while the Worker runs; see
/// [`LlmHost::reconcile`].
pub struct LlmHost {
    catalog: Option<Arc<Catalog>>,
    backend: Option<ActiveBackend>,
    store_dir: PathBuf,
    metainfo_dir: PathBuf,
    isolation: IsolationPolicy,
    inventory: RwLock<HardwareInventory>,
    swarm: Option<Arc<SwarmClient>>,
    offer: Option<Arc<Offer>>,
    announcer: Mutex<Option<JoinHandle<()>>>,
    models: RwLock<BTreeMap<String, Arc<HostedModel>>>,
    progress: RwLock<BTreeMap<String, Progress>>,
    desired: RwLock<Vec<String>>,
    /// Successful requests per model across the network in the last week, as Nodepool last reported.
    demand: RwLock<HashMap<String, u32>>,
    limits: RwLock<HostLimits>,
    threads: RwLock<u32>,
    context_size: Option<u32>,
    max_output_tokens: u32,
    max_concurrent: usize,
    max_queued: usize,
    trust_tier: String,
    catalog_generation: u64,
    reconcile_lock: AsyncMutex<()>,
    last_used: RwLock<HashMap<String, SystemTime>>,
    /// Models that did not fit this computer when they were last tried.
    too_large: RwLock<BTreeSet<String>>,
    /// Memory planned for layers of a model shared with other Workers.
    layer_bytes: std::sync::atomic::AtomicU64,
}

impl Drop for LlmHost {
    fn drop(&mut self) {
        if let Ok(mut announcer) = self.announcer.lock() {
            if let Some(handle) = announcer.take() {
                handle.abort();
            }
        }
    }
}

impl LlmHost {
    /// Verifies the signed catalog, prepares a backend, and offers the files this Worker holds to its peers.
    /// Fails only when no backend can be prepared; a model that cannot start is reported in its state and
    /// retried with [`LlmHost::reconcile`].
    pub async fn start(config: &HostConfig, link: Option<NodepoolLink>) -> Result<Self, HostError> {
        let catalog_bytes = read_file(&config.catalog_path)?;
        let signature = read_text(&config.catalog_signature_path)?;
        let public_key = read_text(&config.catalog_public_key_path)?;
        let key = parse_public_key_hex(public_key.trim())?;
        let catalog = Catalog::verify_and_parse(&catalog_bytes, signature.trim(), &key)?;

        let candidates = candidate_backends(
            &catalog,
            &config.inventory,
            config.gpu_mode,
            &config.backend,
        )?;
        let swarm = link.as_ref().map(|link| {
            Arc::new(SwarmClient::new(
                Arc::clone(&link.endpoint),
                Arc::clone(&link.identity),
                link.dialer.clone(),
            ))
        });
        let mut prepared = None;
        let mut last_failure = None;
        for candidate in candidates {
            match prepare_backend(candidate, config, swarm.as_deref()).await {
                Ok(backend) => {
                    prepared = Some(backend);
                    break;
                }
                Err(error) => {
                    tracing::warn!(backend = %candidate.backend_id, %error, "backend could not be prepared");
                    last_failure = Some((candidate.backend_id.clone(), error.to_string()));
                }
            }
        }
        let backend = match prepared {
            Some(backend) => backend,
            None => {
                let (backend, reason) = last_failure
                    .unwrap_or_else(|| ("none".to_owned(), "no backend was offered".to_owned()));
                return Err(HostError::BackendUnavailable { backend, reason });
            }
        };
        // Bind only once a backend is ready, so a retry after a failure never finds the address in use.
        let offer = match &config.seed {
            Some(seed) => {
                let hub = SeedHub::new(DEFAULT_MAX_CONNECTIONS);
                let listener =
                    TcpListener::bind(seed.listen)
                        .await
                        .map_err(|source| HostError::Read {
                            path: PathBuf::from(seed.listen.to_string()),
                            source,
                        })?;
                tokio::spawn(hub.clone().serve(listener));
                let address = match seed.advertise {
                    Some(address) => Arc::new(move || Some(address)) as SeedAddress,
                    None => link
                        .as_ref()
                        .and_then(|link| link.seed_address.clone())
                        .unwrap_or_else(|| Arc::new(|| None)),
                };
                Some(Arc::new(Offer::new(hub, address, None)))
            }
            None => None,
        };

        let host = Self {
            catalog: Some(Arc::new(catalog.clone())),
            backend: Some(ActiveBackend {
                entry: backend.entry.clone(),
                device_class: backend.device_class,
                device_id: backend.device_id.clone(),
                module: Arc::clone(&backend.module),
                engine_binary: backend.engine_binary.clone(),
            }),
            store_dir: config.store_dir.clone(),
            metainfo_dir: config.metainfo_dir.clone(),
            isolation: config.isolation.clone(),
            inventory: RwLock::new(config.inventory.clone()),
            swarm: swarm.clone(),
            offer: offer.clone(),
            announcer: Mutex::new(None),
            models: RwLock::new(BTreeMap::new()),
            progress: RwLock::new(BTreeMap::new()),
            desired: RwLock::new(config.model_ids.clone()),
            demand: RwLock::default(),
            limits: RwLock::new(HostLimits::default()),
            threads: RwLock::new(config.threads),
            context_size: config.context_size,
            max_output_tokens: config.max_output_tokens,
            max_concurrent: config.max_concurrent_requests,
            max_queued: config.max_queued_requests,
            trust_tier: config.trust_tier.clone(),
            catalog_generation: catalog.generation,
            reconcile_lock: AsyncMutex::new(()),
            last_used: RwLock::new(HashMap::new()),
            too_large: RwLock::default(),
            layer_bytes: Default::default(),
        };
        host.offer_prepared_backend(&backend, config);
        if let (Some(offer), Some(swarm)) = (offer, swarm) {
            let handle = spawn_announcer(swarm, offer);
            *host
                .announcer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
        }
        // Models start best-effort: a model whose file or engine is not ready yet is retried later.
        let desired = config.model_ids.clone();
        if let Err(error) = host
            .reconcile(&desired, config.threads, HostLimits::default())
            .await
        {
            tracing::warn!(%error, "some hosted models are not ready yet; they will be retried");
        }
        Ok(host)
    }

    /// Serves the package this Worker prepared, when the package file is kept here.
    fn offer_prepared_backend(&self, backend: &PreparedBackend, config: &HostConfig) {
        let Some(offer) = self.offer.as_ref() else {
            return;
        };
        if verify_package_file(&backend.zip_path, &backend.entry.package).is_err() {
            return;
        }
        let artifact = package_artifact(&backend.entry);
        match load_metainfo(&config.metainfo_dir, &artifact) {
            Ok(metainfo) => {
                if let Err(error) = offer.offer(
                    &backend.entry.backend_id,
                    metainfo,
                    backend.zip_path.clone(),
                ) {
                    tracing::warn!(%error, "the backend package could not be offered to peers");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "the backend package's metainfo is not available to offer")
            }
        }
    }

    /// A host with no catalog, backend, or models, for tests of the surfaces that do not run inference.
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self {
            catalog: None,
            backend: None,
            store_dir: PathBuf::from("."),
            metainfo_dir: PathBuf::from("."),
            isolation: IsolationPolicy::UnsafeDevelopmentHost,
            inventory: RwLock::new(HardwareInventory::default()),
            swarm: None,
            offer: None,
            announcer: Mutex::new(None),
            models: RwLock::new(BTreeMap::new()),
            progress: RwLock::new(BTreeMap::new()),
            desired: RwLock::new(Vec::new()),
            demand: RwLock::default(),
            limits: RwLock::new(HostLimits::default()),
            threads: RwLock::new(1),
            context_size: None,
            max_output_tokens: 512,
            max_concurrent: 1,
            max_queued: 0,
            trust_tier: "tier0_private".to_owned(),
            catalog_generation: 0,
            reconcile_lock: AsyncMutex::new(()),
            last_used: RwLock::new(HashMap::new()),
            too_large: RwLock::default(),
            layer_bytes: Default::default(),
        }
    }

    /// Where model files are kept.
    pub(crate) fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    /// The first wanted model that does not fit here and has no other size running instead.
    pub(crate) fn too_large_model(&self) -> Option<ModelEntry> {
        let catalog = self.catalog.as_ref()?;
        let too_large = self
            .too_large
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        self.desired()
            .into_iter()
            .filter(|id| too_large.contains(id))
            .filter_map(|id| catalog.model(&id).ok())
            .find(|entry| !self.hosts_family(&entry.family))
            .cloned()
    }

    /// Whether the wanted model `model_id` is left to the layer host.
    pub fn is_shared(&self, model_id: &str) -> bool {
        self.too_large_model()
            .is_some_and(|entry| entry.model_id == model_id)
            && self.layer_bytes.load(std::sync::atomic::Ordering::Relaxed) > 0
    }

    fn is_waiting(&self, model_id: &str) -> bool {
        self.progress
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(model_id)
            .is_some_and(|progress| progress.state == "waiting")
    }

    /// Sets memory aside for layers, so that models planned later leave it alone.
    pub(crate) fn reserve_layers(&self, bytes: u64) {
        self.layer_bytes
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Memory free for layers of a shared model.
    pub(crate) fn layer_budget(&self) -> Result<u64, HostError> {
        let backend = self.backend.as_ref().ok_or(HostError::NotConfigured)?;
        self.model_budget(backend.device_class, self.limits().vram_cap_percent)
    }

    /// The layer engine of the backend in use. It comes in the same verified package as the model server.
    pub(crate) fn layer_engine(&self) -> Result<crate::layer_host::EngineSetup, HostError> {
        let backend = self.backend.as_ref().ok_or(HostError::NotConfigured)?;
        let binary = backend
            .engine_binary
            .with_file_name(crate::package::layer_engine_file());
        if !binary.is_file() {
            return Err(HostError::BackendUnavailable {
                backend: backend.entry.backend_id.clone(),
                reason: "its package has no layer engine, so it cannot share a model".to_owned(),
            });
        }
        Ok(crate::layer_host::EngineSetup {
            binary,
            threads: self.threads(),
            gpu_layers: if backend.device_class == DeviceClass::Cpu {
                0
            } else {
                // More than any model has.
                999
            },
            isolation: self.isolation.clone(),
        })
    }

    /// Downloads parts of a file from the swarm into the sparse file `path`. Each piece is checked on arrival.
    pub(crate) async fn fetch_ranges(
        &self,
        artifact: &Artifact,
        path: &Path,
        ranges: &[std::ops::Range<u64>],
    ) -> Result<(), HostError> {
        let metainfo = load_metainfo(&self.metainfo_dir, artifact).map_err(distribution_error)?;
        let peers = self.peers(artifact).await?;
        if peers.is_empty() {
            return Err(distribution_error(DistributionError::NoPeers(
                artifact.label.clone(),
            )));
        }
        let options = hivemind_model_swarm::DownloadOptions {
            max_bytes_per_sec: self.limits().download_bytes_per_sec,
            ..Default::default()
        };
        let report =
            hivemind_model_swarm::download_ranges(&metainfo, &peers, path, ranges, options)
                .await
                .map_err(|error| {
                    distribution_error(DistributionError::Download(
                        artifact.label.clone(),
                        error.to_string(),
                    ))
                })?;
        self.credit(artifact, report.sources).await;
        Ok(())
    }

    async fn credit(&self, artifact: &Artifact, sources: Sources) {
        if let Some(swarm) = &self.swarm {
            swarm.credit(&artifact.infohash, sources).await;
        }
    }

    /// The peers that offer a file, at addresses this process can connect to.
    async fn peers(&self, artifact: &Artifact) -> Result<Vec<std::net::SocketAddr>, HostError> {
        let swarm = self.swarm.as_ref().ok_or_else(|| {
            HostError::Distribution(format!(
                "{} is not on this computer and this Worker has no Nodepool link to fetch it",
                artifact.label
            ))
        })?;
        swarm
            .peers(&artifact.infohash)
            .await
            .map_err(distribution_error)
    }

    /// The quantization and backend a hosted model runs with, for the answer's record.
    pub fn model_identity(&self, model_id: &str) -> Option<(String, String)> {
        self.models
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(model_id)
            .map(|hosted| (hosted.entry.quantization.clone(), hosted.backend_id.clone()))
    }

    /// The model ids this host runs, in order.
    pub fn model_ids(&self) -> Vec<String> {
        self.models
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// The models the host should run, as last asked. A retry uses this list.
    pub fn desired(&self) -> Vec<String> {
        self.desired
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// The catalog entry for a hosted model.
    pub fn entry(&self, model_id: &str) -> Option<ModelEntry> {
        self.models
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(model_id)
            .map(|hosted| hosted.entry.clone())
    }

    /// CPU threads each hosted model runs with.
    pub fn threads(&self) -> u32 {
        *self
            .threads
            .read()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The limits the host last applied.
    pub fn limits(&self) -> HostLimits {
        *self
            .limits
            .read()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The backend in use, for the Worker page.
    pub fn backend_summary(&self) -> Option<BackendSummary> {
        self.backend.as_ref().map(|backend| BackendSummary {
            backend_id: backend.entry.backend_id.clone(),
            display_name: backend.entry.display_name.clone(),
            engine: backend.entry.module.engine.clone(),
            engine_version: backend.entry.module.engine_version.clone(),
            device_class: backend.device_class.as_str().to_owned(),
        })
    }

    /// Whether the models run on an accelerator. The Worker shows the VRAM limit as applied only then.
    pub fn uses_accelerator(&self) -> bool {
        self.backend
            .as_ref()
            .is_some_and(|backend| backend.device_class != DeviceClass::Cpu)
    }

    /// Every model in the signed catalog, with its file, its state, and whether it is hosted.
    pub fn set_demand(&self, demand: HashMap<String, u32>) {
        *self
            .demand
            .write()
            .unwrap_or_else(|error| error.into_inner()) = demand;
    }

    #[must_use]
    pub fn has_demand(&self) -> bool {
        !self
            .demand
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
    }

    pub fn catalog_summary(&self) -> Vec<CatalogModelSummary> {
        let Some(catalog) = self.catalog.as_ref() else {
            return Vec::new();
        };
        let hosted = self
            .models
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let progress = self
            .progress
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let demand = self
            .demand
            .read()
            .unwrap_or_else(|error| error.into_inner());
        catalog
            .models
            .iter()
            .map(|entry| {
                let is_hosted = hosted.get(&entry.model_id);
                let (state, detail) = match (is_hosted, progress.get(&entry.model_id)) {
                    (Some(_), _) => ("hosted".to_owned(), String::new()),
                    (None, Some(progress)) => (progress.state.to_owned(), progress.detail.clone()),
                    (None, None) => ("not_downloaded".to_owned(), String::new()),
                };
                CatalogModelSummary {
                    model_id: entry.model_id.clone(),
                    family: entry.family.clone(),
                    display_name: entry.display_name.clone(),
                    quantization: entry.quantization.clone(),
                    artifact_format: entry.artifact_format.as_str().to_owned(),
                    context_length: entry.context_length,
                    size_mb: entry.gguf.size_bytes / (1024 * 1024),
                    ram_mb: entry.ram_bytes / (1024 * 1024),
                    recent_demand: demand.get(&entry.model_id).copied().unwrap_or(0),
                    max_output_tokens: is_hosted.map(|hosted| hosted.max_output_tokens),
                    context_size: is_hosted.map(|hosted| hosted.context_size),
                    available: self.store_dir.join(&entry.gguf.file_name).is_file(),
                    hosted: is_hosted.is_some(),
                    state,
                    state_detail: detail,
                }
            })
            .collect()
    }

    /// The hosted models, for Nodepool's routing.
    pub fn hosted_reports(&self) -> Vec<HostedReport> {
        self.models
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .map(|(model_id, hosted)| HostedReport {
                model_id: model_id.clone(),
                quantization: hosted.entry.quantization.clone(),
                max_output_tokens: hosted.max_output_tokens,
                context_size: hosted.context_size,
                backend_id: hosted.backend_id.clone(),
                device_class: hosted.device_class,
                max_concurrent: self.max_concurrent,
            })
            .collect()
    }

    /// The most output a request may ask for on a hosted model, or `None` when the model is not hosted.
    pub fn max_output_tokens(&self, model_id: &str) -> Option<u32> {
        self.models
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(model_id)
            .map(|hosted| hosted.max_output_tokens)
    }

    /// The trust tier the models are advertised under.
    pub fn trust_tier(&self) -> &str {
        &self.trust_tier
    }

    /// Requests one model runs at once. Nodepool never dispatches more than this.
    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }

    pub fn catalog_generation(&self) -> u64 {
        self.catalog_generation
    }

    /// Makes the hosted set `desired` at `threads` CPU threads per model, while the Worker keeps serving. A
    /// model no longer wanted stops once its running requests finish. A model that is missing is downloaded
    /// from peers, checked, planned, and loaded. A model that cannot start is reported, and the others stay up.
    pub async fn reconcile(
        &self,
        desired: &[String],
        threads: u32,
        limits: HostLimits,
    ) -> Result<(), HostError> {
        let catalog = self.catalog.clone().ok_or(HostError::NotConfigured)?;
        let _changes = self.reconcile_lock.lock().await;
        *self
            .desired
            .write()
            .unwrap_or_else(|error| error.into_inner()) = desired.to_vec();
        *self
            .limits
            .write()
            .unwrap_or_else(|error| error.into_inner()) = limits;
        if let Some(offer) = self.offer.as_ref() {
            offer.set_upload_limit(limits.upload_bytes_per_sec);
        }

        let current: Vec<(String, u32)> = self
            .models
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .map(|(id, hosted)| (id.clone(), hosted.threads))
            .collect();
        let (stop, start) = plan_changes(&current, desired, threads);
        for id in &stop {
            let removed = self
                .models
                .write()
                .unwrap_or_else(|error| error.into_inner())
                .remove(id);
            drop(removed);
            self.progress
                .write()
                .unwrap_or_else(|error| error.into_inner())
                .remove(id);
            tracing::info!(model_id = %id, "hosted model stopped");
        }

        if let Some(budget_bytes) = limits.disk_budget_bytes {
            self.enforce_disk_limit(&catalog, desired, budget_bytes);
        }

        let mut first_error = None;
        // Layers of a shared model stay as they are while the model is still wanted.
        let start: Vec<String> = start.into_iter().filter(|id| !self.is_shared(id)).collect();
        let groups = variant_groups(&start, |id| {
            catalog
                .model(id)
                .map(|entry| (entry.family.clone(), entry.gguf.size_bytes))
                .unwrap_or_else(|_| (id.to_owned(), 0))
        });
        for group in &groups {
            if let Err(error) = self.start_family(&catalog, group, threads, limits).await {
                first_error.get_or_insert(error);
            }
        }
        *self
            .threads
            .write()
            .unwrap_or_else(|error| error.into_inner()) = threads;
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(crate) fn set_progress(&self, model_id: &str, state: &'static str, detail: &str) {
        let mut progress = self
            .progress
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if progress.len() >= MAX_PROGRESS_ENTRIES && !progress.contains_key(model_id) {
            return;
        }
        progress.insert(
            model_id.to_owned(),
            Progress {
                state,
                detail: detail.to_owned(),
            },
        );
    }

    fn touch(&self, file_name: &str) {
        self.last_used
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .insert(file_name.to_owned(), SystemTime::now());
    }

    /// Keeps the files of the models wanted and hosted, and removes the least recently used other catalog
    /// files until the catalog files on disk fit the budget.
    fn enforce_disk_limit(&self, catalog: &Catalog, desired: &[String], budget_bytes: u64) {
        let mut keep = BTreeSet::new();
        for id in desired.iter().cloned().chain(self.model_ids()) {
            if let Ok(entry) = catalog.model(&id) {
                keep.insert(entry.gguf.file_name.clone());
            }
        }
        let catalog_files: Vec<String> = catalog
            .models
            .iter()
            .map(|entry| entry.gguf.file_name.clone())
            .collect();
        let last_used = self
            .last_used
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        enforce_disk_budget(
            &self.store_dir,
            &catalog_files,
            &keep,
            budget_bytes,
            &last_used,
        );
    }

    /// Whether a model of this family is hosted. A Worker hosts one size of each family.
    fn hosts_family(&self, family: &str) -> bool {
        self.models
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .any(|hosted| hosted.entry.family == family)
    }

    /// Hosts one size of a model family. `group` lists the family's sizes that are wanted, the larger file first.
    /// The first size whose window reaches `PREFERRED_MIN_WINDOW`, or all the model can use, is hosted; when none does, the size with the
    /// largest window is. The other sizes are not hosted, and the Worker page says so.
    async fn start_family(
        &self,
        catalog: &Catalog,
        group: &[String],
        threads: u32,
        limits: HostLimits,
    ) -> Result<(), HostError> {
        let Some(first) = group.first() else {
            return Ok(());
        };
        let family = catalog
            .model(first)
            .map_err(|_| model_error(first, "the model is not in the signed catalog"))?
            .family
            .clone();
        if self.hosts_family(&family) {
            for id in group {
                self.set_progress(id, "skipped", "");
            }
            return Ok(());
        }

        let mut prepared: Vec<PreparedModel> = Vec::new();
        let mut first_error: Option<HostError> = None;
        for id in group {
            match self.prepare_model(catalog, id, limits).await {
                Ok(model) => {
                    let preferred = has_preferred_window(&model);
                    prepared.push(model);
                    if preferred {
                        break;
                    }
                }
                Err(error) => {
                    // A model that waits for other Workers keeps saying so.
                    if !self.is_waiting(id) {
                        self.set_progress(id, "failed", &error.to_string());
                    }
                    first_error.get_or_insert(error);
                }
            }
        }
        if prepared.is_empty() {
            return first_error.map_or(Ok(()), Err);
        }
        // The loop stops at the first size that reaches the preferred window, which is then the last one prepared.
        // Otherwise the size with the largest window is used; on a tie, the larger file.
        let chosen_index = prepared
            .iter()
            .position(has_preferred_window)
            .or_else(|| {
                prepared
                    .iter()
                    .enumerate()
                    .max_by_key(|(index, model)| {
                        (model.plan.context_per_slot, std::cmp::Reverse(*index))
                    })
                    .map(|(index, _)| index)
            })
            .unwrap_or(0);
        let chosen = prepared.swap_remove(chosen_index);
        for other in &prepared {
            self.set_progress(&other.entry.model_id, "skipped", "");
        }

        let id = chosen.entry.model_id.clone();
        let file_name = chosen.entry.gguf.file_name.clone();
        match self.load_prepared(chosen, threads).await {
            Ok(hosted) => {
                self.models
                    .write()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(id.clone(), Arc::new(hosted));
                self.set_progress(&id, "hosted", "");
                self.touch(&file_name);
                tracing::info!(model_id = %id, "hosted model is ready");
                Ok(())
            }
            Err(error) => {
                tracing::warn!(model_id = %id, %error, "hosted model could not start");
                self.set_progress(&id, "failed", &error.to_string());
                Err(error)
            }
        }
    }

    /// Gets one model onto this computer and plans its window, without loading it. The file is downloaded when it is
    /// missing and checked against the catalog. The window is what the memory free beside the hosted models allows.
    async fn prepare_model(
        &self,
        catalog: &Catalog,
        model_id: &str,
        limits: HostLimits,
    ) -> Result<PreparedModel, HostError> {
        let entry = catalog
            .model(model_id)
            .map_err(|_| model_error(model_id, "the model is not in the signed catalog"))?
            .clone();
        let backend = self.backend.as_ref().ok_or(HostError::NotConfigured)?;
        if !entry.artifact_format.is_hostable_now() {
            return Err(model_error(
                model_id,
                format!(
                    "the `{}` format cannot be hosted yet",
                    entry.artifact_format.as_str()
                ),
            ));
        }

        let model_path = self.store_dir.join(&entry.gguf.file_name);
        if !file_matches(&model_path, entry.gguf.size_bytes, &entry.gguf.sha256) {
            // Refuse before downloading: the weights and their working memory must fit what is free for models.
            let free = self.model_budget(backend.device_class, limits.vram_cap_percent)?;
            let weights_need = entry
                .gguf
                .size_bytes
                .saturating_add(working_bytes(entry.gguf.size_bytes));
            if weights_need >= free {
                self.mark_too_large(model_id, true);
                return Err(model_error(
                    model_id,
                    format!(
                        "the weights need {} MiB with working memory, but {} MiB is free for models here",
                        weights_need.div_ceil(1024 * 1024),
                        free / (1024 * 1024),
                    ),
                ));
            }
            self.set_progress(model_id, "downloading", "");
            let artifact = model_artifact(&entry);
            self.fetch_from_peers(&artifact, &model_path, limits.download_bytes_per_sec)
                .await?;
        }
        self.offer_file(model_id, &model_artifact(&entry), &model_path);

        self.set_progress(model_id, "loading", "");
        let summary = read_summary(&model_path).map_err(|error: GgufError| {
            model_error(model_id, format!("the file header cannot be read: {error}"))
        })?;
        check_quantization(&entry, &summary)?;

        let slots = self.max_concurrent.max(1) as u32;
        let usable = self.model_budget(backend.device_class, limits.vram_cap_percent)?;
        // The window is what the memory allows, bounded by the operator's cap (if one is set) and the model's own limit.
        let requested = self.context_size.unwrap_or(u32::MAX);
        let plan = plan_context(
            entry.gguf.size_bytes,
            &summary,
            requested,
            entry.context_length,
            slots,
            usable,
            self.max_output_tokens,
        )
        .map_err(|error| {
            self.mark_too_large(
                model_id,
                matches!(error, RuntimeError::InsufficientMemory(_)),
            );
            runtime_error(model_id, error)
        })?;
        self.mark_too_large(model_id, false);
        let budget = self.module_budget(backend.device_class, usable);
        Ok(PreparedModel {
            entry,
            model_path,
            plan,
            budget,
        })
    }

    fn mark_too_large(&self, model_id: &str, too_large: bool) {
        let mut marked = self
            .too_large
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if too_large {
            marked.insert(model_id.to_owned());
        } else {
            marked.remove(model_id);
        }
    }

    /// Loads a prepared model into its backend.
    async fn load_prepared(
        &self,
        prepared: PreparedModel,
        threads: u32,
    ) -> Result<HostedModel, HostError> {
        let backend = self.backend.as_ref().ok_or(HostError::NotConfigured)?;
        let slots = self.max_concurrent.max(1) as u32;
        let request = LoadRequest {
            model_path: prepared.model_path.to_string_lossy().into_owned(),
            engine_binary: backend.engine_binary.to_string_lossy().into_owned(),
            device_id: backend.device_id.clone(),
            context_size: prepared.plan.context_per_slot,
            parallel_slots: slots,
            threads,
            gpu_layers: 0,
            isolation: self.isolation_label().to_owned(),
            startup_timeout_ms: LOAD_TIMEOUT_MS,
            memory_budget: Some(prepared.budget),
        };
        let module = Arc::clone(&backend.module);
        let loaded = tokio::task::spawn_blocking(move || module.load(&request))
            .await
            .map_err(|error| HostError::Task(error.to_string()))?
            .map_err(module_error)?;
        Ok(HostedModel {
            entry: prepared.entry,
            handle: loaded.handle,
            module: Arc::clone(&backend.module),
            gate: RequestGate::new(slots as usize, self.max_queued),
            context_size: loaded.context_size,
            max_output_tokens: prepared.plan.max_output_tokens,
            required_bytes: prepared.plan.required_bytes,
            threads,
            backend_id: backend.entry.backend_id.clone(),
            device_class: backend.device_class,
        })
    }

    /// Replaces the hardware this host plans memory with. The Worker calls it before it changes the hosted set, so
    /// each model is planned against the memory that is free at that moment.
    pub fn refresh_inventory(&self, inventory: HardwareInventory) {
        *self
            .inventory
            .write()
            .unwrap_or_else(|error| error.into_inner()) = inventory;
    }

    /// The budget a module receives: the host's free RAM, and on an accelerator the memory the plan allowed there.
    fn module_budget(&self, device: DeviceClass, usable: u64) -> ModuleMemoryBudget {
        let ram = self
            .inventory
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .ram_available_bytes;
        ModuleMemoryBudget {
            available_ram_bytes: ram,
            available_vram_bytes: if device == DeviceClass::Cpu {
                0
            } else {
                usable
            },
        }
    }

    /// The memory a model may use on the device it runs on: what that device has free, less what the hosted
    /// models already hold.
    fn model_budget(&self, device: DeviceClass, vram_cap_percent: u8) -> Result<u64, HostError> {
        let inventory = self
            .inventory
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let free = if device == DeviceClass::Cpu {
            usable_for_model(inventory.ram_available_bytes, false)
        } else {
            let accelerator =
                inventory
                    .accelerator(device)
                    .ok_or_else(|| HostError::BackendUnavailable {
                        backend: self
                            .backend
                            .as_ref()
                            .map(|backend| backend.entry.backend_id.clone())
                            .unwrap_or_default(),
                        reason: format!("the {} device is no longer present", device.as_str()),
                    })?;
            let capped =
                accelerator.memory_total_bytes / 100 * u64::from(vram_cap_percent.clamp(1, 100));
            usable_for_model(capped.min(accelerator.memory_free_bytes), true)
        };
        Ok(free.saturating_sub(self.committed_bytes()))
    }

    /// The memory the hosted models hold, as their plans counted it.
    fn committed_bytes(&self) -> u64 {
        self.models
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .fold(0u64, |sum, hosted| {
                sum.saturating_add(hosted.required_bytes)
            })
            .saturating_add(self.layer_bytes.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn isolation_label(&self) -> &'static str {
        match self.isolation {
            IsolationPolicy::UnsafeDevelopmentHost => "unsafe-dev-host",
            _ => "required",
        }
    }

    /// Downloads one file from the swarm, for a model or a backend package.
    async fn fetch_from_peers(
        &self,
        artifact: &Artifact,
        destination: &Path,
        download_limit: Option<u64>,
    ) -> Result<(), HostError> {
        let metainfo = load_metainfo(&self.metainfo_dir, artifact).map_err(distribution_error)?;
        let peers = self.peers(artifact).await?;
        let sources = fetch(artifact, &metainfo, destination, &peers, download_limit)
            .await
            .map_err(distribution_error)?;
        self.credit(artifact, sources).await;
        Ok(())
    }

    /// Offers a complete model file to peers. A file that cannot be offered is logged, not fatal.
    fn offer_file(&self, label: &str, artifact: &Artifact, path: &Path) {
        let Some(offer) = self.offer.as_ref() else {
            return;
        };
        match load_metainfo(&self.metainfo_dir, artifact) {
            Ok(metainfo) => {
                if let Err(error) = offer.offer(label, metainfo, path.to_path_buf()) {
                    tracing::warn!(%error, "the model file could not be offered to peers");
                }
            }
            Err(error) => tracing::warn!(%error, "the model's metainfo is not available to offer"),
        }
    }

    fn hosted(&self, model_id: &str) -> Result<Arc<HostedModel>, HostError> {
        self.models
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(model_id)
            .cloned()
            .ok_or_else(|| HostError::NotHosted(model_id.to_owned()))
    }

    /// Runs one inference on a hosted model and returns the counts the engine reports.
    pub async fn infer(
        &self,
        model_id: &str,
        input: InferInput,
        sampling: SamplingParams,
    ) -> Result<InferenceOutput, HostError> {
        let hosted = self.hosted(model_id)?;
        let _slot = hosted.gate.enter().await?;
        let keep = Arc::clone(&hosted);
        tokio::task::spawn_blocking(move || -> Result<InferenceOutput, HostError> {
            let prompt = render_prompt(&keep, input)?;
            let request = completion_request(&keep, prompt, sampling);
            let mut content = String::new();
            let outcome = keep
                .module
                .generate(&request, &mut |piece: &str| {
                    content.push_str(piece);
                    true
                })
                .map_err(module_error)?;
            Ok(InferenceOutput {
                content,
                prompt_tokens: outcome.prompt_tokens,
                completion_tokens: outcome.completion_tokens,
                stop_type: outcome.stop_type,
            })
        })
        .await
        .map_err(|error| HostError::Task(error.to_string()))?
    }

    /// Scores an answer another Worker gave to `input`, with a hosted model.
    pub async fn score(
        &self,
        model_id: &str,
        input: InferInput,
        answer: String,
        max_tokens: u32,
        offset: u32,
    ) -> Result<ScoredAnswer, HostError> {
        let hosted = self.hosted(model_id)?;
        let slot = hosted.gate.enter().await?;
        tokio::task::spawn_blocking(move || {
            // Held until the engine is done, also when the caller has gone away.
            let _slot = slot;
            let prompt = render_prompt(&hosted, input)?;
            hosted
                .module
                .score(&ScoreRequest {
                    handle: hosted.handle,
                    prompt,
                    answer,
                    max_tokens,
                    offset,
                })
                .map_err(module_error)
        })
        .await
        .map_err(|error| HostError::Task(error.to_string()))?
    }

    /// Starts a streamed answer. The slot is taken before this returns, so a busy Worker refuses the call
    /// instead of opening an empty stream.
    pub async fn infer_stream(
        self: Arc<Self>,
        model_id: &str,
        input: InferInput,
        sampling: SamplingParams,
    ) -> Result<mpsc::Receiver<Result<StreamEvent, HostError>>, HostError> {
        let hosted = self.hosted(model_id)?;
        let slot = hosted.gate.enter().await?;
        let (tx, rx) = mpsc::channel(32);
        tokio::task::spawn_blocking(move || {
            // The slot is held until the answer is complete or the caller goes away.
            let _slot = slot;
            if let Err(error) = stream_answer(&hosted, input, sampling, &tx) {
                let _ = tx.blocking_send(Err(error));
            }
        });
        Ok(rx)
    }
}

/// A backend package this host has verified, installed, and opened.
struct PreparedBackend {
    entry: BackendEntry,
    device_class: DeviceClass,
    device_id: String,
    module: Arc<BackendModule>,
    engine_binary: PathBuf,
    zip_path: PathBuf,
}

/// Gets one backend package onto this computer, opens its module, and checks that the module is the one the
/// catalog names and that it finds the device the backend runs on.
async fn prepare_backend(
    candidate: &BackendEntry,
    config: &HostConfig,
    swarm: Option<&SwarmClient>,
) -> Result<PreparedBackend, HostError> {
    let store = config.store_dir.as_path();
    let zip_path = package_path(store, &candidate.package);
    let install = match verified_install(store, candidate) {
        Some(dir) => dir,
        None => {
            if verify_package_file(&zip_path, &candidate.package).is_err() {
                let artifact = package_artifact(candidate);
                let swarm = swarm.ok_or_else(|| HostError::BackendUnavailable {
                    backend: candidate.backend_id.clone(),
                    reason: "the package is not on this computer and there is no Nodepool link"
                        .to_owned(),
                })?;
                let metainfo =
                    load_metainfo(&config.metainfo_dir, &artifact).map_err(distribution_error)?;
                let peers = swarm
                    .peers(&artifact.infohash)
                    .await
                    .map_err(distribution_error)?;
                let sources = fetch(&artifact, &metainfo, &zip_path, &peers, None)
                    .await
                    .map_err(distribution_error)?;
                swarm.credit(&artifact.infohash, sources).await;
            }
            install_package(store, candidate, &zip_path).map_err(|error| {
                HostError::BackendUnavailable {
                    backend: candidate.backend_id.clone(),
                    reason: error.to_string(),
                }
            })?
        }
    };

    let module =
        BackendModule::open(&install.join(&candidate.module.library_file)).map_err(|error| {
            HostError::BackendUnavailable {
                backend: candidate.backend_id.clone(),
                reason: error.to_string(),
            }
        })?;
    let description = module.describe().map_err(module_error)?;
    if description.backend_id != candidate.backend_id {
        return Err(HostError::BackendUnavailable {
            backend: candidate.backend_id.clone(),
            reason: format!("the module reports itself as `{}`", description.backend_id),
        });
    }
    let device_class = device_for(candidate, &config.inventory, config.gpu_mode);
    if !description
        .device_classes
        .iter()
        .any(|class| class == device_class.as_str())
    {
        return Err(HostError::BackendUnavailable {
            backend: candidate.backend_id.clone(),
            reason: format!("the module does not run on {}", device_class.as_str()),
        });
    }
    let report = module.probe().map_err(module_error)?;
    let device_id = report
        .devices
        .iter()
        .find(|device| device.device_class == device_class.as_str())
        .map(|device| device.id.clone())
        .ok_or_else(|| HostError::BackendUnavailable {
            backend: candidate.backend_id.clone(),
            reason: format!("the module finds no {} device", device_class.as_str()),
        })?;
    Ok(PreparedBackend {
        entry: candidate.clone(),
        device_class,
        device_id,
        module: Arc::new(module),
        engine_binary: install.join(&candidate.module.engine_file),
        zip_path,
    })
}

/// The swarm artifact a model's GGUF file is fetched as.
pub fn model_artifact(entry: &ModelEntry) -> Artifact {
    Artifact {
        label: entry.model_id.clone(),
        file_name: entry.gguf.file_name.clone(),
        size_bytes: entry.gguf.size_bytes,
        sha256: entry.gguf.sha256.clone(),
        metainfo_sha256: entry.swarm.metainfo_sha256.clone(),
        infohash: entry.swarm.infohash.clone(),
        piece_length: entry.swarm.piece_length,
    }
}

/// The swarm artifact a backend package is fetched as.
pub fn package_artifact(backend: &BackendEntry) -> Artifact {
    Artifact {
        label: backend.backend_id.clone(),
        file_name: backend.package.file_name.clone(),
        size_bytes: backend.package.size_bytes,
        sha256: backend.package.sha256.clone(),
        metainfo_sha256: backend.package.swarm.metainfo_sha256.clone(),
        infohash: backend.package.swarm.infohash.clone(),
        piece_length: backend.package.swarm.piece_length,
    }
}

/// A model whose file is on this computer and planned for this host, ready to load.
struct PreparedModel {
    entry: ModelEntry,
    model_path: PathBuf,
    plan: ContextPlan,
    /// The memory the plan was made against, passed to the module so its offload fits the same budget.
    budget: ModuleMemoryBudget,
}

/// A smaller build is worth trying only when it can give a longer window, so a window as long as the model's own
/// limit is good enough: the other builds are then not even downloaded.
fn has_preferred_window(model: &PreparedModel) -> bool {
    window_is_enough(model.plan.context_per_slot, model.entry.context_length)
}

fn window_is_enough(window: u32, model_limit: u32) -> bool {
    window >= PREFERRED_MIN_WINDOW.min(model_limit)
}

/// Groups the models to start by family. Each group holds one family's sizes, the larger file first, and the groups
/// keep the order in which their families first appear in `ids`. `key` gives a model's family and file size.
fn variant_groups(ids: &[String], key: impl Fn(&str) -> (String, u64)) -> Vec<Vec<String>> {
    let mut groups: Vec<(String, Vec<(u64, String)>)> = Vec::new();
    for id in ids {
        let (family, size) = key(id.as_str());
        match groups.iter_mut().find(|(name, _)| *name == family) {
            Some((_, sizes)) => sizes.push((size, id.clone())),
            None => groups.push((family, vec![(size, id.clone())])),
        }
    }
    groups
        .into_iter()
        .map(|(_, mut sizes)| {
            sizes.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
            sizes.into_iter().map(|(_, id)| id).collect::<Vec<String>>()
        })
        .collect()
}

/// Refuses a model whose header names a different quantization than the catalog.
fn check_quantization(entry: &ModelEntry, summary: &GgufSummary) -> Result<(), HostError> {
    if let Some(label) = summary.file_type.and_then(file_type_label) {
        if label != entry.quantization {
            return Err(model_error(
                &entry.model_id,
                format!(
                    "the file's header says {label}, but the catalog says {}",
                    entry.quantization
                ),
            ));
        }
    }
    Ok(())
}

/// Reads one file, for the signed catalog and its signature.
fn read_file(path: &Path) -> Result<Vec<u8>, HostError> {
    std::fs::read(path).map_err(|source| HostError::Read {
        path: path.to_path_buf(),
        source,
    })
}

fn read_text(path: &Path) -> Result<String, HostError> {
    std::fs::read_to_string(path).map_err(|source| HostError::Read {
        path: path.to_path_buf(),
        source,
    })
}

fn render_prompt(hosted: &HostedModel, input: InferInput) -> Result<String, HostError> {
    match input {
        InferInput::Messages(messages) => {
            let turns: Vec<ChatTurn> = messages
                .into_iter()
                .map(|message| ChatTurn {
                    role: message.role,
                    content: message.content,
                })
                .collect();
            hosted
                .module
                .render(&RenderRequest {
                    handle: hosted.handle,
                    messages: turns,
                })
                .map(|rendered| rendered.prompt)
                .map_err(module_error)
        }
        InferInput::Prompt(prompt) => Ok(prompt),
    }
}

fn completion_request(
    hosted: &HostedModel,
    prompt: String,
    sampling: SamplingParams,
) -> GenerateRequest {
    GenerateRequest {
        handle: hosted.handle,
        prompt,
        max_new_tokens: sampling.max_new_tokens,
        temperature: sampling.temperature,
        top_p: sampling.top_p,
        stop: sampling.stop,
        seed: seed_for(sampling.temperature),
    }
}

/// Streams one answer into `tx`. Returns when the answer is complete, the caller is gone, or the module fails.
fn stream_answer(
    hosted: &HostedModel,
    input: InferInput,
    sampling: SamplingParams,
    tx: &mpsc::Sender<Result<StreamEvent, HostError>>,
) -> Result<(), HostError> {
    let prompt = render_prompt(hosted, input)?;
    let request = completion_request(hosted, prompt, sampling);
    let outcome = hosted
        .module
        .generate(&request, &mut |piece: &str| {
            tx.blocking_send(Ok(StreamEvent::Delta(piece.to_owned())))
                .is_ok()
        })
        .map_err(module_error)?;
    if outcome.stop_type == "cancelled" {
        // The caller went away. No final event is sent, so the request settles at its reservation.
        return Ok(());
    }
    let _ = tx.blocking_send(Ok(StreamEvent::Done {
        prompt_tokens: outcome.prompt_tokens,
        completion_tokens: outcome.completion_tokens,
        stop_type: outcome.stop_type,
    }));
    Ok(())
}

/// Greedy decoding is reproducible, so the seed only matters when sampling.
pub(crate) fn seed_for(temperature: f32) -> u32 {
    if temperature > 0.0 {
        rand::random::<u32>()
    } else {
        0
    }
}

/// The models to stop and the models to start so that `current` (id and thread count) becomes `desired` at
/// `threads`. A model running with another thread count is stopped and started again.
fn plan_changes(
    current: &[(String, u32)],
    desired: &[String],
    threads: u32,
) -> (Vec<String>, Vec<String>) {
    let stop = current
        .iter()
        .filter(|(id, running)| !desired.contains(id) || *running != threads)
        .map(|(id, _)| id.clone())
        .collect();
    let mut start: Vec<String> = Vec::new();
    for id in desired {
        let running = current
            .iter()
            .any(|(current_id, current_threads)| current_id == id && *current_threads == threads);
        if !running && !start.contains(id) {
            start.push(id.clone());
        }
    }
    (stop, start)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn eviction_removes_the_least_recently_used_files_until_the_rest_fit() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100);
        let files = vec![
            CachedModelFile {
                file_name: "old.gguf".to_owned(),
                size_bytes: GIB,
                last_used: SystemTime::UNIX_EPOCH,
            },
            CachedModelFile {
                file_name: "new.gguf".to_owned(),
                size_bytes: GIB,
                last_used: now,
            },
        ];
        let evict = plan_disk_evictions(&files, &BTreeSet::new(), GIB);
        assert_eq!(evict, vec!["old.gguf".to_owned()]);
    }

    #[test]
    fn eviction_never_removes_a_kept_file_even_when_over_the_budget() {
        let files = vec![CachedModelFile {
            file_name: "kept.gguf".to_owned(),
            size_bytes: 2 * GIB,
            last_used: SystemTime::UNIX_EPOCH,
        }];
        let keep: BTreeSet<String> = ["kept.gguf".to_owned()].into_iter().collect();
        assert!(plan_disk_evictions(&files, &keep, GIB).is_empty());
    }

    #[test]
    fn equally_old_files_are_removed_in_name_order() {
        let files = vec![
            CachedModelFile {
                file_name: "b.gguf".to_owned(),
                size_bytes: GIB,
                last_used: SystemTime::UNIX_EPOCH,
            },
            CachedModelFile {
                file_name: "a.gguf".to_owned(),
                size_bytes: GIB,
                last_used: SystemTime::UNIX_EPOCH,
            },
        ];
        assert_eq!(
            plan_disk_evictions(&files, &BTreeSet::new(), GIB),
            vec!["a.gguf".to_owned()]
        );
    }

    #[test]
    fn unchanged_models_keep_running() {
        let current = vec![("a".to_owned(), 4)];
        let (stop, start) = plan_changes(&current, &["a".to_owned()], 4);
        assert!(stop.is_empty() && start.is_empty());
    }

    #[test]
    fn unwanted_models_stop_and_new_ones_start() {
        let current = vec![("a".to_owned(), 4)];
        let (stop, start) = plan_changes(&current, &["b".to_owned()], 4);
        assert_eq!(stop, vec!["a".to_owned()]);
        assert_eq!(start, vec!["b".to_owned()]);
    }

    #[test]
    fn a_thread_change_restarts_every_hosted_model() {
        let current = vec![("a".to_owned(), 4)];
        let (stop, start) = plan_changes(&current, &["a".to_owned()], 8);
        assert_eq!(stop, vec!["a".to_owned()]);
        assert_eq!(start, vec!["a".to_owned()]);
    }

    #[test]
    fn a_full_gate_refuses_at_once_and_a_waiter_gets_the_freed_slot() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let gate = RequestGate::new(1, 1);
            let first = gate.enter().await.expect("the free slot");
            // A second caller waits in the line, so it is not refused yet.
            let waiter = tokio::spawn({
                let gate = Arc::new(gate);
                let waiting = Arc::clone(&gate);
                async move {
                    let permit = waiting.enter().await;
                    (permit.is_ok(), gate)
                }
            });
            tokio::task::yield_now().await;
            drop(first);
            let (granted, _gate) = waiter.await.expect("the waiter finishes");
            assert!(granted, "the waiter gets the freed slot");
        });
    }

    #[test]
    fn with_no_line_a_busy_slot_is_refused_at_once() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let gate = RequestGate::new(1, 0);
            let _held = gate.enter().await.expect("the free slot");
            assert!(matches!(gate.enter().await, Err(HostError::Busy)));
        });
    }

    #[test]
    fn a_quantization_that_disagrees_with_the_header_is_refused() {
        let entry = ModelEntry {
            model_id: "m".to_owned(),
            family: "m".to_owned(),
            display_name: "m".to_owned(),
            artifact_format: hivemind_model_catalog::ArtifactFormat::Gguf,
            quantization: "Q8_0".to_owned(),
            context_length: 4096,
            ram_bytes: GIB,
            gguf: hivemind_model_catalog::GgufPin {
                file_name: "m.gguf".to_owned(),
                size_bytes: GIB,
                sha256: "0".repeat(64),
            },
            swarm: hivemind_model_catalog::SwarmPin {
                metainfo_sha256: "0".repeat(64),
                infohash: "1".repeat(40),
                piece_length: 16 << 10,
            },
            license: hivemind_model_catalog::LicensePin {
                spdx: "MIT".to_owned(),
                text_sha256: "0".repeat(64),
                text_source: "https://example.org/license".to_owned(),
                model_card: "https://example.org/card".to_owned(),
            },
            prices: hivemind_model_catalog::PricePin {
                input_cpt_per_million_tokens: 1,
                output_cpt_per_million_tokens: 1,
            },
        };
        let summary = GgufSummary {
            version: 3,
            architecture: "llama".to_owned(),
            file_type: Some(15),
            context_length: None,
            layers: 1,
            kv_heads_total: 1,
            key_head_dim: 1,
            value_head_dim: 1,
        };
        assert!(matches!(
            check_quantization(&entry, &summary),
            Err(HostError::Model { reason, .. }) if reason.contains("Q4_K_M")
        ));
        let matching = GgufSummary {
            file_type: Some(7),
            ..summary
        };
        assert!(check_quantization(&entry, &matching).is_ok());
    }

    #[test]
    fn a_window_as_long_as_the_model_allows_needs_no_smaller_build() {
        assert!(window_is_enough(2048, 2048));
        assert!(!window_is_enough(2047, 2048));
        assert!(window_is_enough(4096, 32_768));
        assert!(!window_is_enough(3000, 32_768));
    }

    #[test]
    fn the_sizes_of_one_family_group_larger_first_and_families_keep_their_order() {
        let ids: Vec<String> = ["qwen-q4", "smol-q8", "qwen-q8", "smol-q4"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        let size = |id: &str| -> (String, u64) {
            match id {
                "qwen-q4" => ("qwen".to_owned(), 4_700),
                "qwen-q8" => ("qwen".to_owned(), 8_000),
                "smol-q8" => ("smol".to_owned(), 400),
                _ => ("smol".to_owned(), 230),
            }
        };
        assert_eq!(
            variant_groups(&ids, size),
            vec![
                vec!["qwen-q8".to_owned(), "qwen-q4".to_owned()],
                vec!["smol-q8".to_owned(), "smol-q4".to_owned()],
            ]
        );
    }

    #[test]
    fn a_host_with_no_catalog_offers_no_models_and_refuses_changes() {
        let host = LlmHost {
            catalog: None,
            backend: None,
            store_dir: PathBuf::from("."),
            metainfo_dir: PathBuf::from("."),
            isolation: IsolationPolicy::UnsafeDevelopmentHost,
            inventory: RwLock::new(HardwareInventory::default()),
            swarm: None,
            offer: None,
            announcer: Mutex::new(None),
            models: RwLock::new(BTreeMap::new()),
            progress: RwLock::new(BTreeMap::new()),
            desired: RwLock::new(Vec::new()),
            demand: RwLock::default(),
            limits: RwLock::new(HostLimits::default()),
            threads: RwLock::new(1),
            context_size: None,
            max_output_tokens: 512,
            max_concurrent: 1,
            max_queued: 0,
            trust_tier: "tier0_private".to_owned(),
            catalog_generation: 0,
            reconcile_lock: AsyncMutex::new(()),
            last_used: RwLock::new(HashMap::new()),
            too_large: RwLock::default(),
            layer_bytes: Default::default(),
        };
        assert!(host.catalog_summary().is_empty());
        assert!(host.model_ids().is_empty());
        assert!(host.backend_summary().is_none());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        assert!(matches!(
            runtime.block_on(host.reconcile(&[], 1, HostLimits::default())),
            Err(HostError::NotConfigured)
        ));
    }
}
