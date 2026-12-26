//! Lets this Worker hold part of a model that is too large for it, together with the account's other Workers.
//!
//! Nothing has to be set up: a chosen model that does not fit is offered to Nodepool with its sizes, Nodepool says
//! which layers to hold, and the Worker downloads only those, starts them, and reports them ready.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hivemind_llm_runtime::memory::working_bytes;
use hivemind_llm_runtime::{read_summary, IsolationPolicy, LayerEngine, LayerEngineConfig};
use hivemind_model_catalog::ModelEntry;
use hivemind_petals::shard::{GgufIndex, Part, ShardError, MAX_HEADER_BYTES};
use hivemind_proto::llm_inference_service_client::LlmInferenceServiceClient;
use hivemind_proto::{LlmLayerLayout, SyncLlmLayersRequest};
use tokio::task::JoinHandle;

use crate::distribution::file_matches;
use crate::host::{model_artifact, HostError, LlmHost, NodepoolLink};
use crate::layers::{HeldLayers, LayerSlot};
use crate::report::nodepool_url;

/// Nodepool forgets a Worker after three of these.
const STEADY_INTERVAL: Duration = Duration::from_secs(30);
/// While layers load, or while more Workers are awaited.
const BUSY_INTERVAL: Duration = Duration::from_secs(5);
/// How long running requests may finish before their layers go.
const DRAIN_LIMIT: Duration = Duration::from_secs(60);
const LOAD_LIMIT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The first download of a header. Most headers are a few megabytes, nearly all of it the vocabulary.
const HEADER_GUESS: u64 = 4 << 20;

/// Where the account's other Workers reach this Worker's layer service, once that is known.
pub type LayerEndpoint = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// What a layer engine runs with on this Worker.
#[derive(Debug, Clone)]
pub(crate) struct EngineSetup {
    pub binary: PathBuf,
    pub threads: u32,
    pub gpu_layers: u32,
    pub isolation: IsolationPolicy,
}

/// The layers Nodepool gave this Worker.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Assigned {
    model_id: String,
    start: u32,
    end: u32,
    context_size: u32,
    sequences: u32,
}

/// A model's header, and the sizes Nodepool plans with.
struct Model {
    entry: ModelEntry,
    index: GgufIndex,
    layout: LlmLayerLayout,
}

struct LayerHost {
    host: Arc<LlmHost>,
    slot: LayerSlot,
    link: NodepoolLink,
    endpoint: LayerEndpoint,
    model: Option<Arc<Model>>,
    /// Memory that was free before any layers were loaded. Measuring it again with them loaded would count them
    /// twice or not at all, depending on how the system reports mapped files.
    free_bytes: u64,
    held: Option<Assigned>,
    loading: Option<(Assigned, JoinHandle<Result<HeldLayers, HostError>>)>,
    /// Nodepool knows this Worker as a layer holder.
    enrolled: bool,
}

/// Shares models that do not fit, for as long as the returned task runs.
pub fn spawn_layer_sharing(
    host: Arc<LlmHost>,
    slot: LayerSlot,
    link: NodepoolLink,
    endpoint: LayerEndpoint,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut sharing = LayerHost {
            host,
            slot,
            link,
            endpoint,
            model: None,
            free_bytes: 0,
            held: None,
            loading: None,
            enrolled: false,
        };
        loop {
            let wait = match sharing.round().await {
                Ok(wait) => wait,
                Err(error) => {
                    tracing::warn!(%error, "sharing a model with other Workers did not work this round");
                    BUSY_INTERVAL * 2
                }
            };
            tokio::time::sleep(wait).await;
        }
    })
}

impl LayerHost {
    async fn round(&mut self) -> Result<Duration, HostError> {
        let Some(entry) = self.host.too_large_model() else {
            self.stop().await;
            return Ok(BUSY_INTERVAL);
        };
        let model_id = entry.model_id.clone();
        if self
            .model
            .as_ref()
            .is_none_or(|model| model.entry.gguf.sha256 != entry.gguf.sha256)
        {
            self.stop().await;
            match load_model(&self.host, entry).await {
                Ok(model) => self.model = Some(Arc::new(model)),
                Err(error) => {
                    self.host
                        .set_progress(&model_id, "failed", &error.to_string());
                    return Err(error);
                }
            }
        }
        let Some(model) = self.model.clone() else {
            return Ok(BUSY_INTERVAL);
        };
        self.collect_loaded(&model_id).await;
        if self.held.is_none() && self.loading.is_none() {
            self.free_bytes = self.host.layer_budget()?;
        }
        let wanted = self.sync(&model).await?;
        let current = self
            .held
            .as_ref()
            .or(self.loading.as_ref().map(|(target, _)| target));
        if current != wanted.as_ref() {
            self.change(&model, wanted).await?;
        }
        Ok(if self.held.is_some() {
            STEADY_INTERVAL
        } else {
            BUSY_INTERVAL
        })
    }

    /// Tells Nodepool what is here and returns what should be.
    async fn sync(&mut self, model: &Model) -> Result<Option<Assigned>, HostError> {
        let Some(endpoint) = (self.endpoint)() else {
            return Ok(self.held.clone());
        };
        let held = self.held.as_ref();
        let request = SyncLlmLayersRequest {
            model_id: model.entry.model_id.clone(),
            layout: Some(model.layout),
            free_bytes: self.free_bytes,
            endpoint,
            max_concurrent: u32::try_from(self.host.max_concurrent()).unwrap_or(1),
            ready_start_layer: held.map_or(0, |held| held.start),
            ready_end_layer: held.map_or(0, |held| held.end),
            ready_context_size: held.map_or(0, |held| held.context_size),
            ..Default::default()
        };
        let Some(reply) = self.call(request).await? else {
            return Ok(self.held.clone());
        };
        self.enrolled = true;
        if reply.end_layer <= reply.start_layer {
            self.host
                .set_progress(&model.entry.model_id, "waiting", &reply.status_message);
            return Ok(None);
        }
        Ok(Some(Assigned {
            model_id: model.entry.model_id.clone(),
            start: reply.start_layer,
            end: reply.end_layer,
            context_size: reply.context_size,
            sequences: reply.max_concurrent.max(1),
        }))
    }

    /// Sends one report. Nothing is returned while this Worker is not registered.
    async fn call(
        &self,
        mut request: SyncLlmLayersRequest,
    ) -> Result<Option<hivemind_proto::SyncLlmLayersResponse>, HostError> {
        let Some((token, worker_id)) = (self.link.identity)() else {
            return Ok(None);
        };
        request.token = token;
        request.worker_id = worker_id;
        let address = self
            .link
            .endpoint
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let failed = |reason: String| HostError::Distribution(format!("Nodepool: {reason}"));
        let channel = tonic::transport::Endpoint::from_shared(nodepool_url(&address))
            .map_err(|error| failed(error.to_string()))?
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(CONNECT_TIMEOUT * 4)
            .connect()
            .await
            .map_err(|error| failed(error.to_string()))?;
        let reply = LlmInferenceServiceClient::new(channel)
            .sync_llm_layers(request)
            .await
            .map_err(|status| failed(status.message().to_owned()))?
            .into_inner();
        Ok(Some(reply))
    }

    /// Takes over the layers once their load is done.
    async fn collect_loaded(&mut self, model_id: &str) {
        if !self
            .loading
            .as_ref()
            .is_some_and(|(_, task)| task.is_finished())
        {
            return;
        }
        let Some((target, task)) = self.loading.take() else {
            return;
        };
        let outcome = task
            .await
            .unwrap_or_else(|error| Err(HostError::Task(error.to_string())));
        match outcome {
            Ok(layers) => {
                tracing::info!(%model_id, start = target.start, end = target.end, "shared layers are ready");
                let detail = format!("{}-{}", target.start + 1, target.end);
                self.host.set_progress(model_id, "shared", &detail);
                self.slot.set(Some(Arc::new(layers)));
                self.held = Some(target);
            }
            Err(error) => {
                tracing::warn!(%model_id, %error, "shared layers could not start");
                self.host.reserve_layers(0);
                self.host
                    .set_progress(model_id, "failed", &error.to_string());
            }
        }
    }

    /// Drops what is held or loading and loads `wanted` instead.
    async fn change(
        &mut self,
        model: &Arc<Model>,
        wanted: Option<Assigned>,
    ) -> Result<(), HostError> {
        if let Some((_, task)) = self.loading.take() {
            task.abort();
            let _ = task.await;
        }
        let old = self.slot.set(None);
        self.held = None;
        let Some(target) = wanted else {
            retire(old).await;
            self.host.reserve_layers(0);
            return Ok(());
        };
        let setup = self.host.layer_engine()?;
        let weights = part_bytes(&model.index, &target)?;
        let cache = model
            .layout
            .cache_bytes
            .saturating_mul(u64::from(target.end - target.start))
            .saturating_mul(u64::from(target.context_size) * u64::from(target.sequences));
        let memory = weights
            .saturating_add(working_bytes(weights))
            .saturating_add(cache);
        self.host.reserve_layers(memory);
        let (host, model, job) = (Arc::clone(&self.host), Arc::clone(model), target.clone());
        let task = tokio::spawn(async move {
            // The old layers go first: both together may not fit.
            retire(old).await;
            load_layers(&host, &model, &job, setup, memory).await
        });
        self.loading = Some((target, task));
        Ok(())
    }

    /// Gives up sharing, once.
    async fn stop(&mut self) {
        if let Some((_, task)) = self.loading.take() {
            task.abort();
            let _ = task.await;
        }
        retire(self.slot.set(None)).await;
        self.held = None;
        self.model = None;
        self.host.reserve_layers(0);
        if self.enrolled {
            match self.call(SyncLlmLayersRequest::default()).await {
                Ok(_) => self.enrolled = false,
                Err(error) => tracing::debug!(%error, "Nodepool was not told yet"),
            }
        }
    }
}

impl Drop for LayerHost {
    fn drop(&mut self) {
        if let Some((_, task)) = self.loading.take() {
            task.abort();
        }
        self.slot.set(None);
    }
}

/// Lets running requests finish, then ends the engine.
async fn retire(layers: Option<Arc<HeldLayers>>) {
    if let Some(layers) = layers {
        let _ = tokio::time::timeout(DRAIN_LIMIT, layers.drain()).await;
    }
}

fn shard_error(error: ShardError) -> HostError {
    HostError::Distribution(error.to_string())
}

fn file_error(error: std::io::Error) -> HostError {
    HostError::Distribution(error.to_string())
}

fn part_bytes(index: &GgufIndex, target: &Assigned) -> Result<u64, HostError> {
    let mut bytes = index
        .part_bytes(Part::Layers {
            start: target.start,
            end: target.end,
        })
        .map_err(shard_error)?;
    if target.start == 0 {
        bytes = bytes.saturating_add(index.part_bytes(Part::Head).map_err(shard_error)?);
    }
    Ok(bytes)
}

/// The sizes Nodepool plans with. `cache_per_token` covers all layers.
fn layout(
    index: &GgufIndex,
    cache_per_token: u64,
    context: u32,
) -> Result<LlmLayerLayout, HostError> {
    let layers = index.layers();
    let size = |start: u32, end: u32| index.part_bytes(Part::Layers { start, end });
    let mut largest = 0;
    for layer in 0..layers.saturating_sub(1) {
        largest = largest.max(size(layer, layer + 1).map_err(shard_error)?);
    }
    let last = size(layers.saturating_sub(1), layers).map_err(shard_error)?;
    Ok(LlmLayerLayout {
        layers,
        layer_bytes: largest,
        head_bytes: index.part_bytes(Part::Head).map_err(shard_error)?,
        tail_bytes: last.saturating_sub(largest),
        cache_bytes: cache_per_token.div_ceil(u64::from(layers.max(1))),
        context_length: context,
    })
}

/// Files of one model all start with this, so the ones of other models can be told apart.
fn prefix(entry: &ModelEntry) -> &str {
    entry.gguf.sha256.get(..16).unwrap_or(&entry.gguf.sha256)
}

fn layer_dir(host: &LlmHost) -> Result<PathBuf, HostError> {
    let dir = host.store_dir().join("layers");
    std::fs::create_dir_all(&dir).map_err(file_error)?;
    Ok(dir)
}

/// Gets a model's header, from this computer or from peers, and nothing else of it.
async fn load_model(host: &LlmHost, entry: ModelEntry) -> Result<Model, HostError> {
    let dir = layer_dir(host)?;
    let header = dir.join(format!("{}.header", prefix(&entry)));
    let file_len = entry.gguf.size_bytes;
    let cached = std::fs::read(&header)
        .ok()
        .and_then(|bytes| GgufIndex::parse(&bytes, file_len).ok());
    let index = match cached {
        Some(index) => index,
        None => {
            let (index, bytes) = fetch_header(host, &entry, &dir).await?;
            let part = header.with_extension("header.new");
            std::fs::write(&part, bytes).map_err(file_error)?;
            std::fs::rename(&part, &header).map_err(file_error)?;
            index
        }
    };
    let summary = read_summary(&header)
        .map_err(|error| HostError::Distribution(format!("the model header: {error}")))?;
    let layout = layout(&index, summary.kv_bytes_per_token(), entry.context_length)?;
    Ok(Model {
        entry,
        index,
        layout,
    })
}

async fn fetch_header(
    host: &LlmHost,
    entry: &ModelEntry,
    dir: &Path,
) -> Result<(GgufIndex, Vec<u8>), HostError> {
    let file_len = entry.gguf.size_bytes;
    let whole = host.store_dir().join(&entry.gguf.file_name);
    let sparse = dir.join(format!("{}.parts", prefix(entry)));
    let mut want = HEADER_GUESS.min(file_len);
    loop {
        let source = if has_whole_file(&whole, entry).await {
            whole.clone()
        } else {
            host.fetch_ranges(
                &model_artifact(entry),
                &sparse,
                std::slice::from_ref(&(0..want)),
            )
            .await?;
            sparse.clone()
        };
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(File::open(source).map_err(file_error)?, want),
            &mut bytes,
        )
        .map_err(file_error)?;
        match GgufIndex::parse(&bytes, file_len) {
            Ok(index) => {
                bytes.truncate(usize::try_from(index.header_len()).unwrap_or(usize::MAX));
                return Ok((index, bytes));
            }
            Err(ShardError::Incomplete) if want < file_len && want < MAX_HEADER_BYTES as u64 => {
                want = want.saturating_mul(4).min(file_len);
            }
            Err(error) => return Err(shard_error(error)),
        }
    }
}

async fn has_whole_file(path: &Path, entry: &ModelEntry) -> bool {
    let (path, size, sha256) = (
        path.to_path_buf(),
        entry.gguf.size_bytes,
        entry.gguf.sha256.clone(),
    );
    path.is_file()
        && tokio::task::spawn_blocking(move || file_matches(&path, size, &sha256))
            .await
            .unwrap_or(false)
}

/// Gets the layers onto this computer, cuts them out, and starts them.
async fn load_layers(
    host: &LlmHost,
    model: &Arc<Model>,
    target: &Assigned,
    setup: EngineSetup,
    memory: u64,
) -> Result<HeldLayers, HostError> {
    let entry = &model.entry;
    let dir = layer_dir(host)?;
    let mut parts = vec![(
        Part::Layers {
            start: target.start,
            end: target.end,
        },
        dir.join(format!(
            "{}.{}-{}.gguf",
            prefix(entry),
            target.start,
            target.end
        )),
    )];
    if target.start == 0 {
        parts.push((Part::Head, dir.join(format!("{}.head.gguf", prefix(entry)))));
    }
    let missing: Vec<(Part, PathBuf)> = parts
        .iter()
        .filter(|(_, path)| !path.is_file())
        .cloned()
        .collect();
    if !missing.is_empty() {
        let mut ranges = Vec::new();
        for (part, _) in &missing {
            ranges.extend(model.index.byte_ranges(*part).map_err(shard_error)?);
        }
        let bytes: u64 = ranges.iter().map(|range| range.end - range.start).sum();
        if let Some(budget) = host.limits().disk_budget_bytes {
            if bytes > budget {
                return Err(HostError::Distribution(format!(
                    "these layers need {} MiB of disk, more than the limit set for models",
                    bytes.div_ceil(1 << 20)
                )));
            }
        }
        let whole = host.store_dir().join(&entry.gguf.file_name);
        let sparse = dir.join(format!("{}.parts", prefix(entry)));
        let source = if has_whole_file(&whole, entry).await {
            whole
        } else {
            host.set_progress(&entry.model_id, "downloading", "");
            host.fetch_ranges(&model_artifact(entry), &sparse, &ranges)
                .await?;
            sparse.clone()
        };
        let model = Arc::clone(model);
        tokio::task::spawn_blocking(move || cut(&model.index, &source, &missing))
            .await
            .map_err(|error| HostError::Task(error.to_string()))??;
        let _ = std::fs::remove_file(&sparse);
    }
    remove_others(&dir, entry, &parts);
    host.set_progress(&entry.model_id, "loading", "");
    let engine = LayerEngine::start(
        &LayerEngineConfig {
            binary: setup.binary,
            head: parts.get(1).map(|(_, path)| path.clone()),
            layers: Some(parts[0].1.clone()),
            sequences: target.sequences,
            context_size: target.context_size,
            threads: setup.threads,
            gpu_layers: setup.gpu_layers,
            memory_bytes: memory,
            startup_timeout: LOAD_LIMIT,
        },
        &setup.isolation,
    )
    .await
    .map_err(|error| HostError::Model {
        model_id: entry.model_id.clone(),
        reason: error.to_string(),
    })?;
    Ok(HeldLayers::new(
        entry.model_id.clone(),
        target.start,
        target.end,
        engine,
    ))
}

/// Writes each part under another name first, so a part that is there is whole.
fn cut(index: &GgufIndex, source: &Path, parts: &[(Part, PathBuf)]) -> Result<(), HostError> {
    let mut source = File::open(source).map_err(file_error)?;
    for (part, path) in parts {
        let unfinished = path.with_extension(format!("{:016x}.new", rand::random::<u64>()));
        let written = (|| {
            let mut out = BufWriter::new(File::create(&unfinished).map_err(file_error)?);
            index
                .write_part(*part, &mut source, &mut out)
                .map_err(shard_error)?;
            out.flush().map_err(file_error)?;
            out.get_ref().sync_all().map_err(file_error)?;
            std::fs::rename(&unfinished, path).map_err(file_error)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&unfinished);
        }
        written?;
    }
    Ok(())
}

/// Removes parts this Worker no longer needs.
fn remove_others(dir: &Path, entry: &ModelEntry, keep: &[(Part, PathBuf)]) {
    let header = dir.join(format!("{}.header", prefix(entry)));
    let Ok(files) = std::fs::read_dir(dir) else {
        return;
    };
    for path in files.flatten().map(|file| file.path()) {
        if path != header && !keep.iter().any(|(_, kept)| *kept == path) {
            let _ = std::fs::remove_file(&path);
        }
    }
}
