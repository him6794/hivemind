//! Model server process: one llama-server per model, bound to loopback.
//!
//! The server listens only on 127.0.0.1 and requires a random per-process key.
//! The key is written to a permission-restricted temporary key file passed via
//! `--api-key-file` (never via `LLAMA_API_KEY` environment variables or CLI
//! arguments) and is wiped and removed when the server drops. Before the first
//! request, the server must refuse an unauthenticated call; otherwise startup
//! fails closed.
//!
//! Prompt caching is off, so `tokens_evaluated` reports every prompt token.
//! Both unary (`complete`) and SSE token-streaming (`complete_stream`) paths
//! are supported, along with hardware-aware GPU layer offload (`-ngl`) and
//! safe RAM/VRAM + KV-cache planning.

use std::collections::VecDeque;
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::isolation::{
    build_oci_spec, verify_no_symlink, IsolationPolicy, OciSandboxConfig, SandboxMounts,
    CONTAINER_API_KEY_FILE, CONTAINER_MODEL_FILE, CONTAINER_RUNTIME_DIR, CONTAINER_SOCKET_DIR,
};

/// Largest prompt accepted, in UTF-8 bytes.
pub const MAX_PROMPT_BYTES: usize = 64 * 1024;
/// Largest output a single request may ask for.
pub const MAX_NEW_TOKENS: u32 = 4096;
/// Largest response body read from the server.
pub const MAX_RESPONSE_BYTES: usize = 1 << 20;
/// Minimum safe context size when down-sizing for memory pressure.
pub const MIN_SAFE_CONTEXT: u32 = 512;
const MAX_CONTEXT: u32 = 131_072;
const MAX_THREADS: u32 = 256;
const LOG_TAIL_BYTES: usize = 16 * 1024;
const POLL: Duration = Duration::from_millis(100);
const RAM_HEADROOM_FLOOR_BYTES: u64 = 256 * 1024 * 1024;
const VRAM_HEADROOM_FLOOR_BYTES: u64 = 256 * 1024 * 1024;

/// Target compute backend for `llama-server` layer offloading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuBackend {
    #[default]
    Auto,
    Cpu,
    Cuda,
    Metal,
    Vulkan,
    Rocm,
}

impl GpuBackend {
    /// Whether this backend can offload transformer layers to device VRAM/unified memory.
    pub fn supports_offload(self) -> bool {
        !matches!(self, Self::Cpu)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
            Self::Metal => "metal",
            Self::Vulkan => "vulkan",
            Self::Rocm => "rocm",
        }
    }
}

/// How `-ngl` (number of GPU layers) is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuOffloadPolicy {
    /// Compute safe `-ngl` automatically from `HardwareMemoryBudget` (or 0 if CPU-only).
    #[default]
    Auto,
    /// Offload an exact number of layers (`0` forces pure CPU).
    Fixed(u32),
    /// Offload all layers (`999` sentinel understood by `llama-server`).
    All,
}

/// Host RAM / VRAM snapshot used to calculate a safe `-ngl` and context plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareMemoryBudget {
    pub available_ram_bytes: u64,
    pub available_vram_bytes: u64,
    pub backend: GpuBackend,
}

/// Safe resource allocation computed for loading a GGUF model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffloadPlan {
    pub backend: GpuBackend,
    pub gpu_layers: u32,
    pub effective_context_size: u32,
    pub estimated_kv_cache_bytes: u64,
    pub estimated_vram_bytes: u64,
    pub estimated_ram_bytes: u64,
}

/// Computes a safe `-ngl` layer count and context/KV-cache cap from model size,
/// layer count, and available host RAM/VRAM.
///
/// Reserves safety headroom (15% or at least 256 MiB for RAM; 10% or at least
/// 256 MiB for VRAM when a GPU backend is active) so the host does not OOM.
pub fn compute_safe_offload_plan(
    model_bytes: u64,
    total_layers: u32,
    requested_context: u32,
    max_catalog_context: u32,
    budget: HardwareMemoryBudget,
    kv_bytes_per_token: u64,
) -> Result<OffloadPlan, RuntimeError> {
    if model_bytes == 0 {
        return Err(RuntimeError::InvalidConfig("model_bytes must be positive"));
    }
    if requested_context == 0 || requested_context > MAX_CONTEXT {
        return Err(RuntimeError::InvalidConfig(
            "context size must be 1 to 131072",
        ));
    }
    if max_catalog_context == 0 || requested_context > max_catalog_context {
        return Err(RuntimeError::InvalidConfig(
            "context size exceeds the model catalog limit",
        ));
    }

    if kv_bytes_per_token == 0 {
        return Err(RuntimeError::InvalidConfig(
            "the KV cache needs a positive size per token",
        ));
    }
    let layers = total_layers.max(1);
    let usable_ram = usable_memory(budget.available_ram_bytes, 15, RAM_HEADROOM_FLOOR_BYTES);
    let usable_vram = if budget.backend.supports_offload() && budget.available_vram_bytes > 0 {
        usable_memory(budget.available_vram_bytes, 10, VRAM_HEADROOM_FLOOR_BYTES)
    } else {
        0
    };

    // Compute buffer + runtime working set overhead (~12% of model weights, min 64 MiB).
    let runtime_overhead = (model_bytes / 8).max(64 * 1024 * 1024);

    // Pick the largest safe context <= requested_context (halving down to MIN_SAFE_CONTEXT).
    let total_usable = usable_ram.saturating_add(usable_vram);
    let mut effective_context = requested_context;
    loop {
        let kv_bytes = kv_bytes_per_token.saturating_mul(u64::from(effective_context));
        let needed_total = model_bytes
            .saturating_add(kv_bytes)
            .saturating_add(runtime_overhead);
        if needed_total <= total_usable {
            break;
        }
        if effective_context <= MIN_SAFE_CONTEXT {
            return Err(RuntimeError::InsufficientMemory(format!(
                "model requires at least {} MiB (with {effective_context} ctx), but only {} MiB usable RAM+VRAM is available",
                needed_total.div_ceil(1024 * 1024),
                total_usable / (1024 * 1024),
            )));
        }
        effective_context = (effective_context / 2).max(MIN_SAFE_CONTEXT);
    }

    let kv_bytes = kv_bytes_per_token.saturating_mul(u64::from(effective_context));
    let bytes_per_layer = model_bytes.div_ceil(u64::from(layers));

    let (gpu_layers, vram_used, ram_used) = if usable_vram == 0 {
        let ram_total = model_bytes
            .saturating_add(kv_bytes)
            .saturating_add(runtime_overhead);
        if ram_total > usable_ram {
            return Err(RuntimeError::InsufficientMemory(format!(
                "CPU execution requires {} MiB RAM, only {} MiB usable",
                ram_total.div_ceil(1024 * 1024),
                usable_ram / (1024 * 1024),
            )));
        }
        (0u32, 0u64, ram_total)
    } else {
        // Reserve GPU compute buffer overhead (~64 MiB or half of runtime_overhead) in VRAM first.
        let gpu_overhead = (runtime_overhead / 2).min(usable_vram);
        let vram_for_weights_and_kv = usable_vram.saturating_sub(gpu_overhead);
        // If KV cache fits in VRAM alongside at least 1 layer, place KV cache in VRAM.
        let (kv_in_vram, vram_for_layers) =
            if vram_for_weights_and_kv >= kv_bytes.saturating_add(bytes_per_layer) {
                (true, vram_for_weights_and_kv - kv_bytes)
            } else {
                (false, vram_for_weights_and_kv)
            };
        let max_gpu_layers =
            (vram_for_layers / bytes_per_layer.max(1)).min(u64::from(layers)) as u32;
        let vram_weights = u64::from(max_gpu_layers)
            .saturating_mul(bytes_per_layer)
            .min(model_bytes);
        let ram_weights = model_bytes.saturating_sub(vram_weights);
        let vram_total = vram_weights
            .saturating_add(if kv_in_vram { kv_bytes } else { 0 })
            .saturating_add(if max_gpu_layers > 0 { gpu_overhead } else { 0 });
        let ram_total = ram_weights
            .saturating_add(if kv_in_vram { 0 } else { kv_bytes })
            .saturating_add(runtime_overhead);
        if ram_total > usable_ram {
            return Err(RuntimeError::InsufficientMemory(format!(
                "hybrid offload still requires {} MiB host RAM, only {} MiB usable",
                ram_total.div_ceil(1024 * 1024),
                usable_ram / (1024 * 1024),
            )));
        }
        (max_gpu_layers, vram_total, ram_total)
    };

    Ok(OffloadPlan {
        backend: if gpu_layers == 0 {
            GpuBackend::Cpu
        } else {
            budget.backend
        },
        gpu_layers,
        effective_context_size: effective_context,
        estimated_kv_cache_bytes: kv_bytes,
        estimated_vram_bytes: vram_used,
        estimated_ram_bytes: ram_used,
    })
}

/// Memory left for a model after the headroom: `reserve_percent` of `total`, or `floor_bytes` when that
/// is larger, is kept free.
pub(crate) fn usable_memory(total: u64, reserve_percent: u64, floor_bytes: u64) -> u64 {
    let pct_reserve = total.saturating_mul(reserve_percent) / 100;
    let reserve = pct_reserve.max(floor_bytes);
    total.saturating_sub(reserve)
}

/// How to start one model server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub binary: PathBuf,
    pub model: PathBuf,
    pub context_size: u32,
    pub threads: u32,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
    /// Target hardware backend (CPU / CUDA / Metal / Vulkan / ROCm / Auto).
    pub gpu_backend: GpuBackend,
    /// Layer offload policy (`Auto`, `Fixed(n)`, or `All`).
    pub gpu_layers: GpuOffloadPolicy,
    /// Optional host RAM/VRAM budget used when `gpu_layers == GpuOffloadPolicy::Auto`.
    pub memory_budget: Option<HardwareMemoryBudget>,
    /// Optional GGUF byte size & transformer layer count for safe auto-offload calculation.
    pub model_bytes: Option<u64>,
    pub total_layers: Option<u32>,
    /// Optional catalog maximum context length to clamp auto-planned context.
    pub max_catalog_context: Option<u32>,
    /// Requests the server decodes at once (`-np`). Each slot gets `context_size` tokens of its own, so
    /// the server's total context is `context_size * parallel_slots`. Must be 1 to 8.
    pub parallel_slots: u32,
}

impl ServerConfig {
    /// Creates a standard `ServerConfig` with sensible CPU/auto defaults.
    pub fn new(binary: PathBuf, model: PathBuf, context_size: u32, threads: u32) -> Self {
        Self {
            binary,
            model,
            context_size,
            threads,
            startup_timeout: Duration::from_secs(120),
            request_timeout: Duration::from_secs(300),
            gpu_backend: GpuBackend::Auto,
            gpu_layers: GpuOffloadPolicy::Auto,
            memory_budget: None,
            model_bytes: None,
            total_layers: None,
            max_catalog_context: None,
            parallel_slots: 1,
        }
    }

    /// Resolves effective `(gpu_layers, effective_context_size)` before launching.
    pub fn resolve_launch_plan(&self) -> Result<(u32, u32), RuntimeError> {
        validate_config(self)?;
        match self.gpu_layers {
            GpuOffloadPolicy::Fixed(n) => {
                let effective = if self.gpu_backend == GpuBackend::Cpu {
                    0
                } else {
                    n
                };
                Ok((effective, self.context_size))
            }
            GpuOffloadPolicy::All => {
                let effective = if self.gpu_backend == GpuBackend::Cpu {
                    0
                } else {
                    999
                };
                Ok((effective, self.context_size))
            }
            GpuOffloadPolicy::Auto => {
                if let (Some(budget), Some(model_bytes)) = (self.memory_budget, self.model_bytes) {
                    // The KV cache is sized from the model's own header, as `gguf::KV_CACHE_TYPE` stores it.
                    let summary = crate::gguf::read_summary(&self.model).map_err(|_| {
                        RuntimeError::InvalidConfig(
                            "the model header cannot be read to size its KV cache",
                        )
                    })?;
                    let layers = self.total_layers.unwrap_or(summary.layers);
                    let max_ctx = self.max_catalog_context.unwrap_or(self.context_size);
                    let plan = compute_safe_offload_plan(
                        model_bytes,
                        layers,
                        self.context_size,
                        max_ctx,
                        budget,
                        // Every slot holds a full window, so the KV cache grows with the slots.
                        summary
                            .kv_bytes_per_token()
                            .saturating_mul(u64::from(self.parallel_slots)),
                    )?;
                    Ok((plan.gpu_layers, plan.effective_context_size))
                } else if self.gpu_backend == GpuBackend::Cpu
                    || self.gpu_backend == GpuBackend::Auto
                {
                    Ok((0, self.context_size))
                } else {
                    // Explicit GPU backend without explicit budget: offload all layers.
                    Ok((999, self.context_size))
                }
            }
        }
    }
}

/// Most stop sequences one request may carry.
pub const MAX_STOP_SEQUENCES: usize = 16;
/// Largest single stop sequence, in UTF-8 bytes.
pub const MAX_STOP_SEQUENCE_BYTES: usize = 256;

/// One completion request.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionRequest {
    pub prompt: String,
    pub max_new_tokens: u32,
    /// 0 is greedy and reproducible on one machine. The valid range is 0 to 2.
    pub temperature: f32,
    /// Nucleus sampling threshold in (0, 1]. None uses the server default.
    pub top_p: Option<f32>,
    /// Stop sequences forwarded to llama-server.
    pub stop: Vec<String>,
    pub seed: u32,
}

/// One chat turn, rendered into a prompt by the model's own chat template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// `system`, `user`, or `assistant`.
    pub role: String,
    pub content: String,
}

/// Most chat turns one request may carry.
pub const MAX_CHAT_MESSAGES: usize = 128;

/// The server's answer, with the counts the price is computed from.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionResponse {
    pub content: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub stop_type: String,
    pub prompt_per_second: f64,
    pub predicted_per_second: f64,
}

/// One incremental chunk emitted by `LlamaServer::complete_stream`.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamChunk {
    pub delta: String,
    pub stop: bool,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub stop_type: Option<String>,
    pub prompt_per_second: Option<f64>,
    pub predicted_per_second: Option<f64>,
}

/// Failures starting, using, or stopping a model server.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("isolation is not available: {0}")]
    IsolationUnavailable(&'static str),
    #[error("invalid configuration: {0}")]
    InvalidConfig(&'static str),
    #[error("insufficient host memory or VRAM: {0}")]
    InsufficientMemory(String),
    #[error("invalid request: {0}")]
    InvalidRequest(&'static str),
    #[error("server failed to start: {0}")]
    Startup(String),
    #[error("server process failed: {0}")]
    Process(String),
    #[error("request to the server failed: {0}")]
    Transport(String),
    #[error("server answered with HTTP {0}")]
    Status(u16),
    #[error("server response does not have the expected shape: {0}")]
    Response(String),
    #[error("the server truncated the prompt; the request is not charged")]
    PromptTruncated,
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Deserialize)]
struct RawTemplate {
    prompt: String,
}

/// One token of a scored answer, with the tokens the model finds most likely at its place.
#[derive(Debug, Clone, PartialEq)]
pub struct AnswerStep {
    pub token: i32,
    /// Token and log-probability, most likely first. Empty where the model would end the answer.
    pub top: Vec<(i32, f32)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnswerSteps {
    /// Tokens in the whole answer.
    pub answer_tokens: usize,
    pub steps: Vec<AnswerStep>,
}

/// How many of the most likely tokens a scored step names.
const SCORE_TOP: u32 = 20;
/// The most tokens one call scores.
const MAX_SCORED_TOKENS: usize = 256;

#[derive(Deserialize)]
struct RawTokens {
    tokens: Vec<i32>,
}

#[derive(Deserialize)]
struct RawScore {
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    completion_probabilities: Vec<RawStep>,
}

#[derive(Deserialize)]
struct RawStep {
    top_logprobs: Vec<RawLogprob>,
}

#[derive(Deserialize)]
struct RawLogprob {
    id: i32,
    logprob: f32,
}

#[derive(Deserialize)]
struct RawCompletion {
    content: String,
    tokens_evaluated: u64,
    tokens_predicted: u64,
    #[serde(default)]
    stop_type: String,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    timings: Option<RawTimings>,
}

#[derive(Deserialize)]
struct RawStreamChunk {
    #[serde(default)]
    content: String,
    #[serde(default)]
    stop: bool,
    #[serde(default)]
    tokens_evaluated: Option<u64>,
    #[serde(default)]
    tokens_predicted: Option<u64>,
    #[serde(default)]
    stop_type: Option<String>,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    timings: Option<RawTimings>,
}

#[derive(Deserialize)]
struct RawTimings {
    #[serde(default)]
    prompt_per_second: f64,
    #[serde(default)]
    predicted_per_second: f64,
}

/// What keeps a model server tied to this process. On Windows it is a job object that
/// kills the server when the job closes. The operating system closes the job when the
/// process exits, even when the process is killed and runs no destructors.
#[cfg(windows)]
pub(crate) type ProcessGuard = Option<KillOnCloseJob>;

#[cfg(not(windows))]
pub(crate) type ProcessGuard = ();

#[cfg(windows)]
pub(crate) fn bind_process_to_parent(child: &Child) -> Result<ProcessGuard, RuntimeError> {
    let Some(process) = child.raw_handle() else {
        return Err(RuntimeError::Startup(
            "model server has no process handle to bind".to_owned(),
        ));
    };
    KillOnCloseJob::for_process(process)
        .map(Some)
        .map_err(|err| {
            RuntimeError::Startup(format!(
                "could not bind the model server to a job object: {err}"
            ))
        })
}

#[cfg(not(windows))]
pub(crate) fn bind_process_to_parent(_child: &Child) -> Result<ProcessGuard, RuntimeError> {
    Ok(())
}

/// A job object configured to terminate its processes when the last handle closes.
#[cfg(windows)]
pub(crate) struct KillOnCloseJob {
    // Stored as an integer so the running server stays `Send` and `Sync`.
    handle: usize,
}

#[cfg(windows)]
impl KillOnCloseJob {
    fn for_process(process: *mut std::ffi::c_void) -> std::io::Result<Self> {
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        const LIMITS_BYTES: u32 =
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;

        // SAFETY: null security attributes and a null name are valid for an unnamed job.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // From here on the job belongs to `job`, so every early return closes it.
        let job = Self {
            handle: handle as usize,
        };
        // SAFETY: a zeroed limit struct is valid, and its fields are set before use.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `limits` is an initialized struct of the size passed for this class.
        let configured = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                std::ptr::addr_of!(limits).cast(),
                LIMITS_BYTES,
            )
        };
        if configured == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: both handles are valid for the duration of the call.
        let assigned = unsafe { AssignProcessToJobObject(handle, process) };
        if assigned == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

#[cfg(windows)]
impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        // SAFETY: the handle came from CreateJobObjectW and is closed only here.
        unsafe { CloseHandle(self.handle as *mut std::ffi::c_void) };
    }
}

/// The bridge that runs beside llama-server in the sandbox.
#[cfg(windows)]
const SANDBOX_BRIDGE_FILE: &str = "llm-sandbox-bridge.exe";
/// The lowest memory limit the sandbox job gets. It is a safety net: the memory plan sizes the context.
pub(crate) const SANDBOX_MIN_MEMORY_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// The proxy task of a sandboxed server. Dropping it stops the proxy.
struct MuxTask(tokio::task::JoinHandle<std::io::Result<()>>);

impl Drop for MuxTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The processes and handles of a sandboxed server. Dropping them ends both processes (the job closes), releases
/// the grants, stops the proxy, and removes the sandbox folder, in the order the fields are declared.
#[cfg(windows)]
struct SandboxedProcesses {
    server: std::os::windows::io::OwnedHandle,
    bridge: std::os::windows::io::OwnedHandle,
    _job: crate::sandbox_windows::Job,
    _grants: crate::sandbox_windows::Grants,
    _mux: MuxTask,
    _scratch: tempfile::TempDir,
}

/// What runs the server in a sandbox. Only Windows has one, so elsewhere the type cannot be built.
#[cfg(windows)]
type SandboxRuntime = SandboxedProcesses;
#[cfg(not(windows))]
type SandboxRuntime = std::convert::Infallible;

/// RAII temporary API key file with restricted permissions.
/// Wipes key bytes and deletes the file on Drop.
pub struct ApiKeyFile {
    path: PathBuf,
    len: usize,
}

impl ApiKeyFile {
    /// Creates a new uniquely named key file with owner-only permissions.
    pub fn create(api_key: &str) -> Result<Self, RuntimeError> {
        Self::create_in(&std::env::temp_dir(), api_key)
    }

    /// Creates the key file inside `dir`. The sandboxed server reads it from a folder it is granted.
    pub fn create_in(dir: &Path, api_key: &str) -> Result<Self, RuntimeError> {
        let mut suffix = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut suffix);
        let path = dir.join(format!("hivemind-llama-key-{}.key", hex::encode(suffix)));
        let payload = format!("{api_key}\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
        }

        #[cfg(not(unix))]
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
        }

        Ok(Self {
            path,
            len: payload.len(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ApiKeyFile {
    fn drop(&mut self) {
        if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(&self.path) {
            let zeros = vec![0u8; self.len.max(64)];
            let _ = file.write_all(&zeros);
            let _ = file.sync_all();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Builds the CLI arguments passed to `llama-server`.
/// Uses `--api-key-file` instead of `LLAMA_API_KEY` env var and applies the resolved `-ngl`.
pub fn build_server_args(
    model_path: &Path,
    port: u16,
    context_size: u32,
    threads: u32,
    gpu_layers: u32,
    api_key_file: &Path,
    parallel_slots: u32,
) -> Vec<String> {
    // llama-server splits its context across the slots, so the total is the per-slot window times the
    // number of slots. Each request keeps its full window.
    let total_context = context_size.saturating_mul(parallel_slots.max(1));
    vec![
        "-m".to_owned(),
        model_path.to_string_lossy().into_owned(),
        "--host".to_owned(),
        "127.0.0.1".to_owned(),
        "--port".to_owned(),
        port.to_string(),
        "-c".to_owned(),
        total_context.to_string(),
        "-t".to_owned(),
        threads.to_string(),
        "-ngl".to_owned(),
        gpu_layers.to_string(),
        "-np".to_owned(),
        parallel_slots.max(1).to_string(),
        "--cache-type-k".to_owned(),
        crate::gguf::KV_CACHE_TYPE.to_owned(),
        "--cache-type-v".to_owned(),
        crate::gguf::KV_CACHE_TYPE.to_owned(),
        // A quantized value cache needs flash attention, which llama-server does not always turn on by itself.
        "--flash-attn".to_owned(),
        "on".to_owned(),
        "--no-webui".to_owned(),
        "--no-slots".to_owned(),
        "--api-key-file".to_owned(),
        api_key_file.to_string_lossy().into_owned(),
    ]
}

/// A running model server. Dropping it kills the process and wipes the key file.
pub struct LlamaServer {
    child: Option<Child>,
    port: u16,
    base_url: String,
    api_key: String,
    _api_key_file: Option<ApiKeyFile>,
    _container: Option<Container>,
    _proxy: Option<MuxTask>,
    _process_guard: ProcessGuard,
    gpu_layers: u32,
    effective_context_size: u32,
    client: reqwest::Client,
    log_tail: Arc<Mutex<VecDeque<u8>>>,
    // Read only on Windows, where the sandbox exists; elsewhere it is always None.
    #[cfg_attr(not(windows), allow(dead_code))]
    sandbox: Option<SandboxRuntime>,
}

impl LlamaServer {
    /// Starts the server and waits until it reports healthy.
    pub async fn start(
        config: &ServerConfig,
        policy: IsolationPolicy,
    ) -> Result<Self, RuntimeError> {
        let backend = policy.require_backend()?;
        if backend == crate::isolation::ExecutionBackend::WindowsAppContainer {
            return Self::start_in_appcontainer(config).await;
        }
        let oci_config = match backend {
            crate::isolation::ExecutionBackend::Oci(oci) => {
                let model_bytes = std::fs::metadata(&config.model).map_or(0, |file| file.len());
                Some(oci.sized_for(model_bytes, config.threads))
            }
            _ => None,
        };
        let (gpu_layers, effective_context_size) = config.resolve_launch_plan()?;
        let port = free_loopback_port()?;
        let api_key = random_key();
        let api_key_file = ApiKeyFile::create(&api_key)?;

        let (mut command, container) = if let Some(sandbox) = oci_config.as_ref() {
            prepare_oci_command(
                sandbox,
                config,
                port,
                effective_context_size,
                gpu_layers,
                api_key_file.path(),
            )?
        } else {
            let mut cmd = Command::new(&config.binary);
            for (name, _) in std::env::vars_os() {
                if name.to_string_lossy().starts_with("LLAMA_") {
                    cmd.env_remove(name);
                }
            }
            let args = build_server_args(
                &config.model,
                port,
                effective_context_size,
                config.threads,
                gpu_layers,
                api_key_file.path(),
                config.parallel_slots,
            );
            cmd.args(&args);
            (cmd, None)
        };

        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|err| RuntimeError::Startup(err.to_string()))?;

        // Bind before anything else runs under the child. If the bind fails the child is
        // dropped here, and kill_on_drop stops it.
        // On non-Windows the guard is `()`, so the binding is unit by design.
        #[cfg_attr(not(windows), allow(clippy::let_unit_value))]
        let process_guard = bind_process_to_parent(&child)?;
        let log_tail = Arc::new(Mutex::new(VecDeque::with_capacity(LOG_TAIL_BYTES)));
        if let Some(stdout) = child.stdout.take() {
            spawn_drain(stdout, Arc::clone(&log_tail));
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_drain(stderr, Arc::clone(&log_tail));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(config.request_timeout)
            .build()
            .map_err(|err| RuntimeError::Startup(err.to_string()))?;

        // The container has no network, so its server listens on a socket file that is forwarded here.
        let (port, proxy) = match &container {
            Some(container) => {
                let (port, proxy) = forward_to_socket(oci_socket(container.bundle.path())).await?;
                (port, Some(proxy))
            }
            None => (port, None),
        };

        let mut server = Self {
            child: Some(child),
            port,
            base_url: format!("http://127.0.0.1:{port}"),
            api_key,
            _api_key_file: Some(api_key_file),
            _container: container,
            _proxy: proxy,
            _process_guard: process_guard,
            gpu_layers,
            effective_context_size,
            client,
            log_tail,
            sandbox: None,
        };
        server.wait_ready(config.startup_timeout).await?;
        server.check_key_is_enforced().await?;
        Ok(server)
    }

    /// Starts the server in the Windows AppContainer sandbox. The server and its bridge run in the container.
    /// The Worker reaches the bridge through a loopback proxy that carries the bytes over anonymous pipes, so
    /// nothing outside the container connects to the server directly.
    #[cfg(windows)]
    async fn start_in_appcontainer(config: &ServerConfig) -> Result<Self, RuntimeError> {
        let (gpu_layers, effective_context_size) = config.resolve_launch_plan()?;
        let port = free_loopback_port()?;
        let api_key = random_key();
        let scratch = tempfile::Builder::new()
            .prefix("hivemind-llm-sandbox-")
            .tempdir()
            .map_err(|error| {
                RuntimeError::Startup(format!("the sandbox folder could not be created: {error}"))
            })?;
        let api_key_file = ApiKeyFile::create_in(scratch.path(), &api_key)?;
        let runtime_dir = config
            .binary
            .parent()
            .ok_or(RuntimeError::IsolationUnavailable(
                "the engine path has no folder to grant",
            ))?
            .to_path_buf();
        let bridge = runtime_dir.join(SANDBOX_BRIDGE_FILE);
        if !bridge.is_file() {
            return Err(RuntimeError::IsolationUnavailable(
                "llm-sandbox-bridge.exe must sit beside llama-server in the runtime folder",
            ));
        }
        let server_args = build_server_args(
            &config.model,
            port,
            effective_context_size,
            config.threads,
            gpu_layers,
            api_key_file.path(),
            config.parallel_slots,
        );
        let read_files = vec![config.model.clone()];
        let memory_limit_bytes = config
            .model_bytes
            .unwrap_or(0)
            .saturating_mul(3)
            .max(SANDBOX_MIN_MEMORY_BYTES);
        let plan = crate::sandbox_windows::Plan {
            server_program: &config.binary,
            server_args: &server_args,
            bridge_program: &bridge,
            bridge_port: port,
            runtime_dir: &runtime_dir,
            read_files: &read_files,
            scratch_dir: scratch.path(),
            memory_limit_bytes,
        };
        let crate::sandbox_windows::Sandbox {
            server,
            bridge: bridge_process,
            job,
            grants,
            to_bridge,
            from_bridge,
            log,
        } = crate::sandbox_windows::start(&plan).map_err(|error| {
            RuntimeError::Startup(format!("the sandbox could not start: {error}"))
        })?;

        let proxy = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| {
                RuntimeError::Startup(format!("the proxy port could not be opened: {error}"))
            })?;
        let proxy_port = proxy
            .local_addr()
            .map_err(|error| RuntimeError::Startup(error.to_string()))?
            .port();
        let mux_task = tokio::spawn(crate::mux::run_proxy(
            proxy,
            tokio::fs::File::from_std(from_bridge),
            tokio::fs::File::from_std(to_bridge),
        ));
        let log_tail = Arc::new(Mutex::new(VecDeque::with_capacity(LOG_TAIL_BYTES)));
        spawn_drain(tokio::fs::File::from_std(log), Arc::clone(&log_tail));

        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(config.request_timeout)
            .build()
            .map_err(|err| RuntimeError::Startup(err.to_string()))?;
        let mut started = Self {
            child: None,
            port,
            base_url: format!("http://127.0.0.1:{proxy_port}"),
            api_key,
            _api_key_file: Some(api_key_file),
            _container: None,
            _proxy: None,
            _process_guard: None,
            gpu_layers,
            effective_context_size,
            client,
            log_tail,
            sandbox: Some(SandboxedProcesses {
                server,
                bridge: bridge_process,
                _job: job,
                _grants: grants,
                _mux: MuxTask(mux_task),
                _scratch: scratch,
            }),
        };
        started.wait_ready(config.startup_timeout).await?;
        started.check_key_is_enforced().await?;
        Ok(started)
    }

    #[cfg(not(windows))]
    async fn start_in_appcontainer(_config: &ServerConfig) -> Result<Self, RuntimeError> {
        Err(RuntimeError::IsolationUnavailable(
            "the AppContainer sandbox exists only on Windows",
        ))
    }

    /// Connects a client wrapper to an already running loopback server (used in tests).
    #[cfg(test)]
    pub(crate) fn connect_existing_for_test(port: u16, api_key: String) -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("test client");
        Self {
            child: None,
            port,
            base_url: format!("http://127.0.0.1:{port}"),
            api_key,
            _api_key_file: None,
            _container: None,
            _proxy: None,
            _process_guard: ProcessGuard::default(),
            gpu_layers: 0,
            effective_context_size: 2048,
            client,
            log_tail: Arc::new(Mutex::new(VecDeque::new())),
            sandbox: None,
        }
    }

    /// Port the server listens on, on 127.0.0.1.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Resolved `-ngl` GPU layer count used to start this server.
    pub fn gpu_layers(&self) -> u32 {
        self.gpu_layers
    }

    /// Effective context window size used to start this server.
    pub fn effective_context_size(&self) -> u32 {
        self.effective_context_size
    }

    /// Runs one unary completion and returns its counts.
    pub async fn complete(
        &self,
        request: &CompletionRequest,
    ) -> Result<CompletionResponse, RuntimeError> {
        validate_request(request)?;
        let body = build_completion_body(request, false);
        let response = self
            .client
            .post(format!("{}/completion", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|err| RuntimeError::Transport(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(RuntimeError::Status(status.as_u16()));
        }
        let bytes = read_capped(response).await?;
        let raw: RawCompletion = serde_json::from_slice(&bytes)
            .map_err(|err| RuntimeError::Response(err.to_string()))?;
        if raw.truncated {
            return Err(RuntimeError::PromptTruncated);
        }
        if raw.tokens_predicted > u64::from(request.max_new_tokens) {
            return Err(RuntimeError::Response(
                "more tokens were generated than requested".to_owned(),
            ));
        }
        let timings = raw.timings.unwrap_or(RawTimings {
            prompt_per_second: 0.0,
            predicted_per_second: 0.0,
        });
        Ok(CompletionResponse {
            content: raw.content,
            prompt_tokens: raw.tokens_evaluated,
            completion_tokens: raw.tokens_predicted,
            stop_type: raw.stop_type,
            prompt_per_second: timings.prompt_per_second,
            predicted_per_second: timings.predicted_per_second,
        })
    }

    /// Posts one JSON request to the engine and reads its JSON reply.
    async fn post_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<T, RuntimeError> {
        let response = self
            .client
            .post(format!("{}{path}", self.base_url))
            .bearer_auth(&self.api_key)
            .json(body)
            .send()
            .await
            .map_err(|err| RuntimeError::Transport(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(RuntimeError::Status(status.as_u16()));
        }
        let bytes = read_capped(response).await?;
        serde_json::from_slice(&bytes).map_err(|err| RuntimeError::Response(err.to_string()))
    }

    /// Walks up to `max_tokens` tokens of an answer this model did not write, and reads at each one what the model
    /// itself finds most likely there. In a longer answer half of them are its first tokens, which say the most, and
    /// `offset` picks where the other half starts.
    pub async fn score(
        &self,
        prompt: &str,
        answer: &str,
        max_tokens: usize,
        offset: usize,
    ) -> Result<AnswerSteps, RuntimeError> {
        if prompt.is_empty() || answer.is_empty() {
            return Err(RuntimeError::InvalidRequest("prompt or answer is empty"));
        }
        if prompt.len() > MAX_PROMPT_BYTES || answer.len() > MAX_RESPONSE_BYTES {
            return Err(RuntimeError::InvalidRequest("prompt or answer is too long"));
        }
        // The prompt is read as `complete` reads it. The answer is text: a control token spelled out in it is not one.
        let mut tokens: Vec<i32> = self
            .post_json::<RawTokens>(
                "/tokenize",
                &serde_json::json!({ "content": prompt, "add_special": true, "parse_special": true }),
            )
            .await?
            .tokens;
        let answer: Vec<i32> = self
            .post_json::<RawTokens>(
                "/tokenize",
                &serde_json::json!({ "content": answer, "add_special": false, "parse_special": false }),
            )
            .await?
            .tokens;
        let window = max_tokens.min(MAX_SCORED_TOKENS).min(answer.len());
        let head = window - window / 2;
        let tail = head + offset % (answer.len() - window + 1);
        if tokens.len() + tail + window / 2 > self.effective_context_size() as usize {
            return Err(RuntimeError::InvalidRequest(
                "the answer is longer than this model's context",
            ));
        }
        let mut steps = Vec::with_capacity(window);
        for at in (0..head).chain(tail..tail + window / 2) {
            if at == tail {
                tokens.extend_from_slice(&answer[head..tail]);
            }
            let token = answer[at];
            let raw: RawScore = self
                .post_json(
                    "/completion",
                    &serde_json::json!({
                        "prompt": tokens, "n_predict": 1, "temperature": 0,
                        "n_probs": SCORE_TOP, "cache_prompt": true, "stream": false,
                    }),
                )
                .await?;
            if raw.truncated {
                return Err(RuntimeError::PromptTruncated);
            }
            let top = raw
                .completion_probabilities
                .into_iter()
                .next()
                .map(|step| {
                    step.top_logprobs
                        .into_iter()
                        .map(|entry| (entry.id, entry.logprob))
                        .collect()
                })
                .unwrap_or_default();
            steps.push(AnswerStep { token, top });
            tokens.push(token);
        }
        Ok(AnswerSteps {
            answer_tokens: answer.len(),
            steps,
        })
    }

    /// Renders chat messages into one prompt with the model's own chat template.
    /// Pass the result to `complete` as a raw prompt.
    pub async fn apply_template(&self, messages: &[ChatMessage]) -> Result<String, RuntimeError> {
        validate_messages(messages)?;
        let turns: Vec<serde_json::Value> = messages
            .iter()
            .map(|message| serde_json::json!({ "role": message.role, "content": message.content }))
            .collect();
        let response = self
            .client
            .post(format!("{}/apply-template", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&serde_json::json!({ "messages": turns }))
            .send()
            .await
            .map_err(|err| RuntimeError::Transport(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(RuntimeError::Status(status.as_u16()));
        }
        let bytes = read_capped(response).await?;
        let raw: RawTemplate = serde_json::from_slice(&bytes)
            .map_err(|err| RuntimeError::Response(err.to_string()))?;
        if raw.prompt.is_empty() {
            return Err(RuntimeError::Response(
                "chat template rendered an empty prompt".to_owned(),
            ));
        }
        Ok(raw.prompt)
    }

    /// Runs a streaming completion (`stream: true`) and returns a channel of incremental SSE chunks.
    pub async fn complete_stream(
        &self,
        request: &CompletionRequest,
    ) -> Result<mpsc::Receiver<Result<StreamChunk, RuntimeError>>, RuntimeError> {
        validate_request(request)?;
        let body = build_completion_body(request, true);
        let response = self
            .client
            .post(format!("{}/completion", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|err| RuntimeError::Transport(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(RuntimeError::Status(status.as_u16()));
        }

        let max_new = u64::from(request.max_new_tokens);
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            stream_sse_response(response, max_new, tx).await;
        });
        Ok(rx)
    }

    /// Stops the process and waits for it to exit.
    pub async fn shutdown(mut self) -> Result<(), RuntimeError> {
        if let Some(mut child) = self.child.take() {
            child.start_kill()?;
            child.wait().await?;
        }
        #[cfg(windows)]
        if let Some(sandbox) = self.sandbox.take() {
            crate::sandbox_windows::terminate(&sandbox.server);
            crate::sandbox_windows::terminate(&sandbox.bridge);
        }
        Ok(())
    }

    async fn wait_ready(&mut self, limit: Duration) -> Result<(), RuntimeError> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(child) = self.child.as_mut() {
                if let Some(status) = child.try_wait()? {
                    return Err(RuntimeError::Startup(format!(
                        "exited with {status}: {}",
                        self.log_text()
                    )));
                }
            }
            #[cfg(windows)]
            if let Some(sandbox) = self.sandbox.as_ref() {
                let code = crate::sandbox_windows::exit_code(&sandbox.server)
                    .map_err(|error| RuntimeError::Startup(error.to_string()))?;
                if let Some(code) = code {
                    return Err(RuntimeError::Startup(format!(
                        "exited with code {code}: {}",
                        self.log_text()
                    )));
                }
            }
            let healthy = match self
                .client
                .get(format!("{}/health", self.base_url))
                .send()
                .await
            {
                Ok(response) => response.status().is_success(),
                Err(_) => false,
            };
            if healthy {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(RuntimeError::Startup(format!(
                    "not ready after {limit:?}: {}",
                    self.log_text()
                )));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn check_key_is_enforced(&self) -> Result<(), RuntimeError> {
        let response = self
            .client
            .post(format!("{}/completion", self.base_url))
            .json(&serde_json::json!({ "prompt": "x", "n_predict": 1 }))
            .send()
            .await
            .map_err(|err| RuntimeError::Transport(err.to_string()))?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            Ok(())
        } else {
            Err(RuntimeError::Startup(format!(
                "an unauthenticated request got HTTP {} instead of 401",
                response.status().as_u16()
            )))
        }
    }

    fn log_text(&self) -> String {
        let tail = self.log_tail.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes: Vec<u8> = tail.iter().copied().collect();
        let text = String::from_utf8_lossy(&bytes);
        let start = text.len().saturating_sub(2048);
        let start = (start..text.len())
            .find(|index| text.is_char_boundary(*index))
            .unwrap_or(text.len());
        text[start..].to_owned()
    }
}

fn prepare_oci_command(
    sandbox: &OciSandboxConfig,
    config: &ServerConfig,
    port: u16,
    context_size: u32,
    gpu_layers: u32,
    api_key_file: &Path,
) -> Result<(Command, Option<Container>), RuntimeError> {
    let runtime_dir = config.binary.parent().ok_or(RuntimeError::InvalidConfig(
        "binary path has no parent directory",
    ))?;
    let binary_name = config
        .binary
        .file_name()
        .ok_or(RuntimeError::InvalidConfig("binary path has no file name"))?
        .to_string_lossy();
    verify_no_symlink(runtime_dir)?;
    verify_no_symlink(&config.model)?;
    verify_no_symlink(api_key_file)?;

    let mut container_args = vec![format!("{CONTAINER_RUNTIME_DIR}/{binary_name}")];
    container_args.extend(build_server_args(
        Path::new(CONTAINER_MODEL_FILE),
        port,
        context_size,
        config.threads,
        gpu_layers,
        Path::new(CONTAINER_API_KEY_FILE),
        config.parallel_slots,
    ));

    // A `--host` that ends in `.sock` is a Unix socket to llama-server.
    let host = container_args
        .iter()
        .position(|arg| arg == "--host")
        .and_then(|flag| container_args.get_mut(flag + 1))
        .ok_or(RuntimeError::InvalidConfig("the server has no --host"))?;
    *host = format!("{CONTAINER_SOCKET_DIR}/{SOCKET_FILE}");

    let bundle_dir = tempfile::tempdir()?;
    let socket_dir = bundle_dir.path().join(SOCKET_DIR);
    std::fs::create_dir(&socket_dir)?;
    let mounts = SandboxMounts {
        runtime_dir: runtime_dir.to_path_buf(),
        model_file: config.model.clone(),
        api_key_file: api_key_file.to_path_buf(),
        socket_dir,
    };
    let spec = build_oci_spec(sandbox, &mounts, &container_args)?;
    let (command, container) = oci_run_command(sandbox, &spec, bundle_dir)?;
    Ok((command, Some(container)))
}

/// The command that runs `spec`, and the bundle folder it needs while it runs.
/// Where a container's server socket is on the host, below its bundle.
const SOCKET_DIR: &str = "socket";
const SOCKET_FILE: &str = "server.sock";

fn oci_socket(bundle: &Path) -> PathBuf {
    bundle.join(SOCKET_DIR).join(SOCKET_FILE)
}

/// Forwards a loopback port to a server's Unix socket. The server still asks every request for its key.
#[cfg(unix)]
async fn forward_to_socket(socket: PathBuf) -> Result<(u16, MuxTask), RuntimeError> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let _ = client.set_nodelay(true);
            let socket = socket.clone();
            tokio::spawn(async move {
                // Until the server listens the connection just closes, which reads as "not ready".
                if let Ok(mut server) = tokio::net::UnixStream::connect(&socket).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });
    Ok((port, MuxTask(task)))
}

#[cfg(not(unix))]
async fn forward_to_socket(_socket: PathBuf) -> Result<(u16, MuxTask), RuntimeError> {
    Err(RuntimeError::IsolationUnavailable(
        "container sockets exist only on Linux",
    ))
}

/// Ends a container when it is dropped, and when this process ends in any way. Ending `runc run` alone leaves the
/// container running.
///
/// A small shell holds the other end of a pipe and deletes the container once the pipe closes, which the system does
/// for a process that crashed or was killed too.
pub(crate) struct ContainerGuard {
    watcher: std::process::Child,
}

/// How long a dropped guard waits for the container to be gone, so that its memory counts as free afterwards.
const CONTAINER_STOP_WAIT: Duration = Duration::from_secs(5);

impl ContainerGuard {
    fn new(runtime: &Path, container_id: &str) -> Result<Self, RuntimeError> {
        let watcher = std::process::Command::new("/bin/sh")
            .arg("-c")
            // A signal to the whole group must not end the watcher before the Worker it watches.
            .arg(r#"trap "" HUP INT TERM; read -r _; exec "$0" delete --force "$1""#)
            .arg(runtime)
            .arg(container_id)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                RuntimeError::Startup(format!("the container could not be watched: {error}"))
            })?;
        Ok(Self { watcher })
    }
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        drop(self.watcher.stdin.take());
        let deadline = Instant::now() + CONTAINER_STOP_WAIT;
        while let Ok(None) = self.watcher.try_wait() {
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A container's command, and what must live as long as it runs. Dropped in this order: the container, then its files.
pub(crate) struct Container {
    _guard: ContainerGuard,
    bundle: tempfile::TempDir,
}

/// Writes the bundle for `spec` into `bundle` and returns the command that runs it.
pub(crate) fn oci_run_command(
    sandbox: &OciSandboxConfig,
    spec: &serde_json::Value,
    bundle: tempfile::TempDir,
) -> Result<(Command, Container), RuntimeError> {
    let folder = bundle.path();
    if sandbox.rootfs_dir.is_none() {
        std::fs::create_dir_all(folder.join(crate::isolation::BUNDLE_ROOTFS))?;
    }
    let spec_bytes =
        serde_json::to_vec_pretty(spec).map_err(|err| RuntimeError::Startup(err.to_string()))?;
    std::fs::write(folder.join("config.json"), spec_bytes)?;

    let mut id_bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut id_bytes);
    let container_id = format!("hm-llm-{}", hex::encode(id_bytes));

    let mut cmd = Command::new(&sandbox.runtime_binary);
    cmd.arg("run")
        .arg("--bundle")
        .arg(folder)
        .arg(&container_id);
    let guard = ContainerGuard::new(&sandbox.runtime_binary, &container_id)?;
    Ok((
        cmd,
        Container {
            _guard: guard,
            bundle,
        },
    ))
}

/// Parses one `data: ...` SSE line from `llama-server`.
pub fn parse_sse_data_line(
    line: &str,
    max_new_tokens: u64,
) -> Result<Option<StreamChunk>, RuntimeError> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return Ok(None);
    }
    let Some(data) = trimmed.strip_prefix("data:") else {
        return Ok(None);
    };
    let payload = data.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return Ok(None);
    }
    let raw: RawStreamChunk =
        serde_json::from_str(payload).map_err(|err| RuntimeError::Response(err.to_string()))?;
    if raw.truncated {
        return Err(RuntimeError::PromptTruncated);
    }
    if let Some(predicted) = raw.tokens_predicted {
        if predicted > max_new_tokens {
            return Err(RuntimeError::Response(
                "more tokens were generated than requested".to_owned(),
            ));
        }
    }
    Ok(Some(StreamChunk {
        delta: raw.content,
        stop: raw.stop,
        prompt_tokens: raw.tokens_evaluated,
        completion_tokens: raw.tokens_predicted,
        stop_type: raw.stop_type,
        prompt_per_second: raw.timings.as_ref().map(|t| t.prompt_per_second),
        predicted_per_second: raw.timings.as_ref().map(|t| t.predicted_per_second),
    }))
}

async fn stream_sse_response(
    mut response: reqwest::Response,
    max_new_tokens: u64,
    tx: mpsc::Sender<Result<StreamChunk, RuntimeError>>,
) {
    let mut total_bytes = 0usize;
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                total_bytes = total_bytes.saturating_add(chunk.len());
                if total_bytes > MAX_RESPONSE_BYTES {
                    let _ = tx
                        .send(Err(RuntimeError::Response(
                            "streaming response is over the size limit".to_owned(),
                        )))
                        .await;
                    return;
                }
                buffer.extend_from_slice(&chunk);
                if let Some(last_newline) = buffer.iter().rposition(|&byte| byte == b'\n') {
                    let mut should_return = false;
                    match std::str::from_utf8(&buffer[..=last_newline]) {
                        Ok(text) => {
                            for line in text.split('\n') {
                                match parse_sse_data_line(line, max_new_tokens) {
                                    Ok(Some(parsed)) => {
                                        let is_stop = parsed.stop;
                                        if tx.send(Ok(parsed)).await.is_err() || is_stop {
                                            should_return = true;
                                            break;
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(err) => {
                                        let _ = tx.send(Err(err)).await;
                                        should_return = true;
                                        break;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(RuntimeError::Response(err.to_string()))).await;
                            return;
                        }
                    }
                    if should_return {
                        return;
                    }
                    buffer.drain(..=last_newline);
                }
            }
            Ok(None) => {
                if !buffer.is_empty() {
                    let text = match std::str::from_utf8(&buffer) {
                        Ok(valid) => valid,
                        Err(err) => {
                            let _ = tx.send(Err(RuntimeError::Response(err.to_string()))).await;
                            return;
                        }
                    };
                    if !text.trim().is_empty() {
                        match parse_sse_data_line(text, max_new_tokens) {
                            Ok(Some(parsed)) => {
                                let _ = tx.send(Ok(parsed)).await;
                            }
                            Ok(None) => {}
                            Err(err) => {
                                let _ = tx.send(Err(err)).await;
                            }
                        }
                    }
                }
                return;
            }
            Err(err) => {
                let _ = tx.send(Err(RuntimeError::Transport(err.to_string()))).await;
                return;
            }
        }
    }
}

fn validate_config(config: &ServerConfig) -> Result<(), RuntimeError> {
    if config.context_size == 0 || config.context_size > MAX_CONTEXT {
        return Err(RuntimeError::InvalidConfig(
            "context size must be 1 to 131072",
        ));
    }
    if config.threads == 0 || config.threads > MAX_THREADS {
        return Err(RuntimeError::InvalidConfig("threads must be 1 to 256"));
    }
    if config.parallel_slots == 0 || config.parallel_slots > MAX_PARALLEL_SLOTS {
        return Err(RuntimeError::InvalidConfig("parallel slots must be 1 to 8"));
    }
    Ok(())
}

/// Most requests one model server decodes at once.
pub const MAX_PARALLEL_SLOTS: u32 = 8;

fn validate_messages(messages: &[ChatMessage]) -> Result<(), RuntimeError> {
    if messages.is_empty() {
        return Err(RuntimeError::InvalidRequest(
            "at least one chat message is required",
        ));
    }
    if messages.len() > MAX_CHAT_MESSAGES {
        return Err(RuntimeError::InvalidRequest("too many chat messages"));
    }
    let mut total_bytes = 0usize;
    for message in messages {
        if !matches!(message.role.as_str(), "system" | "user" | "assistant") {
            return Err(RuntimeError::InvalidRequest(
                "chat message role must be system, user, or assistant",
            ));
        }
        total_bytes = total_bytes.saturating_add(message.content.len());
    }
    if total_bytes > MAX_PROMPT_BYTES {
        return Err(RuntimeError::InvalidRequest(
            "chat messages are larger than 64 KiB",
        ));
    }
    Ok(())
}

fn build_completion_body(request: &CompletionRequest, stream: bool) -> serde_json::Value {
    let mut body = serde_json::json!({
        "prompt": request.prompt,
        "n_predict": request.max_new_tokens,
        "temperature": request.temperature,
        "seed": request.seed,
        "cache_prompt": false,
        "stream": stream,
    });
    if let Some(obj) = body.as_object_mut() {
        if let Some(top_p) = request.top_p {
            obj.insert("top_p".to_owned(), serde_json::json!(top_p));
        }
        if !request.stop.is_empty() {
            obj.insert("stop".to_owned(), serde_json::json!(request.stop));
        }
    }
    body
}

fn validate_request(request: &CompletionRequest) -> Result<(), RuntimeError> {
    if request.prompt.is_empty() {
        return Err(RuntimeError::InvalidRequest("prompt is empty"));
    }
    if request.prompt.len() > MAX_PROMPT_BYTES {
        return Err(RuntimeError::InvalidRequest("prompt is larger than 64 KiB"));
    }
    if request.max_new_tokens == 0 || request.max_new_tokens > MAX_NEW_TOKENS {
        return Err(RuntimeError::InvalidRequest(
            "max_new_tokens must be 1 to 4096",
        ));
    }
    if !request.temperature.is_finite() || !(0.0..=2.0).contains(&request.temperature) {
        return Err(RuntimeError::InvalidRequest(
            "temperature must be from 0 to 2",
        ));
    }
    if let Some(top_p) = request.top_p {
        if !top_p.is_finite() || top_p <= 0.0 || top_p > 1.0 {
            return Err(RuntimeError::InvalidRequest("top_p must be in (0, 1]"));
        }
    }
    if request.stop.len() > MAX_STOP_SEQUENCES {
        return Err(RuntimeError::InvalidRequest("too many stop sequences"));
    }
    for stop in &request.stop {
        if stop.is_empty() || stop.len() > MAX_STOP_SEQUENCE_BYTES {
            return Err(RuntimeError::InvalidRequest(
                "each stop sequence must be 1 to 256 bytes",
            ));
        }
    }
    Ok(())
}

fn free_loopback_port() -> Result<u16, RuntimeError> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

fn random_key() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, RuntimeError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| RuntimeError::Transport(err.to_string()))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(RuntimeError::Response(
                "response is over the size limit".to_owned(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(crate) fn spawn_drain<R>(mut reader: R, tail: Arc<Mutex<VecDeque<u8>>>)
where
    R: AsyncReadExt + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
                    for byte in &buffer[..read] {
                        if guard.len() == LOG_TAIL_BYTES {
                            guard.pop_front();
                        }
                        guard.push_back(*byte);
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[tokio::test]
    async fn closing_the_job_kills_the_model_process() {
        // ping runs about two minutes, so only the job can end it inside the timeout.
        let mut child = Command::new("ping")
            .args(["-n", "120", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(false)
            .spawn()
            .expect("ping starts");
        let guard = bind_process_to_parent(&child).expect("the child binds to a job");
        assert!(
            child.try_wait().expect("status is readable").is_none(),
            "the child runs before the job closes"
        );
        let closed_at = Instant::now();
        drop(guard);
        tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .expect("the child ends after the job closes")
            .expect("wait succeeds");
        // A killed job reports exit code 0, so the duration is what separates a kill from a finish.
        assert!(
            closed_at.elapsed() < Duration::from_secs(30),
            "the job stopped the child instead of the ping finishing"
        );
    }

    #[test]
    fn validate_messages_accepts_chat_turns_and_rejects_bad_shapes() {
        let turn = |role: &str, content: &str| ChatMessage {
            role: role.to_owned(),
            content: content.to_owned(),
        };
        assert!(validate_messages(&[turn("system", "s"), turn("user", "hi")]).is_ok());
        assert!(validate_messages(&[]).is_err());
        assert!(validate_messages(&[turn("tool", "x")]).is_err());
        let too_many = vec![turn("user", "a"); MAX_CHAT_MESSAGES + 1];
        assert!(validate_messages(&too_many).is_err());
        let too_large = vec![
            turn("user", &"a".repeat(MAX_PROMPT_BYTES)),
            turn("user", "b"),
        ];
        assert!(validate_messages(&too_large).is_err());
    }

    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn requests_outside_the_documented_bounds_are_refused_before_sending() {
        let ok = CompletionRequest {
            prompt: "hello".to_owned(),
            max_new_tokens: 16,
            temperature: 0.0,
            top_p: None,
            stop: Vec::new(),
            seed: 1,
        };
        assert!(validate_request(&ok).is_ok());
        let empty = CompletionRequest {
            prompt: String::new(),
            ..ok.clone()
        };
        assert!(validate_request(&empty).is_err());
        let zero = CompletionRequest {
            max_new_tokens: 0,
            ..ok.clone()
        };
        assert!(validate_request(&zero).is_err());
        let hot = CompletionRequest {
            temperature: 2.5,
            ..ok.clone()
        };
        assert!(validate_request(&hot).is_err());
        let nan = CompletionRequest {
            temperature: f32::NAN,
            ..ok.clone()
        };
        assert!(validate_request(&nan).is_err());
        let bad_top_p_zero = CompletionRequest {
            top_p: Some(0.0),
            ..ok.clone()
        };
        assert!(validate_request(&bad_top_p_zero).is_err());
        let bad_top_p_high = CompletionRequest {
            top_p: Some(1.1),
            ..ok.clone()
        };
        assert!(validate_request(&bad_top_p_high).is_err());
        let valid_top_p = CompletionRequest {
            top_p: Some(0.9),
            stop: vec!["END".to_owned()],
            ..ok.clone()
        };
        assert!(validate_request(&valid_top_p).is_ok());
        let empty_stop = CompletionRequest {
            stop: vec![String::new()],
            ..ok.clone()
        };
        assert!(validate_request(&empty_stop).is_err());
        let too_many_stops = CompletionRequest {
            stop: vec!["x".to_owned(); MAX_STOP_SEQUENCES + 1],
            ..ok
        };
        assert!(validate_request(&too_many_stops).is_err());
    }

    #[test]
    fn keys_are_64_hex_characters_and_differ_between_processes() {
        let first = random_key();
        let second = random_key();
        assert_eq!(first.len(), 64);
        assert_ne!(first, second);
    }

    #[test]
    fn key_file_is_created_with_key_and_deleted_on_drop() {
        let key = random_key();
        let path;
        {
            let kf = ApiKeyFile::create(&key).expect("create key file");
            path = kf.path().to_path_buf();
            assert!(path.exists());
            let content = std::fs::read_to_string(&path).expect("read key file");
            assert_eq!(content.trim(), key);
        }
        assert!(!path.exists(), "key file must be removed on drop");
    }

    #[test]
    fn server_args_use_api_key_file_and_dynamic_gpu_layers() {
        let args = build_server_args(
            Path::new("/models/m.gguf"),
            18099,
            4096,
            8,
            24,
            Path::new("/run/key"),
            1,
        );
        let ngl_pos = args.iter().position(|a| a == "-ngl").expect("-ngl present");
        assert_eq!(args[ngl_pos + 1], "24");
        let kf_pos = args
            .iter()
            .position(|a| a == "--api-key-file")
            .expect("--api-key-file present");
        assert_eq!(args[kf_pos + 1], "/run/key");
        assert!(!args.iter().any(|a| a == "--api-key"));
    }

    #[test]
    fn each_slot_keeps_the_full_window_and_the_server_gets_the_total() {
        let args = build_server_args(
            Path::new("/models/m.gguf"),
            18099,
            4096,
            4,
            0,
            Path::new("/run/key"),
            3,
        );
        let c_pos = args.iter().position(|a| a == "-c").expect("-c present");
        assert_eq!(args[c_pos + 1], "12288");
        let np_pos = args.iter().position(|a| a == "-np").expect("-np present");
        assert_eq!(args[np_pos + 1], "3");
    }

    #[test]
    fn the_kv_cache_is_q8_for_keys_and_values_and_flash_attention_is_on() {
        let args = build_server_args(
            Path::new("/models/m.gguf"),
            18099,
            4096,
            4,
            0,
            Path::new("/run/key"),
            1,
        );
        let value_of = |flag: &str| {
            let pos = args
                .iter()
                .position(|a| a == flag)
                .unwrap_or_else(|| panic!("{flag} present"));
            args[pos + 1].clone()
        };
        assert_eq!(value_of("--cache-type-k"), "q8_0");
        assert_eq!(value_of("--cache-type-v"), "q8_0");
        assert_eq!(value_of("--flash-attn"), "on");
    }

    #[test]
    fn offload_plan_computes_full_gpu_hybrid_and_cpu_safely() {
        let gib = 1024 * 1024 * 1024u64;
        // The KV size per token is passed in, as the header gives it (q8_0). These models use 128 KiB a token for
        // 4 GiB of weights and 256 KiB for 8 GiB, the sizes these expectations were written against.
        let kv_4g = 131_072u64;
        let kv_8g = 262_144u64;
        // 4 GiB 32-layer model on 12 GiB VRAM + 16 GiB RAM -> all 32 layers on GPU
        let full = compute_safe_offload_plan(
            4 * gib,
            32,
            4096,
            8192,
            HardwareMemoryBudget {
                available_ram_bytes: 16 * gib,
                available_vram_bytes: 12 * gib,
                backend: GpuBackend::Cuda,
            },
            kv_4g,
        )
        .expect("full gpu plan");
        assert_eq!(full.gpu_layers, 32);
        assert_eq!(full.backend, GpuBackend::Cuda);
        assert_eq!(full.effective_context_size, 4096);

        // 4 GiB 32-layer model on 3 GiB VRAM + 16 GiB RAM -> hybrid partial offload
        let hybrid = compute_safe_offload_plan(
            4 * gib,
            32,
            4096,
            8192,
            HardwareMemoryBudget {
                available_ram_bytes: 16 * gib,
                available_vram_bytes: 3 * gib,
                backend: GpuBackend::Vulkan,
            },
            kv_4g,
        )
        .expect("hybrid plan");
        assert!(hybrid.gpu_layers > 0 && hybrid.gpu_layers < 32);
        assert_eq!(hybrid.backend, GpuBackend::Vulkan);

        // CPU-only backend -> 0 GPU layers
        let cpu = compute_safe_offload_plan(
            4 * gib,
            32,
            4096,
            8192,
            HardwareMemoryBudget {
                available_ram_bytes: 16 * gib,
                available_vram_bytes: 12 * gib,
                backend: GpuBackend::Cpu,
            },
            kv_4g,
        )
        .expect("cpu plan");
        assert_eq!(cpu.gpu_layers, 0);
        assert_eq!(cpu.backend, GpuBackend::Cpu);

        // Too little total memory -> InsufficientMemory error
        let oom = compute_safe_offload_plan(
            8 * gib,
            32,
            4096,
            8192,
            HardwareMemoryBudget {
                available_ram_bytes: 2 * gib,
                available_vram_bytes: 0,
                backend: GpuBackend::Cpu,
            },
            kv_8g,
        );
        assert!(matches!(oom, Err(RuntimeError::InsufficientMemory(_))));
    }

    #[test]
    fn offload_plan_reduces_context_when_ram_is_tight() {
        let gib = 1024 * 1024 * 1024u64;
        // 4 GiB model with 32768 requested context (~4 GiB KV cache) on 7 GiB RAM -> shrinks context
        let plan = compute_safe_offload_plan(
            4 * gib,
            32,
            32_768,
            32_768,
            HardwareMemoryBudget {
                available_ram_bytes: 7 * gib,
                available_vram_bytes: 0,
                backend: GpuBackend::Cpu,
            },
            131_072,
        )
        .expect("tight plan shrinks context");
        assert!(plan.effective_context_size < 32_768);
        assert!(plan.effective_context_size >= MIN_SAFE_CONTEXT);
    }

    #[test]
    fn a_q8_cache_leaves_more_context_than_an_f16_one_on_the_same_memory() {
        let gib = 1024 * 1024 * 1024u64;
        let plan_with = |kv_bytes_per_token: u64| {
            compute_safe_offload_plan(
                4 * gib,
                32,
                32_768,
                32_768,
                HardwareMemoryBudget {
                    available_ram_bytes: 7 * gib,
                    available_vram_bytes: 0,
                    backend: GpuBackend::Cpu,
                },
                kv_bytes_per_token,
            )
            .expect("fits")
        };
        // Half the bytes per token lets the window grow, so the q8_0 plan keeps more context on the same memory.
        let q8 = plan_with(65_536);
        let f16 = plan_with(131_072);
        assert!(
            q8.effective_context_size > f16.effective_context_size,
            "q8 {} vs f16 {}",
            q8.effective_context_size,
            f16.effective_context_size
        );
    }

    #[tokio::test]
    async fn complete_stream_yields_incremental_sse_tokens_and_final_counts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let expected_key = "test-stream-key".to_owned();
        let key_check = expected_key.clone();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0u8; 4096];
            let read = socket.read(&mut req_buf).await.expect("read");
            let req_text = String::from_utf8_lossy(&req_buf[..read]);
            assert!(req_text.to_ascii_lowercase().contains(&format!(
                "authorization: bearer {}",
                key_check.to_ascii_lowercase()
            )));
            assert!(req_text.contains("\"stream\":true"));

            let sse_body = concat!(
                "data: {\"content\":\"Paris\",\"stop\":false}\n\n",
                "data: {\"content\":\" is\",\"stop\":false}\n\n",
                "data: {\"content\":\" nice.\",\"stop\":true,\"tokens_evaluated\":5,\"tokens_predicted\":3,\"stop_type\":\"eos\",\"timings\":{\"prompt_per_second\":120.0,\"predicted_per_second\":48.5}}\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        });

        let server = LlamaServer::connect_existing_for_test(port, expected_key);
        let mut rx = server
            .complete_stream(&CompletionRequest {
                prompt: "The capital of France is".to_owned(),
                max_new_tokens: 16,
                temperature: 0.0,
                top_p: None,
                stop: Vec::new(),
                seed: 1,
            })
            .await
            .expect("stream starts");

        let mut chunks = Vec::new();
        while let Some(item) = rx.recv().await {
            chunks.push(item.expect("valid chunk"));
        }
        assert_eq!(chunks.len(), 3);
        let combined: String = chunks.iter().map(|c| c.delta.as_str()).collect();
        assert_eq!(combined, "Paris is nice.");
        let last = chunks.last().expect("last");
        assert!(last.stop);
        assert_eq!(last.prompt_tokens, Some(5));
        assert_eq!(last.completion_tokens, Some(3));
        assert_eq!(last.stop_type.as_deref(), Some("eos"));
    }

    async fn write_http_chunk(socket: &mut tokio::net::TcpStream, payload: &[u8]) {
        let header = format!("{:x}\r\n", payload.len());
        socket
            .write_all(header.as_bytes())
            .await
            .expect("write chunk len");
        socket.write_all(payload).await.expect("write chunk body");
        socket.write_all(b"\r\n").await.expect("write chunk crlf");
        socket.flush().await.expect("flush chunk");
    }

    #[tokio::test]
    async fn complete_stream_handles_multibyte_utf8_split_across_http_chunks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let key = "test-utf8-split-key".to_owned();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0u8; 4096];
            let _ = socket.read(&mut req_buf).await.expect("read");

            let sse_body = concat!(
                "data: {\"content\":\"你好\",\"stop\":false}\n\n",
                "data: {\"content\":\"世界\",\"stop\":true,\"tokens_evaluated\":4,\"tokens_predicted\":4,\"stop_type\":\"eos\"}\n\n",
            );
            let bytes = sse_body.as_bytes();
            let first_char_pos = sse_body.find('你').expect("first char present");
            let second_char_pos = sse_body.find('世').expect("second char present");
            // Split 3-byte '你' as 1 + 2 bytes, and 3-byte '世' as 2 + 1 bytes.
            let split1 = first_char_pos + 1;
            let split2 = second_char_pos + 2;

            let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            socket
                .write_all(headers.as_bytes())
                .await
                .expect("write headers");
            write_http_chunk(&mut socket, &bytes[..split1]).await;
            tokio::time::sleep(Duration::from_millis(25)).await;
            write_http_chunk(&mut socket, &bytes[split1..split2]).await;
            tokio::time::sleep(Duration::from_millis(25)).await;
            write_http_chunk(&mut socket, &bytes[split2..]).await;
            socket.write_all(b"0\r\n\r\n").await.expect("write end");
            socket.flush().await.expect("flush end");
        });

        let server = LlamaServer::connect_existing_for_test(port, key);
        let mut rx = server
            .complete_stream(&CompletionRequest {
                prompt: "打招呼".to_owned(),
                max_new_tokens: 16,
                temperature: 0.0,
                top_p: None,
                stop: Vec::new(),
                seed: 1,
            })
            .await
            .expect("stream starts");

        let mut chunks = Vec::new();
        while let Some(item) = rx.recv().await {
            chunks.push(item.expect("valid utf8 chunk across split"));
        }
        assert_eq!(chunks.len(), 2);
        let combined: String = chunks.iter().map(|c| c.delta.as_str()).collect();
        assert_eq!(combined, "你好世界");
        let last = chunks.last().expect("last");
        assert!(last.stop);
        assert_eq!(last.prompt_tokens, Some(4));
        assert_eq!(last.completion_tokens, Some(4));
    }

    #[tokio::test]
    async fn complete_stream_handles_multiple_lines_in_single_chunk() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let key = "test-multi-line-key".to_owned();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0u8; 4096];
            let _ = socket.read(&mut req_buf).await.expect("read");

            let sse_body = concat!(
                ": keepalive\n",
                "data: {\"content\":\"繁體\",\"stop\":false}\n\n",
                "data: {\"content\":\"中文\",\"stop\":false}\n\n",
                "data: {\"content\":\"串流\",\"stop\":true,\"tokens_evaluated\":2,\"tokens_predicted\":3,\"stop_type\":\"eos\"}\n\n",
            );
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            socket
                .write_all(headers.as_bytes())
                .await
                .expect("write headers");
            write_http_chunk(&mut socket, sse_body.as_bytes()).await;
            socket.write_all(b"0\r\n\r\n").await.expect("write end");
            socket.flush().await.expect("flush end");
        });

        let server = LlamaServer::connect_existing_for_test(port, key);
        let mut rx = server
            .complete_stream(&CompletionRequest {
                prompt: "測試".to_owned(),
                max_new_tokens: 16,
                temperature: 0.0,
                top_p: None,
                stop: Vec::new(),
                seed: 1,
            })
            .await
            .expect("stream starts");

        let mut chunks = Vec::new();
        while let Some(item) = rx.recv().await {
            chunks.push(item.expect("valid chunk"));
        }
        assert_eq!(chunks.len(), 3);
        let combined: String = chunks.iter().map(|c| c.delta.as_str()).collect();
        assert_eq!(combined, "繁體中文串流");
        assert!(chunks.last().expect("last").stop);
    }

    #[tokio::test]
    async fn complete_stream_flushes_trailing_line_without_newline() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let key = "test-no-newline-key".to_owned();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0u8; 4096];
            let _ = socket.read(&mut req_buf).await.expect("read");

            let sse_body = concat!(
                "data: {\"content\":\"開頭\",\"stop\":false}\n\n",
                "data: {\"content\":\"結尾\",\"stop\":true,\"tokens_evaluated\":3,\"tokens_predicted\":2,\"stop_type\":\"eos\"}",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            socket.flush().await.expect("flush");
        });

        let server = LlamaServer::connect_existing_for_test(port, key);
        let mut rx = server
            .complete_stream(&CompletionRequest {
                prompt: "測試".to_owned(),
                max_new_tokens: 16,
                temperature: 0.0,
                top_p: None,
                stop: Vec::new(),
                seed: 1,
            })
            .await
            .expect("stream starts");

        let mut chunks = Vec::new();
        while let Some(item) = rx.recv().await {
            chunks.push(item.expect("valid chunk"));
        }
        assert_eq!(chunks.len(), 2);
        let combined: String = chunks.iter().map(|c| c.delta.as_str()).collect();
        assert_eq!(combined, "開頭結尾");
        assert!(chunks.last().expect("last").stop);
    }

    #[tokio::test]
    async fn complete_stream_errors_on_truncated_utf8_at_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let key = "test-truncated-utf8-key".to_owned();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0u8; 4096];
            let _ = socket.read(&mut req_buf).await.expect("read");

            let mut body = b"data: {\"content\":\"".to_vec();
            body.extend_from_slice(&[0xE4, 0xBD]); // Truncated 3-byte UTF-8 sequence
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket
                .write_all(headers.as_bytes())
                .await
                .expect("write headers");
            socket.write_all(&body).await.expect("write body");
            socket.flush().await.expect("flush");
        });

        let server = LlamaServer::connect_existing_for_test(port, key);
        let mut rx = server
            .complete_stream(&CompletionRequest {
                prompt: "測試".to_owned(),
                max_new_tokens: 16,
                temperature: 0.0,
                top_p: None,
                stop: Vec::new(),
                seed: 1,
            })
            .await
            .expect("stream starts");

        let first = rx.recv().await.expect("error item");
        assert!(matches!(first, Err(RuntimeError::Response(_))));
    }
    #[tokio::test]
    async fn complete_forwards_top_p_and_stop_to_llama_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let key = "test-top-p-stop-key".to_owned();

        let captured = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0u8; 8192];
            let read = socket.read(&mut req_buf).await.expect("read");
            let req_text = String::from_utf8_lossy(&req_buf[..read]).into_owned();
            let body_str = req_text
                .split_once("\r\n\r\n")
                .map(|(_, body)| body)
                .unwrap_or("");
            let body_json: serde_json::Value =
                serde_json::from_str(body_str).expect("valid json body");

            let resp_body = r#"{"content":"ok","tokens_evaluated":2,"tokens_predicted":1,"stop_type":"stop","truncated":false}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            body_json
        });

        let server = LlamaServer::connect_existing_for_test(port, key);
        let _ = server
            .complete(&CompletionRequest {
                prompt: "hello".to_owned(),
                max_new_tokens: 16,
                temperature: 0.5,
                top_p: Some(0.85),
                stop: vec!["END".to_owned(), "###".to_owned()],
                seed: 1,
            })
            .await
            .expect("complete ok");

        let body_json = captured.await.expect("captured body");
        let top_p = body_json["top_p"].as_f64().expect("top_p must be present");
        assert!((top_p - 0.85).abs() < 1e-5);
        assert_eq!(body_json["stop"], serde_json::json!(["END", "###"]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_container_is_deleted_when_its_guard_goes_away() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = dir.path().join("runc");
        let log = dir.path().join("log");
        std::fs::write(
            &runtime,
            format!("#!/bin/sh\necho \"$@\" >{}\n", log.display()),
        )
        .expect("write");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let guard = ContainerGuard::new(&runtime, "hm-llm-test").expect("watched");
        // Ending the watcher's group with the Worker's must not end it early.
        std::process::Command::new("kill")
            .arg(guard.watcher.id().to_string())
            .status()
            .expect("kill runs");
        std::thread::sleep(Duration::from_millis(100));
        assert!(!log.exists());
        drop(guard);
        let called = std::fs::read_to_string(&log).expect("the container was deleted");
        assert_eq!(called.trim(), "delete --force hm-llm-test");
    }

    #[tokio::test]
    async fn an_answer_is_scored_token_by_token_after_its_own_prefix() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let engine = tokio::spawn(async move {
            let mut bodies: Vec<serde_json::Value> = Vec::new();
            for reply in [
                r#"{"tokens":[1,2]}"#,
                r#"{"tokens":[10,11,12]}"#,
                r#"{"completion_probabilities":[{"top_logprobs":[{"id":11,"logprob":-0.1},{"id":9,"logprob":-3.0}]}]}"#,
                r#"{"completion_probabilities":[]}"#,
            ] {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut buffer = vec![0u8; 8192];
                let mut read = 0;
                // The head and the body may arrive apart.
                let body = loop {
                    read += socket.read(&mut buffer[read..]).await.expect("read");
                    let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                    if let Some(body) = text
                        .split_once("\r\n\r\n")
                        .and_then(|(_, body)| serde_json::from_str(body).ok())
                    {
                        break body;
                    }
                };
                bodies.push(body);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                socket.write_all(response.as_bytes()).await.expect("write");
            }
            bodies
        });
        let server = LlamaServer::connect_existing_for_test(port, "score-test-key".to_owned());
        // Two of three tokens: the first one, and the last by the offset.
        let scored = server.score("p", "answer", 2, 3).await.expect("scores");
        assert_eq!(scored.answer_tokens, 3);
        assert_eq!(
            scored.steps,
            [
                AnswerStep {
                    token: 10,
                    top: vec![(11, -0.1), (9, -3.0)]
                },
                AnswerStep {
                    token: 12,
                    top: vec![]
                }
            ]
        );
        let bodies = engine.await.expect("engine");
        assert_eq!(bodies[1]["parse_special"], false);
        assert_eq!(bodies[2]["prompt"], serde_json::json!([1, 2]));
        assert_eq!(bodies[3]["prompt"], serde_json::json!([1, 2, 10, 11]));
        assert!(server.score("p", "", 2, 0).await.is_err());
    }

    #[tokio::test]
    async fn complete_stream_forwards_top_p_and_stop_to_llama_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let key = "test-stream-top-p-stop-key".to_owned();

        let captured = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0u8; 8192];
            let read = socket.read(&mut req_buf).await.expect("read");
            let req_text = String::from_utf8_lossy(&req_buf[..read]).into_owned();
            let body_str = req_text
                .split_once("\r\n\r\n")
                .map(|(_, body)| body)
                .unwrap_or("");
            let body_json: serde_json::Value =
                serde_json::from_str(body_str).expect("valid json body");

            let sse_body = "data: {\"content\":\"hi\",\"stop\":true,\"tokens_evaluated\":2,\"tokens_predicted\":1,\"stop_type\":\"stop\"}\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            body_json
        });

        let server = LlamaServer::connect_existing_for_test(port, key);
        let mut rx = server
            .complete_stream(&CompletionRequest {
                prompt: "hello".to_owned(),
                max_new_tokens: 16,
                temperature: 0.5,
                top_p: Some(0.75),
                stop: vec!["STOP".to_owned()],
                seed: 1,
            })
            .await
            .expect("stream starts");
        while let Some(item) = rx.recv().await {
            let _ = item.expect("valid chunk");
        }

        let body_json = captured.await.expect("captured body");
        let top_p = body_json["top_p"].as_f64().expect("top_p must be present");
        assert!((top_p - 0.75).abs() < 1e-5);
        assert_eq!(body_json["stop"], serde_json::json!(["STOP"]));
    }
    #[tokio::test]
    async fn a_required_policy_refuses_to_start_even_with_a_valid_binary() {
        let config = ServerConfig::new(
            PathBuf::from("does-not-exist"),
            PathBuf::from("does-not-exist.gguf"),
            512,
            1,
        );
        assert!(matches!(
            LlamaServer::start(&config, IsolationPolicy::Required).await,
            Err(RuntimeError::IsolationUnavailable(_))
        ));
    }
}
