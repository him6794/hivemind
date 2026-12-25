//! Worker-side runtime admission and routing.
//!
//! The Worker is an untrusted executor.  It may decide whether it can run a
//! request, but it must use the versioned runtime contract and an explicit
//! capability registry rather than inferring a backend from user-provided
//! strings.

use general_compute_runtime::{
    managed_gpu::ManagedGpuRequest, BackendRegistration, CapabilityMatrix, GeneralComputeRequest,
    TrustedWorkerCapabilityRegistration, ValidationError, ValidationErrorCode, WorkerCapabilities,
    GENERAL_COMPUTE_RUNTIME_VERSION,
};
use hivemind_models::WorkerCapabilityReport;
use std::fmt;

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeRoute {
    Legacy,
    ManagedFunctionV1,
    ProductionSandboxedDsl,
    Wasm,
    GeneralComputeV1Alpha1(GeneralComputeRequest),
    ManagedFunctionGpuV1(ManagedGpuRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeAdmissionError {
    ManifestRequired,
    ManifestRuntimeMismatch,
    ManifestMalformed(String),
    ManifestRejected {
        code: ValidationErrorCode,
        message: String,
    },
    UnsupportedRuntime(String),
}

/// Operator setting from the removed native Windows general-compute backend.
const REMOVED_WINDOWS_BACKENDS_ENV: &str = "HIVEMIND_GENERAL_COMPUTE_WINDOWS_BACKENDS";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeAdmissionConfigError {
    InvalidBackends(String),
    InvalidWorkerCapabilities(String),
    InvalidTrustedRegistration(String),
    RemovedWindowsBackends,
}

impl fmt::Display for RuntimeAdmissionConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBackends(message) => {
                write!(
                    formatter,
                    "general-compute backend registry is invalid: {message}"
                )
            }
            Self::InvalidWorkerCapabilities(message) => write!(
                formatter,
                "general-compute worker capabilities are invalid: {message}"
            ),
            Self::InvalidTrustedRegistration(message) => write!(
                formatter,
                "general-compute trusted registration is invalid: {message}"
            ),
            Self::RemovedWindowsBackends => write!(
                formatter,
                "HIVEMIND_GENERAL_COMPUTE_WINDOWS_BACKENDS is no longer supported: the native Windows general-compute backend was removed; unset it to start this worker"
            ),
        }
    }
}

impl std::error::Error for RuntimeAdmissionConfigError {}

impl std::fmt::Display for RuntimeAdmissionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManifestRequired => {
                formatter.write_str("typed runtime request manifest is required")
            }
            Self::ManifestRuntimeMismatch => {
                formatter.write_str("request manifest does not match the selected runtime")
            }
            Self::ManifestMalformed(message) => {
                write!(
                    formatter,
                    "typed runtime request manifest is malformed: {message}"
                )
            }
            Self::ManifestRejected { code, message } => {
                write!(
                    formatter,
                    "typed runtime request was rejected ({code:?}): {message}"
                )
            }
            Self::UnsupportedRuntime(runtime) if runtime == "managed-function-v0" => {
                formatter.write_str("managed-function-v0 has been retired; use hcode")
            }
            Self::UnsupportedRuntime(runtime) if runtime == "managed-function-v1" => {
                formatter.write_str("managed-function-v1 has been retired; use hcode")
            }
            Self::UnsupportedRuntime(runtime) if runtime == "managed-function-gpu-v1" => {
                formatter.write_str("managed-function-gpu-v1 has been retired; use hcode-gpu")
            }
            Self::UnsupportedRuntime(_) => formatter.write_str("unsupported task runtime"),
        }
    }
}

impl std::error::Error for RuntimeAdmissionError {}

#[derive(Debug, Clone)]
pub struct WorkerRuntimeAdmission {
    registry: CapabilityMatrix,
    worker: WorkerCapabilities,
    trusted_registration: TrustedWorkerCapabilityRegistration,
}

impl Default for WorkerRuntimeAdmission {
    fn default() -> Self {
        Self {
            registry: CapabilityMatrix::default(),
            worker: WorkerCapabilities {
                guest_image_digests: Vec::new(),
                capabilities: Vec::new(),
                max_threads: 0,
                gpu_available: false,
            },
            trusted_registration: TrustedWorkerCapabilityRegistration {
                worker: WorkerCapabilities {
                    guest_image_digests: Vec::new(),
                    capabilities: Vec::new(),
                    max_threads: 0,
                    gpu_available: false,
                },
                gpu_capabilities: Vec::new(),
                managed_gpu_backends: Vec::new(),
                backends: Vec::new(),
            },
        }
    }
}

impl WorkerRuntimeAdmission {
    #[must_use]
    pub fn new(registry: CapabilityMatrix, worker: WorkerCapabilities) -> Self {
        Self {
            trusted_registration: TrustedWorkerCapabilityRegistration {
                worker: worker.clone(),
                gpu_capabilities: Vec::new(),
                managed_gpu_backends: Vec::new(),
                backends: registry.backends.clone(),
            },
            registry,
            worker,
        }
    }

    /// Build admission from the complete operator-owned registration. The
    /// registration is the only source of typed GPU identities; a worker's
    /// boolean `gpu_available` claim is not upgraded into a capability row.
    #[must_use]
    pub fn new_with_trusted_registration(
        trusted_registration: TrustedWorkerCapabilityRegistration,
    ) -> Self {
        let registry = CapabilityMatrix::new(trusted_registration.backends.clone());
        let worker = trusted_registration.worker.clone();
        Self {
            registry,
            worker,
            trusted_registration,
        }
    }

    #[must_use]
    pub fn capability_matrix(&self) -> CapabilityMatrix {
        self.registry.clone()
    }

    #[must_use]
    pub fn worker_capabilities(&self) -> WorkerCapabilities {
        self.worker.clone()
    }

    #[must_use]
    pub fn trusted_registration(&self) -> TrustedWorkerCapabilityRegistration {
        self.trusted_registration.clone()
    }

    /// Public admission advertises only the bounded closed-DSL capability.
    /// Typed GPU/image/backend identities remain operator-owned private data.
    #[must_use]
    pub fn public_capability_report(&self) -> WorkerCapabilityReport {
        WorkerCapabilityReport::public_managed_dsl()
    }

    /// Select the concrete operator-approved device for a request. Typed GPU
    /// requests fail closed when the registration has no compatible identity.
    pub fn select_gpu_for_request(
        &self,
        request: &GeneralComputeRequest,
    ) -> Result<Option<general_compute_runtime::gpu::GpuSelection>, ValidationError> {
        self.trusted_registration.select_gpu_for_request(request)
    }

    /// Return whether the operator supplied an explicit typed admission or
    /// Windows backend override. Package provisioning must never replace that
    /// private deployment configuration.
    #[must_use]
    pub fn has_explicit_operator_admission_environment() -> bool {
        [
            "HIVEMIND_GENERAL_COMPUTE_TRUSTED_REGISTRATION",
            "HIVEMIND_GENERAL_COMPUTE_BACKENDS",
            "HIVEMIND_GENERAL_COMPUTE_WORKER_CAPABILITIES",
        ]
        .iter()
        .any(|name| {
            std::env::var(name)
                .ok()
                .is_some_and(|value| !value.trim().is_empty())
        })
    }

    /// Load an operator-owned capability registry.  An absent registry keeps
    /// the alpha runtime disabled; malformed configuration fails closed at
    /// worker startup instead of silently widening admission.
    pub fn from_environment() -> Result<Self, RuntimeAdmissionConfigError> {
        // The removed backend setting must stop startup instead of silently changing
        // the capabilities this worker advertises.
        if std::env::var(REMOVED_WINDOWS_BACKENDS_ENV).is_ok_and(|value| !value.trim().is_empty()) {
            return Err(RuntimeAdmissionConfigError::RemovedWindowsBackends);
        }
        if let Ok(trusted) = std::env::var("HIVEMIND_GENERAL_COMPUTE_TRUSTED_REGISTRATION") {
            if !trusted.trim().is_empty() {
                let registration = serde_json::from_str::<TrustedWorkerCapabilityRegistration>(
                    &trusted,
                )
                .map_err(|error| {
                    RuntimeAdmissionConfigError::InvalidTrustedRegistration(error.to_string())
                })?;
                return Ok(Self::new_with_trusted_registration(registration));
            }
        }
        let backends = std::env::var("HIVEMIND_GENERAL_COMPUTE_BACKENDS").unwrap_or_default();
        let worker =
            std::env::var("HIVEMIND_GENERAL_COMPUTE_WORKER_CAPABILITIES").unwrap_or_default();
        if backends.trim().is_empty() && worker.trim().is_empty() {
            return Ok(Self::default());
        }
        if backends.trim().is_empty() || worker.trim().is_empty() {
            return Err(RuntimeAdmissionConfigError::InvalidBackends(
                "backend registry and worker capabilities must be configured together".into(),
            ));
        }
        let backends = serde_json::from_str::<Vec<BackendRegistration>>(&backends)
            .map_err(|error| RuntimeAdmissionConfigError::InvalidBackends(error.to_string()))?;
        let worker = serde_json::from_str::<WorkerCapabilities>(&worker).map_err(|error| {
            RuntimeAdmissionConfigError::InvalidWorkerCapabilities(error.to_string())
        })?;
        Ok(Self::new(CapabilityMatrix::new(backends), worker))
    }

    pub fn admit(
        &self,
        runtime: &str,
        manifest_json: &[u8],
    ) -> Result<RuntimeRoute, RuntimeAdmissionError> {
        self.admit_with_manifests(runtime, manifest_json, &[])
    }

    /// Admit a typed runtime using its route-specific manifest channel. The
    /// channels are deliberately separate so a general-compute envelope cannot
    /// be reinterpreted as managed GPU-v1 (or vice versa).
    pub fn admit_with_manifests(
        &self,
        runtime: &str,
        general_compute_manifest_json: &[u8],
        managed_gpu_manifest_json: &[u8],
    ) -> Result<RuntimeRoute, RuntimeAdmissionError> {
        let runtime = runtime.trim();
        if !general_compute_manifest_json.is_empty() && !managed_gpu_manifest_json.is_empty() {
            return Err(RuntimeAdmissionError::ManifestRuntimeMismatch);
        }
        match runtime {
            "" => {
                if !general_compute_manifest_json.is_empty()
                    || !managed_gpu_manifest_json.is_empty()
                {
                    return Err(RuntimeAdmissionError::ManifestRuntimeMismatch);
                }
                Ok(RuntimeRoute::Legacy)
            }
            "managed-function-v0" | "managed-function-v1" | "managed-function-gpu-v1" => {
                Err(RuntimeAdmissionError::UnsupportedRuntime(runtime.into()))
            }
            "hcode" => {
                if !general_compute_manifest_json.is_empty()
                    || !managed_gpu_manifest_json.is_empty()
                {
                    return Err(RuntimeAdmissionError::ManifestRuntimeMismatch);
                }
                Ok(RuntimeRoute::ManagedFunctionV1)
            }
            "production_sandboxed_dsl" => {
                if !general_compute_manifest_json.is_empty()
                    || !managed_gpu_manifest_json.is_empty()
                {
                    return Err(RuntimeAdmissionError::ManifestRuntimeMismatch);
                }
                Ok(RuntimeRoute::ProductionSandboxedDsl)
            }
            hivemind_wasm_runtime::RUNTIME => {
                if !general_compute_manifest_json.is_empty()
                    || !managed_gpu_manifest_json.is_empty()
                {
                    return Err(RuntimeAdmissionError::ManifestRuntimeMismatch);
                }
                Ok(RuntimeRoute::Wasm)
            }
            GENERAL_COMPUTE_RUNTIME_VERSION => {
                if general_compute_manifest_json.is_empty() {
                    return Err(RuntimeAdmissionError::ManifestRequired);
                }
                if !managed_gpu_manifest_json.is_empty() {
                    return Err(RuntimeAdmissionError::ManifestRuntimeMismatch);
                }
                let request =
                    serde_json::from_slice::<GeneralComputeRequest>(general_compute_manifest_json)
                        .map_err(|error| {
                            RuntimeAdmissionError::ManifestMalformed(error.to_string())
                        })?;
                self.registry
                    .validate_request(&request, &self.worker)
                    .map_err(rejected)?;
                self.trusted_registration
                    .select_gpu_for_request(&request)
                    .map_err(rejected)?;
                Ok(RuntimeRoute::GeneralComputeV1Alpha1(request))
            }
            general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION => {
                if managed_gpu_manifest_json.is_empty() {
                    return Err(RuntimeAdmissionError::ManifestRequired);
                }
                if !general_compute_manifest_json.is_empty() {
                    return Err(RuntimeAdmissionError::ManifestRuntimeMismatch);
                }
                let request =
                    serde_json::from_slice::<ManagedGpuRequest>(managed_gpu_manifest_json)
                        .map_err(|error| {
                            RuntimeAdmissionError::ManifestMalformed(error.to_string())
                        })?;
                request.validate().map_err(rejected)?;
                self.trusted_registration
                    .select_managed_gpu_for_request(&request)
                    .map_err(rejected)?;
                Ok(RuntimeRoute::ManagedFunctionGpuV1(request))
            }
            other => {
                if !general_compute_manifest_json.is_empty()
                    || !managed_gpu_manifest_json.is_empty()
                {
                    return Err(RuntimeAdmissionError::ManifestRuntimeMismatch);
                }
                Err(RuntimeAdmissionError::UnsupportedRuntime(other.into()))
            }
        }
    }
}

fn rejected(error: ValidationError) -> RuntimeAdmissionError {
    RuntimeAdmissionError::ManifestRejected {
        code: error.code,
        message: error.message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_windows_backend_setting_fails_closed() {
        // Restore the caller environment before asserting. The worker test suite runs
        // with one test thread, so no other test reads this variable concurrently.
        let previous = std::env::var_os(REMOVED_WINDOWS_BACKENDS_ENV);
        std::env::set_var(
            REMOVED_WINDOWS_BACKENDS_ENV,
            "operator-windows-backends.json",
        );
        let result = WorkerRuntimeAdmission::from_environment();
        match previous {
            Some(value) => std::env::set_var(REMOVED_WINDOWS_BACKENDS_ENV, value),
            None => std::env::remove_var(REMOVED_WINDOWS_BACKENDS_ENV),
        }
        assert!(matches!(
            result,
            Err(RuntimeAdmissionConfigError::RemovedWindowsBackends)
        ));
    }
}
