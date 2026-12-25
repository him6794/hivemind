use prost::Message;
use sha2::{Digest, Sha256};

tonic::include_proto!("nodepool");

/// Return the consensus result representation used for quorum identity.
///
/// Usage and operation counts are worker-reported diagnostics, not deterministic
/// execution output, so they must not split otherwise matching results into
/// separate quorum groups.
pub fn canonical_managed_consensus_result(
    result: &ManagedConsensusResult,
) -> ManagedConsensusResult {
    let mut canonical = result.clone();
    canonical.usage_units = 0;
    canonical.executed_ops = 0;
    canonical
}

pub fn managed_consensus_result_digest(result: &ManagedConsensusResult) -> String {
    let canonical = canonical_managed_consensus_result(result);
    format!(
        "sha256:{}",
        hex::encode(Sha256::digest(canonical.encode_to_vec()))
    )
}

/// Maximum UTF-8 byte length accepted for any task identifier at an admission boundary.
pub const TASK_ID_MAX_BYTES: usize = 255;

/// Maximum byte length accepted for `managed-function-v0` source code.
pub const MANAGED_TASK_SOURCE_MAX_BYTES: usize = 64 * 1024;

/// Maximum byte length accepted for `managed-function-v0` JSON input.
pub const MANAGED_JSON_INPUT_MAX_BYTES: usize = 1024 * 1024;

/// Maximum byte length accepted for a general-compute-v1alpha1 request manifest.
pub const GENERAL_COMPUTE_MANIFEST_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Maximum serialized size accepted for a general-compute-v1alpha1 result envelope.
pub const GENERAL_COMPUTE_RESULT_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Maximum raw payload accepted in one general-compute chunk transfer.
pub const GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Maximum encoded message size for the dedicated general-compute chunk RPCs.
/// This is intentionally larger than one raw chunk and is not used for the
/// existing ExecuteTask RPC contract.
pub const GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES: usize =
    GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES + 64 * 1024;

/// Maximum encoded size accepted for one transfer-lease authority request.
pub const GENERAL_COMPUTE_TRANSFER_LEASE_RPC_MESSAGE_MAX_BYTES: usize = 16 * 1024;

/// Maximum byte length accepted for a hcode-gpu request manifest.
/// The manifest carries bounded source and JSON input, so it is intentionally
/// separate from the general-compute artifact manifest cap.
pub const MANAGED_GPU_MANIFEST_MAX_BYTES: usize = 20 * 1024 * 1024;

/// Maximum serialized size accepted for a hcode-gpu result.
pub const MANAGED_GPU_RESULT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Maximum byte length accepted for a Nodepool-issued Worker execution JWT in an
/// authority request.
pub const WORKER_EXECUTION_TOKEN_MAX_BYTES: usize = 8 * 1024;

/// Maximum byte length of task, Worker, execution, attempt, or idempotency
/// identity fields. This matches the persistent control-plane identifiers.
pub const GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES: usize = 255;

/// Maximum byte length accepted for an hcode artifact execution token in a
/// chunk request. Execution tokens are Nodepool-signed JWTs well under this
/// cap; the bound rejects unbounded identity fields before authorization.
pub const HCODE_ARTIFACT_EXECUTION_TOKEN_MAX_BYTES: usize = 16 * 1024;

pub const OBSERVATION_PROTOCOL_VERSION: u32 = 1;
pub const OBSERVATION_ENVELOPE_MAX_BYTES: usize = 64 * 1024;

fn validate_observation_json(version: u32, payload: &str) -> Result<&str, &'static str> {
    if version != OBSERVATION_PROTOCOL_VERSION {
        return Err("unsupported observation envelope version");
    }
    if payload.is_empty() || payload.len() > OBSERVATION_ENVELOPE_MAX_BYTES {
        return Err("observation envelope payload is empty or too large");
    }
    Ok(payload)
}

pub fn validate_hardware_benchmark_envelope(
    envelope: &HardwareBenchmarkReport,
) -> Result<&str, &'static str> {
    validate_observation_json(envelope.protocol_version, &envelope.report_json)
}

pub fn validate_resource_observation_envelope(
    envelope: &ResourceObservation,
) -> Result<&str, &'static str> {
    validate_observation_json(envelope.protocol_version, &envelope.observation_json)
}

pub fn validate_execution_observation_envelope(
    envelope: &ExecutionObservation,
) -> Result<&str, &'static str> {
    validate_observation_json(envelope.protocol_version, &envelope.observation_json)
}

/// Maximum signed admission budget accepted for `managed-function-v0` execution.
/// This cap is frozen as part of the v0 contract.
pub const MANAGED_BUDGET_MAX_USAGE_UNITS: i64 = 1_000_000;

/// v1 has no fixed work-count ceiling. The protobuf field is signed, so this
/// is only its representable positive boundary; Nodepool still checks every
/// task-level hold and replica multiplication with checked arithmetic.
pub const MANAGED_V1_BUDGET_MAX_USAGE_UNITS: i64 = i64::MAX;

/// Maximum status/output byte length accepted in a Worker execution response.
pub const WORKER_STATUS_MESSAGE_MAX_BYTES: usize = 1024 * 1024;

/// Maximum legacy managed-receipt byte length accepted in a Worker execution response.
pub const LEGACY_MANAGED_RECEIPT_MAX_BYTES: usize = 64 * 1024;

/// Maximum serialized size accepted for one managed consensus result.
pub const MANAGED_CONSENSUS_RESULT_MAX_BYTES: usize = 256 * 1024;

/// Maximum serialized size accepted for one Nodepool-derived consensus certificate.
pub const MANAGED_CONSENSUS_CERTIFICATE_MAX_BYTES: usize = 128 * 1024;

/// Validate the additional identity fields used by a managed consensus request.
/// Legacy requests keep version zero and are intentionally accepted by this
/// helper so the existing managed/general-compute/GPU paths remain compatible.
pub fn validate_managed_consensus_request(
    request: &ExecuteTaskRequest,
) -> Result<(), &'static str> {
    if request.consensus_protocol_version == 0 {
        return Ok(());
    }
    if request.consensus_protocol_version != 1 {
        return Err("unsupported managed consensus protocol version");
    }
    if !matches!(
        request.runtime.as_str(),
        "managed-function-v0" | "hcode" | "production_sandboxed_dsl" | "wasm-wasi-v1"
    ) {
        return Err("managed consensus is only supported for managed DSL runtimes");
    }
    for (field, value) in [
        ("task_id", request.task_id.as_str()),
        ("execution_id", request.execution_id.as_str()),
        ("attempt_id", request.attempt_id.as_str()),
        ("idempotency_key", request.idempotency_key.as_str()),
        ("request_digest", request.request_digest.as_str()),
        ("consensus_round_id", request.consensus_round_id.as_str()),
        ("replica_id", request.replica_id.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err("managed consensus request identity is incomplete");
        }
        let max_bytes = if field == "request_digest" {
            71
        } else {
            GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES
        };
        if value.len() > max_bytes {
            return Err("managed consensus identity exceeds the byte limit");
        }
    }
    Ok(())
}

/// Validate the bounded typed result returned by a consensus-mode Worker.
pub fn validate_managed_consensus_response(
    response: &ExecuteTaskResponse,
) -> Result<(), &'static str> {
    if response.consensus_protocol_version == 0
        && response.managed_consensus_result.is_none()
        && response.managed_consensus_result_digest.is_empty()
    {
        return Ok(());
    }
    if response.consensus_protocol_version != 1 {
        return Err("unsupported managed consensus protocol version");
    }
    for (field, value) in [
        ("execution_id", response.execution_id.as_str()),
        ("attempt_id", response.attempt_id.as_str()),
        ("idempotency_key", response.idempotency_key.as_str()),
        ("request_digest", response.request_digest.as_str()),
        ("consensus_round_id", response.consensus_round_id.as_str()),
        ("replica_id", response.replica_id.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err("managed consensus response identity is incomplete");
        }
        let max_bytes = if field == "request_digest" {
            71
        } else {
            GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES
        };
        if value.len() > max_bytes {
            return Err("managed consensus identity exceeds the byte limit");
        }
    }
    let Some(result) = response.managed_consensus_result.as_ref() else {
        return Err("managed consensus result is missing");
    };
    if response.managed_consensus_result_digest.len() > 71
        || result.encoded_len() > MANAGED_CONSENSUS_RESULT_MAX_BYTES
    {
        return Err("managed consensus result exceeds the byte limit");
    }
    if result.protocol_version != response.consensus_protocol_version {
        return Err("managed consensus result protocol version does not match response");
    }
    if result.output_bytes != result.output.len() as u64 {
        return Err("managed consensus result output length does not match payload");
    }
    validate_output_artifact_claims(&result.output_artifacts)?;
    if response.output_artifacts != result.output_artifacts {
        return Err("response output artifacts differ from the consensus result");
    }
    if result.status != "completed" && !result.output_artifacts.is_empty() {
        return Err("only a completed result may keep output artifacts");
    }
    Ok(())
}

/// Most tensors one execution may keep. Matches `MAX_SAVED_TENSORS` in hcode.
pub const OUTPUT_ARTIFACT_MAX_COUNT: usize = 4;
/// Most bytes all kept tensors of one execution may hold together.
pub const OUTPUT_ARTIFACT_MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024;

/// Validate Worker claims about kept tensors: bounded, sorted, unique, and
/// well formed. This checks shape only; whether the bytes exist is proven by
/// reading them, not by this check.
pub fn validate_output_artifact_claims(claims: &[OutputArtifactClaim]) -> Result<(), &'static str> {
    if claims.len() > OUTPUT_ARTIFACT_MAX_COUNT {
        return Err("too many output artifacts");
    }
    let mut total = 0u64;
    let mut previous: Option<&str> = None;
    for claim in claims {
        let name_ok = !claim.name.is_empty()
            && claim.name.len() <= 64
            && claim
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        if !name_ok {
            return Err("output artifact name is invalid");
        }
        if previous.is_some_and(|prev| prev >= claim.name.as_str()) {
            return Err("output artifacts must be sorted by unique name");
        }
        previous = Some(&claim.name);
        let digest_ok = claim.sha256.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !digest_ok {
            return Err("output artifact digest is invalid");
        }
        if claim.size_bytes == 0 {
            return Err("output artifact size is invalid");
        }
        total = total.saturating_add(claim.size_bytes);
        let shard_ok = |digest: &String| {
            digest.strip_prefix("sha256:").is_some_and(|hex| {
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        };
        if !claim.shard_sha256.is_empty()
            && (claim.shard_sha256.len() != 5 || !claim.shard_sha256.iter().all(shard_ok))
        {
            return Err("output artifact shard digests are invalid");
        }
    }
    // Sealing adds a fixed overhead to each output.
    let sealed = claims.iter().filter(|c| !c.shard_sha256.is_empty()).count() as u64;
    if total > OUTPUT_ARTIFACT_MAX_TOTAL_BYTES + 64 * sealed {
        return Err("output artifacts exceed the size limit");
    }
    Ok(())
}

///
/// This value remains in the v0 semantics manifest even though the shared Worker
/// service now has a larger cap for the separately versioned GPU-v1 route.
pub const LEGACY_WORKER_RPC_MESSAGE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Maximum gRPC message size for Worker RPCs.
///
/// The cap must cover the largest admitted managed-GPU manifest or result, in
/// addition to the bounded status, receipt, and protobuf field overhead.
/// Keep the Worker client and server symmetric when changing this value.
pub const WORKER_RPC_MESSAGE_MAX_BYTES: usize = 22 * 1024 * 1024;

/// Maximum gRPC message size of the output storage service.
///
/// A holder hands over one whole saved output between pipeline nodes. Saved outputs
/// are capped at 8 MiB per task, and the rest covers the message's other fields.
pub const OUTPUT_STORAGE_MESSAGE_MAX_BYTES: usize = 9 * 1024 * 1024;

/// Validate the identity, digest syntax, and size binding of one typed upload.
pub fn validate_general_compute_chunk_upload(
    upload: &GeneralComputeChunkUpload,
) -> Result<(), &'static str> {
    validate_chunk_identity(
        &upload.token,
        &upload.execution_id,
        &upload.attempt_id,
        &upload.idempotency_key,
        &upload.request_digest,
        &upload.artifact_id,
    )?;
    if upload.offset < 0 {
        return Err("chunk offset must not be negative");
    }
    if upload.transfer_generation <= 0 {
        return Err("transfer generation must be positive");
    }
    if upload.size_bytes <= 0 {
        return Err("chunk size must be positive");
    }
    let size = usize::try_from(upload.size_bytes).map_err(|_| "chunk size is too large")?;
    if size > GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES {
        return Err("chunk exceeds the upload byte limit");
    }
    if upload.bytes.len() != size {
        return Err("chunk size does not match payload bytes");
    }
    if !is_sha256_digest(&upload.sha256) {
        return Err("chunk digest must be a sha256 digest");
    }
    Ok(())
}

/// Validate the identity and completed-digest list of a resume request.
pub fn validate_general_compute_chunk_resume_request(
    request: &GeneralComputeChunkResumeRequest,
) -> Result<(), &'static str> {
    validate_chunk_identity(
        &request.token,
        &request.execution_id,
        &request.attempt_id,
        &request.idempotency_key,
        &request.request_digest,
        &request.artifact_id,
    )?;
    if request.transfer_generation <= 0 {
        return Err("transfer generation must be positive");
    }
    for digest in &request.completed_sha256 {
        if !is_sha256_digest(digest) {
            return Err("completed chunk digest must be a sha256 digest");
        }
    }
    Ok(())
}

/// Validate the bounded identity and manifest envelope used to prepare a
/// general-compute transfer on a Worker.
pub fn validate_general_compute_prepare_request(
    request: &GeneralComputePrepareRequest,
) -> Result<(), &'static str> {
    if request.task_id.trim().is_empty() {
        return Err("task id is required");
    }
    if request.task_id.len() > TASK_ID_MAX_BYTES {
        return Err("task id exceeds the byte limit");
    }
    if request.token.trim().is_empty() {
        return Err("worker execution token is required");
    }
    if request.token.len() > WORKER_EXECUTION_TOKEN_MAX_BYTES {
        return Err("worker execution token exceeds the byte limit");
    }
    if request.runtime != "general-compute-v1alpha1" {
        return Err("PrepareGeneralCompute requires general-compute-v1alpha1");
    }
    if request.general_compute_manifest_json.is_empty() {
        return Err("general-compute manifest is required");
    }
    if request.general_compute_manifest_json.len() > GENERAL_COMPUTE_MANIFEST_MAX_BYTES {
        return Err("general-compute manifest exceeds the byte limit");
    }
    for value in [
        request.execution_id.as_str(),
        request.attempt_id.as_str(),
        request.idempotency_key.as_str(),
    ] {
        if value.trim().is_empty() {
            return Err("general-compute transfer identity fields are required");
        }
        if value.len() > GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES {
            return Err("general-compute transfer identity field exceeds the byte limit");
        }
    }
    if !is_sha256_digest(&request.request_digest) {
        return Err("request digest must be a sha256 digest");
    }
    if request.transfer_generation <= 0 {
        return Err("transfer generation must be positive");
    }
    if prost::Message::encoded_len(request) > GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES {
        return Err("general-compute preparation exceeds the message limit");
    }
    Ok(())
}

/// Validate a Worker-to-Nodepool transfer-lease authority envelope.
pub fn validate_general_compute_transfer_lease_request(
    request: &ValidateGeneralComputeTransferLeaseRequest,
) -> Result<(), &'static str> {
    if request.token.trim().is_empty() {
        return Err("worker execution token is required");
    }
    if request.token.len() > WORKER_EXECUTION_TOKEN_MAX_BYTES {
        return Err("worker execution token exceeds the byte limit");
    }
    for value in [
        request.worker_id.as_str(),
        request.task_id.as_str(),
        request.execution_id.as_str(),
        request.attempt_id.as_str(),
        request.idempotency_key.as_str(),
    ] {
        if value.trim().is_empty() {
            return Err("transfer lease identity fields are required");
        }
        if value.len() > GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES {
            return Err("transfer lease identity field exceeds the byte limit");
        }
    }
    if request.transfer_generation <= 0 {
        return Err("transfer generation must be positive");
    }
    if !is_sha256_digest(&request.request_digest) {
        return Err("request digest must be a sha256 digest");
    }
    if prost::Message::encoded_len(request) > GENERAL_COMPUTE_TRANSFER_LEASE_RPC_MESSAGE_MAX_BYTES {
        return Err("transfer lease authority request exceeds the message limit");
    }
    Ok(())
}

/// Validate the authenticated user-to-Nodepool source artifact upload
/// envelope before authorization or persistence. This contract deliberately
/// remains separate from the Worker execution-token chunk envelope.
pub fn validate_general_compute_artifact_chunk_upload(
    upload: &GeneralComputeArtifactChunkUpload,
) -> Result<(), &'static str> {
    if upload.token.trim().is_empty() {
        return Err("artifact upload token is required");
    }
    if upload.task_id.trim().is_empty() || upload.task_id.len() > TASK_ID_MAX_BYTES {
        return Err("artifact upload task id is invalid");
    }
    if upload.artifact_id.trim().is_empty() {
        return Err("artifact upload artifact id is required");
    }
    if upload.artifact_id.len() > GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES {
        return Err("artifact upload artifact id exceeds the byte limit");
    }
    if upload.offset < 0 {
        return Err("artifact upload offset must not be negative");
    }
    if upload.size_bytes <= 0 {
        return Err("artifact upload size must be positive");
    }
    let size =
        usize::try_from(upload.size_bytes).map_err(|_| "artifact upload size is too large")?;
    if size > GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES {
        return Err("artifact upload exceeds the upload byte limit");
    }
    if upload.bytes.len() != size {
        return Err("artifact upload size does not match payload bytes");
    }
    if !is_sha256_digest(&upload.sha256) {
        return Err("artifact upload digest must be a sha256 digest");
    }
    Ok(())
}

fn validate_chunk_identity(
    token: &str,
    execution_id: &str,
    attempt_id: &str,
    idempotency_key: &str,
    request_digest: &str,
    artifact_id: &str,
) -> Result<(), &'static str> {
    if token.trim().is_empty()
        || execution_id.trim().is_empty()
        || attempt_id.trim().is_empty()
        || idempotency_key.trim().is_empty()
        || artifact_id.trim().is_empty()
    {
        return Err("chunk transfer identity fields are required");
    }
    if token.len() > WORKER_EXECUTION_TOKEN_MAX_BYTES {
        return Err("chunk transfer token exceeds the byte limit");
    }
    for value in [execution_id, attempt_id, idempotency_key, artifact_id] {
        if value.len() > GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES {
            return Err("chunk transfer identity field exceeds the byte limit");
        }
    }
    if !is_sha256_digest(request_digest) {
        return Err("request digest must be a sha256 digest");
    }
    Ok(())
}

fn is_sha256_digest(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub use batch_runtime_service_client::BatchRuntimeServiceClient;
pub use batch_runtime_service_server::{BatchRuntimeService, BatchRuntimeServiceServer};
pub use general_compute_chunk_service_client::GeneralComputeChunkServiceClient;
pub use general_compute_chunk_service_server::{
    GeneralComputeChunkService, GeneralComputeChunkServiceServer,
};
pub use master_node_service_client::MasterNodeServiceClient;
pub use master_node_service_server::{MasterNodeService, MasterNodeServiceServer};
pub use node_manager_service_client::NodeManagerServiceClient;
pub use node_manager_service_server::{NodeManagerService, NodeManagerServiceServer};
pub use user_service_client::UserServiceClient;
pub use user_service_server::{UserService, UserServiceServer};
pub use vpn_service_client::VpnServiceClient;
pub use vpn_service_server::{VpnService, VpnServiceServer};
pub use worker_node_service_client::WorkerNodeServiceClient;
pub use worker_node_service_server::{WorkerNodeService, WorkerNodeServiceServer};
pub use worker_session_service_client::WorkerSessionServiceClient;
pub use worker_session_service_server::{WorkerSessionService, WorkerSessionServiceServer};

pub const WORKER_SESSION_PROTOCOL_VERSION: u32 = 1;
pub const WORKER_SESSION_FRAME_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const WORKER_SESSION_CLIENT_INSTANCE_MAX_BYTES: usize = 128;
pub const WORKER_SESSION_RESUME_TOKEN_MAX_BYTES: usize = 256;

/// Validate a client hello before it can mutate the Nodepool session registry.
/// Bearer and resume material is intentionally bounded and callers must not
/// log the raw values.
pub fn validate_worker_session_hello(hello: &WorkerSessionHello) -> Result<(), &'static str> {
    if hello.protocol_version != WORKER_SESSION_PROTOCOL_VERSION {
        return Err("unsupported Worker session protocol version");
    }
    if hello.token.trim().is_empty() {
        return Err("Worker session token is required");
    }
    for value in [hello.worker_id.as_str(), hello.owner.as_str()] {
        if value.trim().is_empty() || value.len() > GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES {
            return Err("Worker session identity is invalid");
        }
    }
    if hello.client_instance_id.trim().is_empty()
        || hello.client_instance_id.len() > WORKER_SESSION_CLIENT_INSTANCE_MAX_BYTES
    {
        return Err("Worker session client instance is invalid");
    }
    if hello.token.len() > WORKER_EXECUTION_TOKEN_MAX_BYTES
        || hello.capability_report.as_ref().is_some_and(|report| {
            prost::Message::encoded_len(report) > WORKER_SESSION_FRAME_MAX_BYTES
        })
        || hello.resume_token.len() > WORKER_SESSION_RESUME_TOKEN_MAX_BYTES
        || prost::Message::encoded_len(hello) > WORKER_SESSION_FRAME_MAX_BYTES
    {
        return Err("Worker session hello exceeds the byte limit");
    }
    Ok(())
}

/// Validate one client-to-Nodepool frame and all identity-bearing subfields.
pub fn validate_worker_session_client_frame(
    frame: &WorkerSessionClientFrame,
) -> Result<(), &'static str> {
    if prost::Message::encoded_len(frame) > WORKER_SESSION_FRAME_MAX_BYTES {
        return Err("Worker session frame exceeds the byte limit");
    }
    match frame.frame.as_ref() {
        Some(worker_session_client_frame::Frame::Hello(hello)) => {
            validate_worker_session_hello(hello)
        }
        Some(worker_session_client_frame::Frame::Ack(ack)) => {
            if ack.delivery_sequence == 0
                || ack.task_id.trim().is_empty()
                || ack.attempt_id.trim().is_empty()
                || ack.idempotency_key.trim().is_empty()
            {
                return Err("Worker session acknowledgement identity is invalid");
            }
            Ok(())
        }
        Some(worker_session_client_frame::Frame::CancelAck(ack)) => {
            if ack.delivery_sequence == 0
                || ack.task_id.trim().is_empty()
                || ack.attempt_id.trim().is_empty()
                || ack.idempotency_key.trim().is_empty()
            {
                return Err("Worker session cancellation acknowledgement identity is invalid");
            }
            Ok(())
        }
        Some(worker_session_client_frame::Frame::Result(result)) => {
            if result.delivery_sequence == 0
                || result.task_id.trim().is_empty()
                || result.response.is_none()
            {
                return Err("Worker session result identity is invalid");
            }
            Ok(())
        }
        Some(worker_session_client_frame::Frame::Heartbeat(_)) => Ok(()),
        Some(worker_session_client_frame::Frame::Close(close)) => {
            if close.reason.len() > GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES {
                return Err("Worker session close reason is too long");
            }
            Ok(())
        }
        None => Err("Worker session frame is empty"),
    }
}

/// Validate one Nodepool-to-Worker frame before it is placed on a stream.
pub fn validate_worker_session_server_frame(
    frame: &WorkerSessionServerFrame,
) -> Result<(), &'static str> {
    if prost::Message::encoded_len(frame) > WORKER_SESSION_FRAME_MAX_BYTES {
        return Err("Worker session frame exceeds the byte limit");
    }
    match frame.frame.as_ref() {
        Some(worker_session_server_frame::Frame::Welcome(welcome)) => {
            if welcome.protocol_version != WORKER_SESSION_PROTOCOL_VERSION
                || welcome.session_id.trim().is_empty()
                || welcome.worker_id.trim().is_empty()
                || welcome.owner.trim().is_empty()
                || welcome.client_instance_id.trim().is_empty()
                || welcome.resume_token.len() > WORKER_SESSION_RESUME_TOKEN_MAX_BYTES
            {
                return Err("Worker session welcome is invalid");
            }
            Ok(())
        }
        Some(worker_session_server_frame::Frame::Task(task)) => {
            if task.delivery_sequence == 0 || task.request.is_none() {
                return Err("Worker session task is invalid");
            }
            Ok(())
        }
        Some(worker_session_server_frame::Frame::Cancel(cancel)) => {
            if cancel.delivery_sequence == 0 || cancel.request.is_none() {
                return Err("Worker session cancellation is invalid");
            }
            Ok(())
        }
        Some(worker_session_server_frame::Frame::Heartbeat(_)) => Ok(()),
        Some(worker_session_server_frame::Frame::Error(error)) => {
            if error.status_message.len() > WORKER_STATUS_MESSAGE_MAX_BYTES {
                return Err("Worker session error is too long");
            }
            Ok(())
        }
        Some(worker_session_server_frame::Frame::Close(close)) => {
            if close.reason.len() > GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES {
                return Err("Worker session close reason is too long");
            }
            Ok(())
        }
        None => Err("Worker session frame is empty"),
    }
}

#[cfg(test)]
mod tests {
    use prost::Message;

    use super::{
        managed_consensus_result_digest, validate_general_compute_artifact_chunk_upload,
        validate_general_compute_chunk_resume_request, validate_general_compute_chunk_upload,
        validate_general_compute_prepare_request, validate_general_compute_transfer_lease_request,
        validate_managed_consensus_request, validate_managed_consensus_response,
        validate_worker_session_client_frame, validate_worker_session_server_frame,
        worker_session_client_frame, worker_session_server_frame, ExecuteTaskRequest,
        ExecuteTaskResponse, GeneralComputeArtifactChunkUpload, GeneralComputeChunkDescriptor,
        GeneralComputeChunkResumeRequest, GeneralComputeChunkResumeResponse,
        GeneralComputeChunkUpload, GeneralComputeChunkUploadResponse, GeneralComputePrepareRequest,
        GeneralComputePrepareResponse, HcodeArtifactChunkAuthorization, HcodeArtifactChunkDownload,
        ManagedConsensusResult, UploadTaskRequest, ValidateGeneralComputeTransferLeaseRequest,
        ValidateGeneralComputeTransferLeaseResponse, WorkerCapabilityReport,
        WorkerSessionCancelAck, WorkerSessionClientFrame, WorkerSessionHello,
        WorkerSessionServerFrame, WorkerSessionTask, GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES,
        GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES, GENERAL_COMPUTE_MANIFEST_MAX_BYTES,
        GENERAL_COMPUTE_RESULT_MAX_BYTES, GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES,
        GENERAL_COMPUTE_TRANSFER_LEASE_RPC_MESSAGE_MAX_BYTES,
        HCODE_ARTIFACT_EXECUTION_TOKEN_MAX_BYTES, LEGACY_MANAGED_RECEIPT_MAX_BYTES,
        MANAGED_BUDGET_MAX_USAGE_UNITS, MANAGED_CONSENSUS_RESULT_MAX_BYTES,
        MANAGED_GPU_MANIFEST_MAX_BYTES, MANAGED_GPU_RESULT_MAX_BYTES, MANAGED_JSON_INPUT_MAX_BYTES,
        MANAGED_TASK_SOURCE_MAX_BYTES, MANAGED_V1_BUDGET_MAX_USAGE_UNITS, TASK_ID_MAX_BYTES,
        WORKER_EXECUTION_TOKEN_MAX_BYTES, WORKER_RPC_MESSAGE_MAX_BYTES,
        WORKER_STATUS_MESSAGE_MAX_BYTES,
    };

    #[test]
    fn admission_contract_limits_are_stable() {
        assert_eq!(TASK_ID_MAX_BYTES, 255);
        assert_eq!(MANAGED_TASK_SOURCE_MAX_BYTES, 64 * 1024);
        assert_eq!(MANAGED_JSON_INPUT_MAX_BYTES, 1024 * 1024);
        assert_eq!(GENERAL_COMPUTE_MANIFEST_MAX_BYTES, 4 * 1024 * 1024);
        assert_eq!(GENERAL_COMPUTE_RESULT_MAX_BYTES, 2 * 1024 * 1024);
        assert_eq!(MANAGED_GPU_MANIFEST_MAX_BYTES, 20 * 1024 * 1024);
        assert_eq!(MANAGED_GPU_RESULT_MAX_BYTES, 16 * 1024 * 1024);
        assert_eq!(MANAGED_BUDGET_MAX_USAGE_UNITS, 1_000_000);
        assert_eq!(MANAGED_V1_BUDGET_MAX_USAGE_UNITS, i64::MAX);
        assert_eq!(MANAGED_CONSENSUS_RESULT_MAX_BYTES, 256 * 1024);
        assert_eq!(WORKER_STATUS_MESSAGE_MAX_BYTES, 1024 * 1024);
        assert_eq!(LEGACY_MANAGED_RECEIPT_MAX_BYTES, 64 * 1024);
        assert_eq!(WORKER_EXECUTION_TOKEN_MAX_BYTES, 8 * 1024);
        assert_eq!(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES, 255);
        assert_eq!(
            GENERAL_COMPUTE_TRANSFER_LEASE_RPC_MESSAGE_MAX_BYTES,
            16 * 1024
        );
        assert_eq!(HCODE_ARTIFACT_EXECUTION_TOKEN_MAX_BYTES, 16 * 1024);
    }

    #[test]
    fn hcode_artifact_authorization_carries_manifest_metadata_without_bytes() {
        let request = HcodeArtifactChunkDownload {
            token: "nodepool-execution-token".into(),
            task_id: "tensor-task".into(),
            artifact_id: "model".into(),
            offset: 0,
        };
        let authorization = HcodeArtifactChunkAuthorization {
            artifact_sha256:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
            artifact_size_bytes: 4096,
            chunk_sha256: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                .into(),
            chunk_size_bytes: 4096,
        };
        // The request is the same envelope as the byte download, so a single
        // wire contract covers both RPCs; the response is bounded metadata and
        // deliberately has no bytes field.
        let decoded_request =
            HcodeArtifactChunkDownload::decode(request.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded_request, request);
        let decoded =
            HcodeArtifactChunkAuthorization::decode(authorization.encode_to_vec().as_slice())
                .unwrap();
        assert_eq!(decoded, authorization);
        assert!(authorization.encoded_len() < 256);
    }

    #[test]
    fn worker_rpc_message_cap_covers_managed_execution_response() {
        let response = ExecuteTaskResponse {
            success: true,
            status_message: "x".repeat(WORKER_STATUS_MESSAGE_MAX_BYTES),
            managed_executed_ops: i64::MAX,
            managed_output_bytes: i64::MAX,
            managed_receipt_json: "x".repeat(LEGACY_MANAGED_RECEIPT_MAX_BYTES),
            ..ExecuteTaskResponse::default()
        };
        let worker_rpc_message_max_bytes = std::hint::black_box(WORKER_RPC_MESSAGE_MAX_BYTES);

        assert!(
            worker_rpc_message_max_bytes
                >= WORKER_STATUS_MESSAGE_MAX_BYTES + LEGACY_MANAGED_RECEIPT_MAX_BYTES
        );
        assert_eq!(worker_rpc_message_max_bytes, 22 * 1024 * 1024);
        assert!(response.encoded_len() <= worker_rpc_message_max_bytes);
    }

    #[test]
    fn worker_rpc_message_cap_covers_managed_gpu_payloads() {
        let request = ExecuteTaskRequest {
            managed_gpu_manifest_json: vec![0; MANAGED_GPU_MANIFEST_MAX_BYTES],
            ..ExecuteTaskRequest::default()
        };
        let response = ExecuteTaskResponse {
            managed_gpu_result_json: vec![0; MANAGED_GPU_RESULT_MAX_BYTES],
            status_message: "x".repeat(WORKER_STATUS_MESSAGE_MAX_BYTES),
            managed_receipt_json: "x".repeat(LEGACY_MANAGED_RECEIPT_MAX_BYTES),
            ..ExecuteTaskResponse::default()
        };

        assert!(request.encoded_len() <= WORKER_RPC_MESSAGE_MAX_BYTES);
        assert!(response.encoded_len() <= WORKER_RPC_MESSAGE_MAX_BYTES);
    }

    #[test]
    fn managed_consensus_request_and_result_round_trip_with_identity() {
        let request = ExecuteTaskRequest {
            task_id: "task-1".into(),
            runtime: "managed-function-v0".into(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-1".into(),
            idempotency_key: "idempotency-1".into(),
            request_digest: "sha256:request".into(),
            consensus_round_id: "round-1".into(),
            replica_id: "replica-1".into(),
            consensus_protocol_version: 1,
            ..ExecuteTaskRequest::default()
        };
        validate_managed_consensus_request(&request).unwrap();
        let response = ExecuteTaskResponse {
            execution_id: "execution-1".into(),
            attempt_id: "attempt-1".into(),
            idempotency_key: "idempotency-1".into(),
            request_digest: "sha256:request".into(),
            consensus_round_id: "round-1".into(),
            replica_id: "replica-1".into(),
            consensus_protocol_version: 1,
            managed_consensus_result: Some(ManagedConsensusResult {
                protocol_version: 1,
                status: "completed".into(),
                output: b"ok".to_vec(),
                output_bytes: 2,
                ..ManagedConsensusResult::default()
            }),
            managed_consensus_result_digest: "sha256:digest".into(),
            ..ExecuteTaskResponse::default()
        };
        validate_managed_consensus_response(&response).unwrap();
        let decoded = ExecuteTaskResponse::decode(response.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded.replica_id, "replica-1");
        assert_eq!(decoded.managed_consensus_result.unwrap().output, b"ok");
        let mut incomplete = request;
        incomplete.request_digest.clear();
        assert_eq!(
            validate_managed_consensus_request(&incomplete),
            Err("managed consensus request identity is incomplete")
        );
    }

    #[test]
    fn managed_consensus_request_accepts_hcode_but_not_retired_v1_aliases() {
        let mut request = ExecuteTaskRequest {
            task_id: "task-1".into(),
            runtime: "hcode".into(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-1".into(),
            idempotency_key: "idempotency-1".into(),
            request_digest: "sha256:request".into(),
            consensus_round_id: "round-1".into(),
            replica_id: "replica-1".into(),
            consensus_protocol_version: 1,
            ..ExecuteTaskRequest::default()
        };
        assert_eq!(validate_managed_consensus_request(&request), Ok(()));

        for runtime in ["managed-function-v1", "managed-function-gpu-v1"] {
            request.runtime = runtime.into();
            assert_eq!(
                validate_managed_consensus_request(&request),
                Err("managed consensus is only supported for managed DSL runtimes")
            );
        }
    }

    #[test]
    fn managed_consensus_response_rejects_incomplete_identity() {
        let response = ExecuteTaskResponse {
            consensus_protocol_version: 1,
            ..ExecuteTaskResponse::default()
        };
        assert_eq!(
            validate_managed_consensus_response(&response),
            Err("managed consensus response identity is incomplete")
        );
    }

    #[test]
    fn managed_consensus_digest_excludes_diagnostic_claims() {
        let mut first = ManagedConsensusResult {
            protocol_version: 1,
            status: "completed".into(),
            output: b"ok".to_vec(),
            output_bytes: 2,
            usage_units: 3,
            executed_ops: 4,
            ..ManagedConsensusResult::default()
        };
        let mut second = first.clone();
        second.usage_units = 300;
        second.executed_ops = 400;

        assert_eq!(
            managed_consensus_result_digest(&first),
            managed_consensus_result_digest(&second)
        );
        first.usage_units = 0;
        first.executed_ops = 0;
        assert_eq!(
            managed_consensus_result_digest(&first),
            managed_consensus_result_digest(&second)
        );
    }

    #[test]
    fn managed_gpu_request_and_result_json_fields_round_trip() {
        let manifest = br#"{\"runtime_version\":\"hcode-gpu\"}"#.to_vec();
        let result = br#"{\"status\":\"completed\"}"#.to_vec();

        let execute = ExecuteTaskRequest {
            managed_gpu_manifest_json: manifest.clone(),
            ..ExecuteTaskRequest::default()
        };
        let decoded_execute = ExecuteTaskRequest::decode(execute.encode_to_vec().as_slice())
            .expect("GPU manifest field should survive ExecuteTaskRequest encoding");
        assert_eq!(decoded_execute.managed_gpu_manifest_json, manifest);

        let upload = UploadTaskRequest {
            managed_gpu_manifest_json: decoded_execute.managed_gpu_manifest_json.clone(),
            ..UploadTaskRequest::default()
        };
        let decoded_upload = UploadTaskRequest::decode(upload.encode_to_vec().as_slice())
            .expect("GPU manifest field should survive UploadTaskRequest encoding");
        assert_eq!(decoded_upload.managed_gpu_manifest_json, manifest);

        let response = ExecuteTaskResponse {
            managed_gpu_result_json: result.clone(),
            ..ExecuteTaskResponse::default()
        };
        let decoded_response = ExecuteTaskResponse::decode(response.encode_to_vec().as_slice())
            .expect("GPU result field should survive ExecuteTaskResponse encoding");
        assert_eq!(decoded_response.managed_gpu_result_json, result);
    }

    #[test]
    fn general_compute_result_round_trips_with_a_bounded_payload() {
        let payload = br#"{"status":"completed","output":"ok"}"#.to_vec();
        assert!(payload.len() <= GENERAL_COMPUTE_RESULT_MAX_BYTES);
        let response = ExecuteTaskResponse {
            success: true,
            general_compute_result_json: payload.clone(),
            ..ExecuteTaskResponse::default()
        };

        let decoded = ExecuteTaskResponse::decode(response.encode_to_vec().as_slice()).unwrap();

        assert_eq!(decoded.general_compute_result_json, payload);
    }

    #[test]
    fn worker_rpc_message_cap_covers_the_general_compute_result_payload() {
        let response = ExecuteTaskResponse {
            general_compute_result_json: vec![0; GENERAL_COMPUTE_RESULT_MAX_BYTES],
            ..ExecuteTaskResponse::default()
        };

        assert!(response.encoded_len() <= WORKER_RPC_MESSAGE_MAX_BYTES);
    }

    #[test]
    fn transfer_lease_authority_envelope_round_trips_full_identity() {
        let request = ValidateGeneralComputeTransferLeaseRequest {
            token: "nodepool-signed-worker-execution-token".into(),
            worker_id: "worker-7".into(),
            task_id: "task-1".into(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-2".into(),
            transfer_generation: 3,
            idempotency_key: "idempotency-4".into(),
            request_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        };

        validate_general_compute_transfer_lease_request(&request)
            .expect("fully bound transfer lease request should pass");
        let decoded =
            ValidateGeneralComputeTransferLeaseRequest::decode(request.encode_to_vec().as_slice())
                .expect("transfer lease request should decode");
        assert_eq!(decoded, request);

        let response = ValidateGeneralComputeTransferLeaseResponse {
            success: true,
            status_message: "active".into(),
        };
        let decoded = ValidateGeneralComputeTransferLeaseResponse::decode(
            response.encode_to_vec().as_slice(),
        )
        .expect("transfer lease response should decode");
        assert_eq!(decoded, response);
    }

    #[test]
    fn transfer_lease_authority_validation_rejects_unbound_or_unbounded_identity() {
        let valid = ValidateGeneralComputeTransferLeaseRequest {
            token: "nodepool-signed-worker-execution-token".into(),
            worker_id: "worker-7".into(),
            task_id: "task-1".into(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-2".into(),
            transfer_generation: 3,
            idempotency_key: "idempotency-4".into(),
            request_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        };
        let invalid = [
            ValidateGeneralComputeTransferLeaseRequest {
                token: " ".into(),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                worker_id: String::new(),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                task_id: String::new(),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                execution_id: String::new(),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                attempt_id: String::new(),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                idempotency_key: String::new(),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                request_digest: "not-a-digest".into(),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                transfer_generation: 0,
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                transfer_generation: -1,
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                token: "x".repeat(WORKER_EXECUTION_TOKEN_MAX_BYTES + 1),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                worker_id: "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                task_id: "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                execution_id: "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                attempt_id: "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1),
                ..valid.clone()
            },
            ValidateGeneralComputeTransferLeaseRequest {
                idempotency_key: "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1),
                ..valid.clone()
            },
        ];

        for request in invalid {
            assert!(
                validate_general_compute_transfer_lease_request(&request).is_err(),
                "unbound or unbounded transfer identity must be rejected: {request:?}"
            );
        }

        let maximum = ValidateGeneralComputeTransferLeaseRequest {
            token: "x".repeat(WORKER_EXECUTION_TOKEN_MAX_BYTES),
            worker_id: "w".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES),
            task_id: "t".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES),
            execution_id: "e".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES),
            attempt_id: "a".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES),
            idempotency_key: "i".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES),
            ..valid
        };
        validate_general_compute_transfer_lease_request(&maximum)
            .expect("maximum bounded transfer identity should pass");
        assert!(maximum.encoded_len() <= GENERAL_COMPUTE_TRANSFER_LEASE_RPC_MESSAGE_MAX_BYTES);
    }

    #[test]
    fn general_compute_chunk_upload_round_trips_all_binding_fields() {
        let upload = GeneralComputeChunkUpload {
            token: "nodepool-token".into(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-1".into(),
            idempotency_key: "idempotency-1".into(),
            request_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
            artifact_id: "source".into(),
            offset: 16,
            size_bytes: 4,
            sha256: "sha256:3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb23adc8b7"
                .into(),
            bytes: b"data".to_vec(),
            transfer_generation: 7,
        };

        validate_general_compute_chunk_upload(&upload).expect("valid chunk upload should pass");
        let decoded = GeneralComputeChunkUpload::decode(upload.encode_to_vec().as_slice())
            .expect("chunk upload should decode");
        assert_eq!(decoded, upload);
        assert_eq!(decoded.transfer_generation, 7);
        assert_eq!(decoded.bytes.len(), decoded.size_bytes as usize);
    }

    #[test]
    fn general_compute_chunk_wire_validation_rejects_unbounded_or_unbound_payloads() {
        let mut upload = GeneralComputeChunkUpload {
            token: "nodepool-token".into(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-1".into(),
            idempotency_key: "idempotency-1".into(),
            request_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
            artifact_id: "source".into(),
            offset: 0,
            size_bytes: 4,
            sha256: "sha256:3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb23adc8b7"
                .into(),
            bytes: b"data".to_vec(),
            transfer_generation: 7,
        };

        upload.transfer_generation = 0;
        assert!(validate_general_compute_chunk_upload(&upload).is_err());
        upload.transfer_generation = 7;
        upload.size_bytes = -1;
        assert!(validate_general_compute_chunk_upload(&upload).is_err());
        upload.size_bytes = 4;
        upload.bytes = b"short".to_vec();
        assert!(validate_general_compute_chunk_upload(&upload).is_err());
        upload.bytes = vec![0; GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES + 1];
        upload.size_bytes = upload.bytes.len() as i64;
        assert!(validate_general_compute_chunk_upload(&upload).is_err());
        upload.bytes.clear();
        upload.size_bytes = 0;
        upload.execution_id.clear();
        assert!(validate_general_compute_chunk_upload(&upload).is_err());
    }

    #[test]
    fn general_compute_artifact_upload_wire_validation_rejects_unbound_or_unbounded_payloads() {
        let mut upload = GeneralComputeArtifactChunkUpload {
            token: "user-token".into(),
            task_id: "task-1".into(),
            artifact_id: "source".into(),
            offset: 0,
            size_bytes: 3,
            sha256: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .into(),
            bytes: vec![1, 2, 3],
        };
        assert_eq!(
            validate_general_compute_artifact_chunk_upload(&upload),
            Ok(())
        );

        upload.artifact_id = "a".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES);
        assert_eq!(
            validate_general_compute_artifact_chunk_upload(&upload),
            Ok(())
        );
        upload.artifact_id.push('a');
        assert_eq!(
            validate_general_compute_artifact_chunk_upload(&upload),
            Err("artifact upload artifact id exceeds the byte limit")
        );
        upload.artifact_id = "source".into();

        upload.bytes.pop();
        assert_eq!(
            validate_general_compute_artifact_chunk_upload(&upload),
            Err("artifact upload size does not match payload bytes")
        );
        upload.bytes = vec![0; GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES + 1];
        upload.size_bytes = (GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES + 1) as i64;
        assert_eq!(
            validate_general_compute_artifact_chunk_upload(&upload),
            Err("artifact upload exceeds the upload byte limit")
        );
        upload.bytes.clear();
        upload.size_bytes = 0;
        assert_eq!(
            validate_general_compute_artifact_chunk_upload(&upload),
            Err("artifact upload size must be positive")
        );
    }

    #[test]
    fn general_compute_chunk_identity_rejects_oversized_fields() {
        let valid = GeneralComputeChunkUpload {
            token: "nodepool-token".into(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-1".into(),
            idempotency_key: "idempotency-1".into(),
            request_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
            artifact_id: "source".into(),
            offset: 0,
            size_bytes: 4,
            sha256: "sha256:3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb23adc8b7"
                .into(),
            bytes: b"data".to_vec(),
            transfer_generation: 1,
        };
        validate_general_compute_chunk_upload(&valid).unwrap();

        for field in [
            "execution_id",
            "attempt_id",
            "idempotency_key",
            "artifact_id",
        ] {
            let mut oversized = valid.clone();
            match field {
                "execution_id" => {
                    oversized.execution_id = "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1)
                }
                "attempt_id" => {
                    oversized.attempt_id = "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1)
                }
                "idempotency_key" => {
                    oversized.idempotency_key =
                        "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1)
                }
                "artifact_id" => {
                    oversized.artifact_id = "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1)
                }
                _ => unreachable!(),
            }
            assert!(
                validate_general_compute_chunk_upload(&oversized).is_err(),
                "oversized {field} must be rejected"
            );
        }

        let mut oversized_token = valid;
        oversized_token.token = "x".repeat(WORKER_EXECUTION_TOKEN_MAX_BYTES + 1);
        assert!(validate_general_compute_chunk_upload(&oversized_token).is_err());
    }

    #[test]
    fn general_compute_chunk_resume_validation_binds_identity_and_digest_list() {
        let request = GeneralComputeChunkResumeRequest {
            token: "nodepool-token".into(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-1".into(),
            idempotency_key: "idempotency-1".into(),
            request_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
            artifact_id: "source".into(),
            completed_sha256: vec![
                "sha256:3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb23adc8b7".into(),
            ],
            transfer_generation: 7,
        };

        validate_general_compute_chunk_resume_request(&request)
            .expect("valid resume request should pass");
        let decoded = GeneralComputeChunkResumeRequest::decode(request.encode_to_vec().as_slice())
            .expect("resume request should decode");
        assert_eq!(decoded, request);

        let mut invalid = request;
        invalid.transfer_generation = 0;
        assert!(validate_general_compute_chunk_resume_request(&invalid).is_err());
        invalid.transfer_generation = 7;
        invalid.completed_sha256[0] = "not-a-sha256".into();
        assert!(validate_general_compute_chunk_resume_request(&invalid).is_err());
    }

    #[test]
    fn general_compute_prepare_envelope_round_trips_full_transfer_identity() {
        let request = GeneralComputePrepareRequest {
            task_id: "task-1".into(),
            token: "nodepool-signed-worker-execution-token".into(),
            runtime: "general-compute-v1alpha1".into(),
            general_compute_manifest_json: br#"{"execution_id":"execution-1"}"#.to_vec(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-2".into(),
            idempotency_key: "idempotency-3".into(),
            request_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            transfer_generation: 7,
        };
        let decoded = GeneralComputePrepareRequest::decode(request.encode_to_vec().as_slice())
            .expect("prepare request should decode");
        assert_eq!(decoded, request);

        let response = GeneralComputePrepareResponse {
            success: true,
            status_message: "prepared".into(),
            execution_id: request.execution_id.clone(),
            attempt_id: request.attempt_id.clone(),
            idempotency_key: request.idempotency_key.clone(),
            request_digest: request.request_digest.clone(),
            transfer_generation: request.transfer_generation,
        };
        let decoded = GeneralComputePrepareResponse::decode(response.encode_to_vec().as_slice())
            .expect("prepare response should decode");
        assert_eq!(decoded, response);
    }

    #[test]
    fn general_compute_prepare_validator_rejects_unbound_or_oversized_fields() {
        let valid = GeneralComputePrepareRequest {
            task_id: "task-1".into(),
            token: "nodepool-signed-worker-execution-token".into(),
            runtime: "general-compute-v1alpha1".into(),
            general_compute_manifest_json: br#"{"execution_id":"execution-1"}"#.to_vec(),
            execution_id: "execution-1".into(),
            attempt_id: "attempt-2".into(),
            idempotency_key: "idempotency-3".into(),
            request_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            transfer_generation: 7,
        };
        assert_eq!(validate_general_compute_prepare_request(&valid), Ok(()));

        let mut invalid = valid.clone();
        invalid.task_id.clear();
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
        invalid = valid.clone();
        invalid.task_id = "x".repeat(TASK_ID_MAX_BYTES + 1);
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
        invalid = valid.clone();
        invalid.token = "x".repeat(WORKER_EXECUTION_TOKEN_MAX_BYTES + 1);
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
        invalid = valid.clone();
        invalid.runtime = "managed-function-v0".into();
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
        invalid = valid.clone();
        invalid.general_compute_manifest_json.clear();
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
        invalid = valid.clone();
        invalid.general_compute_manifest_json = vec![0; GENERAL_COMPUTE_MANIFEST_MAX_BYTES + 1];
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
        invalid = valid.clone();
        invalid.execution_id = " ".into();
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
        invalid = valid.clone();
        invalid.attempt_id = "x".repeat(GENERAL_COMPUTE_TRANSFER_ID_MAX_BYTES + 1);
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
        invalid = valid.clone();
        invalid.request_digest = "not-a-sha256".into();
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
        invalid = valid;
        invalid.transfer_generation = 0;
        assert!(validate_general_compute_prepare_request(&invalid).is_err());
    }

    #[test]
    fn general_compute_chunk_rpc_response_round_trips_with_a_separate_message_cap() {
        let response = GeneralComputeChunkUploadResponse {
            success: true,
            status_message: "accepted".into(),
            accepted_chunks: 2,
        };
        let decoded =
            GeneralComputeChunkUploadResponse::decode(response.encode_to_vec().as_slice())
                .expect("chunk RPC response should decode");

        assert_eq!(decoded, response);
        const {
            assert!(
                GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES
                    > GENERAL_COMPUTE_CHUNK_UPLOAD_MAX_BYTES
            );
        }
    }

    #[test]
    fn general_compute_chunk_resume_response_round_trips_missing_descriptors() {
        let response = GeneralComputeChunkResumeResponse {
            success: true,
            status_message: "resume".into(),
            missing_chunks: vec![GeneralComputeChunkDescriptor {
                offset: 8,
                size_bytes: 4,
                sha256: "sha256:3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb23adc8b7"
                    .into(),
            }],
        };
        let decoded =
            GeneralComputeChunkResumeResponse::decode(response.encode_to_vec().as_slice())
                .expect("chunk resume response should decode");
        assert_eq!(decoded, response);
    }

    #[test]
    fn worker_session_frames_round_trip_and_preserve_identity() {
        let hello = WorkerSessionHello {
            protocol_version: super::WORKER_SESSION_PROTOCOL_VERSION,
            token: "jwt-in-memory".into(),
            worker_id: "hm-worker-1".into(),
            owner: "alice".into(),
            client_instance_id: "device-1".into(),
            capability_report: Some(WorkerCapabilityReport {
                protocol_version: 1,
                capabilities_json: "{}".into(),
                newer_capabilities_json: String::new(),
                ready: true,
                readiness_reason: String::new(),
            }),
            resume_token: String::new(),
            last_received_sequence: 0,
        };
        let frame = WorkerSessionClientFrame {
            frame: Some(worker_session_client_frame::Frame::Hello(hello.clone())),
        };
        validate_worker_session_client_frame(&frame).expect("valid hello should pass");
        let decoded = WorkerSessionClientFrame::decode(frame.encode_to_vec().as_slice())
            .expect("session frame should decode");
        assert_eq!(decoded, frame);
        assert!(matches!(
            decoded.frame,
            Some(worker_session_client_frame::Frame::Hello(decoded_hello))
                if decoded_hello.worker_id == hello.worker_id
                    && decoded_hello.client_instance_id == hello.client_instance_id
        ));

        let server_frame = WorkerSessionServerFrame {
            frame: Some(worker_session_server_frame::Frame::Task(WorkerSessionTask {
                delivery_sequence: 1,
                request: Some(ExecuteTaskRequest {
                    task_id: "task-1".into(),
                    execution_id: "execution-1".into(),
                    attempt_id: "attempt-1".into(),
                    idempotency_key: "idempotency-1".into(),
                    request_digest:
                        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                            .into(),
                    ..ExecuteTaskRequest::default()
                }),
            })),
        };
        validate_worker_session_server_frame(&server_frame).expect("valid task frame should pass");
        assert_eq!(
            WorkerSessionServerFrame::decode(server_frame.encode_to_vec().as_slice()).unwrap(),
            server_frame
        );

        let cancel_ack = WorkerSessionClientFrame {
            frame: Some(worker_session_client_frame::Frame::CancelAck(
                WorkerSessionCancelAck {
                    delivery_sequence: 1,
                    task_id: "task-1".into(),
                    attempt_id: "attempt-1".into(),
                    idempotency_key: "idempotency-1".into(),
                },
            )),
        };
        validate_worker_session_client_frame(&cancel_ack)
            .expect("valid cancellation acknowledgement should pass");
        assert_eq!(
            WorkerSessionClientFrame::decode(cancel_ack.encode_to_vec().as_slice()).unwrap(),
            cancel_ack
        );
    }

    #[test]
    fn worker_session_validation_rejects_empty_and_oversized_frames() {
        assert!(
            validate_worker_session_client_frame(&WorkerSessionClientFrame::default()).is_err()
        );
        let oversized = WorkerSessionClientFrame {
            frame: Some(worker_session_client_frame::Frame::Hello(
                WorkerSessionHello {
                    protocol_version: super::WORKER_SESSION_PROTOCOL_VERSION,
                    token: "jwt".into(),
                    worker_id: "worker".into(),
                    owner: "alice".into(),
                    client_instance_id: "device".into(),
                    capability_report: Some(WorkerCapabilityReport {
                        protocol_version: 1,
                        capabilities_json: "x".repeat(super::WORKER_SESSION_FRAME_MAX_BYTES),
                        newer_capabilities_json: String::new(),
                        ready: false,
                        readiness_reason: String::new(),
                    }),
                    ..WorkerSessionHello::default()
                },
            )),
        };
        assert!(validate_worker_session_client_frame(&oversized).is_err());
    }

    use crate::{
        validate_output_artifact_claims, OutputArtifactClaim, OUTPUT_ARTIFACT_MAX_TOTAL_BYTES,
    };

    fn claim(name: &str, hex: char, size: u64) -> OutputArtifactClaim {
        OutputArtifactClaim {
            shard_sha256: Vec::new(),
            name: name.into(),
            sha256: format!("sha256:{}", hex.to_string().repeat(64)),
            size_bytes: size,
        }
    }

    #[test]
    fn output_artifact_claims_are_bounded_sorted_and_well_formed() {
        assert!(validate_output_artifact_claims(&[]).is_ok());
        assert!(validate_output_artifact_claims(&[claim("a", 'a', 8), claim("b", 'b', 8)]).is_ok());
        for bad in [
            vec![claim("b", 'a', 8), claim("a", 'a', 8)],
            vec![claim("a", 'a', 8), claim("a", 'b', 8)],
            vec![claim("A", 'a', 8)],
            vec![claim("", 'a', 8)],
            vec![claim("a", 'a', 0)],
            vec![claim("a", 'g', 8)],
            vec![claim("a", 'a', OUTPUT_ARTIFACT_MAX_TOTAL_BYTES + 1)],
            (0..5).map(|i| claim(&format!("t{i}"), 'a', 8)).collect(),
        ] {
            assert!(validate_output_artifact_claims(&bad).is_err(), "{bad:?}");
        }
        let mut short = claim("a", 'a', 8);
        short.sha256 = "sha256:abc".into();
        assert!(validate_output_artifact_claims(&[short]).is_err());
    }
}
