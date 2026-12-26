//! Versioned contracts for the `general-compute-v1alpha1` runtime.
//!
//! This crate deliberately owns data contracts only.  It has no dependency on
//! the Hivemind database or scheduler, so a worker supervisor and the trusted
//! control plane can share the same validation and serialization rules.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub mod artifact;
pub mod backend;
pub mod cp_python;
pub mod differential;
pub mod execution;
pub mod gpu;
pub mod gpu_tensor;
pub mod hcode_artifacts;
pub mod managed_budget;
pub mod managed_gpu;
pub mod monte_carlo;
pub mod numeric;
pub mod ode;
pub mod onnx;
pub mod onnx_hcode;
pub mod onnx_import;
pub mod production;
pub mod reference;
pub mod rng;
pub mod sandbox;
pub mod sparse_numeric;
pub mod statistics;
pub mod supervisor;
pub mod tensor;
pub mod transport;

pub const GENERAL_COMPUTE_RUNTIME_VERSION: &str = "general-compute-v1alpha1";
/// Frozen runtime identity used by the operator-registered production DSL
/// route. This v0 identity must not be silently upgraded.
pub const MANAGED_DSL_RUNTIME_VERSION: &str = "managed-function-v0";
/// Canonical v0 managed DSL semantics binding.
pub const MANAGED_DSL_SEMANTICS_MANIFEST_SHA256: &str =
    "sha256:d61a8134f665100855402d7455cfcf3b3e701a79ad43e0039f4ad6c5f05bafef";
/// Runtime identity for the built-in usage-settled managed DSL route.
pub const MANAGED_DSL_V1_RUNTIME_VERSION: &str = "hcode";
/// Canonical v1 managed DSL semantics binding.
pub const MANAGED_DSL_V1_SEMANTICS_MANIFEST_SHA256: &str =
    "sha256:0c31a33e7e7325593a3619f569f15d1b1e5f9cc2b6cd162376de697421ccff02";
pub const MANAGED_DSL_V1_COST_MODEL_VERSION: &str = "hcode-execution-cpt-v1";
/// Managed DSL cost model with no charge for a task that ends without a certificate. The
/// cost vectors and per-replica budgets are the v1 ones. Only the settlement outcome changes.
pub const MANAGED_DSL_V2_COST_MODEL_VERSION: &str = "hcode-execution-cpt-v2";
pub const MAX_CPU_MILLIS: u64 = 24 * 60 * 60 * 1000;
pub const MAX_MEMORY_BYTES: u64 = 1024 * 1024 * 1024 * 1024;
pub const MAX_WALL_TIME_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub const MAX_PROCESSES: u32 = 256;
pub const MAX_THREADS: u32 = 4096;
pub const MAX_SCRATCH_BYTES: u64 = 1024 * 1024 * 1024 * 1024;
pub const MAX_OUTPUT_BYTES: u64 = 1024 * 1024 * 1024;
pub const MAX_ARTIFACT_BYTES: u64 = 1024 * 1024 * 1024;
/// Maximum UTF-8 byte length for an artifact identity persisted by Nodepool.
pub const MAX_ARTIFACT_ID_BYTES: usize = 255;
pub const MAX_PROTOCOL_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const PRODUCTION_RESULT_PROTOCOL_VERSION: &str = "general-compute-result-v1";
/// Versioned framing used to bind a production result to the exact source and
/// input bytes mounted into its OCI bundle.
pub const GENERAL_COMPUTE_INPUT_DIGEST_PROTOCOL_VERSION: &str = "general-compute-input-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolError {
    PayloadTooLarge,
    Truncated,
    InvalidJson,
}

pub fn encode_frame<T: Serialize>(
    value: &T,
    max_payload_bytes: usize,
) -> Result<Vec<u8>, ProtocolError> {
    let payload = serde_json::to_vec(value).map_err(|_| ProtocolError::InvalidJson)?;
    if payload.len() > max_payload_bytes {
        return Err(ProtocolError::PayloadTooLarge);
    }
    let payload_len = u32::try_from(payload.len()).map_err(|_| ProtocolError::PayloadTooLarge)?;

    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&payload_len.to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

pub fn decode_frame<T: for<'de> Deserialize<'de>>(
    input: &[u8],
    max_payload_bytes: usize,
) -> Result<(T, usize), ProtocolError> {
    if input.len() < 4 {
        return Err(ProtocolError::Truncated);
    }

    let mut length_bytes = [0u8; 4];
    length_bytes.copy_from_slice(&input[..4]);
    let payload_len = u32::from_be_bytes(length_bytes) as usize;
    if payload_len > max_payload_bytes {
        return Err(ProtocolError::PayloadTooLarge);
    }
    let frame_len = 4usize
        .checked_add(payload_len)
        .ok_or(ProtocolError::PayloadTooLarge)?;
    if input.len() < frame_len {
        return Err(ProtocolError::Truncated);
    }

    let value =
        serde_json::from_slice(&input[4..frame_len]).map_err(|_| ProtocolError::InvalidJson)?;
    Ok((value, frame_len))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralComputeRequest {
    pub execution_id: String,
    pub attempt_id: String,
    pub idempotency_key: String,
    pub request_digest: String,
    pub runtime_version: String,
    pub guest_image_digest: String,
    pub backend_id: String,
    pub entrypoint: String,
    pub source_artifact: ArtifactManifest,
    pub input_artifacts: Vec<ArtifactManifest>,
    pub execution_policy: ExecutionPolicy,
    pub determinism: DeterminismPolicy,
    pub billing_version: String,
    pub cost_model_version: String,
}

impl GeneralComputeRequest {
    /// Return the canonical digest of this request, excluding the digest field itself.
    ///
    /// The field order is fixed by `CanonicalRequest`, so every verifier hashes the
    /// same bytes without relying on a map serializer's ordering.
    ///
    /// # Panics
    ///
    /// Panics only if the canonical request representation cannot be
    /// serialized, which indicates a programming error rather than invalid
    /// task input.
    #[must_use]
    pub fn canonical_request_digest(&self) -> String {
        let canonical = CanonicalRequest::from(self);
        let bytes =
            serde_json::to_vec(&canonical).expect("canonical request serialization is infallible");
        sha256_digest(&bytes)
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        for (name, value) in [
            ("execution id", &self.execution_id),
            ("attempt id", &self.attempt_id),
            ("idempotency key", &self.idempotency_key),
        ] {
            if value.trim().is_empty() {
                return Err(ValidationError::new(
                    ValidationErrorCode::RequestInvalid,
                    format!("{name} must not be empty"),
                ));
            }
        }
        if !is_sha256_digest(&self.request_digest) {
            return Err(ValidationError::new(
                ValidationErrorCode::RequestDigestInvalid,
                "request digest must be a sha256 digest",
            ));
        }
        if self.request_digest != self.canonical_request_digest() {
            return Err(ValidationError::new(
                ValidationErrorCode::RequestDigestMismatch,
                "request digest does not match the canonical request",
            ));
        }
        if self.runtime_version != GENERAL_COMPUTE_RUNTIME_VERSION {
            return Err(ValidationError::new(
                ValidationErrorCode::RuntimeVersionMismatch,
                "unsupported general-compute runtime version",
            ));
        }
        if self.backend_id.trim().is_empty()
            || self.entrypoint.trim().is_empty()
            || !is_sha256_digest(&self.guest_image_digest)
        {
            return Err(ValidationError::new(
                ValidationErrorCode::RequestInvalid,
                "runtime, backend, entrypoint, and guest image digest are required",
            ));
        }

        self.execution_policy.validate()?;
        if !self.execution_policy.filesystem_read_only {
            return Err(ValidationError::new(
                ValidationErrorCode::FilesystemPolicyViolation,
                "general-compute requests require a read-only host filesystem",
            ));
        }

        let mut artifact_ids = std::collections::BTreeSet::new();
        if !artifact_ids.insert(self.source_artifact.artifact_id.as_str()) {
            return Err(ValidationError::new(
                ValidationErrorCode::ArtifactInvalid,
                "artifact ids must be unique",
            ));
        }
        if self.source_artifact.role != ArtifactRole::Source {
            return Err(ValidationError::new(
                ValidationErrorCode::ArtifactInvalid,
                "source artifact has the wrong role",
            ));
        }
        if let Err(message) = self.source_artifact.validate() {
            return Err(ValidationError::new(
                ValidationErrorCode::ArtifactInvalid,
                message,
            ));
        }
        for artifact in &self.input_artifacts {
            if !artifact_ids.insert(artifact.artifact_id.as_str()) {
                return Err(ValidationError::new(
                    ValidationErrorCode::ArtifactInvalid,
                    "artifact ids must be unique",
                ));
            }
            if artifact.role != ArtifactRole::Input {
                return Err(ValidationError::new(
                    ValidationErrorCode::ArtifactInvalid,
                    "input artifact has the wrong role",
                ));
            }
            if let Err(message) = artifact.validate() {
                return Err(ValidationError::new(
                    ValidationErrorCode::ArtifactInvalid,
                    message,
                ));
            }
        }

        if self.billing_version.trim().is_empty() || self.cost_model_version.trim().is_empty() {
            return Err(ValidationError::new(
                ValidationErrorCode::RequestInvalid,
                "billing and cost model versions are required",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralComputeResult {
    pub execution_id: String,
    pub attempt_id: String,
    pub idempotency_key: String,
    pub request_digest: String,
    pub status: ResultStatus,
    pub exit_code: Option<i32>,
    pub error_code: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub output_artifacts: Vec<ArtifactManifest>,
    pub usage: UsageClaim,
    pub runtime_version: String,
    pub backend_id: String,
    pub guest_image_digest: String,
    pub input_sha256: String,
    pub determinism: DeterminismPolicy,
    pub capability_summary: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_selection: Option<gpu::GpuSelection>,
    pub output_manifest_root: String,
    pub evidence: EvidenceEnvelope,
}

/// Versioned stdout envelope emitted by an operator-approved production
/// runner. Raw stdout is never treated as a successful result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductionResultEnvelope {
    pub protocol_version: String,
    pub status: ResultStatus,
    pub exit_code: Option<i32>,
    pub error_code: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub output_artifacts: Vec<ArtifactManifest>,
    pub usage: UsageClaim,
    pub input_sha256: String,
    pub output_manifest_root: String,
}

impl ProductionResultEnvelope {
    pub fn validate_for(&self, request: &GeneralComputeRequest) -> Result<(), ValidationError> {
        let expected = canonical_input_digest_for_request(request)?;
        self.validate_for_with_input_digest(request, &expected)
    }

    /// Validate a production result against bytes that the Worker actually
    /// materialized below its operator-owned artifact root.  The runner's
    /// claimed digest is not accepted merely because it has the right shape.
    pub fn validate_for_with_input_digest(
        &self,
        request: &GeneralComputeRequest,
        expected_input_sha256: &str,
    ) -> Result<(), ValidationError> {
        if self.protocol_version != PRODUCTION_RESULT_PROTOCOL_VERSION {
            return Err(ValidationError::new(
                ValidationErrorCode::ResultBindingMismatch,
                "production result protocol version is unsupported",
            ));
        }
        if self.output_manifest_root != canonical_artifact_root(&self.output_artifacts) {
            return Err(ValidationError::new(
                ValidationErrorCode::ArtifactRootMismatch,
                "production output manifest root does not match artifacts",
            ));
        }
        if !is_sha256_digest(&self.input_sha256) {
            return Err(ValidationError::new(
                ValidationErrorCode::ArtifactInvalid,
                "production input digest is invalid",
            ));
        }
        if !is_sha256_digest(expected_input_sha256) || self.input_sha256 != expected_input_sha256 {
            return Err(ValidationError::new(
                ValidationErrorCode::ResultBindingMismatch,
                "production input digest does not match materialized execution inputs",
            ));
        }
        for artifact in &self.output_artifacts {
            if artifact.role != ArtifactRole::Output {
                return Err(ValidationError::new(
                    ValidationErrorCode::ArtifactInvalid,
                    "production output artifacts must have the output role",
                ));
            }
            if self.status == ResultStatus::Completed && artifact.inline_bytes.is_none() {
                return Err(ValidationError::new(
                    ValidationErrorCode::ArtifactInvalid,
                    "completed production output artifacts must include inline bytes",
                ));
            }
            artifact.validate().map_err(|message| {
                ValidationError::new(ValidationErrorCode::ArtifactInvalid, message)
            })?;
        }
        let output_bytes = self
            .output_artifacts
            .iter()
            .try_fold(0u64, |total, artifact| {
                total.checked_add(artifact.size_bytes)
            })
            .ok_or_else(|| {
                ValidationError::new(
                    ValidationErrorCode::UsageExceedsPolicy,
                    "production output artifact size overflows",
                )
            })?;
        let input_limit = request
            .input_artifacts
            .iter()
            .try_fold(0u64, |total, artifact| {
                total.checked_add(artifact.size_bytes)
            })
            .ok_or_else(|| {
                ValidationError::new(
                    ValidationErrorCode::UsageExceedsPolicy,
                    "production input artifact size overflows",
                )
            })?;
        if output_bytes > request.execution_policy.output_bytes
            || self.usage.cpu_time_ms > request.execution_policy.cpu_millis
            || self.usage.wall_time_ms > request.execution_policy.wall_time_ms
            || self.usage.peak_memory_bytes > request.execution_policy.memory_bytes
            || self.usage.output_bytes > request.execution_policy.output_bytes
            || self.usage.input_bytes > input_limit
        {
            return Err(ValidationError::new(
                ValidationErrorCode::UsageExceedsPolicy,
                "production usage claim exceeds the request policy",
            ));
        }
        let result = GeneralComputeResult {
            execution_id: request.execution_id.clone(),
            attempt_id: request.attempt_id.clone(),
            idempotency_key: request.idempotency_key.clone(),
            request_digest: request.request_digest.clone(),
            status: self.status,
            exit_code: self.exit_code,
            error_code: self.error_code.clone(),
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
            output_artifacts: self.output_artifacts.clone(),
            usage: self.usage.clone(),
            runtime_version: request.runtime_version.clone(),
            backend_id: request.backend_id.clone(),
            guest_image_digest: request.guest_image_digest.clone(),
            input_sha256: self.input_sha256.clone(),
            determinism: request.determinism.clone(),
            capability_summary: Vec::new(),
            gpu_selection: None,
            output_manifest_root: self.output_manifest_root.clone(),
            evidence: EvidenceEnvelope::default(),
        };
        result.validate_status()
    }

    pub fn into_result(
        self,
        request: &GeneralComputeRequest,
    ) -> Result<GeneralComputeResult, ValidationError> {
        let expected = canonical_input_digest_for_request(request)?;
        self.into_result_with_input_digest(request, &expected)
    }

    pub fn into_result_with_input_digest(
        self,
        request: &GeneralComputeRequest,
        expected_input_sha256: &str,
    ) -> Result<GeneralComputeResult, ValidationError> {
        self.validate_for_with_input_digest(request, expected_input_sha256)?;
        Ok(GeneralComputeResult {
            execution_id: request.execution_id.clone(),
            attempt_id: request.attempt_id.clone(),
            idempotency_key: request.idempotency_key.clone(),
            request_digest: request.request_digest.clone(),
            status: self.status,
            exit_code: self.exit_code,
            error_code: self.error_code,
            stdout: self.stdout,
            stderr: self.stderr,
            output_artifacts: self.output_artifacts,
            usage: self.usage,
            runtime_version: request.runtime_version.clone(),
            backend_id: request.backend_id.clone(),
            guest_image_digest: request.guest_image_digest.clone(),
            input_sha256: self.input_sha256,
            determinism: request.determinism.clone(),
            capability_summary: Vec::new(),
            gpu_selection: None,
            output_manifest_root: self.output_manifest_root,
            evidence: EvidenceEnvelope::default(),
        })
    }
}

impl GeneralComputeResult {
    /// Validate that a result belongs to exactly one validated request and backend.
    pub fn validate_against(
        &self,
        request: &GeneralComputeRequest,
        registry: &CapabilityMatrix,
    ) -> Result<(), ValidationError> {
        request.validate()?;
        self.validate_gpu_selection(request)?;
        if self.execution_id != request.execution_id
            || self.attempt_id != request.attempt_id
            || self.idempotency_key != request.idempotency_key
            || self.request_digest != request.request_digest
        {
            return Err(ValidationError::new(
                ValidationErrorCode::ResultBindingMismatch,
                "result identity does not match the request",
            ));
        }
        if self.runtime_version != request.runtime_version
            || self.backend_id != request.backend_id
            || self.guest_image_digest != request.guest_image_digest
            || self.determinism != request.determinism
        {
            return Err(ValidationError::new(
                ValidationErrorCode::ResultBindingMismatch,
                "result runtime binding does not match the request",
            ));
        }
        let Some(backend) = registry
            .backends
            .iter()
            .find(|backend| backend.backend_id == self.backend_id)
        else {
            return Err(ValidationError::new(
                ValidationErrorCode::BackendUnavailable,
                "result backend is not registered",
            ));
        };
        if backend.guest_image_digest != self.guest_image_digest {
            return Err(ValidationError::new(
                ValidationErrorCode::GuestImageMismatch,
                "result guest image is not registered for its backend",
            ));
        }
        self.validate_status()?;
        self.evidence.validate_worker_claim()?;

        for artifact in &self.output_artifacts {
            if artifact.role != ArtifactRole::Output {
                return Err(ValidationError::new(
                    ValidationErrorCode::ArtifactInvalid,
                    "result output artifacts must have the output role",
                ));
            }
            if self.status == ResultStatus::Completed && artifact.inline_bytes.is_none() {
                return Err(ValidationError::new(
                    ValidationErrorCode::ArtifactInvalid,
                    "completed results must include inline output bytes",
                ));
            }
            artifact.validate().map_err(|message| {
                ValidationError::new(ValidationErrorCode::ArtifactInvalid, message)
            })?;
        }
        if self.output_manifest_root != canonical_artifact_root(&self.output_artifacts) {
            return Err(ValidationError::new(
                ValidationErrorCode::ArtifactRootMismatch,
                "result output manifest root does not match its artifacts",
            ));
        }

        let output_artifact_bytes = self
            .output_artifacts
            .iter()
            .try_fold(0u64, |total, artifact| {
                total.checked_add(artifact.size_bytes)
            })
            .ok_or_else(|| {
                ValidationError::new(
                    ValidationErrorCode::UsageExceedsPolicy,
                    "output artifact size overflows",
                )
            })?;
        if output_artifact_bytes > request.execution_policy.output_bytes
            || self.usage.cpu_time_ms > request.execution_policy.cpu_millis
            || self.usage.wall_time_ms > request.execution_policy.wall_time_ms
            || self.usage.peak_memory_bytes > request.execution_policy.memory_bytes
            || self.usage.output_bytes > request.execution_policy.output_bytes
            || self.usage.input_bytes
                > request
                    .input_artifacts
                    .iter()
                    .try_fold(0u64, |total, artifact| {
                        total.checked_add(artifact.size_bytes)
                    })
                    .ok_or_else(|| {
                        ValidationError::new(
                            ValidationErrorCode::UsageExceedsPolicy,
                            "input artifact size overflows",
                        )
                    })?
            || (!request.execution_policy.gpu_required
                && (self.usage.gpu_time_ms != 0 || self.usage.gpu_memory_bytes != 0))
        {
            return Err(ValidationError::new(
                ValidationErrorCode::UsageExceedsPolicy,
                "result usage claim exceeds the request policy",
            ));
        }
        Ok(())
    }

    /// Validate the typed GPU identity claimed by a result against the
    /// request. Nodepool must additionally compare a concrete GPU selection
    /// with its operator-owned registration before treating it as trusted.
    ///
    /// # Panics
    ///
    /// Panics if called with a request that fails its own validation while
    /// claiming a required GPU; callers should pass admitted requests.
    pub fn validate_gpu_selection(
        &self,
        request: &GeneralComputeRequest,
    ) -> Result<(), ValidationError> {
        request.validate()?;
        match (
            request.execution_policy.gpu_required,
            self.gpu_selection.as_ref(),
        ) {
            (false, None) => Ok(()),
            (false, Some(_)) => Err(ValidationError::new(
                ValidationErrorCode::GpuUnavailable,
                "CPU request must not claim a GPU selection",
            )),
            (true, None) => Err(ValidationError::new(
                ValidationErrorCode::GpuUnavailable,
                "GPU request result is missing a selected device or explicit fallback",
            )),
            (true, Some(gpu::GpuSelection::CpuFallback { .. })) => {
                if request
                    .execution_policy
                    .gpu_requirement
                    .as_ref()
                    .is_some_and(|requirement| requirement.allow_cpu_fallback)
                {
                    Ok(())
                } else {
                    Err(ValidationError::new(
                        ValidationErrorCode::GpuUnavailable,
                        "GPU result CPU fallback was not allowed by the request",
                    ))
                }
            }
            (true, Some(gpu::GpuSelection::Gpu(capability))) => {
                capability.validate().map_err(|error| {
                    ValidationError::new(
                        ValidationErrorCode::GpuUnavailable,
                        format!("result GPU capability is invalid: {error}"),
                    )
                })?;
                let requirement = request
                    .execution_policy
                    .gpu_requirement
                    .as_ref()
                    .expect("validated GPU request must carry a typed requirement");
                if capability.vendor != requirement.vendor
                    || capability.compute_capability != requirement.compute_capability
                    || capability.runtime != requirement.runtime
                    || capability.driver_abi != requirement.driver_abi
                    || capability.vram_bytes < requirement.min_vram_bytes
                    || capability.max_streams < requirement.min_streams
                    || capability.image_digest != requirement.image_digest
                {
                    return Err(ValidationError::new(
                        ValidationErrorCode::GpuUnavailable,
                        "result GPU identity does not satisfy the request requirement",
                    ));
                }
                Ok(())
            }
        }
    }

    fn validate_status(&self) -> Result<(), ValidationError> {
        let valid = match self.status {
            ResultStatus::Completed => self.exit_code == Some(0) && self.error_code.is_none(),
            ResultStatus::Failed => {
                self.exit_code != Some(0)
                    && self
                        .error_code
                        .as_deref()
                        .is_some_and(|code| !code.trim().is_empty())
            }
            ResultStatus::Cancelled
            | ResultStatus::TimedOut
            | ResultStatus::ResourceExhausted
            | ResultStatus::BackendUnavailable => {
                self.exit_code.is_none()
                    && self
                        .error_code
                        .as_deref()
                        .is_some_and(|code| !code.trim().is_empty())
            }
        };
        if valid {
            Ok(())
        } else {
            Err(ValidationError::new(
                ValidationErrorCode::ResultStatusInvalid,
                "result status and exit/error code combination is invalid",
            ))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceLevel {
    Unverified,
    Replicated,
    TeeAttested,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceEnvelope {
    pub level: EvidenceLevel,
    pub payload_sha256: Option<String>,
}

impl Default for EvidenceEnvelope {
    fn default() -> Self {
        Self {
            level: EvidenceLevel::Unverified,
            payload_sha256: None,
        }
    }
}

impl EvidenceEnvelope {
    fn validate_worker_claim(&self) -> Result<(), ValidationError> {
        if self.level != EvidenceLevel::Unverified {
            return Err(ValidationError::new(
                ValidationErrorCode::EvidenceInvalid,
                "worker results may only claim unverified evidence",
            ));
        }
        if self
            .payload_sha256
            .as_deref()
            .is_some_and(|digest| !is_sha256_digest(digest))
        {
            return Err(ValidationError::new(
                ValidationErrorCode::EvidenceInvalid,
                "evidence payload digest must be a sha256 digest",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultStatus {
    Completed,
    Failed,
    Cancelled,
    TimedOut,
    ResourceExhausted,
    BackendUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPolicy {
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub wall_time_ms: u64,
    pub max_processes: u32,
    pub max_threads: u32,
    pub scratch_bytes: u64,
    pub output_bytes: u64,
    pub network_allowed: bool,
    pub filesystem_read_only: bool,
    pub gpu_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_requirement: Option<gpu::GpuRequirement>,
    pub cancellation_deadline_ms: Option<u64>,
}

impl ExecutionPolicy {
    fn validate(&self) -> Result<(), ValidationError> {
        let finite_and_positive = [
            (self.cpu_millis, MAX_CPU_MILLIS, "cpu quota"),
            (self.memory_bytes, MAX_MEMORY_BYTES, "memory limit"),
            (self.wall_time_ms, MAX_WALL_TIME_MS, "wall-time limit"),
            (self.scratch_bytes, MAX_SCRATCH_BYTES, "scratch limit"),
            (self.output_bytes, MAX_OUTPUT_BYTES, "output limit"),
        ];
        if finite_and_positive
            .iter()
            .any(|(value, maximum, _)| *value == 0 || *value > *maximum)
        {
            return Err(ValidationError::new(
                ValidationErrorCode::PolicyInvalid,
                "execution quotas must be finite, positive, and within the runtime limits",
            ));
        }
        if self.max_processes == 0
            || self.max_processes > MAX_PROCESSES
            || self.max_threads == 0
            || self.max_threads > MAX_THREADS
        {
            return Err(ValidationError::new(
                ValidationErrorCode::PolicyInvalid,
                "process and thread limits must be finite and within the runtime limits",
            ));
        }
        if self
            .cancellation_deadline_ms
            .is_some_and(|deadline| deadline == 0 || deadline > self.wall_time_ms)
        {
            return Err(ValidationError::new(
                ValidationErrorCode::PolicyInvalid,
                "cancellation deadline must be positive and no later than wall time",
            ));
        }
        match (self.gpu_required, self.gpu_requirement.as_ref()) {
            (true, Some(requirement)) => requirement.validate().map_err(|error| {
                ValidationError::new(
                    ValidationErrorCode::PolicyInvalid,
                    format!("GPU requirement is invalid: {error}"),
                )
            })?,
            (true, None) => {
                return Err(ValidationError::new(
                    ValidationErrorCode::PolicyInvalid,
                    "gpu_required requires a typed GPU requirement",
                ));
            }
            (false, Some(_)) => {
                return Err(ValidationError::new(
                    ValidationErrorCode::PolicyInvalid,
                    "typed GPU requirement requires gpu_required",
                ));
            }
            (false, None) => {}
        }
        Ok(())
    }
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        Self {
            cpu_millis: 60_000,
            memory_bytes: 512 * 1024 * 1024,
            wall_time_ms: 120_000,
            max_processes: 1,
            max_threads: 1,
            scratch_bytes: 256 * 1024 * 1024,
            output_bytes: 16 * 1024 * 1024,
            network_allowed: false,
            filesystem_read_only: true,
            gpu_required: false,
            gpu_requirement: None,
            cancellation_deadline_ms: Some(5_000),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeterminismPolicy {
    pub seed: Option<u64>,
    pub thread_count: u32,
    pub cpu_feature_set: String,
    pub reproducibility: Reproducibility,
}

impl Default for DeterminismPolicy {
    fn default() -> Self {
        Self {
            seed: Some(0),
            thread_count: 1,
            cpu_feature_set: "baseline".into(),
            reproducibility: Reproducibility::Reproducible,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reproducibility {
    Reproducible,
    BestEffort,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UsageClaim {
    pub cpu_time_ms: u64,
    pub wall_time_ms: u64,
    pub peak_memory_bytes: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub gpu_time_ms: u64,
    pub gpu_memory_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactRole {
    Source,
    Input,
    Output,
    Stderr,
    Stdout,
    Checkpoint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationErrorCode {
    RequestInvalid,
    RequestDigestInvalid,
    RequestDigestMismatch,
    RequestBindingMismatch,
    ResultBindingMismatch,
    ResultStatusInvalid,
    UsageExceedsPolicy,
    ArtifactRootMismatch,
    EvidenceInvalid,
    RuntimeVersionMismatch,
    PolicyInvalid,
    FilesystemPolicyViolation,
    ArtifactInvalid,
    BackendUnavailable,
    GuestImageMismatch,
    NetworkDenied,
    GpuUnavailable,
    CapabilityMissing,
    ThreadLimitExceeded,
}

#[derive(Debug, Serialize)]
struct CanonicalRequest<'a> {
    execution_id: &'a str,
    attempt_id: &'a str,
    idempotency_key: &'a str,
    runtime_version: &'a str,
    guest_image_digest: &'a str,
    backend_id: &'a str,
    entrypoint: &'a str,
    source_artifact: &'a ArtifactManifest,
    input_artifacts: &'a [ArtifactManifest],
    execution_policy: &'a ExecutionPolicy,
    determinism: &'a DeterminismPolicy,
    billing_version: &'a str,
    cost_model_version: &'a str,
}

impl<'a> From<&'a GeneralComputeRequest> for CanonicalRequest<'a> {
    fn from(request: &'a GeneralComputeRequest) -> Self {
        Self {
            execution_id: &request.execution_id,
            attempt_id: &request.attempt_id,
            idempotency_key: &request.idempotency_key,
            runtime_version: &request.runtime_version,
            guest_image_digest: &request.guest_image_digest,
            backend_id: &request.backend_id,
            entrypoint: &request.entrypoint,
            source_artifact: &request.source_artifact,
            input_artifacts: &request.input_artifacts,
            execution_policy: &request.execution_policy,
            determinism: &request.determinism,
            billing_version: &request.billing_version,
            cost_model_version: &request.cost_model_version,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationError {
    pub code: ValidationErrorCode,
    pub message: String,
}

impl ValidationError {
    fn new(code: ValidationErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendRegistration {
    pub backend_id: String,
    pub execution_mode: sandbox::BackendExecutionMode,
    pub guest_image_digest: String,
    pub capabilities: Vec<String>,
    pub max_threads: u32,
    pub network_allowed: bool,
    pub filesystem_read_only: bool,
    pub gpu_allowed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerCapabilities {
    pub guest_image_digests: Vec<String>,
    pub capabilities: Vec<String>,
    pub max_threads: u32,
    pub gpu_available: bool,
}

/// Operator-approved general-compute registration for one worker.  This is
/// intentionally distinct from a worker's self-reported registration RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedWorkerCapabilityRegistration {
    pub worker: WorkerCapabilities,
    /// Operator-approved device identities.  This is separate from the
    /// worker's boolean self-report so admission can fail closed on a typed
    /// vendor/runtime/driver/image mismatch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_capabilities: Vec<gpu::GpuCapability>,
    /// Operator-approved registrations for the independent managed GPU DSL.
    /// Legacy general-compute registrations omit this field and therefore do
    /// not enable the managed GPU route.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managed_gpu_backends: Vec<managed_gpu::ManagedGpuBackendRegistration>,
    pub backends: Vec<BackendRegistration>,
}

impl TrustedWorkerCapabilityRegistration {
    /// Validate the operator-owned GPU snapshot and select a deterministic
    /// device for a request.  The worker's boolean `gpu_available` claim is
    /// never sufficient for a typed GPU request.
    ///
    /// # Panics
    ///
    /// Panics if called with a request that fails its own validation while
    /// claiming a required GPU; callers should pass admitted requests.
    pub fn select_gpu_for_request(
        &self,
        request: &GeneralComputeRequest,
    ) -> Result<Option<gpu::GpuSelection>, ValidationError> {
        request.validate()?;
        for capability in &self.gpu_capabilities {
            capability.validate().map_err(|error| {
                ValidationError::new(
                    ValidationErrorCode::GpuUnavailable,
                    format!("trusted GPU capability is invalid: {error}"),
                )
            })?;
        }
        if !request.execution_policy.gpu_required {
            return Ok(None);
        }
        let requirement = request
            .execution_policy
            .gpu_requirement
            .as_ref()
            .expect("validated GPU request must carry a typed requirement");
        gpu::negotiate_gpu(requirement, &self.gpu_capabilities)
            .map(Some)
            .map_err(|error| {
                ValidationError::new(
                    ValidationErrorCode::GpuUnavailable,
                    format!("trusted GPU selection failed: {error}"),
                )
            })
    }

    /// Select a concrete operator-approved CUDA device for the independent
    /// managed GPU-v1 route. This path never returns a CPU fallback and also
    /// requires the stable UUID/ordinal binding needed by the Worker backend.
    pub fn select_managed_gpu_for_request(
        &self,
        request: &managed_gpu::ManagedGpuRequest,
    ) -> Result<managed_gpu::ManagedGpuCapability, ValidationError> {
        managed_gpu::select_trusted_gpu(self, request)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CapabilityMatrix {
    pub backends: Vec<BackendRegistration>,
}

impl CapabilityMatrix {
    #[must_use]
    pub fn new(backends: Vec<BackendRegistration>) -> Self {
        Self { backends }
    }

    pub fn validate_request(
        &self,
        request: &GeneralComputeRequest,
        worker: &WorkerCapabilities,
    ) -> Result<(), ValidationError> {
        request.validate()?;

        let Some(backend) = self
            .backends
            .iter()
            .find(|backend| backend.backend_id == request.backend_id)
        else {
            return Err(ValidationError::new(
                ValidationErrorCode::BackendUnavailable,
                "requested backend is not registered",
            ));
        };

        if backend.guest_image_digest != request.guest_image_digest
            || !worker
                .guest_image_digests
                .iter()
                .any(|digest| digest == &request.guest_image_digest)
        {
            return Err(ValidationError::new(
                ValidationErrorCode::GuestImageMismatch,
                "requested guest image is not registered for this backend and worker",
            ));
        }
        if request.execution_policy.network_allowed && !backend.network_allowed {
            return Err(ValidationError::new(
                ValidationErrorCode::NetworkDenied,
                "backend registration denies network access",
            ));
        }
        if request.execution_policy.gpu_required && (!backend.gpu_allowed || !worker.gpu_available)
        {
            return Err(ValidationError::new(
                ValidationErrorCode::GpuUnavailable,
                "requested GPU capability is unavailable",
            ));
        }
        if request.execution_policy.max_threads > backend.max_threads
            || request.execution_policy.max_threads > worker.max_threads
        {
            return Err(ValidationError::new(
                ValidationErrorCode::ThreadLimitExceeded,
                "requested thread limit exceeds registered capability",
            ));
        }
        for capability in &backend.capabilities {
            if !worker
                .capabilities
                .iter()
                .any(|available| available == capability)
            {
                return Err(ValidationError::new(
                    ValidationErrorCode::CapabilityMissing,
                    format!("worker does not provide capability {capability}"),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactChunk {
    pub offset: u64,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRange {
    pub offset: u64,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactManifest {
    pub artifact_id: String,
    pub role: ArtifactRole,
    pub size_bytes: u64,
    pub mime_type: String,
    pub sha256: String,
    pub chunks: Vec<ArtifactChunk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_bytes: Option<Vec<u8>>,
}

/// Validate the single path component used to identify an artifact. Artifact
/// ids are materialized below an operator-owned root, so separators, rooted
/// paths, drive prefixes, and traversal components are never valid ids.
pub fn validate_artifact_id(value: &str) -> Result<(), String> {
    if value.len() > MAX_ARTIFACT_ID_BYTES {
        return Err("artifact id exceeds the byte limit".into());
    }
    if value.trim().is_empty()
        || value == "."
        || value == ".."
        || value.chars().any(|character| {
            !character.is_ascii_alphanumeric() && !matches!(character, '-' | '_' | '.')
        })
    {
        return Err("artifact id must be a safe single path component".into());
    }
    Ok(())
}

impl ArtifactManifest {
    pub fn inline_json(artifact_id: impl Into<String>, role: ArtifactRole, bytes: &[u8]) -> Self {
        Self {
            artifact_id: artifact_id.into(),
            role,
            size_bytes: bytes.len() as u64,
            mime_type: "application/json".into(),
            sha256: sha256_digest(bytes),
            chunks: Vec::new(),
            inline_bytes: Some(bytes.to_vec()),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_artifact_id(&self.artifact_id)?;
        if self.size_bytes > MAX_ARTIFACT_BYTES {
            return Err("artifact size exceeds the runtime limit".into());
        }

        if let Some(bytes) = &self.inline_bytes {
            if self.size_bytes != bytes.len() as u64 {
                return Err("artifact size does not match bytes".into());
            }
            if self.sha256 != sha256_digest(bytes) {
                return Err("artifact checksum does not match bytes".into());
            }
        }

        let mut previous_end = 0u64;
        for chunk in &self.chunks {
            if chunk.size_bytes == 0 {
                return Err("artifact chunk size must be positive".into());
            }
            if chunk.offset != previous_end {
                return Err("artifact chunks do not cover artifact bytes".into());
            }
            let end = chunk
                .offset
                .checked_add(chunk.size_bytes)
                .ok_or_else(|| "artifact chunk range overflows".to_string())?;
            if end > self.size_bytes {
                return Err("artifact chunk exceeds artifact size".into());
            }
            if !is_sha256_digest(&chunk.sha256) {
                return Err("artifact chunk checksum is invalid".into());
            }
            if let Some(bytes) = &self.inline_bytes {
                let start = usize::try_from(chunk.offset)
                    .map_err(|_| "artifact chunk offset does not fit in the host address space")?;
                let end = usize::try_from(end)
                    .map_err(|_| "artifact chunk end does not fit in the host address space")?;
                let chunk_bytes = bytes
                    .get(start..end)
                    .ok_or_else(|| "artifact chunk range is outside inline bytes".to_string())?;
                if chunk.sha256 != sha256_digest(chunk_bytes) {
                    return Err("chunk checksum does not match inline bytes".into());
                }
            }
            previous_end = end;
        }

        if !self.chunks.is_empty() && previous_end != self.size_bytes {
            return Err("artifact chunks do not cover artifact bytes".into());
        }

        if !is_sha256_digest(&self.sha256) {
            return Err("artifact checksum is invalid".into());
        }
        Ok(())
    }

    pub fn validate_range(&self, range: ArtifactRange) -> Result<Vec<ArtifactChunk>, String> {
        self.validate()?;
        if range.size_bytes == 0 {
            return Err("artifact range must be non-empty".into());
        }
        let end = range
            .offset
            .checked_add(range.size_bytes)
            .ok_or_else(|| "artifact range overflows".to_string())?;
        if end > self.size_bytes {
            return Err("artifact range exceeds artifact size".into());
        }
        if self.chunks.is_empty() {
            return Err("artifact range requires chunk-aligned chunks".into());
        }

        let selected: Vec<_> = self
            .chunks
            .iter()
            .filter(|chunk| chunk.offset >= range.offset && chunk.offset + chunk.size_bytes <= end)
            .cloned()
            .collect();
        let selected_end = selected
            .last()
            .map_or(range.offset, |chunk| chunk.offset + chunk.size_bytes);
        if selected.is_empty()
            || selected[0].offset != range.offset
            || selected_end != end
            || selected
                .windows(2)
                .any(|chunks| chunks[0].offset + chunks[0].size_bytes != chunks[1].offset)
        {
            return Err("artifact range must be chunk-aligned".into());
        }
        Ok(selected)
    }

    pub fn missing_chunks(
        &self,
        completed_sha256: &[String],
    ) -> Result<Vec<ArtifactChunk>, String> {
        self.validate()?;
        for digest in completed_sha256 {
            if !is_sha256_digest(digest) {
                return Err("completed chunk checksum is invalid".into());
            }
            if !self.chunks.iter().any(|chunk| &chunk.sha256 == digest) {
                return Err("completed chunk is not present in artifact manifest".into());
            }
        }
        Ok(self
            .chunks
            .iter()
            .filter(|chunk| {
                !completed_sha256
                    .iter()
                    .any(|digest| digest == &chunk.sha256)
            })
            .cloned()
            .collect())
    }
}

#[must_use]
pub fn sha256_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("sha256:{digest:x}")
}

/// Compute the canonical digest for the bytes mounted into a production
/// execution.  Source bytes are framed first, followed by input artifacts in
/// manifest order; length prefixes prevent concatenation ambiguity.
#[must_use]
pub fn canonical_input_digest(source: &[u8], inputs: &[&[u8]]) -> String {
    let mut canonical = Vec::with_capacity(
        GENERAL_COMPUTE_INPUT_DIGEST_PROTOCOL_VERSION.len()
            + std::mem::size_of::<u64>()
            + source.len()
            + std::mem::size_of::<u64>()
            + inputs
                .iter()
                .map(|input| std::mem::size_of::<u64>() + input.len())
                .sum::<usize>(),
    );
    canonical.extend_from_slice(GENERAL_COMPUTE_INPUT_DIGEST_PROTOCOL_VERSION.as_bytes());
    canonical.push(0);
    append_input_frame(&mut canonical, source);
    canonical.extend_from_slice(&(inputs.len() as u64).to_be_bytes());
    for input in inputs {
        append_input_frame(&mut canonical, input);
    }
    sha256_digest(&canonical)
}

fn append_input_frame(canonical: &mut Vec<u8>, bytes: &[u8]) {
    canonical.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    canonical.extend_from_slice(bytes);
}

fn canonical_input_digest_for_request(
    request: &GeneralComputeRequest,
) -> Result<String, ValidationError> {
    let source = request
        .source_artifact
        .inline_bytes
        .as_deref()
        .ok_or_else(|| {
            ValidationError::new(
                ValidationErrorCode::ArtifactInvalid,
                "production input digest requires materialized source bytes",
            )
        })?;
    let mut inputs = Vec::with_capacity(request.input_artifacts.len());
    for artifact in &request.input_artifacts {
        inputs.push(artifact.inline_bytes.as_deref().ok_or_else(|| {
            ValidationError::new(
                ValidationErrorCode::ArtifactInvalid,
                "production input digest requires materialized input bytes",
            )
        })?);
    }
    Ok(canonical_input_digest(source, &inputs))
}

///
/// # Panics
///
/// Panics only if a canonical artifact manifest cannot be serialized, which
/// indicates a programming error rather than invalid task input.
pub fn canonical_artifact_root(artifacts: &[ArtifactManifest]) -> String {
    let canonical: Vec<_> = artifacts
        .iter()
        .map(CanonicalArtifactManifest::from)
        .collect();
    let bytes =
        serde_json::to_vec(&canonical).expect("artifact manifest serialization is infallible");
    sha256_digest(&bytes)
}

#[derive(Debug, Serialize)]
struct CanonicalArtifactManifest<'a> {
    artifact_id: &'a str,
    role: ArtifactRole,
    size_bytes: u64,
    mime_type: &'a str,
    sha256: &'a str,
    chunks: &'a [ArtifactChunk],
}

impl<'a> From<&'a ArtifactManifest> for CanonicalArtifactManifest<'a> {
    fn from(artifact: &'a ArtifactManifest) -> Self {
        Self {
            artifact_id: &artifact.artifact_id,
            role: artifact.role,
            size_bytes: artifact.size_bytes,
            mime_type: &artifact.mime_type,
            sha256: &artifact.sha256,
            chunks: &artifact.chunks,
        }
    }
}

fn is_sha256_digest(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}
