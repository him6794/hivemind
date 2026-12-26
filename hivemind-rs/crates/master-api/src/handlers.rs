use axum::{
    extract::{Path as AxumPath, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use hivemind_config::HivemindConfig;
use hivemind_models::Claims;
use hivemind_proto::ResourceSpec as ProtoResourceSpec;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::grpc_client::{GrpcClient, JobSpec};
use crate::middleware::AuthUser;

// ---- Shared App State ----

/// Shared application state - Master is a pure HTTP-to-gRPC requestor proxy.
///
/// It does not hold the platform JWT signing secret. Nodepool remains the
/// authority for token validation and authorization.
#[derive(Clone)]
pub struct AppState {
    /// Serves submitted files to Workers from this machine. None when it cannot.
    pub file_host: Option<Arc<hivemind_artifact_peer::host::OwnerHost>>,
    pub grpc_client: GrpcClient,
    pub config: HivemindConfig,
    pub task_submit_limiter: Arc<tokio::sync::Mutex<TaskSubmitRateLimiter>>,
}

#[derive(Clone, Debug)]
struct RateWindow {
    started_at: Instant,
    count: i64,
}

#[derive(Debug, Default)]
pub struct TaskSubmitRateLimiter {
    windows: HashMap<String, RateWindow>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ArtifactDownloadQuery {
    pub artifact_key: Option<String>,
}

impl TaskSubmitRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn allow(&mut self, owner: &str, limit_per_minute: i64, now: Instant) -> bool {
        if limit_per_minute <= 0 {
            return false;
        }

        let window = self
            .windows
            .entry(owner.to_string())
            .or_insert_with(|| RateWindow {
                started_at: now,
                count: 0,
            });

        if now.duration_since(window.started_at) >= Duration::from_secs(60) {
            window.started_at = now;
            window.count = 0;
        }

        if window.count >= limit_per_minute {
            return false;
        }

        window.count += 1;
        true
    }
}

// --- Request/Response types ---

#[derive(Debug, Deserialize)]
pub struct LoginBody {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub success: bool,
    pub message: String,
    pub token: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct VpnBootstrapResponse {
    pub success: bool,
    pub state: String,
    pub endpoint: Option<String>,
    pub overlay_ip: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RegisterBody {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct RegisterResponse {
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTaskBody {
    #[serde(default)]
    pub task_id: String,
    pub torrent: Option<String>,
    pub runtime: Option<String>,
    pub task_source: Option<String>,
    #[serde(default)]
    pub general_compute_manifest_json: Option<serde_json::Value>,
    #[serde(default)]
    pub managed_gpu_manifest_json: Option<serde_json::Value>,
    #[serde(default)]
    pub managed_dsl_backend_id: Option<String>,
    #[serde(default)]
    pub managed_dsl_semantics_manifest_sha256: Option<String>,
    pub memory_gb: Option<i32>,
    pub cpu_score: Option<i32>,
    pub gpu_score: Option<i32>,
    pub gpu_memory_gb: Option<i32>,
    pub storage_gb: Option<i64>,
    pub location: Option<String>,
    pub host_count: Option<i32>,
    pub max_cpt: Option<i64>,
    #[serde(default)]
    pub managed_consensus_version: Option<u32>,
    #[serde(default)]
    pub managed_replica_count: Option<u32>,
    #[serde(default)]
    pub managed_quorum: Option<u32>,
    /// hcode only. Serve tensor artifacts from registered peer sources.
    #[serde(default)]
    pub p2p_artifacts: Option<bool>,
    /// hcode only. Seal saved outputs to this X25519 public key (64 hex) and keep
    /// them on storage Workers. Needs `output_salt` (64 hex).
    #[serde(default)]
    pub output_recipient_key: Option<String>,
    #[serde(default)]
    pub output_salt: Option<String>,
    #[serde(default)]
    pub output_retention_secs: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct PricingBreakdown {
    pub base: i64,
    pub cpu: i64,
    pub gpu: i64,
    pub memory: i64,
    pub gpu_memory: i64,
    pub storage: i64,
    pub host_count: i64,
    pub per_host_total: i64,
    pub total: i64,
}

#[derive(Debug, Serialize)]
pub struct QuoteResponse {
    pub success: bool,
    pub quoted_cpt: i64,
    pub currency: String,
    pub breakdown: PricingBreakdown,
}

#[derive(Debug, Deserialize)]
pub struct RegisterWorkerBody {
    pub username: Option<String>,
    pub worker_id: Option<String>,
    pub ip: String,
    pub cpu_cores: i32,
    pub memory_gb: i32,
    pub cpu_score: i32,
    pub gpu_score: Option<i32>,
    pub gpu_memory_gb: Option<i32>,
    /// GPU count as the caller's own machine reports it. It is never inferred
    /// from the score, VRAM, or name — a reported figure never implies a card.
    /// Defaults to 0 for callers that do not report an inventory count.
    #[serde(default)]
    pub gpu_count: i32,
    pub gpu_name: Option<String>,
    pub storage_total_gb: Option<i64>,
    pub storage_available_gb: Option<i64>,
    pub location: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RemoveWorkerBody {
    pub worker_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralComputeArtifactChunkBody {
    pub artifact_id: String,
    pub offset: u64,
    pub size_bytes: u64,
    pub sha256: String,
    /// Raw chunk bytes represented as JSON numbers so the HTTP contract does
    /// not depend on an implicit base64 decoder.
    pub bytes: Vec<u8>,
}

#[derive(Debug, Serialize)]
pub struct GeneralComputeArtifactChunkResponse {
    pub success: bool,
    pub message: String,
    pub accepted_chunks: i64,
}

fn validate_artifact_chunk_http_body(
    body: &GeneralComputeArtifactChunkBody,
) -> Result<(), &'static str> {
    if body.artifact_id.trim().is_empty() {
        return Err("artifact_id is required");
    }
    let upload = hivemind_proto::GeneralComputeArtifactChunkUpload {
        token: "http-authenticated".into(),
        task_id: "task-id-placeholder".into(),
        artifact_id: body.artifact_id.clone(),
        offset: i64::try_from(body.offset).map_err(|_| "artifact upload offset is invalid")?,
        size_bytes: i64::try_from(body.size_bytes)
            .map_err(|_| "artifact upload size is too large")?,
        sha256: body.sha256.clone(),
        bytes: body.bytes.clone(),
    };
    hivemind_proto::validate_general_compute_artifact_chunk_upload(&upload)
}

struct TaskSubmission {
    body: CreateTaskBody,
}

fn bad_task_response(message: impl Into<String>) -> (StatusCode, Json<TaskResponse>) {
    task_response(StatusCode::BAD_REQUEST, false, message)
}

fn task_response(
    status: StatusCode,
    success: bool,
    message: impl Into<String>,
) -> (StatusCode, Json<TaskResponse>) {
    (
        status,
        Json(TaskResponse {
            success,
            message: message.into(),
            task: None,
        }),
    )
}

fn budget_guard_response(quoted_cpt: i64, max_cpt: i64) -> (StatusCode, Json<TaskResponse>) {
    (
        StatusCode::PAYMENT_REQUIRED,
        Json(TaskResponse {
            success: false,
            message: format!(
                "quote exceeds max_cpt: quoted_cpt={} max_cpt={}",
                quoted_cpt, max_cpt
            ),
            task: None,
        }),
    )
}

fn validate_task_resources(body: &CreateTaskBody) -> Result<(), &'static str> {
    if body.cpu_score.unwrap_or(0) < 0
        || body.gpu_score.unwrap_or(0) < 0
        || body.memory_gb.unwrap_or(0) < 0
        || body.gpu_memory_gb.unwrap_or(0) < 0
        || body.storage_gb.unwrap_or(0) < 0
    {
        return Err("task resource values must be non-negative");
    }
    if body.host_count.unwrap_or(1) < 1 {
        return Err("host_count must be at least 1");
    }
    if body.max_cpt.unwrap_or(0) < 0 {
        return Err("max_cpt must be non-negative");
    }
    Ok(())
}

pub(crate) fn validate_runtime_contract(body: &CreateTaskBody) -> Result<(), &'static str> {
    let runtime = body.runtime.as_deref().map(str::trim).unwrap_or_default();
    if runtime == "managed-function-v0" {
        return Err("managed-function-v0 has been retired; use hcode");
    }
    if runtime == "managed-function-v1" {
        return Err("managed-function-v1 has been retired; use hcode");
    }
    if runtime == "managed-function-gpu-v1" {
        return Err("managed-function-gpu-v1 has been retired; use hcode-gpu");
    }
    // A function source with no runtime would be queued and then fail on the Worker with no reason,
    // because no Worker can execute it without a runtime. Refuse it here instead.
    let has_source = body
        .task_source
        .as_deref()
        .is_some_and(|source| !source.trim().is_empty());
    if has_source && runtime.is_empty() {
        return Err("runtime is required when task_source is set; use hcode");
    }
    let consensus_requested = body.managed_consensus_version.is_some()
        || body.managed_replica_count.is_some()
        || body.managed_quorum.is_some();
    if consensus_requested
        && !matches!(
            runtime,
            "hcode" | "production_sandboxed_dsl" | hivemind_wasm_runtime::RUNTIME
        )
    {
        return Err("managed consensus policy requires a managed DSL runtime");
    }
    if body
        .managed_consensus_version
        .is_some_and(|version| version > 1)
    {
        return Err("unsupported managed consensus protocol version");
    }
    if let Some(replica_count) = body.managed_replica_count {
        if !(2..=7).contains(&replica_count) {
            return Err("managed consensus replica count must be between 2 and 7");
        }
    }
    if let (Some(replica_count), Some(quorum)) = (body.managed_replica_count, body.managed_quorum) {
        if quorum <= replica_count / 2 || quorum > replica_count {
            return Err("managed consensus quorum must be a strict majority of replicas");
        }
    }
    if body.managed_quorum.is_some_and(|quorum| quorum == 0) {
        return Err("managed consensus quorum must be positive");
    }
    if body.general_compute_manifest_json.is_some() && body.managed_gpu_manifest_json.is_some() {
        return Err("general-compute and managed GPU manifests cannot be combined");
    }
    if body.general_compute_manifest_json.is_some() && runtime != "general-compute-v1alpha1" {
        return Err("general-compute request manifest requires runtime general-compute-v1alpha1");
    }
    if body.managed_gpu_manifest_json.is_some()
        && runtime != general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION
    {
        return Err("managed GPU request manifest requires runtime hcode-gpu");
    }
    if runtime != "production_sandboxed_dsl"
        && (body.managed_dsl_backend_id.is_some()
            || body.managed_dsl_semantics_manifest_sha256.is_some())
    {
        return Err("managed DSL identity requires runtime production_sandboxed_dsl");
    }
    match runtime {
        "" => Ok(()),
        "hcode" => {
            let source = body.task_source.as_deref().unwrap_or_default();
            if source.trim().is_empty() {
                return Err("hcode requires non-empty task_source");
            }
            if source.len() > hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES {
                return Err("hcode task_source exceeds the byte limit");
            }
            let input = body.torrent.as_deref().unwrap_or_default();
            if input.trim().is_empty() {
                return Err("hcode requires non-empty JSON input");
            }
            if input.len() > hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES {
                return Err("hcode JSON input exceeds the byte limit");
            }
            if body.max_cpt.unwrap_or(0) <= 0 {
                return Err("hcode budget must be positive");
            }
            Ok(())
        }
        hivemind_wasm_runtime::RUNTIME => {
            use hivemind_wasm_runtime::ModuleError;
            // The Master checks the whole program, so that a wrong build is refused before it costs anything.
            hivemind_wasm_runtime::decode_module(body.task_source.as_deref().unwrap_or_default())
                .and_then(|module| hivemind_wasm_runtime::check_module(&module))
                .map_err(|error| match error {
                    ModuleError::Encoding => "wasm-wasi-v1 task_source must be base64",
                    ModuleError::TooLarge => "wasm-wasi-v1 programs may be at most 1 MiB",
                    ModuleError::NotWasm | ModuleError::Invalid(_) => {
                        "task_source is not a valid WebAssembly program"
                    }
                    ModuleError::Import(_) => {
                        "the program uses functions tasks do not have; build it for wasm32-wasip1"
                    }
                    ModuleError::NoStart => {
                        "the program has no _start function; build it as a command, not as a library"
                    }
                })?;
            let input = body.torrent.as_deref().unwrap_or_default();
            if input.len() > hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES
                || serde_json::from_str::<serde_json::Value>(input).is_err()
            {
                return Err("wasm-wasi-v1 needs a JSON input within the size limit");
            }
            if body.max_cpt.unwrap_or(0) <= 0 {
                return Err("wasm-wasi-v1 budget must be positive");
            }
            Ok(())
        }
        "production_sandboxed_dsl" => {
            let source = body.task_source.as_deref().unwrap_or_default();
            if source.trim().is_empty() {
                return Err("production_sandboxed_dsl requires non-empty task_source");
            }
            if source.len() > hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES {
                return Err("production_sandboxed_dsl task_source exceeds the byte limit");
            }
            let input = body.torrent.as_deref().unwrap_or_default();
            if input.trim().is_empty() {
                return Err("production_sandboxed_dsl requires non-empty JSON input");
            }
            let budget = body.max_cpt.unwrap_or(0);
            if budget <= 0 {
                return Err("production_sandboxed_dsl budget must be positive");
            }
            if body
                .managed_dsl_backend_id
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                return Err("production_sandboxed_dsl requires managed_dsl_backend_id");
            }
            if body
                .managed_dsl_semantics_manifest_sha256
                .as_deref()
                .unwrap_or_default()
                != general_compute_runtime::MANAGED_DSL_SEMANTICS_MANIFEST_SHA256
            {
                return Err("production_sandboxed_dsl requires the canonical semantics digest");
            }
            Ok(())
        }
        "general-compute-v1alpha1" => {
            let manifest = body
                .general_compute_manifest_json
                .as_ref()
                .ok_or("general-compute-v1alpha1 requires a non-empty request manifest")?;
            let bytes = serde_json::to_vec(manifest)
                .map_err(|_| "general-compute-v1alpha1 request manifest is invalid")?;
            if bytes.is_empty() {
                return Err("general-compute-v1alpha1 requires a non-empty request manifest");
            }
            if bytes.len() > hivemind_proto::GENERAL_COMPUTE_MANIFEST_MAX_BYTES {
                return Err("general-compute-v1alpha1 request manifest exceeds the byte limit");
            }
            let request =
                serde_json::from_slice::<general_compute_runtime::GeneralComputeRequest>(&bytes)
                    .map_err(|_| "general-compute-v1alpha1 request manifest is invalid")?;
            request
                .validate()
                .map_err(|_| "general-compute-v1alpha1 request manifest is invalid")?;
            if body
                .torrent
                .as_deref()
                .is_some_and(|input| !input.trim().is_empty())
            {
                return Err("general-compute-v1alpha1 must carry input in its manifest");
            }
            Ok(())
        }
        general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION => {
            if body
                .task_source
                .as_deref()
                .is_some_and(|source| !source.trim().is_empty())
                || body
                    .torrent
                    .as_deref()
                    .is_some_and(|input| !input.trim().is_empty())
            {
                return Err("hcode-gpu uses manifest source and input only");
            }
            let manifest = body
                .managed_gpu_manifest_json
                .as_ref()
                .ok_or("hcode-gpu requires a non-empty request manifest")?;
            let bytes = serde_json::to_vec(manifest)
                .map_err(|_| "hcode-gpu request manifest is invalid")?;
            if bytes.is_empty() {
                return Err("hcode-gpu requires a non-empty request manifest");
            }
            if bytes.len() > hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES {
                return Err("hcode-gpu request manifest exceeds the byte limit");
            }
            let request = serde_json::from_slice::<
                general_compute_runtime::managed_gpu::ManagedGpuRequest,
            >(&bytes)
            .map_err(|_| "hcode-gpu request manifest is invalid")?;
            request
                .validate()
                .map_err(|_| "hcode-gpu request manifest is invalid")?;
            if u64::try_from(body.max_cpt.unwrap_or(0)).ok() != Some(request.reservation_cpt) {
                return Err("hcode-gpu max_cpt must equal reservation_cpt");
            }
            Ok(())
        }
        _ => Err("unsupported task runtime"),
    }
}

fn is_safe_task_id(task_id: &str) -> bool {
    if task_id.len() > hivemind_proto::TASK_ID_MAX_BYTES {
        return false;
    }
    if task_id.len() == 1 && task_id.as_bytes()[0] == b'.' {
        return false;
    }
    !task_id.trim().is_empty()
        && task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !task_id.contains("..")
}

fn normalized_task_id(task_id: &str) -> Option<String> {
    let task_id = task_id.trim();
    if is_safe_task_id(task_id) {
        Some(task_id.to_string())
    } else {
        None
    }
}

fn is_safe_worker_id(worker_id: &str) -> bool {
    is_safe_task_id(worker_id)
}

fn normalized_worker_id(worker_id: &str) -> Option<String> {
    let worker_id = worker_id.trim();
    if is_safe_worker_id(worker_id) {
        Some(worker_id.to_string())
    } else {
        None
    }
}

fn task_submit_limit_per_minute() -> i64 {
    std::env::var("HIVEMIND_TASK_SUBMIT_LIMIT_PER_MINUTE")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(60)
        .max(0)
}

#[allow(dead_code)] // retained for registration policy tests; master no longer exposes public register
fn is_reserved_admin_username(username: &str) -> bool {
    std::env::var("HIVEMIND_ADMIN_USERS")
        .ok()
        .map(|users| {
            users
                .split(',')
                .map(str::trim)
                .filter(|configured| !configured.is_empty())
                .any(|configured| configured == username)
        })
        .unwrap_or(false)
}

async fn enforce_task_submit_rate_limit(
    state: &AppState,
    owner: &str,
) -> Option<(StatusCode, Json<TaskResponse>)> {
    let limit = task_submit_limit_per_minute();
    let mut limiter = state.task_submit_limiter.lock().await;
    if limiter.allow(owner, limit, Instant::now()) {
        None
    } else {
        Some(task_response(
            StatusCode::TOO_MANY_REQUESTS,
            false,
            format!("task submission rate limit exceeded: {} per minute", limit),
        ))
    }
}

#[derive(Debug, Serialize)]
pub struct TaskResponse {
    pub success: bool,
    pub message: String,
    pub task: Option<TaskInfo>,
}

#[derive(Debug, Serialize)]
pub struct TaskListResponse {
    pub success: bool,
    pub tasks: Vec<TaskInfo>,
}

#[derive(Debug, Serialize)]
pub struct BalanceResponse {
    pub success: bool,
    pub balance: i64,
}

#[derive(Debug, Deserialize)]
pub struct ProviderEarningsQuery {
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct ProviderEarningsEntry {
    pub task_id: String,
    pub payer_user: String,
    pub provider_worker_id: Option<String>,
    pub amount_cpt: i64,
    pub status: String,
    pub created_at: String,
}

#[derive(Debug, Serialize)]
pub struct ProviderEarningsResponse {
    pub success: bool,
    pub total_earned_cpt: i64,
    pub currency: String,
    pub entries: Vec<ProviderEarningsEntry>,
}

#[derive(Debug, Serialize)]
pub struct AdminBillingOverviewResponse {
    pub success: bool,
    pub total_payer_debit_cpt: i64,
    pub total_provider_credit_cpt: i64,
    pub total_platform_fee_cpt: i64,
    pub pending_billing_tasks: i64,
    pub currency: String,
}

#[derive(Debug, Serialize)]
pub struct AdminArtifactOverviewResponse {
    pub success: bool,
    pub total_artifacts: i64,
    pub total_size_bytes: i64,
    pub dedup_hits: i64,
    pub resumable_artifacts: i64,
    pub expiring_in_24h: i64,
}

#[derive(Debug, Deserialize)]
pub struct AdminArtifactCleanupBody {
    pub dry_run: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct AdminArtifactCleanupResponse {
    pub success: bool,
    pub dry_run: bool,
    pub expired_candidates: i64,
    pub deleted_rows: i64,
    pub deleted_files: i64,
    pub file_delete_errors: i64,
}

#[derive(Debug, Serialize)]
pub struct WorkerCacheAffinityMetric {
    pub worker_id: String,
    pub completed_tasks: i64,
    pub cache_hits: i64,
    pub recent_completed_tasks_7d: i64,
}

#[derive(Debug, Serialize)]
pub struct AdminSchedulingCacheMetricsResponse {
    pub success: bool,
    pub total_completed_tasks: i64,
    pub total_cache_hits: i64,
    pub cache_hit_rate: f64,
    pub top_workers: Vec<WorkerCacheAffinityMetric>,
}

#[derive(Debug, Deserialize)]
pub struct AdminSchedulingCacheAlertQuery {
    pub low: Option<f64>,
    pub high: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct AdminSchedulingCacheAlertResponse {
    pub success: bool,
    pub low_threshold: f64,
    pub high_threshold: f64,
    pub cache_hit_rate: f64,
    pub severity: String,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct AdminSchedulingCacheAnomalyQuery {
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct AdminSchedulingCacheAnomalyEntry {
    pub severity: String,
    pub cache_hit_rate: f64,
    pub low_threshold: f64,
    pub high_threshold: f64,
    pub message: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProviderWorkerSettingsBody {
    pub enabled: bool,
    pub cpu_cores_limit: i32,
    pub memory_gb_limit: i32,
    pub gpu_memory_gb_limit: i32,
    pub storage_gb_limit: i64,
    pub min_cpt_per_hour: i64,
}

#[derive(Debug, Serialize)]
pub struct ProviderWorkerSettings {
    pub enabled: bool,
    pub cpu_cores_limit: i32,
    pub memory_gb_limit: i32,
    pub gpu_memory_gb_limit: i32,
    pub storage_gb_limit: i64,
    pub min_cpt_per_hour: i64,
}

#[derive(Debug, Serialize)]
pub struct ProviderWorkerSettingsResponse {
    pub success: bool,
    pub worker_id: String,
    pub message: String,
    pub settings: Option<ProviderWorkerSettings>,
}

#[derive(Debug, Serialize)]
pub struct WorkerTrustProfile {
    pub worker_id: String,
    pub successful_tasks: i64,
    pub failed_tasks: i64,
    pub score: i32,
    pub banned: bool,
    pub last_attested_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize)]
pub struct WorkerTrustProfileResponse {
    pub success: bool,
    pub message: String,
    pub trust: Option<WorkerTrustProfile>,
}

#[derive(Debug, Deserialize)]
pub struct WorkerTrustControlBody {
    pub banned: bool,
    pub score: Option<i32>,
}

#[derive(Debug, Serialize)]
pub struct WorkerTrustControlResponse {
    pub success: bool,
    pub worker_id: String,
    pub banned: bool,
    pub score: i32,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct AdminWorkerTrustEntry {
    pub worker_id: String,
    pub username: String,
    pub worker_status: String,
    pub score: i32,
    pub banned: bool,
    pub successful_tasks: i64,
    pub failed_tasks: i64,
    pub last_attested_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize)]
pub struct AdminWorkerTrustListResponse {
    pub success: bool,
    pub entries: Vec<AdminWorkerTrustEntry>,
}

#[derive(Debug, Serialize)]
pub struct WorkerListResponse {
    pub success: bool,
    pub workers: Vec<WorkerInfo>,
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub success: bool,
    pub status_message: String,
}

#[derive(Debug, Serialize)]
pub struct WorkerInfo {
    pub id: String,
    pub worker_id: String,
    pub addr: String,
    pub ip: String,
    pub status: String,
    pub cpu_cores: i32,
    pub memory_gb: i32,
    pub cpu_score: i32,
    pub gpu_score: i32,
    pub gpu_memory_gb: i32,
    pub provider_enabled: bool,
    pub cpu_cores_limit: i32,
    pub memory_gb_limit: i32,
    pub gpu_memory_gb_limit: i32,
    pub storage_gb_limit: i64,
    pub min_cpt_per_hour: i64,
    pub location: String,
    pub cpu_usage: f64,
    pub memory_usage: f64,
    pub gpu_usage: f64,
    pub gpu_memory_usage: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ManagedConsensusInfo {
    pub protocol_version: u32,
    pub state: String,
    pub replica_count: u32,
    pub required_quorum: u32,
    pub votes_received: u32,
    pub matching_votes: u32,
    pub result_digest: String,
    pub certificate_id: String,
    pub evidence_level: String,
    pub decided_at: String,
    pub mode: String,
    pub settlement_id: String,
    pub settlement_authorized: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskInfo {
    pub task_id: String,
    pub owner: String,
    pub status: String,
    pub status_message: String,
    pub worker_ip: String,
    pub output: String,
    pub result_torrent: String,
    pub billed_amount: i64,
    pub billing_settled: bool,
    pub retry_count: i32,
    pub wall_time_ms: i64,
    pub peak_memory_mb: i64,
    pub cpu_usage: f64,
    pub memory_usage: f64,
    pub gpu_usage: f64,
    pub gpu_memory_usage: f64,
    pub deterministic: bool,
    pub worker_id: String,
    pub provider_user: String,
    pub dispatch_status: String,
    pub usage_units: i64,
    pub max_cpt: i64,
    pub runtime: String,
    pub managed_consensus: Option<ManagedConsensusInfo>,
    /// Presence-aware execution metrics. `null` means Nodepool sent no
    /// observation for this task (legacy / in-flight); a non-null object means
    /// Nodepool attached a validated measurement, and within it each gauge is
    /// `null` when the worker did not measure it.
    pub execution_observation: Option<ExecutionObservationView>,
    /// The versioned suite the task's performance requirement was expressed
    /// against, or `null` when the task carries no performance contract.
    pub performance_suite: Option<String>,
}

/// Projection of the Nodepool's validated `ExecutionObservation` payload into
/// the shape the Master UI renders. The envelope carries a canonical JSON
/// document of the typed models contract; the master only parses and re-checks
/// it so an absent value stays `null` (unavailable) rather than being coerced
/// to a fabricated 0. A mismatched version or unparseable payload degrades to
/// "no observation" rather than a partially trusted reading.
#[derive(Debug, Clone, Serialize)]
pub struct ExecutionObservationView {
    pub protocol_version: u32,
    pub cpu_time_ms: Option<i64>,
    pub wall_time_ms: Option<i64>,
    pub peak_memory_mb: Option<i64>,
    pub download_bytes: Option<i64>,
    pub cache_hits: Option<i64>,
    pub cpu_percent: Option<f64>,
    pub memory_percent: Option<f64>,
    pub gpu_percent: Option<f64>,
    pub vram_percent: Option<f64>,
}

/// Parse and validate the observation envelope Nodepool attached to a task.
/// Returns `None` when there is no observation or the payload fails the same
/// version/bounds checks the Nodepool applies, so the UI never renders an
/// unvalidated reading as fact.
fn execution_observation_view(
    envelope: Option<hivemind_proto::ExecutionObservation>,
) -> Option<ExecutionObservationView> {
    let envelope = envelope?;
    if envelope.protocol_version != hivemind_proto::OBSERVATION_PROTOCOL_VERSION {
        return None;
    }
    // The same size bound Nodepool applies on ingest, kept here so the master
    // projection cannot parse a payload that outruns the envelope contract.
    if envelope.observation_json.len() > hivemind_proto::OBSERVATION_ENVELOPE_MAX_BYTES {
        return None;
    }
    let inner: hivemind_models::observations::ExecutionObservation =
        serde_json::from_str(&envelope.observation_json).ok()?;
    if inner.validate().is_err() {
        return None;
    }
    Some(ExecutionObservationView {
        protocol_version: envelope.protocol_version,
        cpu_time_ms: inner.cpu_time_ms,
        wall_time_ms: inner.wall_time_ms,
        peak_memory_mb: inner.peak_memory_mb,
        download_bytes: inner.download_bytes,
        cache_hits: inner.cache_hits,
        cpu_percent: inner.cpu_percent,
        memory_percent: inner.memory_percent,
        gpu_percent: inner.gpu_percent,
        vram_percent: inner.vram_percent,
    })
}

fn performance_suite_view(suite: &str) -> Option<String> {
    let trimmed = suite.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

impl From<hivemind_proto::PricingBreakdown> for PricingBreakdown {
    fn from(pb: hivemind_proto::PricingBreakdown) -> Self {
        Self {
            base: pb.base,
            cpu: pb.cpu,
            gpu: pb.gpu,
            memory: pb.memory,
            gpu_memory: pb.gpu_memory,
            storage: pb.storage,
            host_count: pb.host_count,
            per_host_total: pb.per_host_total,
            total: pb.total,
        }
    }
}

impl From<hivemind_proto::ProviderWorkerSettings> for ProviderWorkerSettings {
    fn from(s: hivemind_proto::ProviderWorkerSettings) -> Self {
        Self {
            enabled: s.enabled,
            cpu_cores_limit: s.cpu_cores_limit,
            memory_gb_limit: s.memory_gb_limit,
            gpu_memory_gb_limit: s.gpu_memory_gb_limit,
            storage_gb_limit: s.storage_gb_limit,
            min_cpt_per_hour: s.min_cpt_per_hour,
        }
    }
}

impl From<hivemind_proto::WorkerInfo> for WorkerInfo {
    fn from(w: hivemind_proto::WorkerInfo) -> Self {
        Self {
            id: w.worker_id.clone(),
            worker_id: w.worker_id.clone(),
            addr: w.ip.clone(),
            ip: w.ip,
            status: w.status,
            cpu_cores: w.cpu_cores,
            memory_gb: w.memory_gb,
            cpu_score: w.cpu_score,
            gpu_score: w.gpu_score,
            gpu_memory_gb: w.gpu_memory_gb,
            provider_enabled: w.provider_enabled,
            cpu_cores_limit: w.cpu_cores_limit,
            memory_gb_limit: w.memory_gb_limit,
            gpu_memory_gb_limit: w.gpu_memory_gb_limit,
            storage_gb_limit: w.storage_gb_limit,
            min_cpt_per_hour: w.min_cpt_per_hour,
            location: w.location,
            cpu_usage: w.cpu_usage,
            memory_usage: w.memory_usage,
            gpu_usage: w.gpu_usage,
            gpu_memory_usage: w.gpu_memory_usage,
        }
    }
}

// Remove old From<hivemind_models::WorkerNode> impl - not needed

fn worker_registration_resources(body: &RegisterWorkerBody) -> ProtoResourceSpec {
    let gpu_score = body.gpu_score.unwrap_or(0);
    let gpu_memory_gb = body.gpu_memory_gb.unwrap_or(0);
    let gpu_name = body
        .gpu_name
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();

    ProtoResourceSpec {
        cpu_cores: body.cpu_cores,
        memory_mb: i64::from(body.memory_gb) * 1024,
        // The count is what the caller's inventory reports. The old
        // `score > 0 || vram > 0 || name` heuristic inferred a card from
        // self-reported figures, so a score alone implied hardware and an
        // unscored card disappeared — the same rule the worker control API
        // already follows.
        gpu_count: body.gpu_count,
        gpu_name,
        vram_mb: i64::from(gpu_memory_gb) * 1024,
        cpu_score: body.cpu_score,
        gpu_score,
        storage_total_gb: body.storage_total_gb.unwrap_or(0),
        storage_available_gb: body.storage_available_gb.unwrap_or(0),
        score_suite: None,
    }
}

// ---- Handlers ----

/// GET /health
pub async fn health_check() -> &'static str {
    "OK"
}

/// POST /api/vpn/bootstrap
///
/// Rehydrate or enroll the local Master VPN using the authenticated bearer
/// token. The one-time Headscale key is consumed inside client-runtime and is
/// never included in this response.
pub async fn bootstrap_vpn(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
) -> (StatusCode, Json<VpnBootstrapResponse>) {
    match crate::vpn_bootstrap::ensure_master_vpn_for_token(&state.config, &token).await {
        Ok(Some(endpoint)) => {
            state.grpc_client.set_endpoint(endpoint).await;
            let status = hivemind_client_runtime::current_vpn_status(
                hivemind_client_runtime::ClientRole::Master,
            );
            let http_status = vpn_bootstrap_http_status_for(&state.config, &status);
            (
                http_status,
                Json(vpn_bootstrap_response(&state.config, status, None)),
            )
        }
        Ok(None) => {
            let status = hivemind_client_runtime::current_vpn_status(
                hivemind_client_runtime::ClientRole::Master,
            );
            let http_status = vpn_bootstrap_http_status_for(&state.config, &status);
            (
                http_status,
                Json(vpn_bootstrap_response(&state.config, status, None)),
            )
        }
        Err(err) => {
            tracing::warn!("Master VPN bootstrap failed: {err}");
            let status = hivemind_client_runtime::current_vpn_status(
                hivemind_client_runtime::ClientRole::Master,
            );
            let http_status = vpn_bootstrap_http_status_for(&state.config, &status);
            (
                http_status,
                Json(vpn_bootstrap_response(
                    &state.config,
                    status,
                    Some("VPN/Nodepool bootstrap failed".to_string()),
                )),
            )
        }
    }
}

/// GET /api/vpn/status
///
/// Return only non-secret local readiness information.
pub async fn vpn_status(
    State(state): State<AppState>,
    AuthUser { .. }: AuthUser,
) -> (StatusCode, Json<VpnBootstrapResponse>) {
    let status =
        hivemind_client_runtime::current_vpn_status(hivemind_client_runtime::ClientRole::Master);
    let http_status = vpn_bootstrap_http_status_for(&state.config, &status);
    (
        http_status,
        Json(vpn_bootstrap_response(&state.config, status, None)),
    )
}

fn vpn_bootstrap_response(
    config: &HivemindConfig,
    status: hivemind_client_runtime::VpnBootstrapStatus,
    fallback_message: Option<String>,
) -> VpnBootstrapResponse {
    let success = hivemind_client_runtime::vpn_bootstrap_status_success(
        config,
        hivemind_client_runtime::ClientRole::Master,
        &status,
    );
    VpnBootstrapResponse {
        success,
        state: status.state.as_str().to_string(),
        endpoint: status.endpoint,
        overlay_ip: status.overlay_ip,
        message: status.message.or(fallback_message),
    }
}

fn vpn_bootstrap_http_status_for(
    config: &HivemindConfig,
    status: &hivemind_client_runtime::VpnBootstrapStatus,
) -> StatusCode {
    if hivemind_client_runtime::vpn_bootstrap_status_success(
        config,
        hivemind_client_runtime::ClientRole::Master,
        status,
    ) {
        StatusCode::OK
    } else {
        vpn_bootstrap_http_status(status.state)
    }
}

fn vpn_bootstrap_http_status(state: hivemind_client_runtime::VpnBootstrapState) -> StatusCode {
    match state {
        hivemind_client_runtime::VpnBootstrapState::ReauthenticationRequired => {
            StatusCode::UNAUTHORIZED
        }
        hivemind_client_runtime::VpnBootstrapState::RetryableFailure => StatusCode::BAD_GATEWAY,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// POST /api/login
///
/// User-deployed master requestor login. The password is checked with Nodepool
/// only; the website never receives it. Once Nodepool issues the user JWT, that
/// token enrolls the VPN through the same token-only path the middleware gate
/// uses. A remote Master whose Nodepool is reachable only over the VPN must
/// already hold an enrolled overlay, which website sign-in provides. Without
/// one, this returns 503 and the caller signs in through the website first.
pub async fn login(
    State(state): State<AppState>,
    Json(body): Json<LoginBody>,
) -> (StatusCode, Json<LoginResponse>) {
    let require_external_overlay = hivemind_client_runtime::external_overlay_required(
        &state.config,
        hivemind_client_runtime::ClientRole::Master,
    );
    // After a restart the way to Nodepool may be gone, or Nodepool was away when this Master started.
    crate::vpn_bootstrap::rejoin_master_vpn(&state.config, &state.grpc_client).await;
    // Strict mode reaches Nodepool only through the enrolled overlay.
    let vpn_state =
        hivemind_client_runtime::current_vpn_status(hivemind_client_runtime::ClientRole::Master)
            .state;
    if require_external_overlay && vpn_state != hivemind_client_runtime::VpnBootstrapState::Ready {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(LoginResponse {
                success: false,
                message: "External overlay enrollment is required before Master login. Sign in through the website first.".into(),
                token: None,
            }),
        );
    }

    let mut grpc = state.grpc_client.clone();
    let token = match grpc.login(&body.username, &body.password).await {
        Ok(resp) if resp.success => resp.token,
        Ok(resp) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(LoginResponse {
                    success: false,
                    message: resp.status_message,
                    token: None,
                }),
            );
        }
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(LoginResponse {
                    success: false,
                    message: format!("nodepool unavailable: {e}"),
                    token: None,
                }),
            );
        }
    };

    // The issued token enrolls the VPN. A directly reachable Nodepool needs no enrollment.
    match crate::vpn_bootstrap::ensure_master_vpn_for_token(&state.config, &token).await {
        Ok(Some(endpoint)) => state.grpc_client.set_endpoint(endpoint).await,
        Ok(None) if require_external_overlay => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(LoginResponse {
                    success: false,
                    message: "External overlay enrollment was lost after Master login".into(),
                    token: None,
                }),
            );
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!("Master VPN bootstrap after login failed: {}", err);
            return (
                StatusCode::BAD_GATEWAY,
                Json(LoginResponse {
                    success: false,
                    message: format!("VPN/nodepool bootstrap failed after login: {err}"),
                    token: None,
                }),
            );
        }
    }

    (
        StatusCode::OK,
        Json(LoginResponse {
            success: true,
            message: "Login successful".into(),
            token: Some(token),
        }),
    )
}

/// POST /api/register
///
/// Master is a user-owned requestor client, not the public multi-tenant account
/// service. Account registration belongs on the official website/website-api.
pub async fn register(
    State(_state): State<AppState>,
    Json(_body): Json<RegisterBody>,
) -> (StatusCode, Json<RegisterResponse>) {
    (
        StatusCode::GONE,
        Json(RegisterResponse {
            success: false,
            message:
                "Register on the official Hivemind website; master is a local requestor client"
                    .into(),
        }),
    )
}

/// POST /api/tasks/quote
pub async fn quote_task(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Json(body): Json<CreateTaskBody>,
) -> (StatusCode, Json<QuoteResponse>) {
    if validate_task_resources(&body).is_err() || validate_runtime_contract(&body).is_err() {
        return (
            StatusCode::BAD_REQUEST,
            Json(QuoteResponse {
                success: false,
                quoted_cpt: 0,
                currency: String::from("CPT"),
                breakdown: PricingBreakdown {
                    base: 0,
                    cpu: 0,
                    gpu: 0,
                    memory: 0,
                    gpu_memory: 0,
                    storage: 0,
                    host_count: 0,
                    per_host_total: 0,
                    total: 0,
                },
            }),
        );
    }
    let mut grpc = state.grpc_client.clone();
    match grpc
        .quote_task(
            &token,
            body.cpu_score.unwrap_or(0),
            body.gpu_score.unwrap_or(0),
            body.memory_gb.unwrap_or(0),
            body.gpu_memory_gb.unwrap_or(0),
            body.storage_gb.unwrap_or(0),
            body.host_count.unwrap_or(1),
        )
        .await
    {
        Ok(resp) => {
            let b: PricingBreakdown = resp.breakdown.unwrap_or_default().into();
            (
                StatusCode::OK,
                Json(QuoteResponse {
                    success: resp.success,
                    quoted_cpt: resp.quoted_cpt,
                    currency: resp.currency,
                    breakdown: b,
                }),
            )
        }
        Err(error) => (
            failure_code(&error),
            Json(QuoteResponse {
                success: false,
                quoted_cpt: 0,
                currency: String::from("CPT"),
                breakdown: PricingBreakdown {
                    base: 0,
                    cpu: 0,
                    gpu: 0,
                    memory: 0,
                    gpu_memory: 0,
                    storage: 0,
                    host_count: 0,
                    per_host_total: 0,
                    total: 0,
                },
            }),
        ),
    }
}

/// The key a caller is rate limited under. A JWT caller is its account. An API token has no account name in
/// the Master, so a digest of the token stands in: each token has its own limit, and the token itself is not
/// kept.
pub(crate) fn rate_limit_key(claims: &Claims, token: &str) -> String {
    if claims.sub.is_empty() {
        let digest = sha2::Sha256::digest(token.as_bytes());
        return format!("api-token:{}", hex::encode(digest));
    }
    claims.sub.clone()
}

#[derive(Debug, Deserialize)]
pub struct CreateApiTokenBody {
    pub name: String,
    /// Zero asks for the default lifetime.
    #[serde(default)]
    pub expires_in_days: i64,
}

#[derive(Debug, Serialize)]
pub struct ApiTokenCreatedResponse {
    pub success: bool,
    pub message: String,
    pub token_id: String,
    /// Shown once. Nodepool keeps only its digest.
    pub api_token: String,
    pub expires_at: String,
}

#[derive(Debug, Serialize)]
pub struct ApiTokenView {
    pub token_id: String,
    pub name: String,
    pub token_prefix: String,
    pub created_at: String,
    pub expires_at: String,
    pub last_used_at: String,
    pub revoked_at: String,
}

#[derive(Debug, Serialize)]
pub struct ApiTokenListResponse {
    pub success: bool,
    pub message: String,
    pub tokens: Vec<ApiTokenView>,
}

#[derive(Debug, Serialize)]
pub struct ApiTokenStatusResponse {
    pub success: bool,
    pub message: String,
}

/// The HTTP status for a call Nodepool did not answer: a client signs in again on 401 and tries again on 503.
fn failure_code(status: &tonic::Status) -> StatusCode {
    match status.code() {
        tonic::Code::Unauthenticated => StatusCode::UNAUTHORIZED,
        tonic::Code::PermissionDenied => StatusCode::FORBIDDEN,
        tonic::Code::Unavailable | tonic::Code::DeadlineExceeded => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Maps the status Nodepool answers with to the HTTP status a client should see.
fn token_status_code(status: &tonic::Status) -> StatusCode {
    match status.code() {
        tonic::Code::Unauthenticated => StatusCode::UNAUTHORIZED,
        tonic::Code::PermissionDenied => StatusCode::FORBIDDEN,
        tonic::Code::NotFound => StatusCode::NOT_FOUND,
        tonic::Code::InvalidArgument => StatusCode::BAD_REQUEST,
        tonic::Code::Unavailable | tonic::Code::DeadlineExceeded => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_GATEWAY,
    }
}

/// POST /api/tokens
pub async fn create_api_token(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Json(body): Json<CreateApiTokenBody>,
) -> (StatusCode, Json<ApiTokenCreatedResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc
        .create_api_token(&token, &body.name, body.expires_in_days)
        .await
    {
        Ok(resp) if resp.success => (
            StatusCode::CREATED,
            Json(ApiTokenCreatedResponse {
                success: true,
                message: resp.status_message,
                token_id: resp.token_id,
                api_token: resp.api_token,
                expires_at: resp.expires_at,
            }),
        ),
        Ok(resp) => (
            StatusCode::BAD_REQUEST,
            Json(ApiTokenCreatedResponse {
                success: false,
                message: resp.status_message,
                token_id: String::new(),
                api_token: String::new(),
                expires_at: String::new(),
            }),
        ),
        Err(status) => (
            token_status_code(&status),
            Json(ApiTokenCreatedResponse {
                success: false,
                message: status.message().to_string(),
                token_id: String::new(),
                api_token: String::new(),
                expires_at: String::new(),
            }),
        ),
    }
}

/// GET /api/tokens
pub async fn list_api_tokens(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
) -> (StatusCode, Json<ApiTokenListResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.list_api_tokens(&token).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(ApiTokenListResponse {
                success: resp.success,
                message: resp.status_message,
                tokens: resp
                    .tokens
                    .into_iter()
                    .map(|t| ApiTokenView {
                        token_id: t.token_id,
                        name: t.name,
                        token_prefix: t.token_prefix,
                        created_at: t.created_at,
                        expires_at: t.expires_at,
                        last_used_at: t.last_used_at,
                        revoked_at: t.revoked_at,
                    })
                    .collect(),
            }),
        ),
        Err(status) => (
            token_status_code(&status),
            Json(ApiTokenListResponse {
                success: false,
                message: status.message().to_string(),
                tokens: Vec::new(),
            }),
        ),
    }
}

/// DELETE /api/tokens/:token_id
pub async fn revoke_api_token(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(token_id): AxumPath<String>,
) -> (StatusCode, Json<ApiTokenStatusResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.revoke_api_token(&token, &token_id).await {
        Ok(resp) if resp.success => (
            StatusCode::OK,
            Json(ApiTokenStatusResponse {
                success: true,
                message: resp.status_message,
            }),
        ),
        Ok(resp) => (
            StatusCode::NOT_FOUND,
            Json(ApiTokenStatusResponse {
                success: false,
                message: resp.status_message,
            }),
        ),
        Err(status) => (
            token_status_code(&status),
            Json(ApiTokenStatusResponse {
                success: false,
                message: status.message().to_string(),
            }),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateJobBody {
    #[serde(default)]
    pub name: String,
    pub task_source: String,
    /// One JSON value per item. Each value is sent as the input of one task.
    pub inputs: Vec<serde_json::Value>,
    #[serde(default)]
    pub per_item_max_cpt: i64,
    /// Zero means per_item_max_cpt times the number of inputs.
    #[serde(default)]
    pub job_max_cpt: i64,
    /// Zero means the network's default replica count.
    #[serde(default)]
    pub replica_count: u32,
    #[serde(default)]
    pub cpu_score: i32,
    #[serde(default)]
    pub gpu_score: i32,
    #[serde(default)]
    pub memory_gb: i64,
    #[serde(default)]
    pub gpu_memory_gb: i64,
    #[serde(default)]
    pub storage_gb: i64,
    #[serde(default)]
    pub host_count: i32,
    /// Optional. A task that runs after every input completed, over their outputs as a JSON array in input
    /// order. It is the job's last item and shares its caps.
    #[serde(default)]
    pub reduce_source: String,
}

#[derive(Debug, Serialize)]
pub struct JobCreatedResponse {
    pub success: bool,
    pub message: String,
    pub job_id: String,
    pub item_count: i64,
    pub job_max_cpt: i64,
}

#[derive(Debug, Serialize)]
pub struct JobBody {
    pub job_id: String,
    pub name: String,
    pub state: String,
    pub note: String,
    pub item_count: i64,
    pub pending: i64,
    pub submitted: i64,
    pub completed: i64,
    pub failed: i64,
    pub refused: i64,
    pub cancelled: i64,
    pub spent_cpt: i64,
    pub reserved_cpt: i64,
    pub per_item_max_cpt: i64,
    pub job_max_cpt: i64,
    pub created_at: String,
    pub updated_at: String,
    pub finished_at: String,
    pub has_reduce: bool,
}

fn job_body(job: hivemind_proto::JobView) -> JobBody {
    JobBody {
        job_id: job.job_id,
        name: job.name,
        state: job.state,
        note: job.note,
        item_count: job.item_count,
        pending: job.pending,
        submitted: job.submitted,
        completed: job.completed,
        failed: job.failed,
        refused: job.refused,
        cancelled: job.cancelled,
        spent_cpt: job.spent_cpt,
        reserved_cpt: job.reserved_cpt,
        per_item_max_cpt: job.per_item_max_cpt,
        job_max_cpt: job.job_max_cpt,
        created_at: job.created_at,
        updated_at: job.updated_at,
        finished_at: job.finished_at,
        has_reduce: job.has_reduce,
    }
}

#[derive(Debug, Serialize)]
pub struct JobItemBody {
    pub index: i64,
    pub task_id: String,
    pub state: String,
    pub max_cpt: i64,
    pub billed_cpt: i64,
    /// The first part of the output. The task's log has all of it.
    pub output_preview: String,
    pub output_bytes: i64,
    pub output_truncated: bool,
    pub status_message: String,
    pub input_bytes: i64,
    /// The pipeline node this item runs. Empty for a plain job.
    pub node_id: String,
}

#[derive(Debug, Serialize)]
pub struct JobStatusResponse {
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct JobGetResponse {
    pub success: bool,
    pub message: String,
    pub job: Option<JobBody>,
}

#[derive(Debug, Serialize)]
pub struct JobListResponse {
    pub success: bool,
    pub message: String,
    pub jobs: Vec<JobBody>,
}

#[derive(Debug, Serialize)]
pub struct JobItemsResponse {
    pub success: bool,
    pub message: String,
    pub total: i64,
    pub items: Vec<JobItemBody>,
}

/// POST /api/jobs
pub async fn create_job(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Json(body): Json<CreateJobBody>,
) -> (StatusCode, Json<JobCreatedResponse>) {
    let inputs: Vec<String> = match body
        .inputs
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(inputs) => inputs,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(JobCreatedResponse {
                    success: false,
                    message: format!("inputs are not JSON: {error}"),
                    job_id: String::new(),
                    item_count: 0,
                    job_max_cpt: 0,
                }),
            )
        }
    };
    let spec = JobSpec {
        per_item_max_cpt: body.per_item_max_cpt,
        job_max_cpt: body.job_max_cpt,
        replica_count: body.replica_count,
        cpu_score: body.cpu_score,
        gpu_score: body.gpu_score,
        memory_gb: body.memory_gb,
        gpu_memory_gb: body.gpu_memory_gb,
        storage_gb: body.storage_gb,
        host_count: body.host_count,
        reduce_source: body.reduce_source,
        nodes: Vec::new(),
    };
    let mut grpc = state.grpc_client.clone();
    match grpc
        .create_job(&token, &body.name, &body.task_source, inputs, spec)
        .await
    {
        Ok(resp) if resp.success => (
            StatusCode::CREATED,
            Json(JobCreatedResponse {
                success: true,
                message: resp.status_message,
                job_id: resp.job_id,
                item_count: resp.item_count,
                job_max_cpt: resp.job_max_cpt,
            }),
        ),
        Ok(resp) => (
            StatusCode::BAD_REQUEST,
            Json(JobCreatedResponse {
                success: false,
                message: resp.status_message,
                job_id: String::new(),
                item_count: 0,
                job_max_cpt: 0,
            }),
        ),
        Err(status) => (
            token_status_code(&status),
            Json(JobCreatedResponse {
                success: false,
                message: status.message().to_string(),
                job_id: String::new(),
                item_count: 0,
                job_max_cpt: 0,
            }),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct PipelineNodeBody {
    pub node_id: String,
    /// The program of an `hcode` or DSL node.
    #[serde(default)]
    pub source: String,
    /// Any JSON value. Absent means null.
    #[serde(default)]
    pub input: Option<serde_json::Value>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub max_cpt: i64,
    /// Any runtime a task can be submitted with. Absent means `hcode`.
    #[serde(default, alias = "kind")]
    pub runtime: Option<String>,
    #[serde(default)]
    pub general_compute_manifest_json: Option<serde_json::Value>,
    #[serde(default)]
    pub managed_gpu_manifest_json: Option<serde_json::Value>,
    #[serde(default)]
    pub managed_dsl_backend_id: Option<String>,
    #[serde(default)]
    pub managed_dsl_semantics_manifest_sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreatePipelineBody {
    #[serde(default)]
    pub name: String,
    /// Zero means the sum of the node caps.
    #[serde(default)]
    pub budget_cpt: i64,
    pub nodes: Vec<PipelineNodeBody>,
    #[serde(default)]
    pub replica_count: u32,
}

#[derive(Debug, Serialize)]
pub struct PipelineCreatedResponse {
    pub success: bool,
    pub message: String,
    pub pipeline_id: String,
    pub node_count: i64,
    pub budget_cpt: i64,
}

/// POST /api/pipelines
///
/// A pipeline is a job whose items depend on each other, so it is listed, read and cancelled as one.
pub async fn create_pipeline(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Json(body): Json<CreatePipelineBody>,
) -> (StatusCode, Json<PipelineCreatedResponse>) {
    let refuse = |status: StatusCode, message: String| {
        (
            status,
            Json(PipelineCreatedResponse {
                success: false,
                message,
                pipeline_id: String::new(),
                node_count: 0,
                budget_cpt: 0,
            }),
        )
    };
    let nodes = body
        .nodes
        .into_iter()
        .map(|node| hivemind_proto::JobNode {
            node_id: node.node_id,
            source: node.source,
            input: node
                .input
                .map(|value| value.to_string())
                .unwrap_or_default(),
            depends_on: node.depends_on,
            max_cpt: node.max_cpt,
            runtime: node.runtime.unwrap_or_default(),
            general_compute_manifest_json: node
                .general_compute_manifest_json
                .map(|value| value.to_string().into_bytes())
                .unwrap_or_default(),
            managed_gpu_manifest_json: node
                .managed_gpu_manifest_json
                .map(|value| value.to_string().into_bytes())
                .unwrap_or_default(),
            managed_dsl_backend_id: node.managed_dsl_backend_id.unwrap_or_default(),
            managed_dsl_semantics_manifest_sha256: node
                .managed_dsl_semantics_manifest_sha256
                .unwrap_or_default(),
        })
        .collect::<Vec<_>>();
    if nodes.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "a pipeline needs nodes".into());
    }
    let spec = JobSpec {
        job_max_cpt: body.budget_cpt,
        replica_count: body.replica_count,
        nodes,
        ..Default::default()
    };
    let mut grpc = state.grpc_client.clone();
    match grpc
        .create_job(&token, &body.name, "", Vec::new(), spec)
        .await
    {
        Ok(resp) if resp.success => (
            StatusCode::CREATED,
            Json(PipelineCreatedResponse {
                success: true,
                message: resp.status_message,
                pipeline_id: resp.job_id,
                node_count: resp.item_count,
                budget_cpt: resp.job_max_cpt,
            }),
        ),
        Ok(resp) => refuse(StatusCode::BAD_REQUEST, resp.status_message),
        Err(status) => refuse(token_status_code(&status), status.message().to_string()),
    }
}

/// GET /api/pipelines/:pipeline_id
pub async fn get_pipeline(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(pipeline_id): AxumPath<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let mut grpc = state.grpc_client.clone();
    let refuse = |status: StatusCode, message: &str| {
        (
            status,
            Json(serde_json::json!({"success": false, "message": message})),
        )
    };
    let job = match grpc.get_job(&token, &pipeline_id).await {
        Ok(resp) if resp.success => resp.job.map(job_body),
        Ok(resp) => return refuse(StatusCode::NOT_FOUND, &resp.status_message),
        Err(status) => return refuse(token_status_code(&status), status.message()),
    };
    // A pipeline holds at most 64 nodes, so one page carries all of them.
    match grpc.list_job_items(&token, &pipeline_id, 0, 100).await {
        Ok(resp) if resp.success => (
            StatusCode::OK,
            Json(serde_json::json!({
                "success": true,
                "message": resp.status_message,
                "pipeline": job,
                "nodes": resp.items.into_iter().map(job_item_body).collect::<Vec<_>>(),
            })),
        ),
        Ok(resp) => refuse(StatusCode::NOT_FOUND, &resp.status_message),
        Err(status) => refuse(token_status_code(&status), status.message()),
    }
}

/// GET /api/jobs
pub async fn list_jobs(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
) -> (StatusCode, Json<JobListResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.list_jobs(&token).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(JobListResponse {
                success: resp.success,
                message: resp.status_message,
                jobs: resp.jobs.into_iter().map(job_body).collect(),
            }),
        ),
        Err(status) => (
            token_status_code(&status),
            Json(JobListResponse {
                success: false,
                message: status.message().to_string(),
                jobs: Vec::new(),
            }),
        ),
    }
}

/// GET /api/jobs/:job_id
pub async fn get_job(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(job_id): AxumPath<String>,
) -> (StatusCode, Json<JobGetResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.get_job(&token, &job_id).await {
        Ok(resp) if resp.success => (
            StatusCode::OK,
            Json(JobGetResponse {
                success: true,
                message: resp.status_message,
                job: resp.job.map(job_body),
            }),
        ),
        Ok(resp) => (
            StatusCode::NOT_FOUND,
            Json(JobGetResponse {
                success: false,
                message: resp.status_message,
                job: None,
            }),
        ),
        Err(status) => (
            token_status_code(&status),
            Json(JobGetResponse {
                success: false,
                message: status.message().to_string(),
                job: None,
            }),
        ),
    }
}

fn job_item_body(item: hivemind_proto::JobItemView) -> JobItemBody {
    JobItemBody {
        index: item.index,
        task_id: item.task_id,
        state: item.state,
        max_cpt: item.max_cpt,
        billed_cpt: item.billed_cpt,
        output_preview: item.output_preview,
        output_bytes: item.output_bytes,
        output_truncated: item.output_truncated,
        status_message: item.status_message,
        input_bytes: item.input_bytes,
        node_id: item.node_id,
    }
}

/// GET /api/jobs/:job_id/items?offset=0&limit=50
pub async fn list_job_items(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> (StatusCode, Json<JobItemsResponse>) {
    let refuse = |message: String| {
        (
            StatusCode::BAD_REQUEST,
            Json(JobItemsResponse {
                success: false,
                message,
                total: 0,
                items: Vec::new(),
            }),
        )
    };
    let parse = |key: &str, default: i64| -> Result<i64, String> {
        match query.get(key) {
            None => Ok(default),
            Some(value) => value
                .parse::<i64>()
                .map_err(|_| format!("{key} must be a whole number")),
        }
    };
    let offset = match parse("offset", 0) {
        Ok(offset) if offset >= 0 => offset,
        Ok(_) => return refuse("offset must not be negative".into()),
        Err(message) => return refuse(message),
    };
    let limit = match parse("limit", 50) {
        Ok(limit) => limit,
        Err(message) => return refuse(message),
    };
    let mut grpc = state.grpc_client.clone();
    match grpc.list_job_items(&token, &job_id, offset, limit).await {
        Ok(resp) if resp.success => (
            StatusCode::OK,
            Json(JobItemsResponse {
                success: true,
                message: resp.status_message,
                total: resp.total,
                items: resp.items.into_iter().map(job_item_body).collect(),
            }),
        ),
        Ok(resp) => (
            StatusCode::NOT_FOUND,
            Json(JobItemsResponse {
                success: false,
                message: resp.status_message,
                total: 0,
                items: Vec::new(),
            }),
        ),
        Err(status) => (
            token_status_code(&status),
            Json(JobItemsResponse {
                success: false,
                message: status.message().to_string(),
                total: 0,
                items: Vec::new(),
            }),
        ),
    }
}

/// POST /api/jobs/:job_id/cancel
pub async fn cancel_job(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(job_id): AxumPath<String>,
) -> (StatusCode, Json<JobStatusResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.cancel_job(&token, &job_id).await {
        Ok(resp) if resp.success => (
            StatusCode::OK,
            Json(JobStatusResponse {
                success: true,
                message: resp.status_message,
            }),
        ),
        Ok(resp) => (
            StatusCode::CONFLICT,
            Json(JobStatusResponse {
                success: false,
                message: resp.status_message,
            }),
        ),
        Err(status) => (
            token_status_code(&status),
            Json(JobStatusResponse {
                success: false,
                message: status.message().to_string(),
            }),
        ),
    }
}

#[derive(Debug, Serialize)]
pub struct AllowanceClaimResponse {
    pub success: bool,
    pub message: String,
    pub granted_cpt: i64,
    pub balance: i64,
    pub next_claim_at: String,
}

/// POST /api/allowance/claim
pub async fn claim_allowance(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
) -> (StatusCode, Json<AllowanceClaimResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.claim_daily_allowance(&token).await {
        Ok(resp) if resp.success => (
            StatusCode::OK,
            Json(AllowanceClaimResponse {
                success: true,
                message: resp.status_message,
                granted_cpt: resp.granted_cpt,
                balance: resp.balance,
                next_claim_at: resp.next_claim_at,
            }),
        ),
        Ok(resp) => (
            StatusCode::CONFLICT,
            Json(AllowanceClaimResponse {
                success: false,
                message: resp.status_message,
                granted_cpt: 0,
                balance: 0,
                next_claim_at: resp.next_claim_at,
            }),
        ),
        Err(status) => (
            token_status_code(&status),
            Json(AllowanceClaimResponse {
                success: false,
                message: status.message().to_string(),
                granted_cpt: 0,
                balance: 0,
                next_claim_at: String::new(),
            }),
        ),
    }
}

/// POST /api/tasks
pub async fn create_task(
    State(state): State<AppState>,
    AuthUser { claims, token }: AuthUser,
    Json(body): Json<CreateTaskBody>,
) -> (StatusCode, Json<TaskResponse>) {
    let owner = rate_limit_key(&claims, &token);
    if let Some(response) = enforce_task_submit_rate_limit(&state, &owner).await {
        return response;
    }
    create_task_from_submission(state, claims.sub, token, TaskSubmission { body }).await
}

/// POST /api/tasks/:task_id/general-compute/artifacts/chunk
///
/// A file of a task this Master hosts stays on this machine, checked against the manifest the
/// task was created with. For any other task the Master only forwards the chunk: Nodepool
/// validates the user token, task ownership, mutable task state, and persisted manifest
/// coordinates before staging any bytes.
pub async fn upload_general_compute_artifact_chunk(
    State(state): State<AppState>,
    AxumPath(task_id): AxumPath<String>,
    AuthUser { token, .. }: AuthUser,
    Json(body): Json<GeneralComputeArtifactChunkBody>,
) -> (StatusCode, Json<GeneralComputeArtifactChunkResponse>) {
    if !is_safe_task_id(&task_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(GeneralComputeArtifactChunkResponse {
                success: false,
                message: "Invalid task_id".into(),
                accepted_chunks: 0,
            }),
        );
    }
    if let Err(message) = validate_artifact_chunk_http_body(&body) {
        let status = if body.size_bytes == 0
            || body.size_bytes > hivemind_proto::GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES as u64
        {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        };
        return (
            status,
            Json(GeneralComputeArtifactChunkResponse {
                success: false,
                message: message.into(),
                accepted_chunks: 0,
            }),
        );
    }
    if let Some(host) = state.file_host.clone() {
        let (task, chunk) = (task_id.clone(), body.clone());
        let stored = tokio::task::spawn_blocking(move || {
            host.put_chunk(
                &task,
                &chunk.artifact_id,
                chunk.offset,
                &chunk.sha256,
                &chunk.bytes,
            )
        })
        .await
        .unwrap_or_else(|error| Err(error.into()));
        match stored {
            Ok(false) => {}
            Ok(true) => {
                return (
                    StatusCode::OK,
                    Json(GeneralComputeArtifactChunkResponse {
                        success: true,
                        message: "kept on this machine for the task's Workers".into(),
                        accepted_chunks: 1,
                    }),
                )
            }
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(GeneralComputeArtifactChunkResponse {
                        success: false,
                        message: error.to_string(),
                        accepted_chunks: 0,
                    }),
                )
            }
        }
    }
    let offset = match i64::try_from(body.offset) {
        Ok(offset) => offset,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(GeneralComputeArtifactChunkResponse {
                    success: false,
                    message: "artifact upload offset is invalid".into(),
                    accepted_chunks: 0,
                }),
            )
        }
    };
    let mut grpc = state.grpc_client.clone();
    match grpc
        .upload_general_compute_artifact_chunk(
            &token,
            &task_id,
            &body.artifact_id,
            offset,
            i64::try_from(body.size_bytes).unwrap_or(i64::MAX),
            &body.sha256,
            body.bytes,
        )
        .await
    {
        Ok(response) => (
            StatusCode::OK,
            Json(GeneralComputeArtifactChunkResponse {
                success: response.success,
                message: response.status_message,
                accepted_chunks: response.accepted_chunks,
            }),
        ),
        Err(error) => (
            artifact_grpc_error_status(&error),
            Json(GeneralComputeArtifactChunkResponse {
                success: false,
                message: error.message().to_string(),
                accepted_chunks: 0,
            }),
        ),
    }
}

/// Reserves space for a task's files on this machine, when Workers can fetch them from here.
///
/// `p2p_artifacts` true requires it and never lets the files reach Nodepool; false turns it off.
/// Without it, hosting is used whenever this Master is on the overlay.
async fn host_task_files(
    state: &AppState,
    account: &str,
    token: &str,
    body: &CreateTaskBody,
    input: &str,
) -> Result<
    Option<Arc<hivemind_artifact_peer::host::OwnerHost>>,
    Box<(StatusCode, Json<TaskResponse>)>,
> {
    let refuse = |status: StatusCode, message: String| {
        Box::new((
            status,
            Json(TaskResponse {
                success: false,
                message,
                task: None,
            }),
        ))
    };
    let required = body.p2p_artifacts == Some(true);
    let files = (body.runtime.as_deref().map(str::trim) == Some("hcode"))
        .then(|| general_compute_runtime::hcode_artifacts::parse_input(input))
        .transpose()
        .map_err(|message| refuse(StatusCode::BAD_REQUEST, message))?
        .flatten()
        .map(|envelope| envelope.artifacts);
    let Some(files) = files else {
        return if required {
            Err(refuse(
                StatusCode::BAD_REQUEST,
                "p2p_artifacts requires an hcode task with tensor artifacts".into(),
            ))
        } else {
            Ok(None)
        };
    };
    if body.p2p_artifacts == Some(false) {
        return Ok(None);
    }
    // An API token has no account name here and cannot register this machine as a source.
    let host = match &state.file_host {
        Some(host) if !account.is_empty() && host.available().await => host.clone(),
        _ if required => {
            return Err(refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "this Master is not on the overlay, so Workers cannot fetch files from it; \
                 sign in with a password session and retry"
                    .into(),
            ))
        }
        _ => return Ok(None),
    };
    let (owner, token, task_id) = (account.to_owned(), token.to_owned(), body.task_id.clone());
    let store = host.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        store.prepare(&owner, &token, &task_id, files, required)
    })
    .await
    .unwrap_or_else(|error| Err(error.into()));
    match prepared {
        Ok(()) => Ok(Some(host)),
        Err(error) if error.to_string() == "task_id already exists" => {
            Err(refuse(StatusCode::CONFLICT, error.to_string()))
        }
        Err(error) if required => Err(refuse(StatusCode::INSUFFICIENT_STORAGE, error.to_string())),
        Err(error) => {
            tracing::warn!(%error, "task files will be staged on Nodepool instead");
            Ok(None)
        }
    }
}

async fn create_task_from_submission(
    state: AppState,
    account: String,
    token: String,
    submission: TaskSubmission,
) -> (StatusCode, Json<TaskResponse>) {
    let TaskSubmission { mut body } = submission;
    let Some(task_id) = normalized_task_id(&body.task_id) else {
        return bad_task_response("task_id is required and must be a safe file name");
    };
    body.task_id = task_id;
    if let Err(message) = validate_task_resources(&body) {
        return bad_task_response(message);
    }
    if let Err(message) = validate_runtime_contract(&body) {
        return bad_task_response(message);
    }
    let mut grpc = state.grpc_client.clone();
    let qr = grpc
        .quote_task(
            &token,
            body.cpu_score.unwrap_or(0),
            body.gpu_score.unwrap_or(0),
            body.memory_gb.unwrap_or(0),
            body.gpu_memory_gb.unwrap_or(0),
            body.storage_gb.unwrap_or(0),
            body.host_count.unwrap_or(1),
        )
        .await;
    let quoted_cpt = match qr {
        Ok(ref r) => r.quoted_cpt,
        Err(e) => {
            return (
                failure_code(&e),
                Json(TaskResponse {
                    success: false,
                    message: format!("Quote failed: {}", e.message()),
                    task: None,
                }),
            )
        }
    };
    if let Some(mc) = body.max_cpt {
        if mc < quoted_cpt {
            return budget_guard_response(quoted_cpt, mc);
        }
    }
    let output_storage = match output_storage_fields(&body) {
        Ok(fields) => fields,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(TaskResponse {
                    success: false,
                    message: message.into(),
                    task: None,
                }),
            )
        }
    };
    // managed-function-v0 tasks carry their JSON input in the `torrent` field;
    // nodepool stores it verbatim as the task input reference.
    let ts = body.torrent.clone().unwrap_or_default();
    let general_compute_manifest_json = body
        .general_compute_manifest_json
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()
        .unwrap_or_default()
        .unwrap_or_default();
    let managed_gpu_manifest_json = body
        .managed_gpu_manifest_json
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()
        .unwrap_or_default()
        .unwrap_or_default();
    let hosted = match host_task_files(&state, &account, &token, &body, &ts).await {
        Ok(hosted) => hosted,
        Err(response) => return *response,
    };
    let req = ProtoResourceSpec {
        cpu_cores: 0,
        memory_mb: body.memory_gb.unwrap_or(0) as i64 * 1024,
        gpu_count: 0,
        gpu_name: String::new(),
        vram_mb: body.gpu_memory_gb.unwrap_or(0) as i64 * 1024,
        cpu_score: body.cpu_score.unwrap_or(0),
        gpu_score: body.gpu_score.unwrap_or(0),
        storage_total_gb: body.storage_gb.unwrap_or(0),
        storage_available_gb: 0,
        score_suite: None,
    };
    let created = grpc
        .upload_task(
            &body.task_id,
            &ts,
            req,
            &body.location.unwrap_or_else(|| "local".into()),
            body.host_count.unwrap_or(1),
            &token,
            body.max_cpt.unwrap_or(quoted_cpt),
            body.runtime.as_deref().unwrap_or(""),
            body.task_source.as_deref().unwrap_or(""),
            &general_compute_manifest_json,
            body.managed_dsl_backend_id.as_deref().unwrap_or_default(),
            body.managed_dsl_semantics_manifest_sha256
                .as_deref()
                .unwrap_or_default(),
            &managed_gpu_manifest_json,
            body.managed_consensus_version.unwrap_or(0),
            body.managed_replica_count.unwrap_or(0),
            body.managed_quorum.unwrap_or(0),
            hosted.is_some(),
            output_storage,
        )
        .await;
    if let Some(host) = hosted {
        if !created.as_ref().is_ok_and(|response| response.success) {
            host.discard(&body.task_id);
        }
    }
    match created {
        Ok(resp) => {
            let s = if resp.success {
                StatusCode::CREATED
            } else if resp.status_message == "task_id already exists" {
                StatusCode::CONFLICT
            } else if resp.status_message.starts_with("insufficient balance") {
                StatusCode::PAYMENT_REQUIRED
            } else {
                StatusCode::BAD_REQUEST
            };
            (
                s,
                Json(TaskResponse {
                    success: resp.success,
                    message: resp.status_message,
                    task: None,
                }),
            )
        }
        Err(e) => (
            failure_code(&e),
            Json(TaskResponse {
                success: false,
                message: e.message().to_string(),
                task: None,
            }),
        ),
    }
}

/// GET /api/tasks
pub async fn list_tasks(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Query(query): Query<HashMap<String, String>>,
) -> (StatusCode, Json<TaskListResponse>) {
    let task_ids: Vec<String> = query
        .get("task_ids")
        .map(|ids| ids.split(',').map(str::to_owned).collect())
        .unwrap_or_default();
    if task_ids.len() > 100 || task_ids.iter().any(|id| !is_safe_task_id(id)) {
        return (
            StatusCode::BAD_REQUEST,
            Json(TaskListResponse {
                success: false,
                tasks: vec![],
            }),
        );
    }
    let mut grpc = state.grpc_client.clone();
    match grpc.get_all_user_tasks(&token, task_ids).await {
        Ok(resp) => {
            let tasks: Vec<TaskInfo> = resp
                .tasks
                .into_iter()
                .map(|t| TaskInfo {
                    task_id: t.task_id,
                    owner: t.owner,
                    status: t.status,
                    status_message: t.status_message,
                    worker_ip: t.worker_ip,
                    output: t.output,
                    result_torrent: t.result_torrent,
                    billed_amount: t.billed_amount,
                    billing_settled: t.billing_settled,
                    retry_count: t.retry_count,
                    wall_time_ms: t.wall_time_ms,
                    peak_memory_mb: t.peak_memory_mb,
                    cpu_usage: t.cpu_usage,
                    memory_usage: t.memory_usage,
                    gpu_usage: t.gpu_usage,
                    gpu_memory_usage: t.gpu_memory_usage,
                    deterministic: t.deterministic,
                    worker_id: t.worker_id,
                    provider_user: t.provider_user,
                    dispatch_status: t.dispatch_status,
                    usage_units: t.usage_units,
                    max_cpt: t.max_cpt,
                    runtime: t.runtime,
                    managed_consensus: t.managed_consensus.map(|consensus| ManagedConsensusInfo {
                        protocol_version: consensus.protocol_version,
                        state: consensus.state,
                        replica_count: consensus.replica_count,
                        required_quorum: consensus.required_quorum,
                        votes_received: consensus.votes_received,
                        matching_votes: consensus.matching_votes,
                        result_digest: consensus.result_digest,
                        certificate_id: consensus.certificate_id,
                        evidence_level: consensus.evidence_level,
                        decided_at: consensus.decided_at,
                        mode: consensus.mode,
                        settlement_id: consensus.settlement_id,
                        settlement_authorized: consensus.settlement_authorized,
                    }),
                    execution_observation: execution_observation_view(t.execution_observation),
                    performance_suite: performance_suite_view(&t.performance_suite),
                })
                .collect();
            (
                StatusCode::OK,
                Json(TaskListResponse {
                    success: true,
                    tasks,
                }),
            )
        }
        Err(error) if error.code() == tonic::Code::Unauthenticated => (
            StatusCode::UNAUTHORIZED,
            Json(TaskListResponse {
                success: false,
                tasks: vec![],
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(TaskListResponse {
                success: false,
                tasks: vec![],
            }),
        ),
    }
}

/// GET /api/balance
pub async fn get_balance(
    State(state): State<AppState>,
    AuthUser { claims, token }: AuthUser,
) -> (StatusCode, Json<BalanceResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.get_balance(&claims.sub, &token).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(BalanceResponse {
                success: resp.success,
                balance: resp.balance,
            }),
        ),
        // A rejected credential is the caller's problem, not a server fault.
        Err(status) => (
            failure_code(&status),
            Json(BalanceResponse {
                success: false,
                balance: 0,
            }),
        ),
    }
}

#[derive(Serialize)]
pub struct LogoutBody {
    pub success: bool,
    /// False when the session goes on because this Master is still sending files of the account's tasks with it.
    pub session_ended: bool,
}

/// POST /api/logout
pub async fn logout(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
) -> (StatusCode, Json<LogoutBody>) {
    if token.starts_with(hivemind_models::API_TOKEN_PREFIX)
        || state
            .file_host
            .as_ref()
            .is_some_and(|host| host.uses_token(&token))
    {
        return (
            StatusCode::OK,
            Json(LogoutBody {
                success: true,
                session_ended: false,
            }),
        );
    }
    let mut grpc = state.grpc_client.clone();
    let ended = grpc
        .logout(&token)
        .await
        .is_ok_and(|response| response.success);
    (
        if ended {
            StatusCode::OK
        } else {
            StatusCode::BAD_GATEWAY
        },
        Json(LogoutBody {
            success: ended,
            session_ended: ended,
        }),
    )
}

/// GET /api/workers
pub async fn list_workers(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Query(query): Query<HashMap<String, String>>,
) -> (StatusCode, Json<WorkerListResponse>) {
    let io = query
        .get("include_offline")
        .or_else(|| query.get("includeOffline"))
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false);
    let mut grpc = state.grpc_client.clone();
    match grpc.list_workers(io, &token).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(WorkerListResponse {
                success: resp.success,
                workers: resp.workers.into_iter().map(WorkerInfo::from).collect(),
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(WorkerListResponse {
                success: false,
                workers: vec![],
            }),
        ),
    }
}

/// POST /api/register-worker
pub async fn register_worker(
    State(state): State<AppState>,
    AuthUser { claims, token }: AuthUser,
    Json(body): Json<RegisterWorkerBody>,
) -> (StatusCode, Json<StatusResponse>) {
    if state.config.general_compute.admission_mode
        != hivemind_config::WorkerAdmissionMode::PrivateStatic
    {
        return (
            StatusCode::FORBIDDEN,
            Json(StatusResponse {
                success: false,
                status_message:
                    "manual worker registration is available only in private_static admission mode; public workers must use authenticated enrollment".into(),
            }),
        );
    }
    if body.ip.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(StatusResponse {
                success: false,
                status_message: "ip is required".into(),
            }),
        );
    }
    let owner = claims.sub;
    if owner.is_empty() {
        return (
            StatusCode::FORBIDDEN,
            Json(StatusResponse {
                success: false,
                status_message: "API tokens cannot register computers; sign in on the computer"
                    .into(),
            }),
        );
    }
    if let Some(u) = body.username.as_deref().map(str::trim) {
        if !u.is_empty() && u != owner {
            return (
                StatusCode::FORBIDDEN,
                Json(StatusResponse {
                    success: false,
                    status_message: "username does not match authenticated subject".into(),
                }),
            );
        }
    }
    let r = worker_registration_resources(&body);
    let worker_id = body
        .worker_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&owner)
        .to_string();
    if !is_safe_worker_id(&worker_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(StatusResponse {
                success: false,
                status_message: "Invalid worker_id".into(),
            }),
        );
    }
    let mut grpc = state.grpc_client.clone();
    match grpc
        .register_worker_node(
            &owner,
            &worker_id,
            &body.ip,
            r,
            &body.location.unwrap_or_else(|| "local".into()),
            &token,
        )
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            Json(StatusResponse {
                success: resp.success,
                status_message: resp.status_message,
            }),
        ),
        Err(e) => (
            failure_code(&e),
            Json(StatusResponse {
                success: false,
                status_message: e.message().to_string(),
            }),
        ),
    }
}

/// POST /api/remove-worker
pub async fn remove_worker(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Json(body): Json<RemoveWorkerBody>,
) -> (StatusCode, Json<StatusResponse>) {
    let worker_id = body.worker_id.trim();
    if !is_safe_worker_id(worker_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(StatusResponse {
                success: false,
                status_message: "Invalid worker_id".into(),
            }),
        );
    }
    let mut grpc = state.grpc_client.clone();
    match grpc.remove_worker(worker_id, &token).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(StatusResponse {
                success: resp.success,
                status_message: resp.status_message,
            }),
        ),
        Err(e) => (
            failure_code(&e),
            Json(StatusResponse {
                success: false,
                status_message: e.message().to_string(),
            }),
        ),
    }
}

/// The HTTP status for a refusal that nodepool sends in a successful gRPC answer. Nodepool reports a
/// task that belongs to someone else as "Not authorized" and a task it cannot find as "Not found", both
/// with success set to false. Any other message keeps the status the route already uses.
fn task_refusal_status(message: &str) -> Option<StatusCode> {
    match message {
        "Not authorized" => Some(StatusCode::FORBIDDEN),
        "Not found" => Some(StatusCode::NOT_FOUND),
        _ => None,
    }
}

#[cfg(test)]
mod task_refusal_status_tests {
    use super::task_refusal_status;
    use axum::http::StatusCode;

    #[test]
    fn nodepool_refusals_become_forbidden_or_not_found() {
        assert_eq!(
            task_refusal_status("Not authorized"),
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            task_refusal_status("Not found"),
            Some(StatusCode::NOT_FOUND)
        );
        // Any other answer keeps the status its route uses, such as 409 for a finished task.
        assert_eq!(
            task_refusal_status("Task has already finished (status: COMPLETED)"),
            None
        );
        assert_eq!(task_refusal_status(""), None);
    }
}

/// GET /api/tasks/:task_id/log
pub async fn get_task_log(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(task_id): AxumPath<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(task_id) = normalized_task_id(&task_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"success":false,"message":"Invalid task_id"})),
        );
    };
    let mut grpc = state.grpc_client.clone();
    match grpc.get_tasklog(&task_id, &token).await {
        Ok(resp) => {
            let status = if resp.success {
                StatusCode::OK
            } else {
                task_refusal_status(&resp.log).unwrap_or(StatusCode::OK)
            };
            (
                status,
                Json(serde_json::json!({"success":resp.success,"task_id":task_id,"log":resp.log})),
            )
        }
        Err(e) => (
            failure_code(&e),
            Json(serde_json::json!({"success":false,"message":e.message()})),
        ),
    }
}

/// Both hex fields or neither, each 32 bytes.
fn output_storage_fields(body: &CreateTaskBody) -> Result<(Vec<u8>, Vec<u8>, i64), &'static str> {
    let decode = |value: &Option<String>| match value {
        None => Ok(Vec::new()),
        Some(text) => hex::decode(text)
            .ok()
            .filter(|bytes| bytes.len() == 32)
            .ok_or("output_recipient_key and output_salt must be 64 hex characters"),
    };
    let key = decode(&body.output_recipient_key)?;
    let salt = decode(&body.output_salt)?;
    if key.is_empty() != salt.is_empty() {
        return Err("output_recipient_key and output_salt are required together");
    }
    let retention = body.output_retention_secs.unwrap_or(0);
    if !(0..=7 * 24 * 60 * 60).contains(&retention) {
        return Err("output_retention_secs must be at most seven days");
    }
    Ok((key, salt, retention))
}

/// GET /api/tasks/:task_id/outputs/:name[?shard=N]
pub async fn get_task_output(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath((task_id, name)): AxumPath<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let refuse = |status: StatusCode, message: &str| {
        (
            status,
            Json(serde_json::json!({"success":false,"message":message})),
        )
    };
    let Some(task_id) = normalized_task_id(&task_id) else {
        return refuse(StatusCode::BAD_REQUEST, "Invalid task_id");
    };
    let shard = match query.get("shard").map(|value| value.parse::<u32>()) {
        None => None,
        Some(Ok(index)) if index < 5 => Some(index),
        Some(_) => return refuse(StatusCode::BAD_REQUEST, "shard must be 0 to 4"),
    };
    let mut grpc = state.grpc_client.clone();
    match grpc.fetch_output(&task_id, &name, shard, &token).await {
        Ok(reply) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "success": true,
                "sealed_sha256": reply.sealed_sha256,
                "sealed_size": reply.sealed_size,
                "available_shards": reply.available_shards,
                "data_hex": hex::encode(reply.bytes),
                "expires_at_unix_ms": reply.expires_at_unix_ms,
            })),
        ),
        Err(status) => refuse(token_status_code(&status), status.message()),
    }
}

/// GET /api/tasks/:task_id/outputs
///
/// Names, digests and sizes only. Nodepool answers for the task's owner alone.
pub async fn list_task_outputs(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(task_id): AxumPath<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let refuse = |status: StatusCode, message: &str| {
        (
            status,
            Json(serde_json::json!({"success":false,"message":message})),
        )
    };
    let Some(task_id) = normalized_task_id(&task_id) else {
        return refuse(StatusCode::BAD_REQUEST, "Invalid task_id");
    };
    let mut grpc = state.grpc_client.clone();
    match grpc.list_task_outputs(&task_id, &token).await {
        Ok(reply) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "success": true,
                "outputs": reply.outputs.into_iter().map(|output| serde_json::json!({
                    "name": output.name,
                    "sha256": output.sha256,
                    "size_bytes": output.size_bytes,
                    "holder_count": output.holder_count,
                })).collect::<Vec<_>>(),
            })),
        ),
        Err(status) => refuse(token_status_code(&status), status.message()),
    }
}

/// GET /api/tasks/:task_id/result
pub async fn get_task_result(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(task_id): AxumPath<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(task_id) = normalized_task_id(&task_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"success":false,"message":"Invalid task_id"})),
        );
    };
    let mut grpc = state.grpc_client.clone();
    match grpc.get_task_result(&task_id, &token).await {
        Ok(resp) => {
            if resp.managed_gpu_result_json.is_empty() {
                let status = if resp.success {
                    StatusCode::OK
                } else {
                    task_refusal_status(&resp.status_message).unwrap_or(StatusCode::OK)
                };
                return (
                    status,
                    Json(serde_json::json!({
                        "success": resp.success,
                        "task_id": task_id,
                        "result_torrent": resp.result_torrent,
                        "status_message": resp.status_message,
                    })),
                );
            }
            if resp.managed_gpu_result_json.len() > hivemind_proto::MANAGED_GPU_RESULT_MAX_BYTES {
                tracing::error!(
                    task_id = %task_id,
                    bytes = resp.managed_gpu_result_json.len(),
                    "Nodepool returned an oversized managed GPU result"
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "success": false,
                        "message": "managed GPU result exceeds the byte limit",
                    })),
                );
            }
            match serde_json::from_slice::<serde_json::Value>(&resp.managed_gpu_result_json) {
                Ok(managed_gpu_result) if managed_gpu_result.is_object() => (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "success": resp.success,
                        "task_id": task_id,
                        "result_torrent": resp.result_torrent,
                        "status_message": resp.status_message,
                        "managed_gpu_result": managed_gpu_result,
                    })),
                ),
                Ok(_) | Err(_) => {
                    tracing::error!(
                        task_id = %task_id,
                        "Nodepool returned a non-object managed GPU result"
                    );
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "success": false,
                            "message": "managed GPU result is malformed",
                        })),
                    )
                }
            }
        }
        Err(e) => (
            failure_code(&e),
            Json(serde_json::json!({"success":false,"message":e.message()})),
        ),
    }
}

/// POST /api/tasks/:task_id/stop
pub async fn stop_task(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(task_id): AxumPath<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(task_id) = normalized_task_id(&task_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"success":false,"message":"Invalid task_id"})),
        );
    };
    let mut grpc = state.grpc_client.clone();
    match grpc.stop_task(&task_id, &token).await {
        Ok(resp) if resp.success => (
            StatusCode::OK,
            Json(serde_json::json!({"success":true,"message":resp.status_message})),
        ),
        Ok(resp) => (
            task_refusal_status(&resp.status_message).unwrap_or(StatusCode::CONFLICT),
            Json(serde_json::json!({"success":false,"message":resp.status_message})),
        ),
        Err(e) => (
            failure_code(&e),
            Json(serde_json::json!({"success":false,"message":e.message()})),
        ),
    }
}

/// GET /api/provider/earnings
pub async fn get_provider_earnings(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Query(query): Query<ProviderEarningsQuery>,
) -> (StatusCode, Json<ProviderEarningsResponse>) {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let mut grpc = state.grpc_client.clone();
    match grpc.get_provider_earnings(&token, limit).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(ProviderEarningsResponse {
                success: resp.success,
                total_earned_cpt: resp.total_earned_cpt,
                currency: resp.currency,
                entries: resp
                    .entries
                    .into_iter()
                    .map(|e| ProviderEarningsEntry {
                        task_id: e.task_id,
                        payer_user: e.payer_user,
                        provider_worker_id: if e.provider_worker_id.is_empty() {
                            None
                        } else {
                            Some(e.provider_worker_id)
                        },
                        amount_cpt: e.amount_cpt,
                        status: e.status,
                        created_at: e.created_at,
                    })
                    .collect(),
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(ProviderEarningsResponse {
                success: false,
                total_earned_cpt: 0,
                currency: String::from("CPT"),
                entries: vec![],
            }),
        ),
    }
}

/// GET /api/provider/workers/:worker_id/settings
pub async fn get_provider_worker_settings(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(worker_id): AxumPath<String>,
) -> (StatusCode, Json<ProviderWorkerSettingsResponse>) {
    let Some(worker_id) = normalized_worker_id(&worker_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ProviderWorkerSettingsResponse {
                success: false,
                worker_id: String::new(),
                message: "Invalid worker_id".into(),
                settings: None,
            }),
        );
    };
    let mut grpc = state.grpc_client.clone();
    match grpc.get_provider_worker_settings(&token, &worker_id).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(ProviderWorkerSettingsResponse {
                success: resp.success,
                worker_id: resp.worker_id,
                message: resp.message,
                settings: resp.settings.map(|s| s.into()),
            }),
        ),
        Err(e) => (
            failure_code(&e),
            Json(ProviderWorkerSettingsResponse {
                success: false,
                worker_id,
                message: e.message().to_string(),
                settings: None,
            }),
        ),
    }
}

/// PUT /api/provider/workers/:worker_id/settings
pub async fn update_provider_worker_settings(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(worker_id): AxumPath<String>,
    Json(body): Json<ProviderWorkerSettingsBody>,
) -> (StatusCode, Json<ProviderWorkerSettingsResponse>) {
    let Some(worker_id) = normalized_worker_id(&worker_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ProviderWorkerSettingsResponse {
                success: false,
                worker_id: String::new(),
                message: "Invalid worker_id".into(),
                settings: None,
            }),
        );
    };
    let mut grpc = state.grpc_client.clone();
    match grpc
        .update_provider_worker_settings(
            &token,
            &worker_id,
            body.enabled,
            body.cpu_cores_limit,
            body.memory_gb_limit,
            body.gpu_memory_gb_limit,
            body.storage_gb_limit,
            body.min_cpt_per_hour,
        )
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            Json(ProviderWorkerSettingsResponse {
                success: resp.success,
                worker_id: resp.worker_id,
                message: resp.message,
                settings: resp.settings.map(|s| s.into()),
            }),
        ),
        Err(e) => (
            failure_code(&e),
            Json(ProviderWorkerSettingsResponse {
                success: false,
                worker_id,
                message: e.message().to_string(),
                settings: None,
            }),
        ),
    }
}

#[derive(Debug, Serialize)]
pub struct AdminSchedulingCacheAnomalyListResponse {
    pub success: bool,
    pub entries: Vec<AdminSchedulingCacheAnomalyEntry>,
}

#[derive(Debug, Serialize)]
pub struct AdminAuditLogEntry {
    pub id: String,
    pub username: String,
    pub action: String,
    pub resource: String,
    pub details: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize)]
pub struct AdminAuditLogListResponse {
    pub success: bool,
    pub entries: Vec<AdminAuditLogEntry>,
}

/// GET /api/admin/billing/overview
pub async fn get_admin_billing_overview(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
) -> (StatusCode, Json<AdminBillingOverviewResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.get_admin_billing_overview(&token).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(AdminBillingOverviewResponse {
                success: resp.success,
                total_payer_debit_cpt: resp.total_payer_debit_cpt,
                total_provider_credit_cpt: resp.total_provider_credit_cpt,
                total_platform_fee_cpt: resp.total_platform_fee_cpt,
                pending_billing_tasks: resp.pending_billing_tasks,
                currency: resp.currency,
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(AdminBillingOverviewResponse {
                success: false,
                total_payer_debit_cpt: 0,
                total_provider_credit_cpt: 0,
                total_platform_fee_cpt: 0,
                pending_billing_tasks: 0,
                currency: "CPT".into(),
            }),
        ),
    }
}

/// GET /api/admin/artifacts/overview
pub async fn get_admin_artifact_overview(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
) -> (StatusCode, Json<AdminArtifactOverviewResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.get_admin_artifact_overview(&token).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(AdminArtifactOverviewResponse {
                success: resp.success,
                total_artifacts: resp.total_artifacts,
                total_size_bytes: resp.total_size_bytes,
                dedup_hits: resp.dedup_hits,
                resumable_artifacts: resp.resumable_artifacts,
                expiring_in_24h: resp.expiring_in_24h,
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(AdminArtifactOverviewResponse {
                success: false,
                total_artifacts: 0,
                total_size_bytes: 0,
                dedup_hits: 0,
                resumable_artifacts: 0,
                expiring_in_24h: 0,
            }),
        ),
    }
}

/// POST /api/admin/artifacts/cleanup
pub async fn cleanup_admin_artifacts(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Json(body): Json<AdminArtifactCleanupBody>,
) -> (StatusCode, Json<AdminArtifactCleanupResponse>) {
    let dry_run = body.dry_run.unwrap_or(true);
    let mut grpc = state.grpc_client.clone();
    match grpc.cleanup_admin_artifacts(&token, dry_run).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(AdminArtifactCleanupResponse {
                success: resp.success,
                dry_run: resp.dry_run,
                expired_candidates: resp.expired_candidates,
                deleted_rows: resp.deleted_rows,
                deleted_files: resp.deleted_files,
                file_delete_errors: resp.file_delete_errors,
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(AdminArtifactCleanupResponse {
                success: false,
                dry_run,
                expired_candidates: 0,
                deleted_rows: 0,
                deleted_files: 0,
                file_delete_errors: 0,
            }),
        ),
    }
}

/// GET /api/admin/scheduling/cache-metrics
pub async fn get_admin_scheduling_cache_metrics(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
) -> (StatusCode, Json<AdminSchedulingCacheMetricsResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.get_admin_scheduling_cache_metrics(&token).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(AdminSchedulingCacheMetricsResponse {
                success: resp.success,
                total_completed_tasks: resp.total_completed_tasks,
                total_cache_hits: resp.total_cache_hits,
                cache_hit_rate: resp.cache_hit_rate,
                top_workers: resp
                    .top_workers
                    .into_iter()
                    .map(|w| WorkerCacheAffinityMetric {
                        worker_id: w.worker_id,
                        completed_tasks: w.completed_tasks,
                        cache_hits: w.cache_hits,
                        recent_completed_tasks_7d: w.recent_completed_tasks_7d,
                    })
                    .collect(),
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(AdminSchedulingCacheMetricsResponse {
                success: false,
                total_completed_tasks: 0,
                total_cache_hits: 0,
                cache_hit_rate: 0.0,
                top_workers: vec![],
            }),
        ),
    }
}

/// GET /api/admin/scheduling/cache-alert
pub async fn get_admin_scheduling_cache_alert(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Query(query): Query<AdminSchedulingCacheAlertQuery>,
) -> (StatusCode, Json<AdminSchedulingCacheAlertResponse>) {
    let low = query.low.unwrap_or(40.0);
    let high = query.high.unwrap_or(70.0);
    let mut grpc = state.grpc_client.clone();
    match grpc
        .get_admin_scheduling_cache_alert(&token, low, high)
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            Json(AdminSchedulingCacheAlertResponse {
                success: resp.success,
                low_threshold: resp.low_threshold,
                high_threshold: resp.high_threshold,
                cache_hit_rate: resp.cache_hit_rate,
                severity: resp.severity,
                message: resp.status_message,
            }),
        ),
        Err(e) => (
            failure_code(&e),
            Json(AdminSchedulingCacheAlertResponse {
                success: false,
                low_threshold: low,
                high_threshold: high,
                cache_hit_rate: 0.0,
                severity: "unknown".into(),
                message: e.message().to_string(),
            }),
        ),
    }
}

/// GET /api/admin/scheduling/cache-anomalies
pub async fn list_admin_scheduling_cache_anomalies(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Query(query): Query<AdminSchedulingCacheAnomalyQuery>,
) -> (StatusCode, Json<AdminSchedulingCacheAnomalyListResponse>) {
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let mut grpc = state.grpc_client.clone();
    match grpc
        .list_admin_scheduling_cache_anomalies(&token, limit)
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            Json(AdminSchedulingCacheAnomalyListResponse {
                success: resp.success,
                entries: resp
                    .entries
                    .into_iter()
                    .map(|e| AdminSchedulingCacheAnomalyEntry {
                        severity: e.severity,
                        cache_hit_rate: e.cache_hit_rate,
                        low_threshold: e.low_threshold,
                        high_threshold: e.high_threshold,
                        message: e.message,
                        created_at: e.created_at.parse().unwrap_or_default(),
                    })
                    .collect(),
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(AdminSchedulingCacheAnomalyListResponse {
                success: false,
                entries: vec![],
            }),
        ),
    }
}

/// GET /api/provider/workers/:worker_id/trust
pub async fn get_provider_worker_trust_profile(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(worker_id): AxumPath<String>,
) -> (StatusCode, Json<WorkerTrustProfileResponse>) {
    let Some(worker_id) = normalized_worker_id(&worker_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(WorkerTrustProfileResponse {
                success: false,
                message: "Invalid worker_id".into(),
                trust: None,
            }),
        );
    };
    let mut grpc = state.grpc_client.clone();
    match grpc.get_worker_trust_profile(&token, &worker_id).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(WorkerTrustProfileResponse {
                success: resp.success,
                message: resp.status_message,
                trust: resp.trust.map(|t| WorkerTrustProfile {
                    worker_id: t.worker_id,
                    successful_tasks: t.successful_tasks,
                    failed_tasks: t.failed_tasks,
                    score: t.score,
                    banned: t.banned,
                    last_attested_at: t.last_attested_at.parse().ok(),
                }),
            }),
        ),
        Err(e) => (
            failure_code(&e),
            Json(WorkerTrustProfileResponse {
                success: false,
                message: e.message().to_string(),
                trust: None,
            }),
        ),
    }
}

/// PUT /api/admin/workers/:worker_id/trust-control
pub async fn update_worker_trust_control(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(worker_id): AxumPath<String>,
    Json(body): Json<WorkerTrustControlBody>,
) -> (StatusCode, Json<WorkerTrustControlResponse>) {
    let Some(worker_id) = normalized_worker_id(&worker_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(WorkerTrustControlResponse {
                success: false,
                worker_id: String::new(),
                banned: false,
                score: 0,
                message: "Invalid worker_id".into(),
            }),
        );
    };
    let score = body.score.unwrap_or(0);
    let mut grpc = state.grpc_client.clone();
    match grpc
        .update_worker_trust_control(&token, &worker_id, body.banned, score)
        .await
    {
        Ok(resp) => (
            StatusCode::OK,
            Json(WorkerTrustControlResponse {
                success: resp.success,
                worker_id: resp.worker_id,
                banned: resp.banned,
                score: resp.score,
                message: resp.status_message,
            }),
        ),
        Err(e) => (
            failure_code(&e),
            Json(WorkerTrustControlResponse {
                success: false,
                worker_id,
                banned: false,
                score: 0,
                message: e.message().to_string(),
            }),
        ),
    }
}

/// GET /api/admin/workers/trust
pub async fn list_admin_worker_trust(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
) -> (StatusCode, Json<AdminWorkerTrustListResponse>) {
    let mut grpc = state.grpc_client.clone();
    match grpc.list_admin_worker_trust(&token).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(AdminWorkerTrustListResponse {
                success: resp.success,
                entries: resp
                    .entries
                    .into_iter()
                    .map(|e| AdminWorkerTrustEntry {
                        worker_id: e.worker_id,
                        username: e.username,
                        worker_status: e.worker_status,
                        score: e.score,
                        banned: e.banned,
                        successful_tasks: e.successful_tasks,
                        failed_tasks: e.failed_tasks,
                        last_attested_at: e.last_attested_at.parse().ok(),
                    })
                    .collect(),
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(AdminWorkerTrustListResponse {
                success: false,
                entries: vec![],
            }),
        ),
    }
}

/// GET /api/admin/audit/logs
pub async fn list_admin_audit_logs(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    Query(query): Query<AdminSchedulingCacheAnomalyQuery>,
) -> (StatusCode, Json<AdminAuditLogListResponse>) {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let mut grpc = state.grpc_client.clone();
    match grpc.list_admin_audit_logs(&token, limit).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(AdminAuditLogListResponse {
                success: resp.success,
                entries: resp
                    .entries
                    .into_iter()
                    .map(|e| AdminAuditLogEntry {
                        id: e.id,
                        username: e.username,
                        action: e.action,
                        resource: e.resource,
                        details: e.details,
                        created_at: e.created_at.parse().unwrap_or_default(),
                    })
                    .collect(),
            }),
        ),
        Err(error) => (
            failure_code(&error),
            Json(AdminAuditLogListResponse {
                success: false,
                entries: vec![],
            }),
        ),
    }
}

pub async fn download_task_artifact(
    State(state): State<AppState>,
    AuthUser { token, .. }: AuthUser,
    AxumPath(task_id): AxumPath<String>,
    Query(query): Query<ArtifactDownloadQuery>,
) -> Response {
    let Some(task_id) = normalized_task_id(&task_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"success":false,"message":"Invalid task_id"})),
        )
            .into_response();
    };
    let artifact_key = match normalized_artifact_key(query.artifact_key.as_deref()) {
        Ok(artifact_key) => artifact_key,
        Err(()) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"success":false,"message":"Invalid artifact key"})),
            )
                .into_response();
        }
    };
    if artifact_key.is_some_and(|value| value.len() > 255) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"success":false,"message":"Invalid artifact key"})),
        )
            .into_response();
    }

    let mut grpc = state.grpc_client.clone();
    match grpc
        .download_task_artifact(&task_id, &token, artifact_key)
        .await
    {
        Ok(resp) if resp.success => {
            let filename = safe_download_filename(&resp.filename);
            let content_type = if resp.content_type.trim().is_empty() {
                "application/octet-stream".to_string()
            } else {
                resp.content_type
            };
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, content_type),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{}\"", filename),
                    ),
                ],
                resp.data,
            )
                .into_response()
        }
        Ok(resp) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"success":false,"message":resp.status_message})),
        )
            .into_response(),
        Err(e) => (
            artifact_grpc_error_status(&e),
            Json(serde_json::json!({"success":false,"message":e.to_string()})),
        )
            .into_response(),
    }
}

fn normalized_artifact_key(value: Option<&str>) -> Result<Option<&str>, ()> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(());
    }
    Ok(Some(trimmed))
}

fn artifact_grpc_error_status(error: &tonic::Status) -> StatusCode {
    match error.code() {
        tonic::Code::NotFound => StatusCode::NOT_FOUND,
        tonic::Code::Unauthenticated => StatusCode::UNAUTHORIZED,
        tonic::Code::PermissionDenied => StatusCode::FORBIDDEN,
        tonic::Code::InvalidArgument => StatusCode::BAD_REQUEST,
        tonic::Code::AlreadyExists => StatusCode::CONFLICT,
        tonic::Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn safe_download_filename(filename: &str) -> String {
    let sanitized: String = filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if sanitized.is_empty() || sanitized.chars().all(|c| c == '.') {
        "artifact.bin".into()
    } else {
        sanitized
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, routing::post, Router};
    use tower::ServiceExt;

    fn admin_users_env_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    #[test]
    fn vpn_bootstrap_response_is_non_secret_and_marks_ready_success() {
        let config = HivemindConfig::for_test();
        let response = vpn_bootstrap_response(
            &config,
            hivemind_client_runtime::VpnBootstrapStatus {
                state: hivemind_client_runtime::VpnBootstrapState::Ready,
                endpoint: Some("127.0.0.1:18051".into()),
                overlay_ip: Some("100.64.0.9".into()),
                message: Some("ready".into()),
            },
            None,
        );
        let value = serde_json::to_value(response).unwrap();

        assert_eq!(value["success"], true);
        assert_eq!(value["state"], "ready");
        assert_eq!(value["endpoint"], "127.0.0.1:18051");
        assert!(value.get("auth_key").is_none());
        assert!(!value.to_string().contains("tskey-auth"));
        assert!(!value.to_string().contains("HEADSCALE_API_KEY"));
    }

    #[test]
    fn vpn_bootstrap_http_status_maps_reauthentication_and_retry() {
        assert_eq!(
            vpn_bootstrap_http_status(
                hivemind_client_runtime::VpnBootstrapState::ReauthenticationRequired
            ),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            vpn_bootstrap_http_status(hivemind_client_runtime::VpnBootstrapState::RetryableFailure),
            StatusCode::BAD_GATEWAY
        );
    }

    fn observation_envelope(
        observation: hivemind_models::observations::ExecutionObservation,
    ) -> Option<hivemind_proto::ExecutionObservation> {
        let payload = serde_json::to_string(&observation).ok()?;
        Some(hivemind_proto::ExecutionObservation {
            protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
            observation_json: payload,
        })
    }

    #[test]
    fn execution_observation_view_keeps_measured_values_and_absent_gauges_distinct() {
        // A measured 0 is preserved; a gauge the worker never measured stays
        // null. The DTO must not collapse the two into one value.
        let observation = hivemind_models::observations::ExecutionObservation {
            version: hivemind_models::observations::OBSERVATION_VERSION,
            cpu_time_ms: None,     // managed DSL leaves CPU time unmeasured
            wall_time_ms: Some(0), // a genuinely measured zero
            peak_memory_mb: Some(128),
            ..Default::default()
        };
        let view = execution_observation_view(observation_envelope(observation));
        let value = view.as_ref().unwrap();
        assert_eq!(value.cpu_time_ms, None);
        assert_eq!(value.wall_time_ms, Some(0));
        assert_eq!(value.peak_memory_mb, Some(128));

        // Absent envelope -> absent observation, not a fabricated zero object.
        assert!(execution_observation_view(None).is_none());
    }

    #[test]
    fn execution_observation_view_rejects_a_mismatched_or_invalid_payload() {
        // A payload whose internal version does not match the suite is not a
        // trusted reading, so it degrades to "no observation".
        let mismatched = hivemind_models::observations::ExecutionObservation {
            version: hivemind_models::observations::OBSERVATION_VERSION + 1,
            wall_time_ms: Some(5),
            ..Default::default()
        };
        let envelope = observation_envelope(mismatched).unwrap();
        assert!(execution_observation_view(Some(envelope)).is_none());

        // A wrong envelope protocol version is rejected before parsing.
        let envelope = hivemind_proto::ExecutionObservation {
            protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION + 1,
            observation_json: "{}".into(),
        };
        assert!(execution_observation_view(Some(envelope)).is_none());
    }

    #[test]
    fn performance_suite_view_collapses_blank_to_absent() {
        assert_eq!(
            performance_suite_view("hivemind-hardware-v1"),
            Some("hivemind-hardware-v1".into())
        );
        assert_eq!(performance_suite_view("  "), None);
        assert_eq!(performance_suite_view(""), None);
    }

    #[test]
    fn public_registration_reserves_configured_admin_username() {
        // Given: the public HTTP registration boundary and a configured admin name.
        let _lock = admin_users_env_lock().lock().unwrap();
        let previous = std::env::var_os("HIVEMIND_ADMIN_USERS");
        std::env::set_var("HIVEMIND_ADMIN_USERS", "other-admin, platform-admin");

        // When: the registration policy evaluates the configured admin username.
        let reserved = is_reserved_admin_username("platform-admin");

        // Then: the HTTP boundary reserves it from public registration.
        match previous {
            Some(value) => std::env::set_var("HIVEMIND_ADMIN_USERS", value),
            None => std::env::remove_var("HIVEMIND_ADMIN_USERS"),
        }
        assert!(reserved);
    }

    #[test]
    fn public_registration_allows_non_admin_username() {
        // Given: one configured admin and a distinct public username.
        let _lock = admin_users_env_lock().lock().unwrap();
        let previous = std::env::var_os("HIVEMIND_ADMIN_USERS");
        std::env::set_var("HIVEMIND_ADMIN_USERS", "platform-admin");

        // When: the registration policy evaluates the non-admin username.
        let reserved = is_reserved_admin_username("ordinary-user");

        // Then: the HTTP boundary leaves that username available.
        match previous {
            Some(value) => std::env::set_var("HIVEMIND_ADMIN_USERS", value),
            None => std::env::remove_var("HIVEMIND_ADMIN_USERS"),
        }
        assert!(!reserved);
    }

    #[tokio::test]
    async fn json_task_creation_rejects_non_empty_zip_path_at_http_boundary() {
        // Given: an authenticated JSON task-create payload naming a local master path.
        let app = Router::new().route(
            "/api/tasks",
            post(|Json(_body): Json<CreateTaskBody>| async { StatusCode::CREATED }),
        );
        let request = Request::builder()
            .method("POST")
            .uri("/api/tasks")
            .header(header::AUTHORIZATION, "Bearer authenticated-test-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({
                    "task_id": "caller-path-probe",
                    "zip_path": "C:\\master-secrets\\private.zip"
                })
                .to_string(),
            ))
            .unwrap();

        // When: axum parses the request through the production JSON boundary type.
        let response = app.oneshot(request).await.unwrap();

        // Then: parsing rejects the path before the task handler can access the filesystem.
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn task_submit_limiter_blocks_after_limit_until_window_resets() {
        let mut limiter = TaskSubmitRateLimiter::new();
        let now = Instant::now();

        assert!(limiter.allow("alice", 2, now));
        assert!(limiter.allow("alice", 2, now + Duration::from_secs(1)));
        assert!(!limiter.allow("alice", 2, now + Duration::from_secs(2)));
        assert!(limiter.allow("alice", 2, now + Duration::from_secs(60)));
    }

    #[test]
    fn task_submit_limiter_zero_limit_blocks_all_submissions() {
        let mut limiter = TaskSubmitRateLimiter::new();

        assert!(!limiter.allow("alice", 0, Instant::now()));
    }

    #[test]
    fn task_id_safety_rejects_single_dot_segment() {
        assert!(is_safe_task_id("task-123"));
        assert!(!is_safe_task_id("."));
    }

    #[test]
    fn submission_task_id_normalization_preserves_safe_caller_id() {
        assert_eq!(
            normalized_task_id("  caller-selected-task  "),
            Some("caller-selected-task".to_string())
        );
        assert_eq!(normalized_task_id("../caller-selected-task"), None);
    }

    #[test]
    fn submission_task_id_accepts_255_bytes_and_rejects_256() {
        let exact = "a".repeat(hivemind_proto::TASK_ID_MAX_BYTES);
        let oversized = "a".repeat(hivemind_proto::TASK_ID_MAX_BYTES + 1);

        assert_eq!(normalized_task_id(&exact), Some(exact));
        assert_eq!(normalized_task_id(&oversized), None);
    }

    #[test]
    fn worker_id_safety_rejects_path_normalizing_values() {
        assert!(is_safe_worker_id("worker-123"));
        assert!(!is_safe_worker_id("."));
        assert!(!is_safe_worker_id("../worker"));
        assert!(!is_safe_worker_id("worker/child"));
    }

    #[test]
    fn artifact_download_grpc_errors_map_to_http_statuses() {
        assert_eq!(
            artifact_grpc_error_status(&tonic::Status::not_found("missing artifact")),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            artifact_grpc_error_status(&tonic::Status::unauthenticated("invalid token")),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            artifact_grpc_error_status(&tonic::Status::permission_denied("forbidden")),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            artifact_grpc_error_status(&tonic::Status::invalid_argument("bad key")),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            artifact_grpc_error_status(&tonic::Status::unavailable("nodepool down")),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            artifact_grpc_error_status(&tonic::Status::internal("backend error")),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn artifact_key_normalization_rejects_blank_explicit_selector() {
        assert_eq!(normalized_artifact_key(None).unwrap(), None);
        assert_eq!(normalized_artifact_key(Some("")).unwrap(), None);
        assert_eq!(
            normalized_artifact_key(Some(" stdout ")).unwrap(),
            Some("stdout")
        );
        assert!(normalized_artifact_key(Some("   ")).is_err());
    }

    #[test]
    fn safe_download_filename_falls_back_for_dot_only_names() {
        assert_eq!(safe_download_filename("."), "artifact.bin");
        assert_eq!(safe_download_filename(".."), "artifact.bin");
        assert_eq!(safe_download_filename("../.."), "artifact.bin");
        assert_eq!(safe_download_filename("..\\.."), "artifact.bin");
    }

    #[test]
    fn worker_registration_resources_preserve_ui_capacity_fields() {
        let body = RegisterWorkerBody {
            username: Some("provider".into()),
            worker_id: Some("worker-42".into()),
            ip: "127.0.0.1:50053".into(),
            cpu_cores: 8,
            memory_gb: 32,
            cpu_score: 900,
            gpu_score: Some(1200),
            gpu_memory_gb: Some(16),
            gpu_count: 1,
            gpu_name: Some("RTX Test".into()),
            storage_total_gb: Some(1000),
            storage_available_gb: Some(750),
            location: Some("taipei".into()),
        };

        let resources = worker_registration_resources(&body);

        assert_eq!(resources.cpu_cores, 8);
        assert_eq!(resources.memory_mb, 32 * 1024);
        assert_eq!(resources.gpu_count, 1);
        assert_eq!(resources.gpu_name, "RTX Test");
        assert_eq!(resources.vram_mb, 16 * 1024);
        assert_eq!(resources.cpu_score, 900);
        assert_eq!(resources.gpu_score, 1200);
        assert_eq!(resources.storage_total_gb, 1000);
        assert_eq!(resources.storage_available_gb, 750);
    }

    #[test]
    fn worker_registration_gpu_count_never_inferred_from_reported_figures() {
        // A score, VRAM figure, and name alone describe self-reported claims;
        // none of them implies physical hardware.
        let mut body = RegisterWorkerBody {
            username: Some("provider".into()),
            worker_id: Some("worker-43".into()),
            ip: "127.0.0.1:50053".into(),
            cpu_cores: 8,
            memory_gb: 32,
            cpu_score: 900,
            gpu_score: Some(1200),
            gpu_memory_gb: Some(16),
            gpu_count: 0,
            gpu_name: Some("RTX Test".into()),
            storage_total_gb: Some(1000),
            storage_available_gb: Some(750),
            location: Some("taipei".into()),
        };

        let resources = worker_registration_resources(&body);
        assert_eq!(resources.gpu_count, 0);
        assert_eq!(resources.gpu_score, 1200);
        assert_eq!(resources.vram_mb, 16 * 1024);

        // A present-but-unscored card still counts when the inventory says so.
        body.gpu_score = None;
        body.gpu_memory_gb = None;
        body.gpu_name = None;
        body.gpu_count = 2;

        let resources = worker_registration_resources(&body);
        assert_eq!(resources.gpu_count, 2);
        assert_eq!(resources.gpu_score, 0);
        assert_eq!(resources.vram_mb, 0);
    }

    fn task_body(
        runtime: Option<&str>,
        source: Option<String>,
        input: Option<String>,
        budget: i64,
    ) -> CreateTaskBody {
        CreateTaskBody {
            output_recipient_key: None,
            output_retention_secs: None,
            output_salt: None,
            task_id: "managed-contract-test".into(),
            torrent: input,
            runtime: runtime.map(str::to_owned),
            task_source: source,
            general_compute_manifest_json: None,
            managed_gpu_manifest_json: None,
            managed_dsl_backend_id: None,
            managed_dsl_semantics_manifest_sha256: None,
            memory_gb: None,
            cpu_score: None,
            gpu_score: None,
            gpu_memory_gb: None,
            storage_gb: None,
            location: None,
            host_count: None,
            max_cpt: Some(budget),
            managed_consensus_version: None,
            managed_replica_count: None,
            managed_quorum: None,
            p2p_artifacts: None,
        }
    }

    #[test]
    fn managed_runtime_source_accepts_64_kib_and_rejects_one_more_byte() {
        let exact = task_body(
            Some("hcode"),
            Some("s".repeat(hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES)),
            Some("{}".into()),
            1,
        );
        let oversized = task_body(
            Some("hcode"),
            Some("s".repeat(hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES + 1)),
            Some("{}".into()),
            1,
        );

        assert_eq!(validate_runtime_contract(&exact), Ok(()));
        assert_eq!(
            validate_runtime_contract(&oversized),
            Err("hcode task_source exceeds the byte limit")
        );
    }

    #[test]
    fn production_dsl_runtime_requires_task_bound_identity() {
        let missing = task_body(
            Some("production_sandboxed_dsl"),
            Some("return input;".into()),
            Some("{}".into()),
            1,
        );
        assert_eq!(
            validate_runtime_contract(&missing),
            Err("production_sandboxed_dsl requires managed_dsl_backend_id")
        );

        let valid = CreateTaskBody {
            managed_dsl_backend_id: Some("dsl-default".into()),
            managed_dsl_semantics_manifest_sha256: Some(
                general_compute_runtime::MANAGED_DSL_SEMANTICS_MANIFEST_SHA256.into(),
            ),
            ..missing
        };
        assert_eq!(validate_runtime_contract(&valid), Ok(()));
    }

    #[test]
    fn general_compute_runtime_requires_an_explicit_manifest() {
        let missing = task_body(Some("general-compute-v1alpha1"), None, Some("{}".into()), 1);

        assert_eq!(
            validate_runtime_contract(&missing),
            Err("general-compute-v1alpha1 requires a non-empty request manifest")
        );
    }

    #[test]
    fn general_compute_runtime_accepts_a_valid_manifest() {
        let request = general_compute_request_json();
        let body = CreateTaskBody {
            general_compute_manifest_json: Some(request),
            ..task_body(Some("general-compute-v1alpha1"), None, None, 1)
        };

        assert_eq!(validate_runtime_contract(&body), Ok(()));
    }

    #[test]
    fn general_compute_runtime_rejects_legacy_torrent_input() {
        let request = general_compute_request_json();
        let body = CreateTaskBody {
            general_compute_manifest_json: Some(request),
            ..task_body(Some("general-compute-v1alpha1"), None, Some("{}".into()), 1)
        };

        assert_eq!(
            validate_runtime_contract(&body),
            Err("general-compute-v1alpha1 must carry input in its manifest")
        );
    }

    #[test]
    fn managed_gpu_runtime_accepts_a_valid_manifest_with_matching_reservation() {
        let body = CreateTaskBody {
            managed_gpu_manifest_json: Some(managed_gpu_request_json(1_000)),
            ..task_body(
                Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION),
                None,
                None,
                1_000,
            )
        };

        assert_eq!(validate_runtime_contract(&body), Ok(()));
    }

    #[test]
    fn managed_gpu_runtime_rejects_cross_route_and_legacy_input_channels() {
        let manifest = managed_gpu_request_json(1_000);
        let cross_route = CreateTaskBody {
            general_compute_manifest_json: Some(general_compute_request_json()),
            managed_gpu_manifest_json: Some(manifest.clone()),
            ..task_body(
                Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION),
                None,
                None,
                1_000,
            )
        };
        assert_eq!(
            validate_runtime_contract(&cross_route),
            Err("general-compute and managed GPU manifests cannot be combined")
        );

        for (source, input) in [(Some("return 1;".into()), None), (None, Some("{}".into()))] {
            let body = CreateTaskBody {
                managed_gpu_manifest_json: Some(manifest.clone()),
                ..task_body(
                    Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION),
                    source,
                    input,
                    1_000,
                )
            };
            assert_eq!(
                validate_runtime_contract(&body),
                Err("hcode-gpu uses manifest source and input only")
            );
        }
    }

    #[test]
    fn managed_gpu_runtime_rejects_malformed_oversized_and_mismatched_manifests() {
        let malformed = CreateTaskBody {
            managed_gpu_manifest_json: Some(serde_json::json!({"not": "a managed GPU request"})),
            ..task_body(
                Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION),
                None,
                None,
                1_000,
            )
        };
        assert_eq!(
            validate_runtime_contract(&malformed),
            Err("hcode-gpu request manifest is invalid")
        );

        let oversized = CreateTaskBody {
            managed_gpu_manifest_json: Some(serde_json::json!({
                "padding": "x".repeat(hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES + 1)
            })),
            ..task_body(
                Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION),
                None,
                None,
                1_000,
            )
        };
        assert_eq!(
            validate_runtime_contract(&oversized),
            Err("hcode-gpu request manifest exceeds the byte limit")
        );

        let mismatched = CreateTaskBody {
            managed_gpu_manifest_json: Some(managed_gpu_request_json(1_000)),
            ..task_body(
                Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION),
                None,
                None,
                999,
            )
        };
        assert_eq!(
            validate_runtime_contract(&mismatched),
            Err("hcode-gpu max_cpt must equal reservation_cpt")
        );
    }

    #[test]
    fn artifact_chunk_http_body_requires_exact_payload_size() {
        let body = GeneralComputeArtifactChunkBody {
            artifact_id: "source".into(),
            offset: 0,
            size_bytes: 4,
            sha256: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .into(),
            bytes: vec![1, 2, 3],
        };
        assert_eq!(
            validate_artifact_chunk_http_body(&body),
            Err("artifact upload size does not match payload bytes")
        );
    }

    #[test]
    fn artifact_chunk_http_body_rejects_zero_and_oversized_payloads() {
        let mut body = GeneralComputeArtifactChunkBody {
            artifact_id: "source".into(),
            offset: 0,
            size_bytes: 0,
            sha256: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .into(),
            bytes: vec![],
        };
        assert_eq!(
            validate_artifact_chunk_http_body(&body),
            Err("artifact upload size must be positive")
        );
        body.size_bytes = hivemind_proto::GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES as u64 + 1;
        body.bytes = vec![0];
        assert_eq!(
            validate_artifact_chunk_http_body(&body),
            Err("artifact upload exceeds the upload byte limit")
        );
    }

    fn managed_gpu_request_json(reservation_cpt: u64) -> serde_json::Value {
        let image_digest =
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let requirement = general_compute_runtime::managed_gpu::ManagedGpuRequirement::new(
            "8.9",
            "12.4",
            "550",
            8 * 1024 * 1024 * 1024,
            1,
            image_digest,
        )
        .unwrap();
        let mut request = general_compute_runtime::managed_gpu::ManagedGpuRequest {
            protocol_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_REQUEST_PROTOCOL_VERSION.into(),
            execution_id: "master-handler-execution".into(),
            attempt_id: "master-handler-attempt".into(),
            idempotency_key: "master-handler-idempotency".into(),
            request_digest: String::new(),
            runtime_version: general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION
                .into(),
            semantics_manifest_sha256:
                general_compute_runtime::managed_gpu::MANAGED_GPU_SEMANTICS_MANIFEST_SHA256.into(),
            operation_registry_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_OPERATION_REGISTRY_VERSION.into(),
            backend_id: "managed-cuda-test".into(),
            guest_image_digest: image_digest.into(),
            source: "gpu_add_f32([1.0], [2.0])".into(),
            input_json: "{}".into(),
            gpu_requirement: requirement,
            limits: general_compute_runtime::managed_gpu::ManagedGpuLimits::default(),
            reservation_cpt,
            billing_version: general_compute_runtime::managed_gpu::MANAGED_GPU_BILLING_VERSION
                .into(),
            cost_model_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_COST_MODEL_VERSION.into(),
            settlement_basis: general_compute_runtime::managed_gpu::MANAGED_GPU_SETTLEMENT_BASIS
                .into(),
        };
        request.request_digest = request.canonical_request_digest();
        serde_json::to_value(request).unwrap()
    }

    fn general_compute_request_json() -> serde_json::Value {
        let mut request = general_compute_runtime::GeneralComputeRequest {
            execution_id: "execution-1".into(),
            attempt_id: "attempt-1".into(),
            idempotency_key: "idempotency-1".into(),
            request_digest: String::new(),
            runtime_version: general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: general_compute_runtime::ArtifactManifest::inline_json(
                "source",
                general_compute_runtime::ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: general_compute_runtime::ExecutionPolicy::default(),
            determinism: general_compute_runtime::DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        serde_json::to_value(request).unwrap()
    }

    #[test]
    fn managed_runtime_input_accepts_one_mib_and_rejects_one_more_byte() {
        let exact = task_body(
            Some("hcode"),
            Some("return 1;".into()),
            Some("i".repeat(hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES)),
            1,
        );
        let oversized = task_body(
            Some("hcode"),
            Some("return 1;".into()),
            Some("i".repeat(hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES + 1)),
            1,
        );

        assert_eq!(validate_runtime_contract(&exact), Ok(()));
        assert_eq!(
            validate_runtime_contract(&oversized),
            Err("hcode JSON input exceeds the byte limit")
        );
    }

    #[test]
    fn managed_runtime_v1_accepts_budgets_beyond_the_retired_v0_limit() {
        let legacy_limit = task_body(
            Some("hcode"),
            Some("return 1;".into()),
            Some("{}".into()),
            hivemind_proto::MANAGED_BUDGET_MAX_USAGE_UNITS,
        );
        let beyond_legacy_limit = task_body(
            Some("hcode"),
            Some("return 1;".into()),
            Some("{}".into()),
            hivemind_proto::MANAGED_BUDGET_MAX_USAGE_UNITS + 1,
        );

        assert_eq!(validate_runtime_contract(&legacy_limit), Ok(()));
        assert_eq!(validate_runtime_contract(&beyond_legacy_limit), Ok(()));
    }

    #[test]
    fn managed_runtime_rejects_blank_fields_and_nonpositive_budget() {
        let blank_source = task_body(Some("hcode"), Some("   ".into()), Some("{}".into()), 1);
        let blank_input = task_body(
            Some("hcode"),
            Some("return 1;".into()),
            Some("   ".into()),
            1,
        );
        let zero_budget = task_body(
            Some("hcode"),
            Some("return 1;".into()),
            Some("{}".into()),
            0,
        );
        let negative_budget = task_body(
            Some("hcode"),
            Some("return 1;".into()),
            Some("{}".into()),
            -1,
        );

        assert_eq!(
            validate_runtime_contract(&blank_source),
            Err("hcode requires non-empty task_source")
        );
        assert_eq!(
            validate_runtime_contract(&blank_input),
            Err("hcode requires non-empty JSON input")
        );
        assert_eq!(
            validate_runtime_contract(&zero_budget),
            Err("hcode budget must be positive")
        );
        assert_eq!(
            validate_runtime_contract(&negative_budget),
            Err("hcode budget must be positive")
        );
    }

    #[test]
    fn retired_runtime_submission_returns_the_hcode_migration_error() {
        for (runtime, replacement) in [
            ("managed-function-v0", "hcode"),
            ("managed-function-v1", "hcode"),
            ("managed-function-gpu-v1", "hcode-gpu"),
        ] {
            let body = task_body(
                Some(&format!(" {runtime} ")),
                Some("return 1;".into()),
                Some("{}".into()),
                1,
            );

            assert_eq!(
                validate_runtime_contract(&body).unwrap_err(),
                format!("{runtime} has been retired; use {replacement}")
            );
        }
    }

    #[test]
    fn runtime_contract_rejects_unknown_runtime_and_preserves_non_managed_defaults() {
        let unsupported = task_body(Some("native-v1"), None, None, 0);
        let non_managed = task_body(None, None, None, 0);
        let source_without_runtime =
            task_body(None, Some("return 1;".into()), Some("{}".into()), 1);
        assert_eq!(
            validate_runtime_contract(&source_without_runtime),
            Err("runtime is required when task_source is set; use hcode")
        );

        assert_eq!(
            validate_runtime_contract(&unsupported),
            Err("unsupported task runtime")
        );
        assert_eq!(validate_runtime_contract(&non_managed), Ok(()));
    }

    #[tokio::test]
    async fn oversized_managed_source_is_rejected_before_nodepool_rpc() {
        let state = AppState {
            file_host: None,
            grpc_client: GrpcClient::new("127.0.0.1:0"),
            config: HivemindConfig::default(),
            task_submit_limiter: Arc::new(tokio::sync::Mutex::new(TaskSubmitRateLimiter::new())),
        };
        let body = task_body(
            Some("hcode"),
            Some("s".repeat(hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES + 1)),
            Some("{}".into()),
            1,
        );

        let (status, response) = create_task_from_submission(
            state,
            String::new(),
            "unused-token".into(),
            TaskSubmission { body },
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(response.message, "hcode task_source exceeds the byte limit");
    }
}
