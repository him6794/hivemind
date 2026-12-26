use anyhow::Result;
use general_compute_runtime::artifact::{ArtifactMaterializer, CasChunkStore};
#[cfg(test)]
use general_compute_runtime::cp_python::{PythonBackendRegistration, PythonBackendRegistry};
use general_compute_runtime::execution::{ExecutionError, ReferenceBackendExecutor};
use general_compute_runtime::managed_gpu::{
    ManagedGpuCapability, ManagedGpuEvidence, ManagedGpuRequest, ManagedGpuResult,
    ManagedGpuStatus, ManagedGpuUsage, MANAGED_GPU_OPERATION_COST_UNITS,
    MANAGED_GPU_RUNTIME_VERSION,
};
use general_compute_runtime::production::{
    ManagedDslBackendRegistry, ManagedGpuProductionBackendRegistry, ProductionBackendConfig,
    ProductionBackendRegistry,
};
use general_compute_runtime::sandbox::{BackendExecutionMode, ProductionSandboxLauncher};
use general_compute_runtime::supervisor::{Cancellation, RunResult, RunStatus};
use general_compute_runtime::{
    ArtifactManifest, ArtifactRole, DeterminismPolicy, ExecutionPolicy, GeneralComputeRequest,
    GeneralComputeResult, ResultStatus, TrustedWorkerCapabilityRegistration,
    MANAGED_DSL_V1_RUNTIME_VERSION, MANAGED_DSL_V1_SEMANTICS_MANIFEST_SHA256,
};
use hivemind_config::HivemindConfig;
use hivemind_models::Task;
use managed_function_runtime::{
    render_output_bounded, ExecutionLimits, ExecutionReceipt, ManagedExecutor,
};
use serde_json::{json, Map, Value as JsonValue};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Instant;
use tokio::sync::watch;

/// Owns only task-scoped production directories. The guard runs after the
/// runner future has returned, so result bytes and terminal facts
/// have already been captured before host files are removed.
struct ProductionTaskCleanup {
    roots: Vec<PathBuf>,
    cleanup_on_drop: bool,
}

impl ProductionTaskCleanup {
    fn new(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            roots: roots.into_iter().collect(),
            cleanup_on_drop: true,
        }
    }

    fn cleanup(&mut self) {
        for root in self.roots.drain(..) {
            match std::fs::symlink_metadata(&root) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    tracing::error!(
                        path = %root.display(),
                        "production task cleanup refused a non-directory or symlink root"
                    );
                }
                Ok(_) => {
                    if let Err(error) = std::fs::remove_dir_all(&root) {
                        tracing::error!(
                            path = %root.display(),
                            error = %error,
                            "production task cleanup failed; durable maintenance will retry"
                        );
                        if let Err(record_error) = crate::maintenance::record_cleanup_failure(&root)
                        {
                            tracing::error!(
                                path = %root.display(),
                                error = %record_error,
                                "production task cleanup failure could not be recorded durably"
                            );
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::error!(
                        path = %root.display(),
                        error = %error,
                        "production task cleanup could not inspect its root"
                    );
                    if let Err(record_error) = crate::maintenance::record_cleanup_failure(&root) {
                        tracing::error!(
                            path = %root.display(),
                            error = %record_error,
                            "production task cleanup failure could not be recorded durably"
                        );
                    }
                }
            }
        }
    }
}

impl Drop for ProductionTaskCleanup {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            self.cleanup();
        }
    }
}

fn production_execution_scope(request: &GeneralComputeRequest, task: &Task) -> String {
    let canonical = format!(
        "{}\0{}\0{}\0{}",
        task.task_id, request.execution_id, request.attempt_id, request.idempotency_key
    );
    let digest = general_compute_runtime::sha256_digest(canonical.as_bytes());
    let digest = digest.strip_prefix("sha256:").unwrap_or(digest.as_str());
    // OCI runtimes accept at most 64 bytes for a container ID. Keep the
    // execution scope deterministic while leaving enough digest material to
    // make accidental overlap between attempts infeasible.
    format!("exec-{}", &digest[..59])
}

fn is_managed_function_task(task: &Task) -> bool {
    task.runtime.as_deref() == Some(MANAGED_DSL_V1_RUNTIME_VERSION)
}

fn is_managed_gpu_task(task: &Task) -> bool {
    task.runtime.as_deref() == Some(MANAGED_GPU_RUNTIME_VERSION)
}

fn managed_function_limits(task: &Task) -> Result<ExecutionLimits> {
    let max_usage_units = u64::try_from(task.max_cpt)
        .ok()
        .filter(|usage| *usage > 0)
        .ok_or_else(|| anyhow::anyhow!("managed-function budget must be positive"))?;
    Ok(ExecutionLimits::for_managed_function_budget(
        max_usage_units,
    ))
}

fn checked_managed_i64(value: u64, name: &str) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| anyhow::anyhow!("managed {name} exceeds the database counter range"))
}

#[derive(Debug, Clone, Copy)]
struct ManagedReceiptMetadata<'a> {
    runtime: &'a str,
    execution_mode: Option<&'a str>,
    backend_id: Option<&'a str>,
    semantics_digest: Option<&'a str>,
}

fn managed_function_receipt_metadata() -> ManagedReceiptMetadata<'static> {
    ManagedReceiptMetadata {
        runtime: MANAGED_DSL_V1_RUNTIME_VERSION,
        execution_mode: None,
        backend_id: Some(MANAGED_DSL_V1_RUNTIME_VERSION),
        semantics_digest: Some(MANAGED_DSL_V1_SEMANTICS_MANIFEST_SHA256),
    }
}

fn managed_receipt_json(
    receipt: &ExecutionReceipt,
    status: &str,
    output_bytes: usize,
    failure_code: Option<&str>,
    failure_message: Option<&str>,
    metadata: ManagedReceiptMetadata<'_>,
) -> String {
    let mut object = Map::new();
    object.insert("runtime".into(), json!(metadata.runtime));
    if let Some(execution_mode) = metadata.execution_mode {
        object.insert("execution_mode".into(), json!(execution_mode));
    }
    if let Some(backend_id) = metadata.backend_id {
        object.insert("backend_id".into(), json!(backend_id));
    }
    if let Some(semantics_digest) = metadata.semantics_digest {
        object.insert("semantics_manifest_sha256".into(), json!(semantics_digest));
    }
    object.insert("status".into(), json!(status));
    object.insert("usage_units".into(), json!(receipt.usage_units));
    object.insert("executed_ops".into(), json!(receipt.executed_ops));
    object.insert("function_calls".into(), json!(receipt.function_calls));
    object.insert("loop_iterations".into(), json!(receipt.loop_iterations));
    object.insert("max_call_depth".into(), json!(receipt.max_call_depth));
    object.insert("output_bytes".into(), json!(output_bytes));
    object.insert(
        "failure_code".into(),
        failure_code.map_or(JsonValue::Null, |code| json!(code)),
    );
    object.insert(
        "failure_message".into(),
        failure_message.map_or(JsonValue::Null, |message| json!(message)),
    );
    JsonValue::Object(object).to_string()
}

/// Keeps each tensor a program saved on this Worker and returns the claims to
/// report, sorted by name. A claim is only made for bytes that are stored and
/// can be read back, so a Worker without an output store fails the task instead.
fn store_saved_outputs(
    saved: &[managed_function_runtime::SavedTensor],
    store: Option<&crate::hcode_cache::ChunkCache>,
) -> std::result::Result<Vec<hivemind_proto::OutputArtifactClaim>, String> {
    if saved.is_empty() {
        return Ok(Vec::new());
    }
    let store = store.ok_or_else(|| {
        "this Worker has no output store, so it cannot keep saved tensors".to_string()
    })?;
    let mut claims = Vec::with_capacity(saved.len());
    for tensor in saved {
        if !store.put(&tensor.sha256, &tensor.safetensors) {
            return Err(format!("saved tensor {} could not be stored", tensor.name));
        }
        claims.push(hivemind_proto::OutputArtifactClaim {
            shard_sha256: Vec::new(),
            name: tensor.name.clone(),
            sha256: tensor.sha256.clone(),
            size_bytes: tensor.safetensors.len() as u64,
        });
    }
    claims.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(claims)
}

fn failed_managed_task_result(
    task: &Task,
    start: Instant,
    error_code: &str,
    error_message: String,
    partial_receipt: Option<&ExecutionReceipt>,
    metadata: ManagedReceiptMetadata<'_>,
) -> Result<super::TaskResult> {
    let receipt = partial_receipt.cloned().unwrap_or_default();
    let usage_units = checked_managed_i64(receipt.usage_units, "usage units")?;
    let output_bytes = checked_managed_i64(
        u64::try_from(receipt.output_bytes)
            .map_err(|_| anyhow::anyhow!("managed output bytes exceed the counter range"))?,
        "output bytes",
    )?;
    let receipt_json = managed_receipt_json(
        &receipt,
        "failed",
        receipt.output_bytes,
        Some(error_code),
        Some(&error_message),
        metadata,
    );
    Ok(super::TaskResult {
        saved_outputs: Vec::new(),
        task_id: task.task_id.clone(),
        success: false,
        output: None,
        error: Some(error_message),
        exit_code: 1,
        cpu_time_ms: None,
        wall_time_ms: Some(start.elapsed().as_millis() as i64),
        peak_memory_mb: None,
        managed_executed_ops: usage_units,
        managed_output_bytes: output_bytes,
        managed_receipt_json: Some(receipt_json),
        general_compute_result_json: None,
        managed_gpu_result_json: None,
    })
}

pub(crate) async fn run_hcode_artifact_task(
    task: Task,
    mut cancel_rx: watch::Receiver<bool>,
    access: crate::HcodeArtifactAccess,
) -> Result<super::TaskResult> {
    if !is_managed_function_task(&task) {
        anyhow::bail!("tensor artifacts require hcode");
    }
    let start = Instant::now();
    let envelope = general_compute_runtime::hcode_artifacts::parse_input(
        task.torrent_source.as_deref().unwrap_or("null"),
    )
    .map_err(anyhow::Error::msg)?
    .ok_or_else(|| anyhow::anyhow!("tensor input envelope is missing"))?;
    let download = async {
        let mut inputs = managed_function_runtime::TensorArtifacts::default();
        for artifact in &envelope.artifacts {
            if let Some(p2p) = &access.p2p {
                // Peer-only: any failure fails the attempt; Nodepool bytes are never used.
                let bytes = crate::hcode_p2p::download_artifact_cached(
                    p2p.control.as_ref(),
                    p2p.peers.as_ref(),
                    p2p.cache.as_ref(),
                    crate::hcode_p2p::DownloadPolicy::WORKER,
                    &access.token,
                    &task.task_id,
                    artifact,
                )
                .await
                .map_err(|error| {
                    anyhow::anyhow!("tensor artifact peer download failed: {error}")
                })?;
                inputs.insert(artifact.artifact_id.clone(), bytes, &artifact.sha256)?;
                continue;
            }
            let mut bytes = Vec::with_capacity(artifact.size_bytes as usize);
            for chunk in &artifact.chunks {
                let payload = access
                    .authority
                    .download_hcode_chunk(
                        &access.token,
                        &task.task_id,
                        &artifact.artifact_id,
                        chunk.offset,
                    )
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("tensor artifact download failed: {error:?}")
                    })?;
                if payload.len() as u64 != chunk.size_bytes
                    || general_compute_runtime::sha256_digest(&payload) != chunk.sha256
                {
                    anyhow::bail!("tensor artifact chunk does not match the task manifest");
                }
                bytes.extend_from_slice(&payload);
            }
            inputs.insert(artifact.artifact_id.clone(), bytes, &artifact.sha256)?;
        }
        Ok::<_, anyhow::Error>(inputs)
    };
    let inputs = tokio::select! {
        result = download => result?,
        _ = wait_for_cancellation(&mut cancel_rx) => anyhow::bail!("Task execution stopped during tensor transfer"),
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let execution_cancelled = cancelled.clone();
    let mut execution = tokio::task::spawn_blocking(move || {
        execute_managed_function_task_with_artifacts(
            &task,
            start,
            &execution_cancelled,
            Some(&inputs),
        )
    });
    tokio::select! {
        result = &mut execution => result.map_err(anyhow::Error::from)?,
        _ = wait_for_cancellation(&mut cancel_rx) => {
            cancelled.store(true, Ordering::Release);
            execution.await.map_err(anyhow::Error::from)?
        }
    }
}

fn execute_managed_function_task(
    task: &Task,
    start: Instant,
    cancelled: &AtomicBool,
) -> Result<super::TaskResult> {
    execute_managed_function_task_with_artifacts(task, start, cancelled, None)
}

fn execute_managed_function_task_with_artifacts(
    task: &Task,
    start: Instant,
    cancelled: &AtomicBool,
    artifacts: Option<&managed_function_runtime::TensorArtifacts>,
) -> Result<super::TaskResult> {
    let runtime = MANAGED_DSL_V1_RUNTIME_VERSION;
    let source = task
        .task_source
        .as_deref()
        .filter(|source| !source.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("{runtime} task_source is required"))?;
    let input = task
        .torrent_source
        .as_deref()
        .filter(|input| !input.trim().is_empty())
        .unwrap_or("null");
    let envelope =
        general_compute_runtime::hcode_artifacts::parse_input(input).map_err(anyhow::Error::msg)?;
    let decoded_input;
    let input = if let Some(envelope) = envelope {
        if artifacts.is_none() {
            anyhow::bail!("task tensor artifacts were not prepared");
        }
        decoded_input = serde_json::to_string(&envelope.input)?;
        decoded_input.as_str()
    } else {
        input
    };
    let limits = managed_function_limits(task)?;
    let max_output_bytes = limits.max_output_bytes;
    let evaluated = if let Some(artifacts) = artifacts {
        ManagedExecutor.execute_json_input_with_artifacts(
            source,
            limits,
            input,
            artifacts,
            Some(cancelled),
        )
    } else {
        ManagedExecutor.execute_json_input_with_cancel(source, limits, input, cancelled)
    };
    let execution = match evaluated {
        Ok(execution) => execution,
        Err(error) => {
            let error_message = if error.code() == "cancelled" {
                "Task execution stopped".to_string()
            } else {
                error.to_string()
            };
            return failed_managed_task_result(
                task,
                start,
                error.code(),
                error_message,
                error.partial_receipt(),
                managed_function_receipt_metadata(),
            );
        }
    };
    let saved_outputs = match store_saved_outputs(
        &execution.saved,
        crate::hcode_cache::shared_output_store_from_env().as_deref(),
    ) {
        Ok(claims) => claims,
        Err(message) => {
            return failed_managed_task_result(
                task,
                start,
                "artifact_error",
                message,
                Some(&execution.receipt),
                managed_function_receipt_metadata(),
            );
        }
    };
    let output = if execution.output.is_empty() {
        match render_output_bounded(&execution.value, max_output_bytes) {
            Ok(output) => output,
            Err(error) => {
                let error_message = error.to_string();
                return failed_managed_task_result(
                    task,
                    start,
                    error.code(),
                    error_message,
                    Some(&execution.receipt),
                    managed_function_receipt_metadata(),
                );
            }
        }
    } else {
        execution.output
    };
    let output_bytes = checked_managed_i64(
        u64::try_from(output.len())
            .map_err(|_| anyhow::anyhow!("managed output bytes exceed the counter range"))?,
        "output bytes",
    )?;
    let receipt = managed_receipt_json(
        &execution.receipt,
        "completed",
        output.len(),
        execution.receipt.failure_code.as_deref(),
        execution.receipt.failure_message.as_deref(),
        managed_function_receipt_metadata(),
    );

    Ok(super::TaskResult {
        saved_outputs,
        task_id: task.task_id.clone(),
        success: true,
        output: Some(output),
        error: None,
        exit_code: 0,
        cpu_time_ms: None,
        wall_time_ms: Some(start.elapsed().as_millis() as i64),
        peak_memory_mb: None,
        managed_executed_ops: checked_managed_i64(execution.receipt.usage_units, "usage units")?,
        managed_output_bytes: output_bytes,
        managed_receipt_json: Some(receipt),
        general_compute_result_json: None,
        managed_gpu_result_json: None,
    })
}

fn execute_wasm_task(
    task: &Task,
    start: Instant,
    cancelled: &AtomicBool,
) -> Result<super::TaskResult> {
    use hivemind_wasm_runtime as wasm;
    let budget = u64::try_from(task.max_cpt).unwrap_or(0);
    let input = task.torrent_source.as_deref().unwrap_or("null");
    let receipt = |usage_units, output_bytes| ExecutionReceipt {
        executed_ops: usage_units,
        usage_units,
        output_bytes,
        ..ExecutionReceipt::default()
    };
    let metadata = ManagedReceiptMetadata {
        runtime: wasm::RUNTIME,
        execution_mode: None,
        backend_id: Some(wasm::RUNTIME),
        semantics_digest: Some(wasm::semantics_digest()),
    };
    let ran = wasm::decode_module(task.task_source.as_deref().unwrap_or_default())
        .map_err(|error| wasm::Failed {
            code: "invalid_program",
            message: error.to_string(),
            usage_units: 0,
        })
        .and_then(|module| wasm::run(&module, input, budget, cancelled));
    let finished = match ran {
        Ok(finished) => finished,
        Err(failed) => {
            let message = match failed.code {
                "cancelled" => "Task execution stopped".to_owned(),
                _ => failed.message,
            };
            return failed_managed_task_result(
                task,
                start,
                failed.code,
                message,
                Some(&receipt(failed.usage_units, 0)),
                metadata,
            );
        }
    };
    let output_bytes = finished.output.len();
    Ok(super::TaskResult {
        saved_outputs: Vec::new(),
        task_id: task.task_id.clone(),
        success: true,
        managed_receipt_json: Some(managed_receipt_json(
            &receipt(finished.usage_units, output_bytes),
            "completed",
            output_bytes,
            None,
            None,
            metadata,
        )),
        output: Some(finished.output),
        error: None,
        exit_code: 0,
        cpu_time_ms: None,
        wall_time_ms: Some(start.elapsed().as_millis() as i64),
        peak_memory_mb: None,
        managed_executed_ops: checked_managed_i64(finished.usage_units, "usage units")?,
        managed_output_bytes: output_bytes as i64,
        general_compute_result_json: None,
        managed_gpu_result_json: None,
    })
}

fn execute_managed_dsl_task(
    task: &Task,
    start: Instant,
    cancelled: &AtomicBool,
    registry: &ManagedDslBackendRegistry,
) -> Result<super::TaskResult> {
    let backend_id = task
        .managed_dsl_backend_id
        .as_deref()
        .filter(|backend_id| !backend_id.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("production_sandboxed_dsl backend_id is required"))?;
    let backend = registry.get(backend_id).ok_or_else(|| {
        anyhow::anyhow!("production_sandboxed_dsl backend is not operator-approved")
    })?;
    let semantics_digest = task
        .managed_dsl_semantics_manifest_sha256
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("production_sandboxed_dsl semantics digest is required"))?;
    if semantics_digest != backend.semantics_manifest_sha256 {
        return Err(anyhow::anyhow!(
            "production_sandboxed_dsl semantics digest does not match operator registration"
        ));
    }
    let source = task
        .task_source
        .as_deref()
        .filter(|source| !source.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("production_sandboxed_dsl task_source is required"))?;
    let input = task
        .torrent_source
        .as_deref()
        .filter(|input| !input.trim().is_empty())
        .unwrap_or("null");
    let requested_usage = (task.max_cpt > 0).then_some(task.max_cpt as u64);
    let max_usage_units = requested_usage
        .map(|requested| requested.min(backend.max_usage_units))
        .or(Some(backend.max_usage_units));
    let limits = ExecutionLimits {
        max_output_bytes: backend.max_output_bytes as u64,
        ..ExecutionLimits::for_managed_function_budget(
            max_usage_units.unwrap_or(backend.max_usage_units),
        )
    };
    let execution =
        match ManagedExecutor.execute_json_input_with_cancel(source, limits, input, cancelled) {
            Ok(execution) => execution,
            Err(error) => {
                let error_message = if error.code() == "cancelled" {
                    "Task execution stopped".to_string()
                } else {
                    error.to_string()
                };
                return failed_managed_task_result(
                    task,
                    start,
                    error.code(),
                    error_message,
                    error.partial_receipt(),
                    ManagedReceiptMetadata {
                        runtime: "managed-function-v0",
                        execution_mode: Some("production_sandboxed_dsl"),
                        backend_id: Some(backend.backend_id.as_str()),
                        semantics_digest: Some(backend.semantics_manifest_sha256.as_str()),
                    },
                );
            }
        };
    let output = if execution.output.is_empty() {
        match render_output_bounded(&execution.value, backend.max_output_bytes as u64) {
            Ok(output) => output,
            Err(error) => {
                let error_message = error.to_string();
                return failed_managed_task_result(
                    task,
                    start,
                    error.code(),
                    error_message,
                    Some(&execution.receipt),
                    ManagedReceiptMetadata {
                        runtime: "managed-function-v0",
                        execution_mode: Some("production_sandboxed_dsl"),
                        backend_id: Some(backend.backend_id.as_str()),
                        semantics_digest: Some(backend.semantics_manifest_sha256.as_str()),
                    },
                );
            }
        }
    } else {
        execution.output
    };
    let output_bytes = checked_managed_i64(
        u64::try_from(output.len())
            .map_err(|_| anyhow::anyhow!("managed output bytes exceed the counter range"))?,
        "output bytes",
    )?;
    let receipt = managed_receipt_json(
        &execution.receipt,
        "completed",
        output.len(),
        None,
        None,
        ManagedReceiptMetadata {
            runtime: "managed-function-v0",
            execution_mode: Some("production_sandboxed_dsl"),
            backend_id: Some(backend.backend_id.as_str()),
            semantics_digest: Some(backend.semantics_manifest_sha256.as_str()),
        },
    );
    Ok(super::TaskResult {
        saved_outputs: Vec::new(),
        task_id: task.task_id.clone(),
        success: true,
        output: Some(output),
        error: None,
        exit_code: 0,
        cpu_time_ms: None,
        wall_time_ms: Some(start.elapsed().as_millis() as i64),
        peak_memory_mb: None,
        managed_executed_ops: checked_managed_i64(execution.receipt.usage_units, "usage units")?,
        managed_output_bytes: output_bytes,
        managed_receipt_json: Some(receipt),
        general_compute_result_json: None,
        managed_gpu_result_json: None,
    })
}

pub async fn run_task(task: &Task, config: &HivemindConfig) -> Result<super::TaskResult> {
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    run_task_with_cancel(task, config, cancel_rx).await
}

pub async fn run_task_with_cancel(
    task: &Task,
    config: &HivemindConfig,
    cancel_rx: watch::Receiver<bool>,
) -> Result<super::TaskResult> {
    run_task_with_cancel_and_backends(
        task,
        config,
        cancel_rx,
        None,
        None,
        production_backends_from_environment()?,
        runtime_capability_matrix_from_environment(),
    )
    .await
}

#[cfg(test)]
pub async fn run_task_with_cancel_and_reference(
    task: &Task,
    config: &HivemindConfig,
    cancel_rx: watch::Receiver<bool>,
    reference_executor: Option<Arc<ReferenceBackendExecutor>>,
) -> Result<super::TaskResult> {
    run_task_with_cancel_and_reference_and_cas(task, config, cancel_rx, reference_executor, None)
        .await
}

#[cfg(test)]
pub async fn run_task_with_cancel_and_reference_and_cas(
    task: &Task,
    config: &HivemindConfig,
    cancel_rx: watch::Receiver<bool>,
    reference_executor: Option<Arc<ReferenceBackendExecutor>>,
    cas_store: Option<Arc<CasChunkStore>>,
) -> Result<super::TaskResult> {
    run_task_with_cancel_and_backends(
        task,
        config,
        cancel_rx,
        reference_executor,
        cas_store,
        production_backends_from_environment()?,
        runtime_capability_matrix_from_environment(),
    )
    .await
}

pub(crate) async fn run_task_with_cancel_and_backends(
    task: &Task,
    config: &HivemindConfig,
    cancel_rx: watch::Receiver<bool>,
    reference_executor: Option<Arc<ReferenceBackendExecutor>>,
    cas_store: Option<Arc<CasChunkStore>>,
    production_backends: Option<Arc<ProductionBackendRegistry>>,
    capability_matrix: Option<Arc<general_compute_runtime::CapabilityMatrix>>,
) -> Result<super::TaskResult> {
    run_task_with_cancel_and_backends_and_trusted_registration(
        task,
        config,
        cancel_rx,
        reference_executor,
        cas_store,
        production_backends,
        capability_matrix,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_task_with_cancel_and_backends_and_trusted_registration(
    task: &Task,
    config: &HivemindConfig,
    cancel_rx: watch::Receiver<bool>,
    reference_executor: Option<Arc<ReferenceBackendExecutor>>,
    cas_store: Option<Arc<CasChunkStore>>,
    production_backends: Option<Arc<ProductionBackendRegistry>>,
    capability_matrix: Option<Arc<general_compute_runtime::CapabilityMatrix>>,
    trusted_registration: Option<TrustedWorkerCapabilityRegistration>,
) -> Result<super::TaskResult> {
    run_task_with_cancel_and_backends_and_trusted_registration_and_managed_gpu(
        task,
        config,
        cancel_rx,
        reference_executor,
        cas_store,
        production_backends,
        None,
        capability_matrix,
        trusted_registration,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_task_with_cancel_and_backends_and_trusted_registration_and_managed_gpu(
    task: &Task,
    config: &HivemindConfig,
    cancel_rx: watch::Receiver<bool>,
    reference_executor: Option<Arc<ReferenceBackendExecutor>>,
    cas_store: Option<Arc<CasChunkStore>>,
    production_backends: Option<Arc<ProductionBackendRegistry>>,
    managed_gpu_production_backends: Option<Arc<ManagedGpuProductionBackendRegistry>>,
    capability_matrix: Option<Arc<general_compute_runtime::CapabilityMatrix>>,
    trusted_registration: Option<TrustedWorkerCapabilityRegistration>,
) -> Result<super::TaskResult> {
    run_task_with_cancel_and_backends_and_trusted_registration_and_managed_gpu_with_context(
        task,
        config,
        cancel_rx,
        reference_executor,
        cas_store,
        production_backends,
        managed_gpu_production_backends,
        capability_matrix,
        trusted_registration,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_task_with_cancel_and_backends_and_trusted_registration_and_managed_gpu_with_context(
    task: &Task,
    config: &HivemindConfig,
    mut cancel_rx: watch::Receiver<bool>,
    reference_executor: Option<Arc<ReferenceBackendExecutor>>,
    cas_store: Option<Arc<CasChunkStore>>,
    production_backends: Option<Arc<ProductionBackendRegistry>>,
    managed_gpu_production_backends: Option<Arc<ManagedGpuProductionBackendRegistry>>,
    capability_matrix: Option<Arc<general_compute_runtime::CapabilityMatrix>>,
    trusted_registration: Option<TrustedWorkerCapabilityRegistration>,
) -> Result<super::TaskResult> {
    let start = Instant::now();
    tracing::info!(
        "Executing task {} (runtime: {}, requires GPU: {}, storage: {}GB)",
        task.task_id,
        task.runtime.as_deref().unwrap_or("<none>"),
        task.req_gpu_score > 0,
        task.req_storage_gb
    );

    if task.runtime.as_deref() == Some("production_sandboxed_dsl") {
        let task = task.clone();
        let registry = managed_dsl_backends_from_environment()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let execution_cancelled = cancelled.clone();
        let mut execution = tokio::task::spawn_blocking(move || {
            execute_managed_dsl_task(&task, start, &execution_cancelled, &registry)
        });
        return tokio::select! {
            result = &mut execution => result.map_err(anyhow::Error::from)?,
            _ = wait_for_cancellation(&mut cancel_rx) => {
                cancelled.store(true, Ordering::Release);
                execution.await.map_err(anyhow::Error::from)?
            }
        };
    }

    if task.runtime.as_deref() == Some(hivemind_wasm_runtime::RUNTIME) {
        let task = task.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let execution_cancelled = cancelled.clone();
        let mut execution = tokio::task::spawn_blocking(move || {
            execute_wasm_task(&task, start, &execution_cancelled)
        });
        return tokio::select! {
            result = &mut execution => result.map_err(anyhow::Error::from)?,
            _ = wait_for_cancellation(&mut cancel_rx) => {
                cancelled.store(true, Ordering::Release);
                execution.await.map_err(anyhow::Error::from)?
            }
        };
    }

    if is_managed_function_task(task) {
        let task = task.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let execution_cancelled = cancelled.clone();
        let mut execution = tokio::task::spawn_blocking(move || {
            execute_managed_function_task(&task, start, &execution_cancelled)
        });
        return tokio::select! {
            result = &mut execution => result.map_err(anyhow::Error::from)?,
            _ = wait_for_cancellation(&mut cancel_rx) => {
                cancelled.store(true, Ordering::Release);
                execution.await.map_err(anyhow::Error::from)?
            }
        };
    }

    if task.runtime.as_deref() == Some("managed-function-v0") {
        return Err(anyhow::anyhow!(
            "managed-function-v0 has been retired; use hcode"
        ));
    }
    if task.runtime.as_deref() == Some("managed-function-v1") {
        return Err(anyhow::anyhow!(
            "managed-function-v1 has been retired; use hcode"
        ));
    }
    if task.runtime.as_deref() == Some("managed-function-gpu-v1") {
        return Err(anyhow::anyhow!(
            "managed-function-gpu-v1 has been retired; use hcode-gpu"
        ));
    }

    if is_managed_gpu_task(task) {
        let task = task.clone();
        let trusted_registration = trusted_registration.clone();
        let managed_gpu_production_backends = managed_gpu_production_backends.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let runtime_cancellation = Arc::new(Cancellation::new());
        let execution_cancelled = cancelled.clone();
        let execution_runtime_cancellation = runtime_cancellation.clone();
        let mut execution = tokio::task::spawn_blocking(move || {
            execute_managed_gpu_task(
                &task,
                trusted_registration.as_ref(),
                managed_gpu_production_backends.as_deref(),
                &execution_cancelled,
                &execution_runtime_cancellation,
            )
        });
        return tokio::select! {
            result = &mut execution => result.map_err(anyhow::Error::from)?,
            _ = wait_for_cancellation(&mut cancel_rx) => {
                cancelled.store(true, Ordering::Release);
                runtime_cancellation.cancel();
                execution.await.map_err(anyhow::Error::from)?
            }
        };
    }

    if task.runtime.as_deref() == Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION) {
        let task = task.clone();
        let reference_executor = reference_executor.clone();
        let production_backends = production_backends.clone();
        let config = config.clone();
        let cas_store = cas_store.clone();
        let capability_matrix = capability_matrix.clone();
        let trusted_registration = trusted_registration.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let runtime_cancellation = Arc::new(Cancellation::new());
        let execution_cancelled = cancelled.clone();
        let execution_runtime_cancellation = runtime_cancellation.clone();
        let mut execution = tokio::task::spawn_blocking(move || {
            execute_general_compute_task(
                &task,
                &config,
                reference_executor.as_deref(),
                cas_store.as_deref(),
                production_backends.as_deref(),
                capability_matrix.as_deref(),
                trusted_registration.as_ref(),
                &execution_cancelled,
                &execution_runtime_cancellation,
            )
        });
        return tokio::select! {
            result = &mut execution => result.map_err(anyhow::Error::from)?,
            _ = wait_for_cancellation(&mut cancel_rx) => {
                cancelled.store(true, Ordering::Release);
                runtime_cancellation.cancel();
                execution.await.map_err(anyhow::Error::from)?
            }
        };
    }

    Err(anyhow::anyhow!(
        "unsupported runtime {:?}",
        task.runtime.as_deref().unwrap_or("<none>")
    ))
}

fn execute_managed_gpu_task(
    task: &Task,
    trusted_registration: Option<&TrustedWorkerCapabilityRegistration>,
    managed_gpu_production_backends: Option<&ManagedGpuProductionBackendRegistry>,
    cancelled: &AtomicBool,
    cancellation: &Cancellation,
) -> Result<super::TaskResult> {
    let request = task
        .managed_gpu_manifest_json
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("hcode-gpu request manifest is required"))
        .and_then(|manifest| {
            serde_json::from_slice::<ManagedGpuRequest>(manifest).map_err(|error| {
                anyhow::anyhow!("hcode-gpu request manifest is malformed: {error}")
            })
        })?;
    if let Err(error) = request.validate() {
        return Ok(failed_managed_gpu_task(
            task,
            format!("hcode-gpu request rejected: {error:?}"),
        ));
    }
    let Some(trusted_registration) = trusted_registration else {
        return Ok(failed_managed_gpu_task(
            task,
            "hcode-gpu requires an operator-approved trusted registration".into(),
        ));
    };
    let selected_gpu = match trusted_registration.select_managed_gpu_for_request(&request) {
        Ok(selection) => selection,
        Err(error) => {
            return Ok(failed_managed_gpu_task(
                task,
                format!("hcode-gpu GPU admission failed: {error:?}"),
            ));
        }
    };
    if cancelled.load(Ordering::Acquire) {
        return typed_managed_gpu_task_result(
            task,
            managed_gpu_result(
                &request,
                selected_gpu,
                ManagedGpuStatus::Cancelled,
                Some("cancelled"),
                String::new(),
                gpu_usage(&request, 0, 0, 0),
            )?,
        );
    }

    let Some(registry) = managed_gpu_production_backends else {
        return typed_managed_gpu_task_result(
            task,
            managed_gpu_result(
                &request,
                selected_gpu,
                ManagedGpuStatus::BackendUnavailable,
                Some("backend_unavailable"),
                String::new(),
                gpu_usage(&request, 0, 0, 0),
            )?,
        );
    };
    let Some(backend) = registry.get(&request.backend_id) else {
        return typed_managed_gpu_task_result(
            task,
            managed_gpu_result(
                &request,
                selected_gpu,
                ManagedGpuStatus::BackendUnavailable,
                Some("backend_unavailable"),
                String::new(),
                gpu_usage(&request, 0, 0, 0),
            )?,
        );
    };
    if backend.backend_id != request.backend_id
        || backend.guest_image_digest != request.guest_image_digest
    {
        return typed_managed_gpu_task_result(
            task,
            managed_gpu_result(
                &request,
                selected_gpu,
                ManagedGpuStatus::BackendUnavailable,
                Some("backend_unavailable"),
                String::new(),
                gpu_usage(&request, 0, 0, 0),
            )?,
        );
    }

    let bundle_request = managed_gpu_bundle_request(&request, &selected_gpu)?;
    let launch = match backend.launch_for_managed_gpu_capability(&selected_gpu) {
        Ok(launch) => launch,
        Err(error) => {
            tracing::warn!(
                task_id = %task.task_id,
                backend_id = %request.backend_id,
                error = %error,
                "managed GPU production launch rejected"
            );
            return typed_managed_gpu_task_result(
                task,
                managed_gpu_result(
                    &request,
                    selected_gpu,
                    ManagedGpuStatus::BackendUnavailable,
                    Some("backend_unavailable"),
                    String::new(),
                    gpu_usage(&request, 0, 0, 0),
                )?,
            );
        }
    };
    let execution_scope = production_execution_scope(&bundle_request, task);
    let (bundle_root, artifact_root) = match backend.materialize_bundle_for_execution(
        &bundle_request,
        &task.task_id,
        &execution_scope,
        &launch,
    ) {
        Ok(paths) => paths,
        Err(error) => {
            tracing::warn!(
                task_id = %task.task_id,
                backend_id = %request.backend_id,
                error = %error,
                "managed GPU production bundle materialization failed"
            );
            return typed_managed_gpu_task_result(
                task,
                managed_gpu_result(
                    &request,
                    selected_gpu,
                    ManagedGpuStatus::BackendUnavailable,
                    Some("backend_unavailable"),
                    String::new(),
                    gpu_usage(&request, 0, 0, 0),
                )?,
            );
        }
    };
    let _cleanup = ProductionTaskCleanup::new([bundle_root.clone(), artifact_root.clone()]);

    let materializer = ArtifactMaterializer::new(&artifact_root)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let artifacts = std::iter::once(&bundle_request.source_artifact)
        .chain(bundle_request.input_artifacts.iter());
    for artifact in artifacts {
        let materialized = materializer
            .materialize(artifact)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let bytes = std::fs::read(&materialized.path).map_err(|error| {
            anyhow::anyhow!("managed GPU materialized artifact cannot be read: {error}")
        })?;
        if materialized.size_bytes != artifact.size_bytes
            || materialized.sha256 != artifact.sha256
            || bytes.len() as u64 != artifact.size_bytes
            || general_compute_runtime::sha256_digest(&bytes) != artifact.sha256
        {
            return typed_managed_gpu_task_result(
                task,
                managed_gpu_result(
                    &request,
                    selected_gpu,
                    ManagedGpuStatus::BackendUnavailable,
                    Some("backend_unavailable"),
                    String::new(),
                    gpu_usage(&request, 0, 0, 0),
                )?,
            );
        }
    }

    let launcher = ProductionSandboxLauncher::with_oci_runner_command(
        backend.runner_executable.clone(),
        backend.runner_prefix_args.clone(),
    )
    .with_runner_state_root(backend.runner_state_root.clone())
    .with_runner_sha256(backend.runner_sha256.clone())
    .with_timeout(std::time::Duration::from_millis(
        request.limits.max_wall_time_ms,
    ))
    .with_output_limits(
        backend.max_output_bytes,
        backend.max_output_bytes.saturating_mul(2),
    );
    let started = Instant::now();
    let run = match launcher.run_materialized_bundle(
        &launch,
        &bundle_root,
        &artifact_root,
        &execution_scope,
        cancellation,
    ) {
        Ok(run) => run,
        Err(error) => {
            tracing::warn!(
                task_id = %task.task_id,
                backend_id = %request.backend_id,
                error = %error,
                "managed GPU production runner failed to start"
            );
            return typed_managed_gpu_task_result(
                task,
                managed_gpu_result(
                    &request,
                    selected_gpu,
                    ManagedGpuStatus::BackendUnavailable,
                    Some("backend_unavailable"),
                    String::new(),
                    gpu_usage(&request, 0, 0, 0),
                )?,
            );
        }
    };
    let elapsed_ms = bounded_elapsed_ms(started, request.limits.max_wall_time_ms);
    let typed = match run.status {
        RunStatus::Completed => {
            let parsed = match serde_json::from_slice::<ManagedGpuResult>(&run.stdout) {
                Ok(result) => result,
                Err(error) => {
                    tracing::warn!(
                        task_id = %task.task_id,
                        backend_id = %request.backend_id,
                        error = %error,
                        "managed GPU runner returned an invalid typed result"
                    );
                    managed_gpu_result(
                        &request,
                        selected_gpu.clone(),
                        ManagedGpuStatus::BackendUnavailable,
                        Some("backend_unavailable"),
                        String::new(),
                        gpu_usage(&request, 0, elapsed_ms, 0),
                    )?
                }
            };
            if !managed_gpu_process_result_exit_is_valid(run.exit_code, &parsed) {
                managed_gpu_result(
                    &request,
                    selected_gpu.clone(),
                    ManagedGpuStatus::BackendUnavailable,
                    Some("backend_unavailable"),
                    String::new(),
                    gpu_usage(&request, 0, elapsed_ms, 0),
                )?
            } else {
                parsed
            }
        }
        RunStatus::Failed => {
            let status = if run.exit_code.is_some_and(|code| code != 0) {
                ManagedGpuStatus::Failed
            } else {
                ManagedGpuStatus::BackendUnavailable
            };
            managed_gpu_result(
                &request,
                selected_gpu.clone(),
                status,
                Some(if status == ManagedGpuStatus::Failed {
                    "runner_failed"
                } else {
                    "backend_unavailable"
                }),
                String::new(),
                gpu_usage(&request, 0, elapsed_ms, 0),
            )?
        }
        RunStatus::TimedOut => managed_gpu_result(
            &request,
            selected_gpu.clone(),
            ManagedGpuStatus::TimedOut,
            Some("wall_time_exceeded"),
            String::new(),
            gpu_usage(&request, 0, request.limits.max_wall_time_ms, 0),
        )?,
        RunStatus::Cancelled => managed_gpu_result(
            &request,
            selected_gpu.clone(),
            ManagedGpuStatus::Cancelled,
            Some("cancelled"),
            String::new(),
            gpu_usage(&request, 0, elapsed_ms, 0),
        )?,
        RunStatus::OutputLimitExceeded => managed_gpu_result(
            &request,
            selected_gpu.clone(),
            ManagedGpuStatus::ResourceExhausted,
            Some("resource_exhausted"),
            String::new(),
            gpu_usage(&request, 0, elapsed_ms, 0),
        )?,
    };

    if let Err(error) = typed.validate_against(&request, trusted_registration) {
        tracing::warn!(
            task_id = %task.task_id,
            backend_id = %request.backend_id,
            error = ?error,
            "managed GPU runner result failed Worker validation"
        );
        return typed_managed_gpu_task_result(
            task,
            managed_gpu_result(
                &request,
                selected_gpu,
                ManagedGpuStatus::BackendUnavailable,
                Some("backend_unavailable"),
                String::new(),
                gpu_usage(&request, 0, elapsed_ms, 0),
            )?,
        );
    }
    typed_managed_gpu_task_result(task, typed)
}

fn managed_gpu_bundle_request(
    request: &ManagedGpuRequest,
    selected_gpu: &ManagedGpuCapability,
) -> Result<GeneralComputeRequest> {
    let manifest_bytes = serde_json::to_vec(request)?;
    let selection_bytes = serde_json::to_vec(selected_gpu)?;
    let mut bundle_request = GeneralComputeRequest {
        execution_id: request.execution_id.clone(),
        attempt_id: request.attempt_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        request_digest: String::new(),
        runtime_version: general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into(),
        guest_image_digest: request.guest_image_digest.clone(),
        backend_id: request.backend_id.clone(),
        entrypoint: MANAGED_GPU_RUNTIME_VERSION.into(),
        source_artifact: ArtifactManifest::inline_json(
            "source",
            ArtifactRole::Source,
            request.source.as_bytes(),
        ),
        input_artifacts: vec![
            ArtifactManifest::inline_json(
                "input",
                ArtifactRole::Input,
                request.input_json.as_bytes(),
            ),
            ArtifactManifest::inline_json("manifest", ArtifactRole::Input, &manifest_bytes),
            ArtifactManifest::inline_json("selection", ArtifactRole::Input, &selection_bytes),
        ],
        execution_policy: ExecutionPolicy {
            wall_time_ms: request.limits.max_wall_time_ms,
            output_bytes: request.limits.max_output_bytes,
            ..ExecutionPolicy::default()
        },
        determinism: DeterminismPolicy::default(),
        billing_version: request.billing_version.clone(),
        cost_model_version: request.cost_model_version.clone(),
    };
    bundle_request.request_digest = bundle_request.canonical_request_digest();
    Ok(bundle_request)
}

fn bounded_elapsed_ms(started: Instant, max_ms: u64) -> u64 {
    let elapsed = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    elapsed.min(max_ms)
}

fn managed_gpu_process_result_exit_is_valid(
    process_exit_code: Option<i32>,
    result: &ManagedGpuResult,
) -> bool {
    if process_exit_code != Some(0) {
        return false;
    }
    match result.status {
        ManagedGpuStatus::Completed => result.exit_code == Some(0),
        ManagedGpuStatus::Failed => false,
        ManagedGpuStatus::Cancelled
        | ManagedGpuStatus::TimedOut
        | ManagedGpuStatus::ResourceExhausted
        | ManagedGpuStatus::BackendUnavailable => result.exit_code.is_none(),
    }
}

fn gpu_usage(
    request: &ManagedGpuRequest,
    executed_operations: u64,
    wall_time_ms: u64,
    output_bytes: u64,
) -> ManagedGpuUsage {
    ManagedGpuUsage {
        source_bytes: request.source.len() as u64,
        input_bytes: request.input_json.len() as u64,
        output_bytes,
        executed_operations,
        operation_cost_units: executed_operations.saturating_mul(MANAGED_GPU_OPERATION_COST_UNITS),
        wall_time_ms,
        gpu_time_ms: wall_time_ms.min(request.limits.max_gpu_time_ms),
        gpu_memory_bytes: 0,
    }
}

fn managed_gpu_result(
    request: &ManagedGpuRequest,
    selected_gpu: ManagedGpuCapability,
    status: ManagedGpuStatus,
    error_code: Option<&str>,
    output: String,
    usage: ManagedGpuUsage,
) -> Result<ManagedGpuResult> {
    let output_sha256 = general_compute_runtime::sha256_digest(output.as_bytes());
    Ok(ManagedGpuResult {
        protocol_version: general_compute_runtime::managed_gpu::MANAGED_GPU_RESULT_PROTOCOL_VERSION
            .into(),
        execution_id: request.execution_id.clone(),
        attempt_id: request.attempt_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        request_digest: request.request_digest.clone(),
        runtime_version: request.runtime_version.clone(),
        semantics_manifest_sha256: request.semantics_manifest_sha256.clone(),
        operation_registry_version: request.operation_registry_version.clone(),
        backend_id: request.backend_id.clone(),
        guest_image_digest: request.guest_image_digest.clone(),
        source_sha256: request.source_sha256(),
        input_sha256: request.input_sha256(),
        reservation_cpt: request.reservation_cpt,
        status,
        exit_code: match status {
            ManagedGpuStatus::Completed => Some(0),
            ManagedGpuStatus::Failed => Some(1),
            ManagedGpuStatus::Cancelled
            | ManagedGpuStatus::TimedOut
            | ManagedGpuStatus::ResourceExhausted
            | ManagedGpuStatus::BackendUnavailable => None,
        },
        error_code: error_code.map(str::to_owned),
        output,
        output_sha256,
        selected_gpu,
        usage,
        evidence: ManagedGpuEvidence::default(),
    })
}

fn typed_managed_gpu_task_result(
    task: &Task,
    typed: ManagedGpuResult,
) -> Result<super::TaskResult> {
    let encoded = serde_json::to_vec(&typed)?;
    let completed = typed.status == ManagedGpuStatus::Completed;
    Ok(super::TaskResult {
        saved_outputs: Vec::new(),
        task_id: task.task_id.clone(),
        success: completed,
        output: completed.then(|| typed.output.clone()),
        error: (!completed).then(|| {
            typed
                .error_code
                .clone()
                .unwrap_or_else(|| "backend_unavailable".into())
        }),
        exit_code: typed.exit_code.unwrap_or(1),
        cpu_time_ms: None,
        wall_time_ms: Some(typed.usage.wall_time_ms.min(i64::MAX as u64) as i64),
        peak_memory_mb: Some(
            (typed.usage.gpu_memory_bytes / (1024 * 1024)).min(i64::MAX as u64) as i64,
        ),
        managed_executed_ops: typed.usage.executed_operations.min(i64::MAX as u64) as i64,
        managed_output_bytes: typed.usage.output_bytes.min(i64::MAX as u64) as i64,
        managed_receipt_json: None,
        general_compute_result_json: None,
        managed_gpu_result_json: Some(encoded),
    })
}

fn failed_managed_gpu_task(task: &Task, error: String) -> super::TaskResult {
    super::TaskResult {
        saved_outputs: Vec::new(),
        task_id: task.task_id.clone(),
        success: false,
        output: None,
        error: Some(error),
        exit_code: 1,
        cpu_time_ms: None,
        wall_time_ms: None,
        peak_memory_mb: None,
        managed_executed_ops: 0,
        managed_output_bytes: 0,
        managed_receipt_json: None,
        general_compute_result_json: None,
        managed_gpu_result_json: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_general_compute_task(
    task: &Task,
    config: &HivemindConfig,
    reference_executor: Option<&ReferenceBackendExecutor>,
    cas_store: Option<&CasChunkStore>,
    production_backends: Option<&ProductionBackendRegistry>,
    capability_matrix: Option<&general_compute_runtime::CapabilityMatrix>,
    trusted_registration: Option<&TrustedWorkerCapabilityRegistration>,
    cancelled: &AtomicBool,
    cancellation: &Cancellation,
) -> Result<super::TaskResult> {
    #[cfg(not(test))]
    let _ = reference_executor;

    let request = task
        .general_compute_manifest_json
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("general-compute request manifest is required"))
        .and_then(|manifest| {
            serde_json::from_slice::<GeneralComputeRequest>(manifest).map_err(|error| {
                anyhow::anyhow!("general-compute request manifest is malformed: {error}")
            })
        })?;
    if cancelled.load(Ordering::Acquire) {
        cancellation.cancel();
    }
    if request.validate().is_err() {
        return typed_task_result(
            task,
            failed_general_compute_result(&request, "request_invalid", None),
        );
    }
    let trusted_gpu_selection = match trusted_gpu_selection(&request, trusted_registration) {
        Ok(selection) => selection,
        Err(_error) => {
            return typed_task_result(
                task,
                failed_general_compute_result(&request, "gpu_unavailable", None),
            );
        }
    };
    let result = match backend_execution_mode(capability_matrix, &request.backend_id) {
        Some(BackendExecutionMode::ProductionSandboxedOci) => {
            let Some(production) =
                production_backends.and_then(|registry| registry.get(&request.backend_id))
            else {
                return typed_task_result(
                    task,
                    failed_general_compute_result(
                        &request,
                        "backend_unavailable",
                        trusted_gpu_selection.clone(),
                    ),
                );
            };
            execute_production_backend_task(
                &request,
                task,
                config,
                production,
                cas_store,
                cancelled,
                cancellation,
                trusted_gpu_selection.clone(),
            )
        }
        #[cfg(test)]
        Some(BackendExecutionMode::ReferenceDirect) if reference_executor.is_some() => {
            let executor = reference_executor.expect("guarded by is_some");
            let root = absolute_runtime_root(config, &task.task_id)?;
            let materializer = ArtifactMaterializer::new(root)
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            match cas_store {
                Some(store) => executor.execute_with_cas_with_cancellation(
                    &request,
                    &materializer,
                    store,
                    cancellation,
                ),
                None => executor.execute_with_cancellation(&request, &materializer, cancellation),
            }
        }
        #[cfg(test)]
        None if reference_executor.is_some() && production_backends.is_none() => {
            let executor = reference_executor.expect("guarded by is_some");
            let root = absolute_runtime_root(config, &task.task_id)?;
            let materializer = ArtifactMaterializer::new(root)
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            match cas_store {
                Some(store) => executor.execute_with_cas_with_cancellation(
                    &request,
                    &materializer,
                    store,
                    cancellation,
                ),
                None => executor.execute_with_cancellation(&request, &materializer, cancellation),
            }
        }
        _ => Err(ExecutionError::BackendUnavailable(
            "backend execution mode is not operator-configured".into(),
        )),
    };
    let typed = match result {
        Ok(mut result) => {
            result.gpu_selection = trusted_gpu_selection;
            result
        }
        Err(error) => {
            tracing::warn!(
                task_id = %task.task_id,
                backend_id = %request.backend_id,
                error = %error,
                "general-compute execution failed"
            );
            failed_general_compute_result_with_error(&request, &error, trusted_gpu_selection)
        }
    };
    typed_task_result(task, typed)
}

fn trusted_gpu_selection(
    request: &GeneralComputeRequest,
    registration: Option<&TrustedWorkerCapabilityRegistration>,
) -> Result<Option<general_compute_runtime::gpu::GpuSelection>, String> {
    match registration {
        Some(registration) => registration
            .select_gpu_for_request(request)
            .map_err(|error| error.message),
        None if request.execution_policy.gpu_required => {
            Err("typed GPU request requires an operator-approved trusted registration".into())
        }
        None => Ok(None),
    }
}

fn typed_task_result(task: &Task, typed: GeneralComputeResult) -> Result<super::TaskResult> {
    let encoded = serde_json::to_vec(&typed)?;
    let completed = typed.status == ResultStatus::Completed;
    Ok(super::TaskResult {
        saved_outputs: Vec::new(),
        task_id: task.task_id.clone(),
        success: completed,
        output: completed.then(|| typed.stdout.clone()),
        error: (!completed).then(|| {
            typed
                .error_code
                .clone()
                .unwrap_or_else(|| "backend_unavailable".into())
        }),
        exit_code: typed.exit_code.unwrap_or(1),
        cpu_time_ms: Some(typed.usage.cpu_time_ms.min(i64::MAX as u64) as i64),
        wall_time_ms: Some(typed.usage.wall_time_ms.min(i64::MAX as u64) as i64),
        peak_memory_mb: Some(
            (typed.usage.peak_memory_bytes / (1024 * 1024)).min(i64::MAX as u64) as i64,
        ),
        managed_executed_ops: 0,
        managed_output_bytes: typed.usage.output_bytes.min(i64::MAX as u64) as i64,
        managed_receipt_json: None,
        general_compute_result_json: Some(encoded),
        managed_gpu_result_json: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_production_backend_task(
    request: &GeneralComputeRequest,
    task: &Task,
    config: &HivemindConfig,
    backend: &ProductionBackendConfig,
    cas_store: Option<&CasChunkStore>,
    cancelled: &AtomicBool,
    cancellation: &Cancellation,
    trusted_gpu_selection: Option<general_compute_runtime::gpu::GpuSelection>,
) -> Result<GeneralComputeResult, ExecutionError> {
    if backend.backend_id != request.backend_id
        || backend.guest_image_digest != request.guest_image_digest
    {
        return Err(ExecutionError::BackendUnavailable(
            "production backend registration does not match request".into(),
        ));
    }
    if cancelled.load(Ordering::Acquire) {
        cancellation.cancel();
    }
    backend
        .validate_request_mounts(request)
        .map_err(|error| ExecutionError::BackendUnavailable(error.to_string()))?;
    let launch = backend
        .launch_for_gpu_selection(trusted_gpu_selection.as_ref())
        .map_err(|error| ExecutionError::BackendUnavailable(error.to_string()))?;
    let execution_scope = production_execution_scope(request, task);
    let (bundle_root, artifact_root) = backend
        .materialize_bundle_for_execution(request, &task.task_id, &execution_scope, &launch)
        .map_err(|error| ExecutionError::BackendUnavailable(error.to_string()))?;
    let _cleanup = ProductionTaskCleanup::new([bundle_root.clone(), artifact_root.clone()]);
    let materializer = ArtifactMaterializer::new(&artifact_root)
        .map_err(|error| ExecutionError::BackendUnavailable(error.to_string()))?;
    let mut materialized_bytes = Vec::with_capacity(1 + request.input_artifacts.len());
    for artifact in std::iter::once(&request.source_artifact).chain(request.input_artifacts.iter())
    {
        let materialized = match cas_store {
            Some(store) => materializer.materialize_with_cas(artifact, store),
            None => materializer.materialize(artifact),
        }
        .map_err(|error| ExecutionError::BackendUnavailable(error.to_string()))?;
        if materialized.size_bytes != artifact.size_bytes || materialized.sha256 != artifact.sha256
        {
            return Err(ExecutionError::BackendUnavailable(
                "materialized production artifact identity mismatch".into(),
            ));
        }
        let bytes = std::fs::read(&materialized.path).map_err(|error| {
            ExecutionError::BackendUnavailable(format!(
                "materialized production artifact cannot be read: {error}"
            ))
        })?;
        if bytes.len() as u64 != artifact.size_bytes
            || general_compute_runtime::sha256_digest(&bytes) != artifact.sha256
        {
            return Err(ExecutionError::BackendUnavailable(
                "materialized production artifact bytes changed after verification".into(),
            ));
        }
        materialized_bytes.push(bytes);
    }
    let Some(source_bytes) = materialized_bytes.first() else {
        return Err(ExecutionError::BackendUnavailable(
            "production source artifact was not materialized".into(),
        ));
    };
    let input_bytes = materialized_bytes
        .iter()
        .skip(1)
        .map(Vec::as_slice)
        .collect::<Vec<_>>();
    if let Some(onnx) = &backend.onnx {
        onnx.validate_input_tensors(&input_bytes)
            .map_err(|error| ExecutionError::BackendUnavailable(error.to_string()))?;
    }
    let input_sha256 = general_compute_runtime::canonical_input_digest(source_bytes, &input_bytes);
    for mount in &backend.policy.mounts {
        if let general_compute_runtime::sandbox::SandboxMount::ReadOnlyArtifact {
            artifact_id,
            ..
        } = mount
        {
            let path = artifact_root.join(artifact_id);
            let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
                ExecutionError::BackendUnavailable(format!(
                    "declared production artifact mount is unavailable: {error}"
                ))
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(ExecutionError::BackendUnavailable(
                    "declared production artifact mount is not a regular file".into(),
                ));
            }
        }
    }
    let launcher = ProductionSandboxLauncher::with_oci_runner_command(
        backend.runner_executable.clone(),
        backend.runner_prefix_args.clone(),
    )
    .with_runner_state_root(backend.runner_state_root.clone())
    .with_runner_sha256(backend.runner_sha256.clone())
    .with_timeout(std::time::Duration::from_millis(
        request.execution_policy.wall_time_ms,
    ))
    .with_output_limits(
        backend.max_output_bytes,
        backend.max_output_bytes.saturating_mul(2),
    );
    let result = launcher
        .run_materialized_bundle(
            &launch,
            &bundle_root,
            &artifact_root,
            &execution_scope,
            cancellation,
        )
        .map_err(|error| ExecutionError::BackendUnavailable(error.to_string()))?;
    production_result(request, result, input_sha256, config, trusted_gpu_selection)
}

fn production_result(
    request: &GeneralComputeRequest,
    result: RunResult,
    input_sha256: String,
    _config: &HivemindConfig,
    trusted_gpu_selection: Option<general_compute_runtime::gpu::GpuSelection>,
) -> Result<GeneralComputeResult, ExecutionError> {
    let run_status = result.status;
    let status = match run_status {
        RunStatus::Completed if result.exit_code == Some(0) => ResultStatus::Completed,
        RunStatus::Cancelled => ResultStatus::Cancelled,
        RunStatus::TimedOut => ResultStatus::TimedOut,
        RunStatus::OutputLimitExceeded => ResultStatus::ResourceExhausted,
        RunStatus::Completed | RunStatus::Failed => ResultStatus::Failed,
    };
    let stderr = String::from_utf8(result.stderr)
        .map_err(|_| ExecutionError::BackendUnavailable("production stderr is not UTF-8".into()))?;

    // A killed or truncated runner cannot emit a complete envelope. Preserve
    // the supervisor's terminal status instead of converting timeout,
    // cancellation, or output-limit failures into BackendUnavailable.
    if run_status != RunStatus::Completed {
        let exit_code = match status {
            ResultStatus::Failed => result.exit_code.filter(|code| *code != 0).or(Some(1)),
            _ => None,
        };
        let error_code = match status {
            ResultStatus::Cancelled => "cancelled",
            ResultStatus::TimedOut => "wall_time_exceeded",
            ResultStatus::ResourceExhausted => "resource_exhausted",
            ResultStatus::Failed => "backend_failed",
            ResultStatus::Completed | ResultStatus::BackendUnavailable => "backend_unavailable",
        };
        let envelope = general_compute_runtime::ProductionResultEnvelope {
            protocol_version: general_compute_runtime::PRODUCTION_RESULT_PROTOCOL_VERSION.into(),
            status,
            exit_code,
            error_code: Some(error_code.into()),
            stdout: String::new(),
            stderr: String::new(),
            output_artifacts: Vec::new(),
            usage: Default::default(),
            input_sha256,
            output_manifest_root: general_compute_runtime::canonical_artifact_root(&[]),
        };
        let expected_input_sha256 = envelope.input_sha256.clone();
        let mut typed = envelope
            .into_result_with_input_digest(request, &expected_input_sha256)
            .map_err(|error| {
                ExecutionError::BackendUnavailable(format!(
                    "production terminal result validation failed: {}",
                    error.message
                ))
            })?;
        typed.gpu_selection = trusted_gpu_selection;
        typed.stderr = stderr;
        return Ok(typed);
    }

    let stdout_bytes = result.stdout;
    let envelope: general_compute_runtime::ProductionResultEnvelope =
        serde_json::from_slice(&stdout_bytes).map_err(|error| {
            ExecutionError::BackendUnavailable(format!(
                "production result decoder rejected stdout: {error}; runner exit_code={:?}; runner stderr: {}",
                result.exit_code,
                stderr.trim()
            ))
        })?;
    let mut typed = envelope
        .into_result_with_input_digest(request, &input_sha256)
        .map_err(|error| {
            ExecutionError::BackendUnavailable(format!(
                "production result validation failed: {}",
                error.message
            ))
        })?;
    typed.gpu_selection = trusted_gpu_selection;
    if typed.status != status {
        return Err(ExecutionError::BackendUnavailable(
            "production result status disagrees with runner status".into(),
        ));
    }
    typed.stderr = stderr;
    typed.exit_code = match status {
        ResultStatus::Completed => Some(0),
        ResultStatus::Failed => result.exit_code.or(Some(1)),
        _ => None,
    };
    Ok(typed)
}

#[cfg(test)]
fn absolute_runtime_root(config: &HivemindConfig, task_id: &str) -> Result<std::path::PathBuf> {
    if !crate::sandbox::is_safe_task_id(task_id) {
        anyhow::bail!("unsafe task id for general-compute artifact root");
    }
    let root = std::path::PathBuf::from(&config.executor.sandbox_dir);
    let root = if root.is_absolute() {
        root
    } else {
        std::env::current_dir()?.join(root)
    };
    Ok(root.join("general-compute").join(task_id))
}

fn error_code(error: &ExecutionError) -> &'static str {
    match error {
        ExecutionError::BackendUnavailable(_) => "backend_unavailable",
        ExecutionError::Capability(_) => "capability_rejected",
        ExecutionError::Artifact(_) => "artifact_invalid",
        ExecutionError::Request(_) => "request_invalid",
        ExecutionError::UnsupportedExecutionMode => "backend_unavailable",
        ExecutionError::UnsupportedEntrypoint => "request_invalid",
        ExecutionError::SourceNotUtf8 | ExecutionError::InputNotUtf8 => "artifact_invalid",
        ExecutionError::MultipleInputArtifacts => "request_invalid",
        ExecutionError::Backend(_) => "backend_failed",
    }
}

fn failed_general_compute_result_with_error(
    request: &GeneralComputeRequest,
    error: &ExecutionError,
    gpu_selection: Option<general_compute_runtime::gpu::GpuSelection>,
) -> GeneralComputeResult {
    let mut result = failed_general_compute_result(request, error_code(error), gpu_selection);
    result.stderr = error.to_string();
    result
}

fn failed_general_compute_result(
    request: &GeneralComputeRequest,
    code: &str,
    gpu_selection: Option<general_compute_runtime::gpu::GpuSelection>,
) -> GeneralComputeResult {
    GeneralComputeResult {
        execution_id: request.execution_id.clone(),
        attempt_id: request.attempt_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        request_digest: request.request_digest.clone(),
        status: ResultStatus::BackendUnavailable,
        exit_code: None,
        error_code: Some(code.into()),
        stdout: String::new(),
        stderr: String::new(),
        output_artifacts: Vec::new(),
        usage: Default::default(),
        runtime_version: request.runtime_version.clone(),
        backend_id: request.backend_id.clone(),
        guest_image_digest: request.guest_image_digest.clone(),
        input_sha256: general_compute_runtime::sha256_digest(&[]),
        determinism: request.determinism.clone(),
        capability_summary: Vec::new(),
        gpu_selection,
        output_manifest_root: general_compute_runtime::canonical_artifact_root(&[]),
        evidence: Default::default(),
    }
}

#[cfg(test)]
pub fn reference_executor_from_environment(
    admission: &crate::runtime_admission::WorkerRuntimeAdmission,
) -> Option<Arc<ReferenceBackendExecutor>> {
    let registrations = std::env::var("HIVEMIND_GENERAL_COMPUTE_REFERENCE_BACKENDS").ok()?;
    let registrations =
        serde_json::from_str::<Vec<PythonBackendRegistration>>(&registrations).ok()?;
    let registry = PythonBackendRegistry::new(registrations).ok()?;
    Some(Arc::new(
        ReferenceBackendExecutor::new_with_trusted_registration(
            admission.capability_matrix(),
            admission.worker_capabilities(),
            registry,
            admission.trusted_registration(),
        ),
    ))
}

pub fn managed_dsl_backends_from_environment() -> anyhow::Result<ManagedDslBackendRegistry> {
    let path = std::env::var("HIVEMIND_MANAGED_DSL_PRODUCTION_BACKENDS")
        .map_err(|_| anyhow::anyhow!("production_sandboxed_dsl backend registry is unavailable"))?;
    if path.trim().is_empty() {
        return Err(anyhow::anyhow!(
            "production_sandboxed_dsl backend registry is unavailable"
        ));
    }
    let bytes = std::fs::read(&path).map_err(|error| {
        anyhow::anyhow!("failed to read operator managed DSL backend registry {path:?}: {error}")
    })?;
    let registrations = serde_json::from_slice(&bytes).map_err(|error| {
        anyhow::anyhow!("operator managed DSL backend registry is invalid: {error}")
    })?;
    ManagedDslBackendRegistry::new(registrations).map_err(|error| {
        anyhow::anyhow!("operator managed DSL backend registry is invalid: {error}")
    })
}

pub fn managed_gpu_production_backends_from_environment(
) -> anyhow::Result<Option<Arc<ManagedGpuProductionBackendRegistry>>> {
    let path = match std::env::var("HIVEMIND_MANAGED_GPU_PRODUCTION_BACKENDS") {
        Ok(path) if !path.trim().is_empty() => path,
        _ => return Ok(None),
    };
    let bytes = std::fs::read(&path).map_err(|error| {
        anyhow::anyhow!(
            "failed to read operator managed GPU production backend registry {path:?}: {error}"
        )
    })?;
    let registrations = serde_json::from_slice(&bytes).map_err(|error| {
        anyhow::anyhow!("operator managed GPU production backend registry is invalid: {error}")
    })?;
    ManagedGpuProductionBackendRegistry::new(registrations)
        .map(Arc::new)
        .map(Some)
        .map_err(|error| {
            anyhow::anyhow!("operator managed GPU production backend registry is invalid: {error}")
        })
}

pub fn production_backends_from_environment(
) -> anyhow::Result<Option<Arc<ProductionBackendRegistry>>> {
    match std::env::var("HIVEMIND_GENERAL_COMPUTE_PRODUCTION_BACKENDS") {
        Ok(path) if !path.trim().is_empty() => read_production_backends(Path::new(&path)),
        _ => Ok(None),
    }
}

/// The container deployment always names the fixed path, whether or not the operator put a registry
/// there. Without one the Worker runs, without production backends. One that is there but cannot be
/// used is an error the operator has to see.
fn read_production_backends(path: &Path) -> anyhow::Result<Option<Arc<ProductionBackendRegistry>>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                ?path,
                "no operator production backend registry; production backends stay off"
            );
            return Ok(None);
        }
        Err(error) => {
            anyhow::bail!("failed to read operator production backend registry {path:?}: {error}")
        }
    };
    let registrations =
        serde_json::from_slice::<Vec<ProductionBackendConfig>>(&bytes).map_err(|error| {
            anyhow::anyhow!("operator production backend registry is invalid: {error}")
        })?;
    ProductionBackendRegistry::new(registrations)
        .map(Arc::new)
        .map(Some)
        .map_err(|error| {
            anyhow::anyhow!("operator production backend registry is invalid: {error}")
        })
}

pub fn runtime_capability_matrix_from_environment(
) -> Option<Arc<general_compute_runtime::CapabilityMatrix>> {
    let registrations = match std::env::var("HIVEMIND_GENERAL_COMPUTE_BACKENDS") {
        Ok(backends) if !backends.trim().is_empty() => {
            serde_json::from_str::<Vec<general_compute_runtime::BackendRegistration>>(&backends)
                .ok()?
        }
        _ => {
            let trusted = std::env::var("HIVEMIND_GENERAL_COMPUTE_TRUSTED_REGISTRATION").ok()?;
            serde_json::from_str::<TrustedWorkerCapabilityRegistration>(&trusted)
                .ok()?
                .backends
        }
    };
    Some(Arc::new(general_compute_runtime::CapabilityMatrix::new(
        registrations,
    )))
}

fn backend_execution_mode(
    capability_matrix: Option<&general_compute_runtime::CapabilityMatrix>,
    backend_id: &str,
) -> Option<BackendExecutionMode> {
    capability_matrix.and_then(|matrix| {
        matrix
            .backends
            .iter()
            .find(|backend| backend.backend_id == backend_id)
            .map(|backend| backend.execution_mode)
    })
}

/// Load the optional operator-owned local CAS root. Invalid or relative roots
/// disable CAS materialization rather than widening the worker's filesystem
/// access or falling back to an inferred path.
pub fn cas_store_from_environment() -> Option<Arc<CasChunkStore>> {
    let root = std::env::var("HIVEMIND_GENERAL_COMPUTE_CAS_ROOT").ok()?;
    if root.trim().is_empty() {
        return None;
    }
    match CasChunkStore::new(root) {
        Ok(store) => Some(Arc::new(store)),
        Err(error) => {
            tracing::warn!(error = %error, "general-compute CAS root is invalid; CAS execution disabled");
            None
        }
    }
}

async fn wait_for_cancellation(cancellation: &mut watch::Receiver<bool>) {
    if *cancellation.borrow() {
        return;
    }
    while cancellation.changed().await.is_ok() {
        if *cancellation.borrow() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {

    fn run_saving(source: &str) -> Vec<managed_function_runtime::SavedTensor> {
        ManagedExecutor
            .execute_json_input(
                source,
                ExecutionLimits::for_managed_function_budget(u64::MAX),
                "null",
            )
            .unwrap()
            .saved
    }

    #[test]
    fn saved_tensors_are_stored_and_claimed_in_name_order() {
        let saved = run_saving(
            r#"save_tensor("b", tensor([2.0])); save_tensor("a", tensor([1, 2])); return 0;"#,
        );
        let dir = tempfile::tempdir().unwrap();
        let store = crate::hcode_cache::ChunkCache::open(
            dir.path(),
            1 << 20,
            std::time::Duration::from_secs(60),
        )
        .unwrap();
        let claims = store_saved_outputs(&saved, Some(&store)).unwrap();
        assert_eq!(
            claims.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        for claim in &claims {
            let kept = saved.iter().find(|t| t.name == claim.name).unwrap();
            assert_eq!(claim.sha256, kept.sha256);
            assert_eq!(claim.size_bytes, kept.safetensors.len() as u64);
            assert_eq!(
                store.get(&claim.sha256, claim.size_bytes).as_deref(),
                Some(kept.safetensors.as_slice()),
                "a claimed output must be readable back"
            );
        }
    }

    #[test]
    fn a_saved_tensor_larger_than_one_chunk_is_kept() {
        let bytes = vec![7u8; 2 * general_compute_runtime::hcode_artifacts::CHUNK_BYTES];
        let sha256 = general_compute_runtime::sha256_digest(&bytes);
        let dir = tempfile::tempdir().unwrap();
        let store = crate::hcode_cache::ChunkCache::open(
            dir.path(),
            16 << 20,
            std::time::Duration::from_secs(60),
        )
        .unwrap()
        .with_max_entry_bytes(managed_function_runtime::MAX_SAVED_TENSOR_BYTES as u64);
        assert!(store.put(&sha256, &bytes));
        assert_eq!(store.get(&sha256, bytes.len() as u64), Some(bytes));
    }

    #[test]
    fn a_worker_without_an_output_store_refuses_to_claim_saved_tensors() {
        let saved = run_saving(r#"save_tensor("a", tensor([1])); return 0;"#);
        assert!(store_saved_outputs(&saved, None).is_err());
        assert!(store_saved_outputs(&[], None).unwrap().is_empty());
    }

    #[test]
    fn replicas_running_the_same_program_make_identical_claims() {
        let source =
            r#"save_tensor("w", matmul(tensor([[1.0, 2.0]]), tensor([[3.0], [4.0]]))); return 0;"#;
        let dir = tempfile::tempdir().unwrap();
        let store = crate::hcode_cache::ChunkCache::open(
            dir.path(),
            1 << 20,
            std::time::Duration::from_secs(60),
        )
        .unwrap();
        let first = store_saved_outputs(&run_saving(source), Some(&store)).unwrap();
        let second = store_saved_outputs(&run_saving(source), Some(&store)).unwrap();
        assert_eq!(first, second);
    }
    use super::*;
    use chrono::Utc;
    use general_compute_runtime::managed_gpu::{
        ManagedGpuBackendRegistration, ManagedGpuLimits, ManagedGpuRequirement,
        MANAGED_GPU_RUNTIME_VERSION,
    };
    use hivemind_models::TaskStatus;
    use serde_json::Value;
    use tempfile::TempDir;
    use uuid::Uuid;

    include!("hcode_artifact_tests.rs");

    #[test]
    fn failed_production_result_retains_diagnostic_detail() {
        let request = production_request(
            "oci-success",
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "execution-diagnostic-test",
        );
        let error = ExecutionError::BackendUnavailable("runner stderr: permission denied".into());

        let result = failed_general_compute_result_with_error(&request, &error, None);

        assert_eq!(result.error_code.as_deref(), Some("backend_unavailable"));
        assert_eq!(
            result.stderr,
            "general-compute backend unavailable: runner stderr: permission denied"
        );
    }

    #[test]
    fn production_execution_scope_fits_the_oci_container_id_limit() {
        let request = production_request(
            "oci-scope",
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "execution-scope-test",
        );
        let task = test_task_with_source("null");
        let scope = production_execution_scope(&request, &task);

        assert_eq!(scope.len(), 64);
        assert!(scope.starts_with("exec-"));
        assert!(scope[5..].bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn managed_function_v1_executes_without_host_artifact_or_process() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        config.torrent.api_dir = tmp.path().join("api").to_string_lossy().to_string();
        std::fs::create_dir_all(&config.torrent.api_dir).unwrap();
        let mut task = test_task_with_source("{\"items\":[1,2,3]}");
        task.runtime = Some("hcode".into());
        task.task_source = Some(
            "let total = 0; for item in get(input, \"items\") { let total = total + item; } return total;"
                .into(),
        );
        task.max_cpt = 1000;

        let result = run_task(&task, &config).await.unwrap();

        assert!(result.success);
        assert_eq!(result.output.as_deref(), Some("6"));
        assert_eq!(result.exit_code, 0);
        assert!(result.managed_receipt_json.is_some());
        assert!(result.managed_executed_ops > 0);
        assert_eq!(result.managed_output_bytes, 1);
    }

    #[tokio::test]
    async fn retired_runtime_task_is_rejected_before_execution() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        for (runtime, replacement) in [
            ("managed-function-v0", "hcode"),
            ("managed-function-v1", "hcode"),
            ("managed-function-gpu-v1", "hcode-gpu"),
        ] {
            let mut task = test_task_with_source("null");
            task.runtime = Some(runtime.into());

            let error = run_task(&task, &config)
                .await
                .expect_err("retired runtimes must not execute");

            assert_eq!(
                error.to_string(),
                format!("{runtime} has been retired; use {replacement}")
            );
        }
    }

    #[test]
    fn production_sandboxed_dsl_executes_without_general_compute_launcher() {
        let mut task = test_task_with_source("{\"items\":[1,2,3]}");
        task.runtime = Some("production_sandboxed_dsl".into());
        task.task_source = Some(
            "let total = 0; for item in get(input, \"items\") { let total = total + item; } return total;"
                .into(),
        );
        task.max_cpt = 1000;
        task.managed_dsl_backend_id = Some("managed-default".into());
        task.managed_dsl_semantics_manifest_sha256 =
            Some(general_compute_runtime::MANAGED_DSL_SEMANTICS_MANIFEST_SHA256.into());
        let registry = ManagedDslBackendRegistry::new(vec![
            general_compute_runtime::production::ManagedDslBackendRegistration {
                backend_id: "managed-default".into(),
                runtime_version: general_compute_runtime::MANAGED_DSL_RUNTIME_VERSION.into(),
                semantics_manifest_sha256:
                    general_compute_runtime::MANAGED_DSL_SEMANTICS_MANIFEST_SHA256.into(),
                max_usage_units: 1000,
                max_output_bytes: 4096,
            },
        ])
        .unwrap();

        let result =
            execute_managed_dsl_task(&task, Instant::now(), &AtomicBool::new(false), &registry)
                .expect("closed DSL execution should return a task result");

        assert!(result.success);
        assert_eq!(result.output.as_deref(), Some("6"));
        let receipt: Value = serde_json::from_str(result.managed_receipt_json.as_deref().unwrap())
            .expect("DSL receipt should be JSON");
        assert_eq!(receipt["execution_mode"], "production_sandboxed_dsl");
        assert_eq!(receipt["backend_id"], "managed-default");
        assert_eq!(
            receipt["semantics_manifest_sha256"],
            general_compute_runtime::MANAGED_DSL_SEMANTICS_MANIFEST_SHA256
        );
    }

    #[test]
    fn production_sandboxed_dsl_requires_an_operator_backend() {
        let mut task = test_task_with_source("null");
        task.runtime = Some("production_sandboxed_dsl".into());
        task.managed_dsl_backend_id = Some("managed-default".into());
        task.managed_dsl_semantics_manifest_sha256 =
            Some(general_compute_runtime::MANAGED_DSL_SEMANTICS_MANIFEST_SHA256.into());
        let registry = ManagedDslBackendRegistry::new(Vec::new()).unwrap();
        let error =
            execute_managed_dsl_task(&task, Instant::now(), &AtomicBool::new(false), &registry)
                .expect_err("closed DSL must fail closed without operator configuration");
        assert!(error
            .to_string()
            .contains("production_sandboxed_dsl backend is not operator-approved"));
    }

    #[tokio::test]
    async fn managed_function_v1_budget_exhaustion_preserves_partial_usage() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let mut task = test_task_with_source("null");
        task.runtime = Some("hcode".into());
        task.max_cpt = 2;
        task.task_source = Some("return 1 + 2 + 3;".into());

        let result = run_task(&task, &config).await.unwrap();

        assert!(!result.success);
        assert!(result
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("budget_exhausted"));
        assert!(result.managed_executed_ops > 0);
        assert!(result.managed_executed_ops <= task.max_cpt);
        let receipt: Value =
            serde_json::from_str(result.managed_receipt_json.as_deref().unwrap()).unwrap();
        assert_eq!(receipt["runtime"], "hcode");
        assert_eq!(receipt["status"], "failed");
        assert_eq!(receipt["failure_code"], "budget_exhausted");
        assert_eq!(receipt["usage_units"], receipt["executed_ops"]);
        assert!(receipt["usage_units"].as_u64().unwrap() <= task.max_cpt as u64);
    }

    #[tokio::test]
    async fn managed_function_task_keeps_its_usage_budget_while_enforcing_default_call_depth() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let mut source = String::new();
        for depth in 0..64 {
            source.push_str(&format!(
                "fn step_{depth}() {{ return step_{}(); }}\n",
                depth + 1
            ));
        }
        source.push_str("fn step_64() { return 0; }\nreturn step_0();");

        let mut task = test_task_with_source("null");
        task.runtime = Some("hcode".into());
        task.max_cpt = 10_000;
        task.task_source = Some(source);

        let result = run_task(&task, &config).await.unwrap();

        assert!(!result.success);
        assert!(result
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("call_depth_exceeded"));
        assert!(result
            .managed_receipt_json
            .as_deref()
            .unwrap_or_default()
            .contains("call_depth_exceeded"));
    }

    #[tokio::test]
    async fn managed_function_task_rejects_an_oversized_return_value_before_reporting_success() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let mut expression = "\"x\"".to_string();
        for _ in 0..21 {
            expression = format!("double({expression})");
        }

        let mut task = test_task_with_source("null");
        task.runtime = Some("hcode".into());
        task.max_cpt = 10_000;
        task.task_source = Some(format!(
            "fn double(value) {{ return value + value; }} return {expression};"
        ));

        let result = run_task(&task, &config).await.unwrap();

        assert!(!result.success);
        assert!(result
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("value_limit_exceeded"));
        assert!(result
            .managed_receipt_json
            .as_deref()
            .unwrap_or_default()
            .contains("value_limit_exceeded"));
    }

    #[tokio::test]
    async fn unsupported_runtime_returns_error() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let task = test_task_with_source("payload");

        let error = run_task(&task, &config).await.unwrap_err();
        assert!(error.to_string().contains("unsupported runtime"));
    }

    #[tokio::test]
    async fn alpha_without_reference_configuration_returns_typed_backend_unavailable() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let mut request = GeneralComputeRequest {
            execution_id: "execution-1".into(),
            attempt_id: "attempt-1".into(),
            idempotency_key: "idempotency-1".into(),
            request_digest: String::new(),
            runtime_version: general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest: format!("sha256:{}", "a".repeat(64)),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: general_compute_runtime::ArtifactManifest::inline_json(
                "source",
                general_compute_runtime::ArtifactRole::Source,
                b"result = 1",
            ),
            input_artifacts: Vec::new(),
            execution_policy: general_compute_runtime::ExecutionPolicy::default(),
            determinism: general_compute_runtime::DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let mut task = test_task_with_source("null");
        task.runtime = Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());

        let result = run_task(&task, &config).await.unwrap();

        assert!(!result.success);
        let typed: GeneralComputeResult =
            serde_json::from_slice(result.general_compute_result_json.as_deref().unwrap()).unwrap();
        assert_eq!(typed.status, ResultStatus::BackendUnavailable);
        assert_eq!(typed.error_code.as_deref(), Some("backend_unavailable"));
    }

    #[tokio::test]
    async fn production_capability_without_production_configuration_never_uses_reference_executor()
    {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let image = format!("sha256:{}", "a".repeat(64));
        let mut request = GeneralComputeRequest {
            execution_id: "execution-production-routing".into(),
            attempt_id: "attempt-production-routing".into(),
            idempotency_key: "idempotency-production-routing".into(),
            request_digest: String::new(),
            runtime_version: general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest: image.clone(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: general_compute_runtime::ArtifactManifest::inline_json(
                "source",
                general_compute_runtime::ArtifactRole::Source,
                b"result = 1",
            ),
            input_artifacts: Vec::new(),
            execution_policy: general_compute_runtime::ExecutionPolicy::default(),
            determinism: general_compute_runtime::DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let capabilities = general_compute_runtime::CapabilityMatrix::new(vec![
            general_compute_runtime::BackendRegistration {
                backend_id: request.backend_id.clone(),
                execution_mode: BackendExecutionMode::ProductionSandboxedOci,
                guest_image_digest: image.clone(),
                capabilities: vec!["cpu".into()],
                max_threads: 2,
                network_allowed: false,
                filesystem_read_only: true,
                gpu_allowed: false,
            },
        ]);
        let worker = general_compute_runtime::WorkerCapabilities {
            guest_image_digests: vec![image.clone()],
            capabilities: vec!["cpu".into()],
            max_threads: 2,
            gpu_available: false,
        };
        let python_registry = PythonBackendRegistry::new(vec![PythonBackendRegistration {
            backend_id: request.backend_id.clone(),
            executable: python_executable().into(),
            runtime_version: "CPython 3.12.9".into(),
            guest_image_digest: image,
            protocol_version: "general-compute-wire-v1".into(),
            max_output_bytes: 1024,
            execution_mode: BackendExecutionMode::ReferenceDirect,
        }])
        .unwrap();
        let reference = Arc::new(ReferenceBackendExecutor::new(
            capabilities.clone(),
            worker,
            python_registry,
        ));
        let mut task = test_task_with_source("null");
        task.task_id = "production-routing-task".into();
        task.runtime = Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let result = run_task_with_cancel_and_backends(
            &task,
            &config,
            cancel_rx,
            Some(reference),
            None,
            None,
            Some(Arc::new(capabilities)),
        )
        .await
        .unwrap();

        assert!(!result.success);
        let typed: GeneralComputeResult =
            serde_json::from_slice(result.general_compute_result_json.as_deref().unwrap()).unwrap();
        assert_eq!(typed.status, ResultStatus::BackendUnavailable);
        assert_eq!(typed.error_code.as_deref(), Some("backend_unavailable"));
    }

    #[tokio::test]
    async fn production_worker_missing_pinned_bundle_rootfs_fails_closed() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let image = format!("sha256:{}", "b".repeat(64));
        let registration = production_registration(tmp.path().join("production"), &image);
        let backend_id = registration.backend_id.clone();
        let production = Arc::new(ProductionBackendRegistry::new(vec![registration]).unwrap());
        let request = production_request(&backend_id, &image, "execution-production-rootfs");
        let capabilities = production_capabilities(&backend_id, &image);
        let mut task = test_task_with_source("null");
        task.task_id = "production-rootfs-task".into();
        task.runtime = Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let result = run_task_with_cancel_and_backends(
            &task,
            &config,
            cancel_rx,
            None,
            None,
            Some(production),
            Some(Arc::new(capabilities)),
        )
        .await
        .unwrap();

        assert!(!result.success);
        let typed: GeneralComputeResult =
            serde_json::from_slice(result.general_compute_result_json.as_deref().unwrap()).unwrap();
        assert_eq!(typed.status, ResultStatus::BackendUnavailable);
        assert_eq!(typed.error_code.as_deref(), Some("backend_unavailable"));
    }

    #[tokio::test]
    async fn production_worker_missing_pinned_runner_fails_closed() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let image = format!("sha256:{}", "c".repeat(64));
        let root = tmp.path().join("production");
        let registration = production_registration(root.clone(), &image);
        std::fs::create_dir_all(registration.bundle_root.join("rootfs")).unwrap();
        let backend_id = registration.backend_id.clone();
        let production = Arc::new(ProductionBackendRegistry::new(vec![registration]).unwrap());
        let request = production_request(&backend_id, &image, "execution-production-runner");
        let capabilities = production_capabilities(&backend_id, &image);
        let mut task = test_task_with_source("null");
        task.task_id = "production-runner-task".into();
        task.runtime = Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let result = run_task_with_cancel_and_backends(
            &task,
            &config,
            cancel_rx,
            None,
            None,
            Some(production),
            Some(Arc::new(capabilities)),
        )
        .await
        .unwrap();

        assert!(!result.success);
        let typed: GeneralComputeResult =
            serde_json::from_slice(result.general_compute_result_json.as_deref().unwrap()).unwrap();
        assert_eq!(typed.status, ResultStatus::BackendUnavailable);
        assert_eq!(typed.error_code.as_deref(), Some("backend_unavailable"));
    }

    #[tokio::test]
    async fn production_worker_routes_materialized_bundle_to_operator_runner() {
        // This is a process-level routing fixture with an operator-owned fake
        // runner. It proves the Worker materializes and validates the bundle,
        // then consumes the versioned result envelope; it is not a claim that
        // this host has real rootless OCI isolation.
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let image = format!("sha256:{}", "d".repeat(64));
        let root = tmp.path().join("production-success");
        let mut registration = production_registration(root.clone(), &image);
        std::fs::create_dir_all(registration.bundle_root.join("rootfs")).unwrap();
        std::fs::create_dir_all(&registration.runner_state_root).unwrap();
        std::fs::write(
            &registration.seccomp_profile_path,
            test_seccomp_profile_bytes(),
        )
        .unwrap();
        let request = production_request(
            &registration.backend_id,
            &image,
            "execution-production-success",
        );
        let envelope = general_compute_runtime::ProductionResultEnvelope {
            protocol_version: general_compute_runtime::PRODUCTION_RESULT_PROTOCOL_VERSION.into(),
            status: ResultStatus::Completed,
            exit_code: Some(0),
            error_code: None,
            stdout: "operator runner output".into(),
            stderr: String::new(),
            output_artifacts: Vec::new(),
            usage: Default::default(),
            input_sha256: general_compute_runtime::canonical_input_digest(b"result = 1", &[]),
            output_manifest_root: general_compute_runtime::canonical_artifact_root(&[]),
        };
        let result_path = root.join("runner-result.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&result_path, serde_json::to_vec(&envelope).unwrap()).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let runner = root.join("fake-runc.sh");
            let result_literal = result_path.to_string_lossy().replace('\'', "'\\''");
            std::fs::write(&runner, format!("#!/bin/sh\ncat '{result_literal}'\n")).unwrap();
            let mut permissions = std::fs::metadata(&runner).unwrap().permissions();
            permissions.set_mode(0o700);
            std::fs::set_permissions(&runner, permissions).unwrap();
            registration.runner_executable = runner;
            registration.runner_prefix_args = Vec::new();
        }
        #[cfg(windows)]
        {
            let script = root.join("fake-runc.cmd");
            std::fs::write(
                &script,
                format!(
                    "@echo off\r\ntype \"{}\"\r\nexit /b 0\r\n",
                    result_path.display()
                ),
            )
            .unwrap();
            registration.runner_executable =
                std::path::PathBuf::from(std::env::var("ComSpec").unwrap());
            registration.runner_prefix_args =
                vec!["/C".into(), script.to_string_lossy().into_owned()];
        }
        registration.runner_sha256 = general_compute_runtime::sha256_digest(
            &std::fs::read(&registration.runner_executable).unwrap(),
        );

        let production = Arc::new(ProductionBackendRegistry::new(vec![registration]).unwrap());
        let capabilities = production_capabilities(&request.backend_id, &image);
        let mut task = test_task_with_source("null");
        task.task_id = "production-success-task".into();
        task.runtime = Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let result = run_task_with_cancel_and_backends(
            &task,
            &config,
            cancel_rx,
            None,
            None,
            Some(production),
            Some(Arc::new(capabilities)),
        )
        .await
        .unwrap();

        assert!(
            result.success,
            "production runner fixture failed: {:?} {:?}",
            result.error, result.general_compute_result_json
        );
        assert_eq!(result.output.as_deref(), Some("operator runner output"));
        let typed: GeneralComputeResult =
            serde_json::from_slice(result.general_compute_result_json.as_deref().unwrap()).unwrap();
        assert_eq!(typed.status, ResultStatus::Completed);
        assert_eq!(
            typed.input_sha256,
            general_compute_runtime::canonical_input_digest(b"result = 1", &[])
        );
    }

    #[test]
    fn production_result_preserves_terminal_supervisor_status_without_an_envelope() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let image = format!("sha256:{}", "f".repeat(64));
        let request = production_request(
            "python-cpython-312",
            &image,
            "execution-production-result-timeout",
        );
        let run = RunResult {
            status: RunStatus::TimedOut,
            exit_code: None,
            reaped: true,
            stdout: Vec::new(),
            stderr: b"runner stopped after deadline".to_vec(),
            stdout_truncated: false,
            stderr_truncated: false,
        };
        let expected = general_compute_runtime::canonical_input_digest(b"result = 1", &[]);

        let typed = production_result(&request, run, expected, &config, None)
            .expect("a supervisor timeout should become a typed result");
        assert_eq!(typed.status, ResultStatus::TimedOut);
        assert_eq!(typed.error_code.as_deref(), Some("wall_time_exceeded"));
        assert_eq!(typed.exit_code, None);
        assert_eq!(typed.stderr, "runner stopped after deadline");
    }

    #[test]
    fn production_result_rejects_a_digest_not_bound_to_materialized_source_bytes() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let image = format!("sha256:{}", "f".repeat(64));
        let request = production_request(
            "python-cpython-312",
            &image,
            "execution-production-result-digest",
        );
        let output = general_compute_runtime::ArtifactManifest::inline_json(
            "stdout",
            general_compute_runtime::ArtifactRole::Output,
            b"ok",
        );
        let envelope = general_compute_runtime::ProductionResultEnvelope {
            protocol_version: general_compute_runtime::PRODUCTION_RESULT_PROTOCOL_VERSION.into(),
            status: ResultStatus::Completed,
            exit_code: Some(0),
            error_code: None,
            stdout: "ok".into(),
            stderr: String::new(),
            output_artifacts: vec![output.clone()],
            usage: Default::default(),
            input_sha256: general_compute_runtime::sha256_digest(&[]),
            output_manifest_root: general_compute_runtime::canonical_artifact_root(&[output]),
        };
        let run = RunResult {
            status: RunStatus::Completed,
            exit_code: Some(0),
            reaped: true,
            stdout: serde_json::to_vec(&envelope).unwrap(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        };
        let expected = general_compute_runtime::canonical_input_digest(b"result = 1", &[]);

        let error = production_result(&request, run, expected, &config, None)
            .expect_err("a runner digest that omits the source bytes must fail closed");
        assert!(error.to_string().contains("input digest"));
    }

    #[tokio::test]
    async fn alpha_worker_executes_with_an_operator_provided_cas_store() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let image = format!("sha256:{}", "a".repeat(64));
        let source_bytes = b"result = input['value'] + 1";
        let input_bytes = br#"{"value":4}"#;

        fn cas_manifest(
            artifact_id: &str,
            role: general_compute_runtime::ArtifactRole,
            bytes: &[u8],
        ) -> (general_compute_runtime::ArtifactManifest, Vec<Vec<u8>>) {
            let split = bytes.len() / 2;
            let chunks = vec![bytes[..split].to_vec(), bytes[split..].to_vec()];
            let manifest = general_compute_runtime::ArtifactManifest {
                artifact_id: artifact_id.into(),
                role,
                size_bytes: bytes.len() as u64,
                mime_type: "text/plain".into(),
                sha256: general_compute_runtime::sha256_digest(bytes),
                chunks: chunks
                    .iter()
                    .enumerate()
                    .map(|(index, chunk)| general_compute_runtime::ArtifactChunk {
                        offset: if index == 0 { 0 } else { split as u64 },
                        size_bytes: chunk.len() as u64,
                        sha256: general_compute_runtime::sha256_digest(chunk),
                    })
                    .collect(),
                inline_bytes: None,
            };
            (manifest, chunks)
        }

        let (source, source_chunks) = cas_manifest(
            "worker-cas-source",
            general_compute_runtime::ArtifactRole::Source,
            source_bytes,
        );
        let (input, input_chunks) = cas_manifest(
            "worker-cas-input",
            general_compute_runtime::ArtifactRole::Input,
            input_bytes,
        );
        let mut request = GeneralComputeRequest {
            execution_id: "execution-cas".into(),
            attempt_id: "attempt-cas".into(),
            idempotency_key: "idempotency-cas".into(),
            request_digest: String::new(),
            runtime_version: general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest: image.clone(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: source,
            input_artifacts: vec![input],
            execution_policy: general_compute_runtime::ExecutionPolicy::default(),
            determinism: general_compute_runtime::DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();

        let capabilities = general_compute_runtime::CapabilityMatrix::new(vec![
            general_compute_runtime::BackendRegistration {
                backend_id: request.backend_id.clone(),
                execution_mode:
                    general_compute_runtime::sandbox::BackendExecutionMode::ReferenceDirect,
                guest_image_digest: image.clone(),
                capabilities: vec!["cpu".into()],
                max_threads: 2,
                network_allowed: false,
                filesystem_read_only: true,
                gpu_allowed: false,
            },
        ]);
        let worker = general_compute_runtime::WorkerCapabilities {
            guest_image_digests: vec![image.clone()],
            capabilities: vec!["cpu".into()],
            max_threads: 2,
            gpu_available: false,
        };
        let python_registry = PythonBackendRegistry::new(vec![PythonBackendRegistration {
            backend_id: request.backend_id.clone(),
            executable: python_executable().into(),
            runtime_version: "CPython 3.12.9".into(),
            guest_image_digest: image,
            protocol_version: "general-compute-wire-v1".into(),
            max_output_bytes: 1024,
            execution_mode: general_compute_runtime::sandbox::BackendExecutionMode::ReferenceDirect,
        }])
        .unwrap();
        let reference = Arc::new(ReferenceBackendExecutor::new(
            capabilities,
            worker,
            python_registry,
        ));
        let cas_root = TempDir::new().unwrap();
        let store = general_compute_runtime::artifact::CasChunkStore::new(cas_root.path()).unwrap();
        for (artifact, chunks) in [
            (&request.source_artifact, source_chunks),
            (&request.input_artifacts[0], input_chunks),
        ] {
            for (manifest_chunk, bytes) in artifact.chunks.iter().zip(chunks) {
                store
                    .put_chunk(&manifest_chunk.sha256, &bytes)
                    .expect("verified chunk should be stored");
            }
        }

        let mut task = test_task_with_source("null");
        task.task_id = "worker-cas-task".into();
        task.runtime = Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let result = run_task_with_cancel_and_reference_and_cas(
            &task,
            &config,
            cancel_rx,
            Some(reference),
            Some(Arc::new(store)),
        )
        .await
        .unwrap();

        assert!(result.success);
        assert_eq!(result.output.as_deref(), Some("5"));
        assert!(result.general_compute_result_json.is_some());
    }

    #[tokio::test]
    async fn managed_gpu_worker_requires_the_dedicated_production_registry() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let (request, _capability, trusted_registration) = managed_gpu_worker_fixture();
        let mut task = test_task_with_source("null");
        task.task_id = "managed-gpu-no-registry".into();
        task.runtime = Some(MANAGED_GPU_RUNTIME_VERSION.into());
        task.managed_gpu_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let result = run_task_with_cancel_and_backends_and_trusted_registration_and_managed_gpu(
            &task,
            &config,
            cancel_rx,
            None,
            None,
            None,
            None,
            None,
            Some(trusted_registration.clone()),
        )
        .await
        .unwrap();

        assert!(!result.success);
        assert!(result.output.is_none());
        assert!(result.general_compute_result_json.is_none());
        let typed: ManagedGpuResult =
            serde_json::from_slice(result.managed_gpu_result_json.as_deref().unwrap()).unwrap();
        assert_eq!(typed.status, ManagedGpuStatus::BackendUnavailable);
        assert_eq!(typed.error_code.as_deref(), Some("backend_unavailable"));
        assert!(typed
            .validate_against(&request, &trusted_registration)
            .is_ok());
    }

    #[test]
    fn managed_gpu_runner_process_exit_contract_keeps_typed_terminal_statuses() {
        let (request, capability, _trusted_registration) = managed_gpu_worker_fixture();
        let cases = [
            (ManagedGpuStatus::Completed, None, true),
            (ManagedGpuStatus::Failed, Some("execution_failed"), false),
            (ManagedGpuStatus::Cancelled, Some("cancelled"), true),
            (ManagedGpuStatus::TimedOut, Some("wall_time_exceeded"), true),
            (
                ManagedGpuStatus::ResourceExhausted,
                Some("resource_exhausted"),
                true,
            ),
            (
                ManagedGpuStatus::BackendUnavailable,
                Some("backend_unavailable"),
                true,
            ),
        ];

        for (status, error_code, valid_on_zero_process_exit) in cases {
            let result = managed_gpu_result(
                &request,
                capability.clone(),
                status,
                error_code,
                if status == ManagedGpuStatus::Completed {
                    "ok".into()
                } else {
                    String::new()
                },
                gpu_usage(
                    &request,
                    0,
                    0,
                    if status == ManagedGpuStatus::Completed {
                        2
                    } else {
                        0
                    },
                ),
            )
            .unwrap();

            assert_eq!(
                managed_gpu_process_result_exit_is_valid(Some(0), &result),
                valid_on_zero_process_exit,
                "unexpected zero-exit compatibility for {status:?}"
            );
            assert!(!managed_gpu_process_result_exit_is_valid(None, &result));
            assert!(!managed_gpu_process_result_exit_is_valid(Some(1), &result));
        }

        let mut completed_without_logical_exit = managed_gpu_result(
            &request,
            capability.clone(),
            ManagedGpuStatus::Completed,
            None,
            "ok".into(),
            gpu_usage(&request, 0, 0, 2),
        )
        .unwrap();
        completed_without_logical_exit.exit_code = None;
        assert!(!managed_gpu_process_result_exit_is_valid(
            Some(0),
            &completed_without_logical_exit
        ));

        let mut unavailable_with_logical_exit = managed_gpu_result(
            &request,
            capability,
            ManagedGpuStatus::BackendUnavailable,
            Some("backend_unavailable"),
            String::new(),
            gpu_usage(&request, 0, 0, 0),
        )
        .unwrap();
        unavailable_with_logical_exit.exit_code = Some(1);
        assert!(!managed_gpu_process_result_exit_is_valid(
            Some(0),
            &unavailable_with_logical_exit
        ));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn managed_gpu_worker_routes_through_the_production_runner_boundary() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path().join("sandbox").to_str().unwrap());
        let image = format!("sha256:{}", "d".repeat(64));
        let (mut request, capability, trusted_registration) =
            managed_gpu_worker_fixture_with_image(&image);
        let root = tmp.path().join("managed-gpu-production");
        let bundle_root = root.join("bundles");
        let runner_state_root = root.join("runner-state");
        let seccomp_profile_path = root.join("seccomp.json");
        std::fs::create_dir_all(bundle_root.join("rootfs")).unwrap();
        std::fs::create_dir_all(&runner_state_root).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&seccomp_profile_path, test_seccomp_profile_bytes()).unwrap();

        let typed_runner_result = managed_gpu_result(
            &request,
            capability.clone(),
            ManagedGpuStatus::Completed,
            None,
            "runner output".into(),
            gpu_usage(&request, 0, 0, "runner output".len() as u64),
        )
        .unwrap();
        let result_path = root.join("runner-result.json");
        std::fs::write(
            &result_path,
            serde_json::to_vec(&typed_runner_result).unwrap(),
        )
        .unwrap();
        let mut registration =
            managed_gpu_production_registration(root.clone(), &request, capability.clone());
        #[cfg(windows)]
        {
            let script = root.join("fake-runc.cmd");
            std::fs::write(
                &script,
                format!(
                    "@echo off\r\ntype \"{}\"\r\nexit /b 0\r\n",
                    result_path.display()
                ),
            )
            .unwrap();
            registration.runner_executable =
                std::path::PathBuf::from(std::env::var("ComSpec").unwrap());
            registration.runner_prefix_args =
                vec!["/C".into(), script.to_string_lossy().into_owned()];
        }
        registration.runner_sha256 = general_compute_runtime::sha256_digest(
            &std::fs::read(&registration.runner_executable).unwrap(),
        );
        let production =
            Arc::new(ManagedGpuProductionBackendRegistry::new(vec![registration]).unwrap());
        request.request_digest = request.canonical_request_digest();
        let mut task = test_task_with_source("null");
        task.task_id = "managed-gpu-production-runner".into();
        task.runtime = Some(MANAGED_GPU_RUNTIME_VERSION.into());
        task.managed_gpu_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let result = run_task_with_cancel_and_backends_and_trusted_registration_and_managed_gpu(
            &task,
            &config,
            cancel_rx,
            None,
            None,
            None,
            Some(production),
            None,
            Some(trusted_registration),
        )
        .await
        .unwrap();

        assert!(
            result.success,
            "managed GPU runner failed: {:?}",
            result.error
        );
        let typed: ManagedGpuResult =
            serde_json::from_slice(result.managed_gpu_result_json.as_deref().unwrap()).unwrap();
        assert_eq!(typed.status, ManagedGpuStatus::Completed);
        assert_eq!(typed.output, "runner output");
        assert!(result.managed_receipt_json.is_none());
        assert!(result.general_compute_result_json.is_none());
    }

    fn managed_gpu_worker_fixture() -> (
        ManagedGpuRequest,
        ManagedGpuCapability,
        TrustedWorkerCapabilityRegistration,
    ) {
        managed_gpu_worker_fixture_with_image(
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
    }

    fn managed_gpu_worker_fixture_with_image(
        image: &str,
    ) -> (
        ManagedGpuRequest,
        ManagedGpuCapability,
        TrustedWorkerCapabilityRegistration,
    ) {
        let requirement =
            ManagedGpuRequirement::new("8.9", "12.4", "550", 8 * 1024 * 1024 * 1024, 1, image)
                .unwrap();
        let capability = ManagedGpuCapability::new(
            "managed-gpu-test-0",
            "8.9",
            "12.4",
            "550",
            16 * 1024 * 1024 * 1024,
            32,
            image,
            0,
            "GPU-0123456789abcdef",
        )
        .unwrap();
        let mut request = ManagedGpuRequest {
            protocol_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_REQUEST_PROTOCOL_VERSION.into(),
            execution_id: "managed-gpu-worker-execution".into(),
            attempt_id: "managed-gpu-worker-attempt".into(),
            idempotency_key: "managed-gpu-worker-idempotency".into(),
            request_digest: String::new(),
            runtime_version: MANAGED_GPU_RUNTIME_VERSION.into(),
            semantics_manifest_sha256:
                general_compute_runtime::managed_gpu::MANAGED_GPU_SEMANTICS_MANIFEST_SHA256.into(),
            operation_registry_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_OPERATION_REGISTRY_VERSION.into(),
            backend_id: "managed-gpu-test-backend".into(),
            guest_image_digest: image.into(),
            source: "return 1".into(),
            input_json: "null".into(),
            gpu_requirement: requirement,
            limits: ManagedGpuLimits::default(),
            reservation_cpt: 10,
            billing_version: general_compute_runtime::managed_gpu::MANAGED_GPU_BILLING_VERSION
                .into(),
            cost_model_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_COST_MODEL_VERSION.into(),
            settlement_basis: general_compute_runtime::managed_gpu::MANAGED_GPU_SETTLEMENT_BASIS
                .into(),
        };
        request.request_digest = request.canonical_request_digest();
        let trusted_registration = TrustedWorkerCapabilityRegistration {
            worker: general_compute_runtime::WorkerCapabilities {
                guest_image_digests: vec![image.into()],
                capabilities: vec![MANAGED_GPU_RUNTIME_VERSION.into()],
                max_threads: 4,
                gpu_available: true,
            },
            gpu_capabilities: Vec::new(),
            managed_gpu_backends: vec![ManagedGpuBackendRegistration {
                backend_id: request.backend_id.clone(),
                runtime_version: MANAGED_GPU_RUNTIME_VERSION.into(),
                semantics_manifest_sha256:
                    general_compute_runtime::managed_gpu::MANAGED_GPU_SEMANTICS_MANIFEST_SHA256
                        .into(),
                operation_registry_version:
                    general_compute_runtime::managed_gpu::MANAGED_GPU_OPERATION_REGISTRY_VERSION
                        .into(),
                guest_image_digest: image.into(),
                billing_version: general_compute_runtime::managed_gpu::MANAGED_GPU_BILLING_VERSION
                    .into(),
                cost_model_version:
                    general_compute_runtime::managed_gpu::MANAGED_GPU_COST_MODEL_VERSION.into(),
                reservation_cpt: request.reservation_cpt,
                max_source_bytes: 256 * 1024,
                max_input_bytes: 16 * 1024 * 1024,
                max_output_bytes: 16 * 1024 * 1024,
                max_operations: 1_000_000,
                max_gpu_time_ms: 120_000,
                capabilities: vec![capability.clone()],
            }],
            backends: Vec::new(),
        };
        (request, capability, trusted_registration)
    }

    #[cfg(windows)]
    fn managed_gpu_production_registration(
        root: std::path::PathBuf,
        request: &ManagedGpuRequest,
        capability: ManagedGpuCapability,
    ) -> general_compute_runtime::production::ManagedGpuProductionBackendConfig {
        general_compute_runtime::production::ManagedGpuProductionBackendConfig {
            backend_id: request.backend_id.clone(),
            guest_image_digest: request.guest_image_digest.clone(),
            bundle_root: root.join("bundles"),
            artifact_root: root.join("artifacts"),
            runner_executable: root.join("runner.exe"),
            runner_state_root: root.join("runner-state"),
            seccomp_profile_path: root.join("seccomp.json"),
            runner_prefix_args: Vec::new(),
            runner_sha256: format!("sha256:{}", "0".repeat(64)),
            entrypoint: vec!["/usr/local/bin/managed-gpu-runner".into()],
            policy: general_compute_runtime::sandbox::LinuxSandboxPolicy {
                oci_privilege: general_compute_runtime::sandbox::OciPrivilegeMode::Rootless,
                namespaces: vec![
                    general_compute_runtime::sandbox::LinuxNamespace::User,
                    general_compute_runtime::sandbox::LinuxNamespace::Pid,
                    general_compute_runtime::sandbox::LinuxNamespace::Mount,
                    general_compute_runtime::sandbox::LinuxNamespace::Network,
                ],
                cgroup: general_compute_runtime::sandbox::CgroupPolicy::V2,
                seccomp: general_compute_runtime::sandbox::SeccompPolicy::DefaultDeny {
                    profile_sha256: general_compute_runtime::sha256_digest(
                        test_seccomp_profile_bytes(),
                    ),
                },
                privilege_escalation:
                    general_compute_runtime::sandbox::PrivilegeEscalationPolicy::NoNewPrivileges,
                root_filesystem: general_compute_runtime::sandbox::RootFilesystemPolicy::ReadOnly,
                network: general_compute_runtime::sandbox::SandboxNetworkPolicy::DenyAll,
                mounts: vec![
                    general_compute_runtime::sandbox::SandboxMount::ReadOnlyArtifact {
                        artifact_id: "source".into(),
                        destination: "/work/source".into(),
                    },
                    general_compute_runtime::sandbox::SandboxMount::ReadOnlyArtifact {
                        artifact_id: "input".into(),
                        destination: "/work/input".into(),
                    },
                    general_compute_runtime::sandbox::SandboxMount::ReadOnlyArtifact {
                        artifact_id: "manifest".into(),
                        destination: "/work/manifest".into(),
                    },
                    general_compute_runtime::sandbox::SandboxMount::ReadOnlyArtifact {
                        artifact_id: "selection".into(),
                        destination: "/work/selection".into(),
                    },
                ],
                devices: Vec::new(),
            },
            gpu_device_mappings: vec![general_compute_runtime::production::GpuDeviceMapping {
                device_id: capability.device_id,
                devices: vec![general_compute_runtime::sandbox::SandboxDevice {
                    path: "/dev/nvidiactl".into(),
                    device_type: general_compute_runtime::sandbox::SandboxDeviceType::Char,
                    major: 195,
                    minor: 255,
                    access: "rw".into(),
                }],
            }],
            max_output_bytes: 16 * 1024 * 1024,
        }
    }

    fn python_executable() -> &'static str {
        if cfg!(windows) {
            "python"
        } else {
            "python3"
        }
    }

    fn test_config(sandbox_dir: &str) -> HivemindConfig {
        let mut config = HivemindConfig::default();
        config.executor.sandbox_dir = sandbox_dir.into();
        config.auth.jwt_secret = "unit-test-jwt-secret".into();
        // Workers only need the platform public key; the default sample key is valid.
        config
    }

    fn production_registration(root: std::path::PathBuf, image: &str) -> ProductionBackendConfig {
        ProductionBackendConfig {
            backend_id: "python-cpython-312".into(),
            guest_image_digest: image.into(),
            bundle_root: root.join("bundles"),
            artifact_root: root.join("artifacts"),
            runner_executable: root.join("runc"),
            runner_state_root: root.join("runner-state"),
            seccomp_profile_path: root.join("seccomp.json"),
            runner_prefix_args: Vec::new(),
            runner_sha256: format!("sha256:{}", "d".repeat(64)),
            entrypoint: vec!["python".into(), "/runtime/runner.py".into()],
            policy: general_compute_runtime::sandbox::LinuxSandboxPolicy {
                oci_privilege: general_compute_runtime::sandbox::OciPrivilegeMode::Rootless,
                namespaces: vec![
                    general_compute_runtime::sandbox::LinuxNamespace::User,
                    general_compute_runtime::sandbox::LinuxNamespace::Pid,
                    general_compute_runtime::sandbox::LinuxNamespace::Mount,
                    general_compute_runtime::sandbox::LinuxNamespace::Network,
                ],
                cgroup: general_compute_runtime::sandbox::CgroupPolicy::V2,
                seccomp: general_compute_runtime::sandbox::SeccompPolicy::DefaultDeny {
                    profile_sha256: general_compute_runtime::sha256_digest(
                        test_seccomp_profile_bytes(),
                    ),
                },
                privilege_escalation:
                    general_compute_runtime::sandbox::PrivilegeEscalationPolicy::NoNewPrivileges,
                root_filesystem: general_compute_runtime::sandbox::RootFilesystemPolicy::ReadOnly,
                network: general_compute_runtime::sandbox::SandboxNetworkPolicy::DenyAll,
                mounts: vec![
                    general_compute_runtime::sandbox::SandboxMount::ReadOnlyArtifact {
                        artifact_id: "source".into(),
                        destination: "/work/source".into(),
                    },
                ],
                devices: Vec::new(),
            },
            gpu_device_mappings: Vec::new(),
            onnx: None,
            max_output_bytes: 1024,
        }
    }

    fn test_seccomp_profile_bytes() -> &'static [u8] {
        br#"{"defaultAction":"SCMP_ACT_ERRNO","syscalls":[{"action":"SCMP_ACT_ALLOW","names":["exit","exit_group"]}]}"#
    }

    fn production_request(
        backend_id: &str,
        image: &str,
        execution_id: &str,
    ) -> GeneralComputeRequest {
        let mut request = GeneralComputeRequest {
            execution_id: execution_id.into(),
            attempt_id: "attempt-production-worker".into(),
            idempotency_key: "idempotency-production-worker".into(),
            request_digest: String::new(),
            runtime_version: general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest: image.into(),
            backend_id: backend_id.into(),
            entrypoint: "main".into(),
            source_artifact: general_compute_runtime::ArtifactManifest::inline_json(
                "source",
                general_compute_runtime::ArtifactRole::Source,
                b"result = 1",
            ),
            input_artifacts: Vec::new(),
            execution_policy: general_compute_runtime::ExecutionPolicy::default(),
            determinism: general_compute_runtime::DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        request
    }

    fn production_capabilities(
        backend_id: &str,
        image: &str,
    ) -> general_compute_runtime::CapabilityMatrix {
        general_compute_runtime::CapabilityMatrix::new(vec![
            general_compute_runtime::BackendRegistration {
                backend_id: backend_id.into(),
                execution_mode: BackendExecutionMode::ProductionSandboxedOci,
                guest_image_digest: image.into(),
                capabilities: vec!["cpu".into()],
                max_threads: 2,
                network_allowed: false,
                filesystem_read_only: true,
                gpu_allowed: false,
            },
        ])
    }

    fn test_task_with_source(source: impl Into<String>) -> Task {
        let now = Utc::now();
        Task {
            id: Uuid::new_v4(),
            task_id: "sandbox-gate-test".into(),
            owner: "requestor".into(),
            worker_id: None,
            worker_ip: None,
            status: TaskStatus::Pending,
            status_message: None,
            output: None,
            result_torrent: None,
            torrent_source: Some(source.into()),
            runtime: None,
            task_source: None,
            general_compute_manifest_json: None,
            managed_gpu_manifest_json: None,
            managed_dsl_backend_id: None,
            managed_dsl_semantics_manifest_sha256: None,
            expected_btih: None,
            cpu_usage: 0.0,
            memory_usage: 0.0,
            gpu_usage: 0.0,
            gpu_memory_usage: 0.0,
            req_cpu_score: 1,
            req_gpu_score: 0,
            req_memory_gb: 1,
            req_gpu_memory_gb: 0,
            req_storage_gb: 1,
            host_count: 1,
            max_cpt: 1,
            billing_settled: false,
            billed_amount: 0,
            managed_executed_ops: 0,
            managed_output_bytes: 0,
            managed_receipt_json: None,
            retry_count: 0,
            max_retries: 3,
            deadline: None,
            deterministic: false,
            side_effects: false,
            priority: 0,
            cpu_time_ms: 0,
            wall_time_ms: 0,
            peak_memory_mb: 0,
            download_bytes: 0,
            cache_hits: 0,
            execution_observation_json: None,
            created_at: now,
            last_update: now,
            completed_at: None,
        }
    }
}

#[cfg(test)]
mod production_registry_tests {
    use super::read_production_backends;

    #[test]
    fn a_missing_registry_turns_production_off_and_a_broken_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backends.json");
        assert!(read_production_backends(&path).unwrap().is_none());

        std::fs::write(&path, "{").unwrap();
        assert!(read_production_backends(&path).is_err());
    }
}
