use anyhow::Result;
use chrono::{DateTime, Utc};
use general_compute_runtime::{
    managed_gpu::{
        ManagedGpuCapability, ManagedGpuEvidence, ManagedGpuRequest, ManagedGpuResult,
        ManagedGpuStatus, ManagedGpuUsage, MANAGED_GPU_BILLING_VERSION,
        MANAGED_GPU_COST_MODEL_VERSION, MANAGED_GPU_RUNTIME_VERSION, MANAGED_GPU_SETTLEMENT_BASIS,
    },
    GeneralComputeRequest, GeneralComputeResult, ResultStatus, TrustedWorkerCapabilityRegistration,
};
use hivemind_managed_consensus::{ConsensusCertificate, QuorumPolicy};
use hivemind_models::{
    Task, TaskStatus, WorkerNode, PRIVATE_STATIC_ADMISSION_MODE, PUBLIC_DYNAMIC_ADMISSION_MODE,
};
use prost::Message;
use sha1::{Digest, Sha1};
use sha2::Sha256;
use sqlx::{FromRow, PgPool, Postgres, Transaction};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::{scheduler::PUBLIC_DYNAMIC_CAPABILITY_MAX_AGE_SECS, BatchTaskReport};

pub struct TaskRepository {
    pub pool: PgPool,
}

pub(crate) const MANAGED_FUNCTION_V0_RETIREMENT_REASON: &str = "managed-function-v0 retired";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedConsensusPolicy {
    pub protocol_version: u16,
    pub replica_count: u16,
    pub quorum: u16,
    pub mode: String,
}

/// Nodepool-issued, metadata-only authorization for one hcode artifact chunk.
/// It is computed live from the active replica assignment and the immutable
/// manifest identity. It is not a lease: it carries no bytes, no other
/// identities, and must not be treated as reusable once the assignment moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HcodeArtifactChunkAuthorization {
    pub artifact_sha256: String,
    pub artifact_size_bytes: i64,
    pub chunk_sha256: String,
    pub chunk_size_bytes: i64,
}

/// A tensor a task kept with `save_tensor`, as the quorum agreed on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOutputArtifact {
    pub name: String,
    pub sha256: String,
    pub size_bytes: u64,
    /// Workers whose replicas reported exactly these bytes. They are the only
    /// sources Nodepool has evidence for.
    pub shard_sha256: Vec<String>,
    pub holder_worker_ids: Vec<String>,
}

pub(crate) enum HcodeChunkRead {
    Bytes,
    Metadata,
    PeerLease,
}

/// All read paths check the current assignment in the same statement as the read.
/// Only static query fragments are interpolated; caller values are SQL binds.
pub(crate) fn hcode_artifact_chunk_sql(mode: HcodeChunkRead) -> String {
    let (select, chunk_join, chunk_gate) = match mode {
        HcodeChunkRead::Bytes => (
            "SELECT c.content, m.sha256, m.size_bytes",
            "JOIN general_compute_artifact_chunks c
               ON c.task_id = m.task_id AND c.artifact_id = m.artifact_id AND c.offset_bytes = m.offset_bytes",
            " AND octet_length(c.content) = m.size_bytes",
        ),
        HcodeChunkRead::Metadata => (
            "SELECT f.sha256, f.size_bytes, m.sha256, m.size_bytes",
            "",
            "",
        ),
        HcodeChunkRead::PeerLease => (
            "SELECT f.id AS artifact_row_id, f.owner_user_id, t.owner,
                    r.id AS replica_row_id, r.transfer_generation,
                    t.deadline AS task_deadline, a.deadline AS attempt_deadline,
                    f.expires_at AS artifact_deadline, m.offset_bytes,
                    jsonb_build_object(
                        'task_id', t.task_id, 'artifact_id', f.artifact_id,
                        'artifact_sha256', f.sha256, 'artifact_size_bytes', f.size_bytes,
                        'offset', m.offset_bytes, 'chunk_sha256', m.sha256,
                        'chunk_size_bytes', m.size_bytes) AS scope",
            "",
            "",
        ),
    };
    let chunk_limit = general_compute_runtime::hcode_artifacts::CHUNK_BYTES;
    // A verifier re-running a certified task reads the same inputs while its reservation lasts. Peer leases are
    // not extended to it.
    let spot_check = if matches!(mode, HcodeChunkRead::PeerLease) {
        String::new()
    } else {
        format!(
            " UNION ALL {select}
         FROM tasks t
         JOIN managed_spot_checks s ON s.task_id = t.task_id
         JOIN general_compute_artifacts f ON f.task_id = t.task_id
         JOIN general_compute_artifact_manifest_chunks m
           ON m.task_id = f.task_id AND m.artifact_id = f.artifact_id
         {chunk_join}
         WHERE t.task_id = $1 AND t.owner = $2 AND t.runtime = 'hcode'
           AND s.sampled AND s.verdict IS NULL AND s.verifier = $3
           AND s.claimed_at > NOW() - INTERVAL '{} minutes'
           AND s.execution_id = $4 AND s.worker_attempt_id = $5 AND s.request_digest = $6
           AND $7 = 'managed-consensus-v1:' || replace(t.id::text, '-', '')
           AND f.artifact_id = $8 AND m.offset_bytes = $9
           AND s.round_id = $10 AND s.replica_id = $11 AND $12 = 1 AND $13::bigint = 1
           AND (f.transport_mode = 'p2p' OR (f.complete AND f.availability_status = 'available'))
           AND f.expires_at > NOW()
           AND m.size_bytes <= {chunk_limit}{chunk_gate}",
            crate::spot_checks::CLAIM_TIMEOUT_MINUTES
        )
    };
    format!(
        "{select}
         FROM tasks t
         JOIN managed_consensus_attempts a ON a.id = t.managed_consensus_attempt_id
         JOIN managed_consensus_replicas r ON r.attempt_id = a.id AND r.task_id = t.task_id
         JOIN general_compute_artifacts f ON f.task_id = t.task_id
         JOIN general_compute_artifact_manifest_chunks m
           ON m.task_id = f.task_id AND m.artifact_id = f.artifact_id
         {chunk_join}
         WHERE t.task_id = $1 AND t.owner = $2 AND t.runtime = 'hcode'
           AND t.status IN ('ASSIGNED', 'RUNNING')
           AND a.state IN ('dispatching', 'running') AND a.deadline > NOW()
           AND r.state IN ('assigned', 'running') AND r.worker_id = $3
           AND a.execution_id = $4 AND r.execution_id = $4
           AND r.worker_attempt_id = $5 AND a.request_digest = $6 AND r.request_digest = $6
           AND $7 = 'managed-consensus-v1:' || replace(t.id::text, '-', '')
           AND f.artifact_id = $8 AND m.offset_bytes = $9
           AND a.round_id = $10 AND r.replica_id = $11 AND $12 = 1
           AND $13::bigint = 1
           AND (f.transport_mode = 'p2p' OR (f.complete AND f.availability_status = 'available'))
           AND f.expires_at > NOW()
           AND m.size_bytes <= {chunk_limit}{chunk_gate}{spot_check}"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ManagedConsensusAttempt {
    pub id: Uuid,
    pub task_id: String,
    pub execution_id: String,
    pub round_id: String,
    pub request_digest: String,
    pub replica_count: i32,
    pub quorum: i32,
    pub mode: String,
    pub state: String,
    pub deadline: DateTime<Utc>,
}

#[derive(Debug, FromRow)]
struct ManagedConsensusPendingCertificateRow {
    output: Option<String>,
    task_uuid: Uuid,
    runtime: Option<String>,
    task_source: Option<String>,
    torrent_source: Option<String>,
    managed_dsl_backend_id: Option<String>,
    managed_dsl_semantics_manifest_sha256: Option<String>,
    managed_certificate_id: Option<Uuid>,
    certificate_id: Uuid,
    execution_id: String,
    round_id: String,
    request_digest: String,
    protocol_version: i32,
    evidence_level: String,
    result_digest: String,
    output_bytes: i64,
    quorum: i32,
    matching_votes: i32,
    participant_worker_ids: serde_json::Value,
    participant_replica_ids: serde_json::Value,
    certificate_digest: String,
    replica_count: i32,
    attempt_quorum: i32,
    attempt_execution_id: String,
    attempt_round_id: String,
    attempt_request_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ManagedConsensusReplica {
    pub id: Uuid,
    pub task_id: String,
    pub attempt_id: Uuid,
    pub replica_id: String,
    pub worker_id: String,
    pub worker_ip: String,
    pub provider_user: String,
    pub execution_id: String,
    pub worker_attempt_id: String,
    pub request_digest: String,
    pub transfer_generation: Option<i64>,
    pub state: String,
    pub success: Option<bool>,
    pub result_digest: Option<String>,
    pub output_bytes: Option<i64>,
    pub result_json: Option<Vec<u8>>,
    pub usage_units: Option<i64>,
    pub executed_ops: Option<i64>,
}

#[derive(Debug, Clone, FromRow)]
struct ManagedV1TaskSettlementRow {
    id: Uuid,
    status: String,
    owner: String,
    max_cpt: i64,
    billed_amount: i64,
    managed_consensus_attempt_id: Option<Uuid>,
    runtime: Option<String>,
    task_source: Option<String>,
    torrent_source: Option<String>,
    managed_dsl_backend_id: Option<String>,
    managed_dsl_semantics_manifest_sha256: Option<String>,
    managed_certificate_id: Option<Uuid>,
    managed_result_digest: Option<String>,
    output: Option<String>,
    managed_executed_ops: i64,
}

#[derive(Debug, Clone, FromRow)]
struct ManagedV1UsageHoldRow {
    id: Uuid,
    task_id: String,
    attempt_id: Uuid,
    owner: String,
    max_cpt: i64,
    replica_count: i32,
    reserved_usage_cpt: i64,
    reserved_fee_cpt: i64,
    held_total_cpt: i64,
    state: String,
    certificate_id: Option<Uuid>,
    billing_version: String,
    cost_model_version: String,
    settlement_basis: String,
}

#[derive(Debug, FromRow)]
struct ManagedConsensusStopPendingStateRow {
    task_status: String,
    attempt_state: String,
    current_attempt_id: Option<Uuid>,
    winning_votes: i32,
    runtime: Option<String>,
}

#[derive(Debug, FromRow)]
struct ManagedV1HeldAllowanceRow {
    replica_allowance_cpt: i64,
    replica_count: i32,
    reserved_usage_cpt: i64,
    reserved_fee_cpt: i64,
    held_total_cpt: i64,
    billing_version: String,
    cost_model_version: String,
    settlement_basis: String,
}

#[derive(Debug, FromRow)]
struct ManagedV1ReplicaAllowanceForAttemptRow {
    replica_allowance_cpt: i64,
    replica_count: i32,
    reserved_usage_cpt: i64,
    reserved_fee_cpt: i64,
    held_total_cpt: i64,
    billing_version: String,
    cost_model_version: String,
    settlement_basis: String,
    task_max_cpt: i64,
    billed_amount: i64,
}

struct ManagedV1HeldAllowance<'a> {
    replica_allowance_cpt: i64,
    replica_count: i32,
    reserved_usage_cpt: i64,
    reserved_fee_cpt: i64,
    held_total_cpt: i64,
    billing_version: &'a str,
    cost_model_version: &'a str,
    settlement_basis: &'a str,
}

impl ManagedV1UsageHoldRow {
    fn held_allowance(&self) -> ManagedV1HeldAllowance<'_> {
        ManagedV1HeldAllowance {
            replica_allowance_cpt: self.max_cpt,
            replica_count: self.replica_count,
            reserved_usage_cpt: self.reserved_usage_cpt,
            reserved_fee_cpt: self.reserved_fee_cpt,
            held_total_cpt: self.held_total_cpt,
            billing_version: &self.billing_version,
            cost_model_version: &self.cost_model_version,
            settlement_basis: &self.settlement_basis,
        }
    }
}

impl ManagedV1HeldAllowanceRow {
    fn held_allowance(&self) -> ManagedV1HeldAllowance<'_> {
        ManagedV1HeldAllowance {
            replica_allowance_cpt: self.replica_allowance_cpt,
            replica_count: self.replica_count,
            reserved_usage_cpt: self.reserved_usage_cpt,
            reserved_fee_cpt: self.reserved_fee_cpt,
            held_total_cpt: self.held_total_cpt,
            billing_version: &self.billing_version,
            cost_model_version: &self.cost_model_version,
            settlement_basis: &self.settlement_basis,
        }
    }
}

impl ManagedV1ReplicaAllowanceForAttemptRow {
    fn held_allowance(&self) -> ManagedV1HeldAllowance<'_> {
        ManagedV1HeldAllowance {
            replica_allowance_cpt: self.replica_allowance_cpt,
            replica_count: self.replica_count,
            reserved_usage_cpt: self.reserved_usage_cpt,
            reserved_fee_cpt: self.reserved_fee_cpt,
            held_total_cpt: self.held_total_cpt,
            billing_version: &self.billing_version,
            cost_model_version: &self.cost_model_version,
            settlement_basis: &self.settlement_basis,
        }
    }
}

fn decode_managed_consensus_digest(value: &str) -> Option<[u8; 32]> {
    let encoded = value.strip_prefix("sha256:")?;
    let digest = hex::decode(encoded).ok()?;
    digest.try_into().ok()
}

#[derive(Debug, FromRow)]
struct ManagedConsensusObservationTaskRow {
    status: String,
    managed_consensus_attempt_id: Option<Uuid>,
    runtime: Option<String>,
    max_cpt: i64,
    task_source: Option<String>,
    torrent_source: Option<String>,
    managed_dsl_backend_id: Option<String>,
    managed_dsl_semantics_manifest_sha256: Option<String>,
}

#[derive(Debug, FromRow)]
struct ManagedV1LedgerReplayRow {
    task_id: String,
    payer_user: String,
    provider_worker_id: Option<String>,
    provider_user: Option<String>,
    kind: String,
    amount_cpt: i64,
    currency: String,
    status: String,
}

#[derive(Debug, FromRow)]
struct ManagedV1ReplicaPayoutReplayRow {
    hold_id: Uuid,
    task_id: String,
    attempt_id: Uuid,
    replica_id: String,
    worker_id: String,
    provider_user: Option<String>,
    usage_units: i64,
    payout_amount_cpt: i64,
    eligible: bool,
    result_digest: Option<String>,
    result_status: Option<String>,
    rejection_reason: Option<String>,
    idempotency_key: String,
}

struct ManagedV1LedgerEntry<'a> {
    task_id: &'a str,
    payer_user: &'a str,
    provider_worker_id: Option<&'a str>,
    provider_user: Option<&'a str>,
    kind: &'a str,
    amount_cpt: i64,
    idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedConsensusAssignment {
    pub replica_id: String,
    pub worker_id: String,
    pub worker_ip: String,
    pub attempt_id: Uuid,
    pub execution_id: String,
    pub round_id: String,
    pub worker_attempt_id: String,
    pub request_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedConsensusObservationOutcome {
    Recorded,
    Duplicate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedConsensusStopTarget {
    pub worker_id: String,
    pub worker_ip: String,
    pub execution_id: String,
    pub worker_attempt_id: String,
    pub idempotency_key: String,
    pub request_digest: String,
    pub round_id: String,
    pub replica_id: String,
}

type ManagedConsensusStopTargetRow = (String, String, String, String, String, String, String, Uuid);
type ManagedConsensusObservationRow = (
    Uuid,
    Option<String>,
    Option<Vec<u8>>,
    Option<bool>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);
type ManagedConsensusTaskRow = (
    Uuid,
    String,
    String,
    i64,
    bool,
    Option<Uuid>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Nodepool-owned immutable identity and lifecycle state for one general-
/// compute artifact. Attempt manifests may rotate, but this row does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneralComputeArtifactState {
    pub artifact_id: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub expected_chunk_count: u64,
    pub availability_status: String,
    pub complete: bool,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Nodepool-owned lease for one general-compute transfer attempt. A Worker
/// never chooses the generation; it is allocated transactionally when the
/// task assignment changes and is revoked before redispatch.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct GeneralComputeTransferLease {
    pub task_id: String,
    pub execution_id: String,
    pub attempt_id: String,
    pub worker_id: String,
    pub generation: i64,
    pub state: String,
    pub expires_at: Option<DateTime<Utc>>,
}

impl GeneralComputeTransferLease {
    pub fn matches_assignment(
        &self,
        task_id: &str,
        execution_id: &str,
        attempt_id: &str,
        worker_id: &str,
    ) -> bool {
        self.state == "active"
            && self.task_id == task_id
            && self.execution_id == execution_id
            && self.attempt_id == attempt_id
            && self.worker_id == worker_id
            && self.generation > 0
            && self.expires_at.is_none_or(|expiry| expiry > Utc::now())
    }
}

/// Immutable Nodepool-owned capability binding for one managed GPU attempt.
/// The registration and selected device are captured together at assignment;
/// mutable Worker registration changes cannot rewrite this attempt's trust
/// boundary or strand its terminal result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedGpuAttemptBinding {
    pub capability_snapshot_json: String,
    pub selected_gpu: ManagedGpuCapability,
}

/// Who owns a managed GPU terminal failure. Worker-owned typed results affect
/// reputation and attestations; Nodepool-owned synthetic results do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedGpuFailureAttribution {
    Worker,
    Nodepool,
}

#[derive(Debug, thiserror::Error)]
enum ManagedGpuAttemptBindingError {
    #[error("managed GPU capability binding is not UTF-8: {0}")]
    InvalidUtf8(String),
    #[error("managed GPU capability binding is malformed: {0}")]
    MalformedSnapshot(String),
    #[error("managed GPU selected device is malformed: {0}")]
    MalformedSelectedGpu(String),
    #[error("managed GPU selected device is invalid: {0}")]
    InvalidSelectedGpu(String),
}

fn managed_gpu_task_status(status: ManagedGpuStatus) -> &'static str {
    match status {
        ManagedGpuStatus::Cancelled => "CANCELLED",
        ManagedGpuStatus::TimedOut => "TIMED_OUT",
        ManagedGpuStatus::Failed
        | ManagedGpuStatus::ResourceExhausted
        | ManagedGpuStatus::BackendUnavailable => "FAILED",
        ManagedGpuStatus::Completed => unreachable!("completed status has no failure task status"),
    }
}

const PLATFORM_FEE_BPS: i64 = general_compute_runtime::managed_budget::PLATFORM_FEE_BPS; // 10%
const GENERAL_COMPUTE_BILLING_VERSION: &str = "billing-v1";
const GENERAL_COMPUTE_COST_MODEL_VERSION: &str = "cost-v1";
const MANAGED_CONSENSUS_BILLING_VERSION: &str = "consensus-billing-v1";
const MANAGED_CONSENSUS_COST_MODEL_VERSION: &str = "consensus-reservation-v1";
const MANAGED_CONSENSUS_V1_LEGACY_BILLING_VERSION: &str = "hcode-billing-v1";
const MANAGED_CONSENSUS_V1_BILLING_VERSION: &str = "hcode-billing-v2-total-budget";
const MANAGED_CONSENSUS_V1_COST_MODEL_VERSION: &str =
    general_compute_runtime::MANAGED_DSL_V1_COST_MODEL_VERSION;
/// Settlement rule from v2 on: a task that ends without a certificate is not charged. New
/// holds use this identity. Holds created earlier keep their v1 rule.
const MANAGED_CONSENSUS_V2_BILLING_VERSION: &str = "hcode-billing-v3-failed-no-charge";
const MANAGED_CONSENSUS_V2_COST_MODEL_VERSION: &str =
    general_compute_runtime::MANAGED_DSL_V2_COST_MODEL_VERSION;
pub const MANAGED_CONSENSUS_POLICY_PENDING_MESSAGE: &str = "awaiting managed consensus policy";
const MANAGED_CONSENSUS_SETTLEMENT_BASIS: &str = "nodepool-reservation";
const MANAGED_CONSENSUS_V1_SETTLEMENT_BASIS: &str = "accepted-replica-executed-ops";
pub(crate) const MIN_WORKER_REPUTATION_SCORE: i32 = 20;

/// Nodepool-owned settlement evidence for an alpha general-compute result.
/// Worker usage remains an unverified claim; the amount is the task's fixed
/// reservation and never a worker-selected variable price.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GeneralComputeSettlement {
    worker_id: String,
    execution_id: String,
    attempt_id: String,
    idempotency_key: String,
    request_digest: String,
    billing_version: String,
    cost_model_version: String,
    usage_claim_json: Vec<u8>,
    evidence_level: String,
    basis: String,
    amount_cpt: i64,
}

/// Nodepool-owned settlement evidence for the independent managed GPU route.
/// Worker usage remains an unverified claim; the amount is the task's fixed
/// reservation and never a worker-selected variable price.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ManagedGpuSettlement {
    worker_id: String,
    execution_id: String,
    attempt_id: String,
    idempotency_key: String,
    request_digest: String,
    attempt_generation: i64,
    billing_version: String,
    cost_model_version: String,
    usage_claim_json: Vec<u8>,
    evidence_level: String,
    basis: String,
    amount_cpt: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManagedV1ReplicaEvidence {
    replica_id: String,
    worker_id: String,
    provider_user: Option<String>,
    usage_units: i64,
    result_digest: Option<String>,
    result_status: Option<String>,
    valid: bool,
    rejection_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManagedV1ReplicaPayout {
    replica_id: String,
    worker_id: String,
    provider_user: Option<String>,
    usage_units: i64,
    payout_amount_cpt: i64,
    eligible: bool,
    result_digest: Option<String>,
    result_status: Option<String>,
    rejection_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManagedV1SettlementPlan {
    reserved_usage_cpt: i64,
    reserved_fee_cpt: i64,
    held_total_cpt: i64,
    actual_usage_cpt: i64,
    actual_fee_cpt: i64,
    charged_amount_cpt: i64,
    refund_cpt: i64,
    terminal_outcome: String,
    plan_hash: String,
    payouts: Vec<ManagedV1ReplicaPayout>,
}

// The v1 budget arithmetic lives in `general_compute_runtime::managed_budget` so the
// Master's dry run and the CLI quote with the same functions the scheduler settles with.
fn managed_v1_fee(amount_cpt: i64) -> Result<i64> {
    Ok(general_compute_runtime::managed_budget::fee(amount_cpt)?)
}

/// Calculate the worst-case v1 hold from a per-replica allowance. This is also
/// the persisted-hold formula used to settle historical in-progress attempts.
pub fn managed_v1_worst_case_hold(max_cpt: i64, replica_count: u16) -> Result<(i64, i64, i64)> {
    Ok(general_compute_runtime::managed_budget::worst_case_hold(
        max_cpt,
        replica_count,
    )?)
}

/// Derive the largest equal per-replica allowance that fits a task-total v1
/// budget, including the platform fee on aggregate replica usage.
/// Returns (per-replica allowance, reserved usage, reserved fee, total hold).
pub fn managed_v1_total_budget_hold(
    task_max_cpt: i64,
    replica_count: u16,
) -> Result<(i64, i64, i64, i64)> {
    Ok(general_compute_runtime::managed_budget::total_budget_hold(
        task_max_cpt,
        replica_count,
    )?)
}

fn validate_managed_v1_held_allowance(allowance: ManagedV1HeldAllowance<'_>) -> Result<i64> {
    if allowance.replica_allowance_cpt <= 0
        || !(2..=7).contains(&allowance.replica_count)
        || !matches!(
            allowance.billing_version,
            MANAGED_CONSENSUS_V1_LEGACY_BILLING_VERSION
                | MANAGED_CONSENSUS_V1_BILLING_VERSION
                | MANAGED_CONSENSUS_V2_BILLING_VERSION
        )
        || !matches!(
            allowance.cost_model_version,
            MANAGED_CONSENSUS_V1_COST_MODEL_VERSION | MANAGED_CONSENSUS_V2_COST_MODEL_VERSION
        )
        || allowance.settlement_basis != MANAGED_CONSENSUS_V1_SETTLEMENT_BASIS
    {
        anyhow::bail!("managed v1 held allowance metadata is invalid");
    }
    let replica_count = u16::try_from(allowance.replica_count)
        .map_err(|_| anyhow::anyhow!("managed v1 held replica count is invalid"))?;
    let expected = managed_v1_worst_case_hold(allowance.replica_allowance_cpt, replica_count)?;
    if expected
        != (
            allowance.reserved_usage_cpt,
            allowance.reserved_fee_cpt,
            allowance.held_total_cpt,
        )
    {
        anyhow::bail!("managed v1 held allowance reservation is inconsistent");
    }
    Ok(allowance.replica_allowance_cpt)
}

fn validate_managed_v1_hold_budget_values(
    task_max_cpt: i64,
    billed_amount: i64,
    replica_allowance_cpt: i64,
    held_total_cpt: i64,
    billing_version: &str,
) -> Result<()> {
    if billing_version == MANAGED_CONSENSUS_V1_LEGACY_BILLING_VERSION {
        if replica_allowance_cpt != task_max_cpt {
            anyhow::bail!("legacy managed v1 allowance is not bound to the task cap");
        }
    } else if billing_version == MANAGED_CONSENSUS_V1_BILLING_VERSION
        || billing_version == MANAGED_CONSENSUS_V2_BILLING_VERSION
    {
        let total = billed_amount
            .checked_add(held_total_cpt)
            .ok_or_else(|| anyhow::anyhow!("managed v1 task-total hold calculation overflowed"))?;
        if task_max_cpt <= 0 || billed_amount < 0 || total > task_max_cpt {
            anyhow::bail!("managed v1 hold exceeds the remaining task-total budget");
        }
    }
    Ok(())
}

fn validate_managed_v1_hold_budget(
    task: &ManagedV1TaskSettlementRow,
    hold: &ManagedV1UsageHoldRow,
) -> Result<()> {
    validate_managed_v1_hold_budget_values(
        task.max_cpt,
        task.billed_amount,
        hold.max_cpt,
        hold.held_total_cpt,
        &hold.billing_version,
    )
}

fn reject_managed_v1_evidence(
    valid: &mut bool,
    rejection_reason: &mut Option<String>,
    reason: &str,
) {
    if *valid {
        *rejection_reason = Some(reason.to_owned());
    }
    *valid = false;
}

/// Locks a Worker's queue row and refuses when every execution slot is in use.
/// Active reservations and legacy assignments both count against capacity.
async fn ensure_consensus_worker_slot(
    tx: &mut Transaction<'_, Postgres>,
    worker_id: &str,
) -> Result<()> {
    let capacity: Option<i32> = sqlx::query_scalar(
        "SELECT queue_capacity FROM worker_nodes WHERE worker_id = $1 FOR UPDATE",
    )
    .bind(worker_id)
    .fetch_optional(&mut **tx)
    .await?;
    let capacity = capacity
        .ok_or_else(|| anyhow::anyhow!("consensus Worker {worker_id} is not registered"))?
        .max(1) as i64;
    let active_reservations: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM managed_consensus_worker_reservations r
         JOIN managed_consensus_attempts a ON a.id = r.attempt_id
         JOIN tasks t ON t.managed_consensus_attempt_id = a.id
         WHERE r.worker_id = $1 AND r.state = 'active'
           AND a.state IN (
                'dispatching', 'running', 'stop_pending', 'cancel_pending',
                'quorum_stop_pending', 'shadow_stop_pending'
           )
           AND t.status IN ('ASSIGNED', 'RUNNING', 'FAILED', 'CANCELLED', 'COMPLETED', 'OBSERVED')",
    )
    .bind(worker_id)
    .fetch_one(&mut **tx)
    .await?;
    let active_legacy_assignments: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
         WHERE worker_id = $1 AND managed_consensus_attempt_id IS NULL
           AND status IN ('ASSIGNED', 'RUNNING')",
    )
    .bind(worker_id)
    .fetch_one(&mut **tx)
    .await?;
    if active_reservations + active_legacy_assignments >= capacity {
        anyhow::bail!("consensus Worker {worker_id} has no available execution slot");
    }
    Ok(())
}

/// Deadline after one replica escalation: the current deadline plus one attempt
/// timeout, capped at twice the timeout measured from creation. `None` means the
/// cap leaves no window, so a further replica could not run.
fn escalated_attempt_deadline(
    created_at: DateTime<Utc>,
    deadline: DateTime<Utc>,
    timeout: chrono::Duration,
) -> Option<DateTime<Utc>> {
    let cap = created_at + timeout + timeout;
    let extended = std::cmp::min(deadline + timeout, cap);
    (extended > deadline).then_some(extended)
}

fn plan_managed_v1_settlement(
    max_cpt: i64,
    replica_count: i32,
    terminal_outcome: &str,
    certificate_digest: Option<&str>,
    evidence: &[ManagedV1ReplicaEvidence],
    cost_model_version: &str,
) -> Result<ManagedV1SettlementPlan> {
    if max_cpt <= 0 {
        anyhow::bail!("managed v1 settlement allowance must be positive");
    }
    // A replica that was never dispatched has no row and no evidence. Its share of
    // the hold is returned through refund_cpt.
    if replica_count <= 0
        || evidence.is_empty()
        || evidence.len() > usize::try_from(replica_count).unwrap_or(0)
    {
        anyhow::bail!("managed v1 settlement replica count is inconsistent");
    }
    if terminal_outcome.trim().is_empty() {
        anyhow::bail!("managed v1 settlement outcome is missing");
    }
    let reserved_usage_cpt = max_cpt
        .checked_mul(i64::from(replica_count))
        .ok_or_else(|| anyhow::anyhow!("managed v1 reserved usage calculation overflowed"))?;
    let reserved_fee_cpt = managed_v1_fee(reserved_usage_cpt)?;
    let held_total_cpt = reserved_usage_cpt
        .checked_add(reserved_fee_cpt)
        .ok_or_else(|| anyhow::anyhow!("managed v1 hold calculation overflowed"))?;
    let mut actual_usage_cpt = 0_i64;
    let mut payouts = Vec::with_capacity(evidence.len());
    for item in evidence {
        let usage_units = item.usage_units.max(0);
        let payout_amount_cpt = if item.valid { usage_units } else { 0 };
        if item.valid {
            actual_usage_cpt = actual_usage_cpt
                .checked_add(usage_units)
                .ok_or_else(|| anyhow::anyhow!("managed v1 usage aggregation overflowed"))?;
        }
        payouts.push(ManagedV1ReplicaPayout {
            replica_id: item.replica_id.clone(),
            worker_id: item.worker_id.clone(),
            provider_user: item.provider_user.clone(),
            usage_units,
            payout_amount_cpt,
            eligible: item.valid,
            result_digest: item.result_digest.clone(),
            result_status: item.result_status.clone(),
            rejection_reason: item.rejection_reason.clone(),
        });
    }
    payouts.sort_by(|left, right| left.replica_id.cmp(&right.replica_id));
    if actual_usage_cpt > reserved_usage_cpt {
        anyhow::bail!("managed v1 usage exceeds the reserved amount");
    }
    let actual_fee_cpt = managed_v1_fee(actual_usage_cpt)?;
    let charged_amount_cpt = actual_usage_cpt
        .checked_add(actual_fee_cpt)
        .ok_or_else(|| anyhow::anyhow!("managed v1 charge calculation overflowed"))?;
    let refund_cpt = held_total_cpt
        .checked_sub(charged_amount_cpt)
        .ok_or_else(|| anyhow::anyhow!("managed v1 settlement charge exceeds the hold"))?;
    let hash_payload = serde_json::json!({
        "version": cost_model_version,
        "reserved_usage_cpt": reserved_usage_cpt,
        "reserved_fee_cpt": reserved_fee_cpt,
        "held_total_cpt": held_total_cpt,
        "actual_usage_cpt": actual_usage_cpt,
        "actual_fee_cpt": actual_fee_cpt,
        "charged_amount_cpt": charged_amount_cpt,
        "refund_cpt": refund_cpt,
        "terminal_outcome": terminal_outcome,
        "certificate_digest": certificate_digest,
        "payouts": payouts.iter().map(|payout| serde_json::json!({
            "replica_id": payout.replica_id,
            "worker_id": payout.worker_id,
            "provider_user": payout.provider_user,
            "usage_units": payout.usage_units,
            "payout_amount_cpt": payout.payout_amount_cpt,
            "eligible": payout.eligible,
            "result_digest": payout.result_digest,
            "result_status": payout.result_status,
            "rejection_reason": payout.rejection_reason,
        })).collect::<Vec<_>>(),
    });
    let plan_hash = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(serde_json::to_vec(&hash_payload)?))
    );
    Ok(ManagedV1SettlementPlan {
        reserved_usage_cpt,
        reserved_fee_cpt,
        held_total_cpt,
        actual_usage_cpt,
        actual_fee_cpt,
        charged_amount_cpt,
        refund_cpt,
        terminal_outcome: terminal_outcome.to_owned(),
        plan_hash,
        payouts,
    })
}

fn managed_v1_replica_assignment_identity_matches(
    task_id: &str,
    attempt: &ManagedConsensusAttempt,
    replica: &ManagedConsensusReplica,
) -> bool {
    replica.task_id == task_id
        && replica.attempt_id == attempt.id
        && replica.execution_id == attempt.execution_id
        && replica.worker_attempt_id == format!("{}:{}", attempt.round_id, replica.replica_id)
        && replica.request_digest == attempt.request_digest
}

fn classify_managed_v1_replica_evidence(
    task_id: &str,
    task: &ManagedV1TaskSettlementRow,
    attempt: &ManagedConsensusAttempt,
    replica: &ManagedConsensusReplica,
    replica_allowance_cpt: i64,
) -> ManagedV1ReplicaEvidence {
    let mut valid = true;
    let mut rejection_reason = None;
    let mut result_status = None;
    let provider_user =
        (!replica.provider_user.trim().is_empty()).then(|| replica.provider_user.trim().to_owned());
    let usage_units = replica.usage_units.unwrap_or_default();

    if !managed_v1_replica_assignment_identity_matches(task_id, attempt, replica) {
        reject_managed_v1_evidence(
            &mut valid,
            &mut rejection_reason,
            "replica assignment identity is stale or inconsistent",
        );
    }
    if !matches!(replica.state.as_str(), "reported" | "failed") {
        reject_managed_v1_evidence(
            &mut valid,
            &mut rejection_reason,
            "replica did not report a terminal result",
        );
    }
    let Some(result_json) = replica.result_json.as_deref() else {
        reject_managed_v1_evidence(
            &mut valid,
            &mut rejection_reason,
            "replica result is missing",
        );
        return ManagedV1ReplicaEvidence {
            replica_id: replica.replica_id.clone(),
            worker_id: replica.worker_id.clone(),
            provider_user,
            usage_units,
            result_digest: replica.result_digest.clone(),
            result_status,
            valid,
            rejection_reason,
        };
    };
    if result_json.len() > hivemind_proto::MANAGED_CONSENSUS_RESULT_MAX_BYTES {
        reject_managed_v1_evidence(
            &mut valid,
            &mut rejection_reason,
            "replica result exceeds the byte limit",
        );
    }
    let result = match hivemind_proto::ManagedConsensusResult::decode(result_json) {
        Ok(result) => {
            result_status = Some(result.status.clone());
            Some(result)
        }
        Err(_) => {
            reject_managed_v1_evidence(
                &mut valid,
                &mut rejection_reason,
                "replica result is malformed",
            );
            None
        }
    };
    if let Some(result) = result {
        let completed = result.status == "completed";
        let result_digest = hivemind_proto::managed_consensus_result_digest(&result);
        let expected_backend = managed_consensus_backend_id(
            task.runtime.as_deref(),
            task.managed_dsl_backend_id.as_deref(),
        );
        let expected_semantics = managed_consensus_semantics_digest(
            task.runtime.as_deref(),
            task.managed_dsl_semantics_manifest_sha256.as_deref(),
        );
        let expected_source_digest = hivemind_managed_consensus::digest_hex(
            task.task_source.as_deref().unwrap_or_default().as_bytes(),
        );
        let expected_input_digest = hivemind_managed_consensus::digest_hex(
            task.torrent_source
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        let usage_matches = replica.usage_units.is_some()
            && replica.executed_ops.is_some()
            && usage_units >= 0
            && replica.executed_ops == replica.usage_units
            && u64::try_from(usage_units).ok() == Some(result.usage_units)
            && u64::try_from(usage_units).ok() == Some(result.executed_ops);
        if result.encode_to_vec() != result_json
            || result.protocol_version
                != u32::from(hivemind_managed_consensus::CONSENSUS_PROTOCOL_VERSION)
            || !matches!(result.status.as_str(), "completed" | "failed")
            || replica.success != Some(completed)
            || (completed && replica.state != "reported")
            || (!completed && replica.state != "failed")
            || result.output_bytes != result.output.len() as u64
            || replica.output_bytes != i64::try_from(result.output_bytes).ok()
            || replica.result_digest.as_deref() != Some(result_digest.as_str())
            || !hivemind_models::is_usage_settled(Some(&result.runtime))
            || Some(result.runtime.as_str()) != task.runtime.as_deref().map(str::trim)
            || result.backend_id != expected_backend
            || result.semantics_manifest_sha256 != expected_semantics
            || result.source_sha256 != expected_source_digest
            || result.input_sha256 != expected_input_digest
            || !usage_matches
            || usage_units > replica_allowance_cpt
            || hivemind_proto::validate_output_artifact_claims(&result.output_artifacts).is_err()
            || (!completed && !result.output_artifacts.is_empty())
        {
            reject_managed_v1_evidence(
                &mut valid,
                &mut rejection_reason,
                "replica result evidence is invalid",
            );
        }
    }
    ManagedV1ReplicaEvidence {
        replica_id: replica.replica_id.clone(),
        worker_id: replica.worker_id.clone(),
        provider_user,
        usage_units,
        result_digest: replica.result_digest.clone(),
        result_status,
        valid,
        rejection_reason,
    }
}

/// Retries for a settlement transaction that loses a deadlock. Account-lock ordering
/// removes the cycle, so retries only cover a residual conflict.
const SETTLEMENT_DEADLOCK_ATTEMPTS: u32 = 3;

/// Runs a settlement transaction body again after a deadlock, at most `attempts` times
/// in total. Each run must begin its own transaction, so a rolled-back run leaves no
/// partial state and the retry starts fresh.
async fn retry_on_deadlock<T, F, Fut>(attempts: u32, mut run: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 1;
    loop {
        match run().await {
            Err(error)
                if attempt < attempts && hivemind_database::postgres::is_deadlock_error(&error) =>
            {
                tracing::warn!(attempt, "settlement transaction deadlocked; retrying");
                tokio::time::sleep(std::time::Duration::from_millis(10 * u64::from(attempt))).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// Replica rows an attempt must hold at settlement, when its initial count was persisted:
/// the initial set plus every replica added since. `None` marks an attempt created before
/// the count was persisted, which keeps the relaxed bounds.
async fn persisted_replica_rows(
    conn: &mut sqlx::PgConnection,
    attempt_id: Uuid,
) -> Result<Option<i64>> {
    let (initial, added): (Option<i32>, i32) = sqlx::query_as(
        "SELECT initial_replicas, added_replicas FROM managed_consensus_attempts WHERE id = $1",
    )
    .bind(attempt_id)
    .fetch_one(conn)
    .await?;
    Ok(initial.map(|initial| i64::from(initial) + i64::from(added)))
}

/// Users whose balances a settlement changes: the owner, who receives any refund, and
/// each eligible provider that receives a payout.
fn settlement_account_names<'a>(owner: &'a str, plan: &'a ManagedV1SettlementPlan) -> Vec<&'a str> {
    std::iter::once(owner)
        .chain(
            plan.payouts
                .iter()
                .filter(|payout| payout.eligible && payout.payout_amount_cpt > 0)
                .filter_map(|payout| payout.provider_user.as_deref()),
        )
        .collect()
}

async fn apply_managed_v1_settlement(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    owner: &str,
    hold: &ManagedV1UsageHoldRow,
    attempt_id: Uuid,
    plan: &ManagedV1SettlementPlan,
    certificate_id: Option<Uuid>,
) -> Result<()> {
    if hold.reserved_usage_cpt != plan.reserved_usage_cpt
        || hold.reserved_fee_cpt != plan.reserved_fee_cpt
        || hold.held_total_cpt != plan.held_total_cpt
    {
        anyhow::bail!("managed v1 usage hold does not match the settlement plan");
    }
    let accounts = settlement_account_names(owner, plan);
    hivemind_database::postgres::lock_user_accounts(tx, &accounts).await?;
    let key_prefix = format!("hcode:{}:{}", hold.task_id, attempt_id.simple());
    if plan.charged_amount_cpt > 0 {
        insert_managed_v1_ledger_entry(
            tx,
            &ManagedV1LedgerEntry {
                task_id,
                payer_user: owner,
                provider_worker_id: None,
                provider_user: None,
                kind: "payer_debit",
                amount_cpt: plan.charged_amount_cpt,
                idempotency_key: format!("{key_prefix}:payer-debit"),
            },
        )
        .await?;
    }
    if plan.actual_fee_cpt > 0 {
        insert_managed_v1_ledger_entry(
            tx,
            &ManagedV1LedgerEntry {
                task_id,
                payer_user: owner,
                provider_worker_id: None,
                provider_user: None,
                kind: "platform_fee",
                amount_cpt: plan.actual_fee_cpt,
                idempotency_key: format!("{key_prefix}:platform-fee"),
            },
        )
        .await?;
    }
    for payout in &plan.payouts {
        let payout_key = format!("{key_prefix}:{}:provider-credit", payout.replica_id);
        insert_managed_v1_replica_payout(tx, hold.id, task_id, attempt_id, payout, &payout_key)
            .await?;
        if payout.eligible && payout.payout_amount_cpt > 0 {
            let provider_user = payout.provider_user.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "managed v1 provider account is missing for Worker {}",
                    payout.worker_id
                )
            })?;
            let provider_balance_limit = i64::MAX - payout.payout_amount_cpt;
            let credited = sqlx::query(
                "UPDATE users SET balance = balance + $1, updated_at = NOW()
                 WHERE username = $2 AND is_active = true AND balance <= $3",
            )
            .bind(payout.payout_amount_cpt)
            .bind(provider_user)
            .bind(provider_balance_limit)
            .execute(&mut **tx)
            .await?
            .rows_affected()
                == 1;
            if !credited {
                anyhow::bail!("managed v1 provider account is unavailable");
            }
            insert_managed_v1_ledger_entry(
                tx,
                &ManagedV1LedgerEntry {
                    task_id,
                    payer_user: owner,
                    provider_worker_id: Some(&payout.worker_id),
                    provider_user: Some(provider_user),
                    kind: "provider_credit",
                    amount_cpt: payout.payout_amount_cpt,
                    idempotency_key: payout_key.clone(),
                },
            )
            .await?;
        }
    }
    if plan.refund_cpt > 0 {
        let owner_balance_limit = i64::MAX - plan.refund_cpt;
        let refunded = sqlx::query(
            "UPDATE users SET balance = balance + $1, updated_at = NOW()
             WHERE username = $2 AND is_active = true AND balance <= $3",
        )
        .bind(plan.refund_cpt)
        .bind(owner)
        .bind(owner_balance_limit)
        .execute(&mut **tx)
        .await?
        .rows_affected()
            == 1;
        if !refunded {
            anyhow::bail!("managed v1 payer account is unavailable for hold refund");
        }
        insert_managed_v1_ledger_entry(
            tx,
            &ManagedV1LedgerEntry {
                task_id,
                payer_user: owner,
                provider_worker_id: None,
                provider_user: None,
                kind: "payer_refund",
                amount_cpt: plan.refund_cpt,
                idempotency_key: format!("{key_prefix}:payer-refund"),
            },
        )
        .await?;
    }
    let hold_updated = sqlx::query(
        "UPDATE managed_consensus_usage_holds
         SET actual_usage_cpt = $2, actual_fee_cpt = $3,
             charged_amount_cpt = $4, refund_cpt = $5,
             state = 'settled', terminal_outcome = $6,
             certificate_id = $7, settlement_plan_hash = $8, settled_at = NOW()
         WHERE id = $1 AND state = 'held'",
    )
    .bind(hold.id)
    .bind(plan.actual_usage_cpt)
    .bind(plan.actual_fee_cpt)
    .bind(plan.charged_amount_cpt)
    .bind(plan.refund_cpt)
    .bind(&plan.terminal_outcome)
    .bind(certificate_id)
    .bind(&plan.plan_hash)
    .execute(&mut **tx)
    .await?;
    if hold_updated.rows_affected() != 1 {
        anyhow::bail!("managed v1 usage hold changed before settlement");
    }
    Ok(())
}

async fn settle_managed_v1_hold_without_certificate(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    attempt_id: Uuid,
    terminal_outcome: &str,
) -> Result<bool> {
    let task = sqlx::query_as::<_, ManagedV1TaskSettlementRow>(
        "SELECT id, status, owner, max_cpt, billed_amount,
                managed_consensus_attempt_id, runtime, task_source, torrent_source,
                managed_dsl_backend_id, managed_dsl_semantics_manifest_sha256,
                managed_certificate_id, managed_result_digest, output,
                managed_executed_ops
         FROM tasks WHERE task_id = $1 FOR UPDATE",
    )
    .bind(task_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(task) = task else {
        return Ok(false);
    };
    if !hivemind_models::is_usage_settled(task.runtime.as_deref()) {
        return Ok(false);
    }
    let attempt = sqlx::query_as::<_, ManagedConsensusAttempt>(
        "SELECT id, task_id, execution_id, round_id, request_digest,
                replica_count, quorum, mode, state, deadline
         FROM managed_consensus_attempts
         WHERE id = $1 AND task_id = $2 FOR UPDATE",
    )
    .bind(attempt_id)
    .bind(task_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| anyhow::anyhow!("managed v1 settlement attempt was not found"))?;
    if task.managed_consensus_attempt_id != Some(attempt.id) {
        anyhow::bail!("managed v1 settlement attempt is not active for the task");
    }
    if attempt.mode == "observe" {
        return Ok(false);
    }
    if attempt.mode != "enforce" {
        anyhow::bail!("managed v1 settlement attempt mode is invalid");
    }
    let hold = sqlx::query_as::<_, ManagedV1UsageHoldRow>(
        "SELECT id, task_id, attempt_id, owner, max_cpt, replica_count,
                reserved_usage_cpt, reserved_fee_cpt, held_total_cpt, state,
                certificate_id, billing_version, cost_model_version, settlement_basis
         FROM managed_consensus_usage_holds
         WHERE task_id = $1 AND attempt_id = $2
         FOR UPDATE",
    )
    .bind(task_id)
    .bind(attempt_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| anyhow::anyhow!("managed v1 usage hold is missing"))?;
    if hold.state != "held" {
        return Ok(false);
    }
    if hold.task_id != task_id
        || hold.attempt_id != attempt.id
        || hold.owner != task.owner
        || hold.max_cpt <= 0
        || hold.replica_count != attempt.replica_count
    {
        anyhow::bail!("managed v1 usage hold is not bound to the active attempt");
    }
    validate_managed_v1_held_allowance(hold.held_allowance())?;
    validate_managed_v1_hold_budget(&task, &hold)?;
    if hold.certificate_id.is_some() {
        anyhow::bail!("managed v1 usage hold has a conflicting certificate");
    }
    let replicas = sqlx::query_as::<_, ManagedConsensusReplica>(
        "SELECT r.id, r.task_id, r.attempt_id, r.replica_id, r.worker_id,
                r.worker_ip, r.provider_user, r.execution_id, r.worker_attempt_id, r.request_digest,
                r.transfer_generation, r.state, r.success, r.result_digest,
                r.output_bytes, r.result_json, r.usage_units, r.executed_ops
         FROM managed_consensus_replicas r
         WHERE r.task_id = $1 AND r.attempt_id = $2
         ORDER BY r.replica_id
         FOR UPDATE",
    )
    .bind(task_id)
    .bind(attempt_id)
    .fetch_all(&mut **tx)
    .await?;
    match persisted_replica_rows(tx, attempt.id).await? {
        Some(expected) if i64::try_from(replicas.len()).ok() != Some(expected) => {
            anyhow::bail!("managed v1 attempt does not contain the persisted replica set");
        }
        Some(_) => {}
        None if replicas.is_empty()
            || replicas.len() > usize::try_from(attempt.replica_count).unwrap_or(0) =>
        {
            anyhow::bail!("managed v1 attempt does not contain the assigned replica set");
        }
        None => {}
    }
    let mut evidence: Vec<_> = replicas
        .iter()
        .map(|replica| {
            classify_managed_v1_replica_evidence(task_id, &task, &attempt, replica, hold.max_cpt)
        })
        .collect();
    if hold.billing_version == MANAGED_CONSENSUS_V2_BILLING_VERSION {
        // From v2 on, a task that ends without a certificate is not charged, so no
        // replica work is billable. The usage is still recorded in the payout rows.
        for item in &mut evidence {
            item.valid = false;
            item.rejection_reason = Some("task ended without a certificate".to_owned());
        }
    }
    let plan = plan_managed_v1_settlement(
        hold.max_cpt,
        attempt.replica_count,
        terminal_outcome,
        None,
        &evidence,
        &hold.cost_model_version,
    )?;
    apply_managed_v1_settlement(tx, task_id, &task.owner, &hold, attempt.id, &plan, None).await?;
    let billed_amount = task
        .billed_amount
        .checked_add(plan.charged_amount_cpt)
        .ok_or_else(|| anyhow::anyhow!("managed v1 billed amount overflowed"))?;
    let executed_ops = task
        .managed_executed_ops
        .checked_add(plan.actual_usage_cpt)
        .ok_or_else(|| anyhow::anyhow!("managed v1 executed usage overflowed"))?;
    let updated = sqlx::query(
        "UPDATE tasks SET billing_settled = true, billed_amount = $2,
            managed_executed_ops = $3, last_update = NOW()
         WHERE task_id = $1 AND managed_consensus_attempt_id = $4",
    )
    .bind(task_id)
    .bind(billed_amount)
    .bind(executed_ops)
    .bind(attempt.id)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() != 1 {
        anyhow::bail!("managed v1 task changed before terminal settlement");
    }
    Ok(true)
}

fn managed_consensus_backend_id(task_runtime: Option<&str>, backend_id: Option<&str>) -> String {
    if let Some(identity) = hivemind_models::usage_settled_identity(task_runtime) {
        return identity.0.to_owned();
    }
    backend_id
        .filter(|backend_id| !backend_id.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if task_runtime.map(str::trim)
                == Some(general_compute_runtime::MANAGED_DSL_RUNTIME_VERSION)
            {
                hivemind_managed_consensus::MANAGED_DSL_DEFAULT_BACKEND_ID.to_owned()
            } else {
                String::new()
            }
        })
}

fn managed_consensus_semantics_digest(
    task_runtime: Option<&str>,
    semantics_digest: Option<&str>,
) -> String {
    if let Some(identity) = hivemind_models::usage_settled_identity(task_runtime) {
        return identity.1.to_owned();
    }
    semantics_digest
        .filter(|digest| !digest.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if task_runtime.map(str::trim)
                == Some(general_compute_runtime::MANAGED_DSL_RUNTIME_VERSION)
            {
                hivemind_managed_consensus::MANAGED_DSL_DEFAULT_SEMANTICS_DIGEST.to_owned()
            } else {
                String::new()
            }
        })
}

fn consensus_request_digest(task: &Task, execution_id: &str, round_id: &str) -> String {
    let mut bytes = Vec::new();
    for value in [
        task.task_id.as_str(),
        execution_id,
        round_id,
        task.runtime.as_deref().unwrap_or_default(),
        task.task_source.as_deref().unwrap_or_default(),
        task.torrent_source.as_deref().unwrap_or_default(),
        task.managed_dsl_backend_id.as_deref().unwrap_or_default(),
        task.managed_dsl_semantics_manifest_sha256
            .as_deref()
            .unwrap_or_default(),
        &task.max_cpt.to_string(),
    ] {
        bytes.extend_from_slice(&(value.len() as u64).to_be_bytes());
        bytes.extend_from_slice(value.as_bytes());
    }
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

impl TaskRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) fn is_worker_trusted(score: i32, banned: bool) -> bool {
        !banned && score >= MIN_WORKER_REPUTATION_SCORE
    }

    pub(crate) async fn trusted_workers(&self, workers: &[WorkerNode]) -> Result<Vec<WorkerNode>> {
        if workers.is_empty() {
            return Ok(vec![]);
        }

        let ids: Vec<String> = workers.iter().map(|w| w.worker_id.clone()).collect();
        let rows: Vec<(String, i32, bool)> = sqlx::query_as(
            "SELECT worker_id, score, banned
             FROM worker_reputation
             WHERE worker_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await?;

        let trust_map: std::collections::HashMap<String, (i32, bool)> = rows
            .into_iter()
            .map(|(worker_id, score, banned)| (worker_id, (score, banned)))
            .collect();

        Ok(workers
            .iter()
            .filter(|worker| match trust_map.get(&worker.worker_id) {
                Some((score, banned)) => Self::is_worker_trusted(*score, *banned),
                None => false,
            })
            .cloned()
            .collect())
    }

    /// Records why a queued managed task is waiting for Workers. Only queued rows change, and a
    /// message that is already current is not rewritten, so repeated dispatch passes stay cheap.
    pub(crate) async fn note_waiting_for_workers(
        &self,
        task_id: &str,
        message: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE tasks SET status_message = $2
             WHERE task_id = $1 AND status IN ('PENDING', 'QUEUED') AND worker_id IS NULL
               AND status_message IS DISTINCT FROM $2",
        )
        .bind(task_id)
        .bind(message)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Clears a waiting reason once the task has been placed on Workers.
    pub(crate) async fn clear_waiting_for_workers(&self, task_id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE tasks SET status_message = NULL
             WHERE task_id = $1 AND status_message LIKE 'Waiting for %'",
        )
        .bind(task_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn set_managed_consensus_policy(
        &self,
        task_id: &str,
        protocol_version: u32,
        replica_count: u16,
        quorum: u16,
        mode: &str,
    ) -> Result<()> {
        let policy = QuorumPolicy::new(replica_count, quorum)
            .map_err(|error| anyhow::anyhow!("invalid managed consensus policy: {error}"))?;
        if protocol_version != u32::from(hivemind_managed_consensus::CONSENSUS_PROTOCOL_VERSION) {
            anyhow::bail!("unsupported managed consensus protocol version");
        }
        if !matches!(mode, "observe" | "enforce") {
            anyhow::bail!("managed consensus mode must be observe or enforce");
        }
        let mut tx = self.pool.begin().await?;
        let task: Option<(Option<String>, String, bool, bool)> = sqlx::query_as(
            "SELECT runtime, status, deterministic, side_effects
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((runtime, status, deterministic, side_effects)) = task else {
            anyhow::bail!("cannot persist consensus policy for an unknown task");
        };
        if !matches!(
            runtime.as_deref().map(str::trim),
            Some("hcode" | "production_sandboxed_dsl" | "wasm-wasi-v1")
        ) {
            anyhow::bail!("managed consensus policy requires an active managed DSL runtime");
        }
        if !matches!(status.as_str(), "PENDING" | "QUEUED") {
            anyhow::bail!("managed consensus policy can only be assigned to a pending task");
        }
        if !deterministic || side_effects {
            anyhow::bail!(
                "managed consensus policy requires a deterministic side-effect-free task"
            );
        }
        sqlx::query(
            "INSERT INTO managed_consensus_policies
                (task_id, protocol_version, replica_count, quorum, deterministic_required, mode)
             VALUES ($1, $2, $3, $4, true, $5)
             ON CONFLICT (task_id) DO UPDATE SET
                protocol_version = EXCLUDED.protocol_version,
                replica_count = EXCLUDED.replica_count,
                quorum = EXCLUDED.quorum,
                deterministic_required = EXCLUDED.deterministic_required,
                mode = EXCLUDED.mode",
        )
        .bind(task_id)
        .bind(i32::from(protocol_version as u16))
        .bind(i32::from(policy.replica_count))
        .bind(i32::from(policy.required_quorum))
        .bind(mode)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE tasks SET status_message = NULL, last_update = NOW()
             WHERE task_id = $1 AND status_message = 'awaiting managed consensus policy'",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn managed_consensus_stop_targets(
        &self,
        task_id: &str,
        expected_attempt_id: Uuid,
    ) -> Result<Vec<ManagedConsensusStopTarget>> {
        Self::managed_consensus_stop_targets_with(&self.pool, task_id, expected_attempt_id).await
    }

    /// Reads the stop targets through any executor, so the expiry claim can read them
    /// inside its locked transaction.
    async fn managed_consensus_stop_targets_with<'e, E>(
        executor: E,
        task_id: &str,
        expected_attempt_id: Uuid,
    ) -> Result<Vec<ManagedConsensusStopTarget>>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let rows: Vec<ManagedConsensusStopTargetRow> = sqlx::query_as(
            "SELECT r.worker_id, r.worker_ip, r.execution_id, r.worker_attempt_id,
                    r.request_digest, a.round_id, r.replica_id, t.id
             FROM tasks t
             JOIN managed_consensus_attempts a
               ON a.id = t.managed_consensus_attempt_id
             JOIN managed_consensus_replicas r
               ON r.attempt_id = a.id
             WHERE t.task_id = $1
               AND t.managed_consensus_attempt_id = $2
               AND a.id = $2
               AND t.status IN ('ASSIGNED', 'RUNNING', 'FAILED', 'CANCELLED', 'COMPLETED', 'OBSERVED')
               AND a.state IN (
                    'dispatching', 'running', 'stop_pending', 'cancel_pending',
                    'quorum_stop_pending', 'shadow_stop_pending'
               )
               AND r.state IN ('assigned', 'running', 'stop_pending', 'cancel_pending')
             ORDER BY r.replica_id",
        )
        .bind(task_id)
        .bind(expected_attempt_id)
        .fetch_all(executor)
        .await?;
        rows.into_iter()
            .map(
                |(
                    worker_id,
                    worker_ip,
                    execution_id,
                    worker_attempt_id,
                    request_digest,
                    round_id,
                    replica_id,
                    task_uuid,
                )| {
                    if worker_ip.trim().is_empty() {
                        anyhow::bail!(
                            "managed consensus Worker {} has no routable endpoint",
                            worker_id
                        );
                    }
                    Ok(ManagedConsensusStopTarget {
                        worker_id,
                        worker_ip,
                        execution_id,
                        worker_attempt_id,
                        idempotency_key: format!("managed-consensus-v1:{}", task_uuid.simple()),
                        request_digest,
                        round_id,
                        replica_id,
                    })
                },
            )
            .collect()
    }

    /// Claims an attempt for timeout expiry. The attempt row is locked while its
    /// persisted deadline is checked and its stop targets are read. Escalation extends
    /// the deadline under the same row lock, so an extension that committed first makes
    /// the claim return `None`. An extension that waits sees the claimed deadline in its
    /// own guard and leaves the attempt running.
    pub(crate) async fn claim_managed_consensus_expiry(
        &self,
        task_id: &str,
        attempt_id: Uuid,
    ) -> Result<Option<(Vec<ManagedConsensusStopTarget>, DateTime<Utc>)>> {
        let mut tx = self.pool.begin().await?;
        let deadline: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT deadline FROM managed_consensus_attempts
             WHERE id = $1 AND task_id = $2
             FOR UPDATE",
        )
        .bind(attempt_id)
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(deadline) = deadline.filter(|deadline| *deadline <= Utc::now()) else {
            tx.commit().await?;
            return Ok(None);
        };
        let targets =
            Self::managed_consensus_stop_targets_with(&mut *tx, task_id, attempt_id).await?;
        tx.commit().await?;
        Ok(Some((targets, deadline)))
    }

    pub(crate) async fn managed_consensus_pending_stop_attempts(
        &self,
    ) -> Result<Vec<(Task, ManagedConsensusAttempt)>> {
        let attempts = sqlx::query_as::<_, ManagedConsensusAttempt>(
            "SELECT a.id, a.task_id, a.execution_id, a.round_id, a.request_digest,
                    a.replica_count, a.quorum, a.mode, a.state, a.deadline
             FROM managed_consensus_attempts a
             JOIN tasks t ON t.managed_consensus_attempt_id = a.id
             WHERE (
                    a.state = 'quorum_stop_pending'
                    AND t.status IN ('ASSIGNED', 'RUNNING')
               ) OR (
                    a.state IN ('stop_pending', 'cancel_pending', 'quorum_stop_pending', 'shadow_stop_pending')
                    AND t.status IN ('FAILED', 'CANCELLED', 'COMPLETED', 'OBSERVED')
               )
             ORDER BY a.updated_at",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut pending = Vec::with_capacity(attempts.len());
        for attempt in attempts {
            if let Some(task) = self.find_by_task_id(&attempt.task_id).await? {
                pending.push((task, attempt));
            }
        }
        Ok(pending)
    }

    pub(crate) async fn mark_managed_consensus_stop_pending(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        reason: &str,
    ) -> Result<Option<Task>> {
        self.mark_managed_consensus_stop_pending_guarded(task_id, attempt_id, reason, None)
            .await
    }

    /// Expiry counterpart of `mark_managed_consensus_stop_pending`. It applies the same
    /// claimed-deadline guard as `mark_managed_consensus_expired_no_quorum`.
    pub(crate) async fn mark_managed_consensus_expired_stop_pending(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        claimed_deadline: DateTime<Utc>,
        reason: &str,
    ) -> Result<Option<Task>> {
        self.mark_managed_consensus_stop_pending_guarded(
            task_id,
            attempt_id,
            reason,
            Some(claimed_deadline),
        )
        .await
    }

    async fn mark_managed_consensus_stop_pending_guarded(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        reason: &str,
        claimed_deadline: Option<DateTime<Utc>>,
    ) -> Result<Option<Task>> {
        let mut tx = self.pool.begin().await?;
        let current: Option<(String, Option<Uuid>)> = sqlx::query_as(
            "SELECT status, managed_consensus_attempt_id
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, current_attempt_id)) = current else {
            tx.commit().await?;
            return Ok(None);
        };
        if !matches!(status.as_str(), "ASSIGNED" | "RUNNING")
            || current_attempt_id != Some(attempt_id)
        {
            tx.commit().await?;
            return Ok(None);
        }
        let attempt = sqlx::query(
            "UPDATE managed_consensus_attempts
             SET state = 'stop_pending', failure_reason = $2, updated_at = NOW()
             WHERE id = $1 AND task_id = $3 AND state IN ('dispatching', 'running')
               AND ($4::timestamptz IS NULL OR deadline = $4)",
        )
        .bind(attempt_id)
        .bind(reason)
        .bind(task_id)
        .bind(claimed_deadline)
        .execute(&mut *tx)
        .await?;
        if attempt.rows_affected() != 1 {
            tx.commit().await?;
            return Ok(None);
        }
        sqlx::query(
            "UPDATE managed_consensus_replicas
             SET state = 'stop_pending', rejection_reason = $2
             WHERE task_id = $1 AND attempt_id = $3
               AND state IN ('assigned', 'running')",
        )
        .bind(task_id)
        .bind(reason)
        .bind(attempt_id)
        .execute(&mut *tx)
        .await?;
        let task = sqlx::query_as::<_, Task>(
            "UPDATE tasks SET status = 'FAILED',
                managed_consensus_state = 'stop_pending',
                managed_consensus_updated_at = NOW(), last_update = NOW(),
                status_message = $2, completed_at = NOW()
             WHERE task_id = $1 AND managed_consensus_attempt_id = $3
               AND status IN ('ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(task_id)
        .bind(reason)
        .bind(attempt_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(task)
    }

    pub(crate) async fn mark_managed_consensus_replica_stop_confirmed(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        replica_id: &str,
    ) -> Result<bool> {
        // A terminal report already proves that this replica is no longer running.
        // Preserve its evidence while making stop confirmation idempotent.
        let updated = sqlx::query(
            "UPDATE managed_consensus_replicas r
             SET state = CASE
                     WHEN r.state IN ('reported', 'failed', 'cancelled', 'superseded') THEN r.state
                     ELSE 'stopped'
                 END,
                 rejection_reason = CASE
                     WHEN r.state IN ('reported', 'failed', 'cancelled', 'superseded')
                         THEN r.rejection_reason
                     ELSE 'worker stop confirmed'
                 END
             FROM tasks t
             WHERE r.task_id = $1 AND r.attempt_id = $2 AND r.replica_id = $3
               AND t.task_id = r.task_id AND t.managed_consensus_attempt_id = r.attempt_id
               AND r.state IN (
                    'assigned', 'running', 'stop_pending', 'cancel_pending', 'stopped',
                    'reported', 'failed', 'cancelled', 'superseded'
               )",
        )
        .bind(task_id)
        .bind(attempt_id)
        .bind(replica_id)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() == 1)
    }

    pub(crate) async fn mark_managed_consensus_quorum_stop_pending(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        certificate: &ConsensusCertificate,
        output: &str,
    ) -> Result<Option<Task>> {
        if certificate.binding.task_id != task_id {
            anyhow::bail!("managed consensus certificate task binding is invalid");
        }
        let marked = if hivemind_models::is_usage_settled(Some(&certificate.binding.runtime)) {
            self.complete_managed_consensus_v1(certificate, output, false, true, Some(attempt_id))
                .await?
        } else {
            self.complete_managed_consensus(certificate, output, false)
                .await?
        };
        if !marked {
            return Ok(None);
        }
        self.find_by_task_id(task_id).await
    }

    async fn load_managed_consensus_pending_certificate(
        &self,
        task_id: &str,
        attempt_id: Uuid,
    ) -> Result<Option<(ConsensusCertificate, String)>> {
        let row = sqlx::query_as::<_, ManagedConsensusPendingCertificateRow>(
            "SELECT t.output, t.id AS task_uuid, t.runtime, t.task_source, t.torrent_source,
                    t.managed_dsl_backend_id, t.managed_dsl_semantics_manifest_sha256,
                    t.managed_certificate_id, c.id AS certificate_id, c.execution_id,
                    c.round_id, c.request_digest, c.protocol_version, c.evidence_level,
                    c.result_digest, c.output_bytes, c.quorum, c.matching_votes,
                    c.participant_worker_ids, c.participant_replica_ids, c.certificate_digest,
                    a.replica_count, a.quorum AS attempt_quorum,
                    a.execution_id AS attempt_execution_id, a.round_id AS attempt_round_id,
                    a.request_digest AS attempt_request_digest
             FROM tasks t
             JOIN managed_consensus_attempts a ON a.id = $2 AND a.task_id = t.task_id
             JOIN managed_consensus_certificates c ON c.task_id = t.task_id
                 AND c.attempt_id = a.id AND c.settlement_authorized = true AND c.mode = 'enforce'
             WHERE t.task_id = $1 AND t.managed_consensus_attempt_id = a.id",
        )
        .bind(task_id)
        .bind(attempt_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(output) = row.output else {
            return Ok(None);
        };
        if row.managed_certificate_id != Some(row.certificate_id)
            || row.execution_id != row.attempt_execution_id
            || row.round_id != row.attempt_round_id
            || row.request_digest != row.attempt_request_digest
            || row.quorum != row.attempt_quorum
            || row.attempt_quorum <= 0
            || row.replica_count <= 0
        {
            return Ok(None);
        }
        let Ok(participant_worker_ids) =
            serde_json::from_value::<Vec<String>>(row.participant_worker_ids)
        else {
            return Ok(None);
        };
        let Ok(participant_replica_ids) =
            serde_json::from_value::<Vec<String>>(row.participant_replica_ids)
        else {
            return Ok(None);
        };
        if participant_worker_ids.is_empty()
            || participant_worker_ids.len() != participant_replica_ids.len()
            || participant_worker_ids.len()
                > hivemind_managed_consensus::MAX_CERTIFICATE_OBSERVATIONS
        {
            return Ok(None);
        }
        let replicas: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT replica_id, worker_id, worker_attempt_id, result_digest
             FROM managed_consensus_replicas
             WHERE attempt_id = $1 AND replica_id = ANY($2)",
        )
        .bind(attempt_id)
        .bind(&participant_replica_ids)
        .fetch_all(&self.pool)
        .await?;
        if replicas.len() != participant_replica_ids.len() {
            return Ok(None);
        }
        let replicas_by_id: HashMap<&str, &(String, String, String, Option<String>)> = replicas
            .iter()
            .map(|replica| (replica.0.as_str(), replica))
            .collect();
        let Some(result_digest) = decode_managed_consensus_digest(&row.result_digest) else {
            return Ok(None);
        };
        let output_digest = hivemind_managed_consensus::output_digest(output.as_bytes());
        let Ok(output_bytes) = u64::try_from(row.output_bytes) else {
            return Ok(None);
        };
        if output.len() as u64 != output_bytes {
            return Ok(None);
        }
        let mut participants = Vec::with_capacity(participant_replica_ids.len());
        for (worker_id, replica_id) in participant_worker_ids
            .into_iter()
            .zip(participant_replica_ids)
        {
            let Some((
                persisted_replica_id,
                persisted_worker_id,
                worker_attempt_id,
                persisted_digest,
            )) = replicas_by_id.get(replica_id.as_str()).copied()
            else {
                return Ok(None);
            };
            let Some(participant_result_digest) = persisted_digest
                .as_deref()
                .and_then(decode_managed_consensus_digest)
            else {
                return Ok(None);
            };
            if *persisted_replica_id != replica_id
                || *persisted_worker_id != worker_id
                || participant_result_digest != result_digest
            {
                return Ok(None);
            }
            participants.push(hivemind_managed_consensus::ConsensusParticipant {
                worker_id,
                replica_id,
                attempt_id: worker_attempt_id.clone(),
                output_digest,
                result_digest: participant_result_digest,
                output_bytes,
            });
        }
        let Some(certificate_digest) = decode_managed_consensus_digest(&row.certificate_digest)
        else {
            return Ok(None);
        };
        let protocol_version = u16::try_from(row.protocol_version).ok();
        let required_quorum = u16::try_from(row.quorum).ok();
        let replica_count = u16::try_from(row.replica_count).ok();
        let matching_count = u16::try_from(row.matching_votes).ok();
        let (
            Some(protocol_version),
            Some(required_quorum),
            Some(replica_count),
            Some(matching_count),
        ) = (
            protocol_version,
            required_quorum,
            replica_count,
            matching_count,
        )
        else {
            return Ok(None);
        };
        let runtime = row.runtime.unwrap_or_default();
        let certificate = ConsensusCertificate {
            protocol_version,
            evidence_level: row.evidence_level,
            binding: hivemind_managed_consensus::ConsensusBinding {
                task_id: task_id.to_owned(),
                execution_id: row.execution_id,
                round_id: row.round_id,
                idempotency_key: format!("managed-consensus-v1:{}", row.task_uuid.simple()),
                request_digest: row.request_digest,
                runtime: runtime.clone(),
                backend_id: managed_consensus_backend_id(
                    Some(&runtime),
                    row.managed_dsl_backend_id.as_deref(),
                ),
                semantics_digest: managed_consensus_semantics_digest(
                    Some(&runtime),
                    row.managed_dsl_semantics_manifest_sha256.as_deref(),
                ),
                source_digest: hivemind_managed_consensus::digest_hex(
                    row.task_source.as_deref().unwrap_or_default().as_bytes(),
                ),
                input_digest: hivemind_managed_consensus::digest_hex(
                    row.torrent_source.as_deref().unwrap_or_default().as_bytes(),
                ),
            },
            required_quorum,
            replica_count,
            matching_count,
            result_digest,
            output_digest,
            output_bytes,
            participants,
            certificate_digest,
        };
        if hivemind_managed_consensus::certificate_digest(&certificate) != certificate_digest {
            return Ok(None);
        }
        Ok(Some((certificate, output)))
    }

    pub(crate) async fn finalize_managed_consensus_stop_pending(
        &self,
        task_id: &str,
        attempt_id: Uuid,
    ) -> Result<Option<Task>> {
        retry_on_deadlock(SETTLEMENT_DEADLOCK_ATTEMPTS, || {
            self.finalize_managed_consensus_stop_pending_once(task_id, attempt_id)
        })
        .await
    }

    async fn finalize_managed_consensus_stop_pending_once(
        &self,
        task_id: &str,
        attempt_id: Uuid,
    ) -> Result<Option<Task>> {
        let mut try_quorum_certificate = true;
        loop {
            let mut tx = self.pool.begin().await?;
            let current: Option<ManagedConsensusStopPendingStateRow> = sqlx::query_as(
                "SELECT t.status AS task_status, a.state AS attempt_state,
                        t.managed_consensus_attempt_id AS current_attempt_id,
                        t.managed_winning_votes AS winning_votes, t.runtime
                 FROM tasks t
                 JOIN managed_consensus_attempts a ON a.id = t.managed_consensus_attempt_id
                 WHERE t.task_id = $1 AND a.id = $2 FOR UPDATE",
            )
            .bind(task_id)
            .bind(attempt_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(ManagedConsensusStopPendingStateRow {
                task_status,
                attempt_state,
                current_attempt_id,
                winning_votes,
                runtime,
            }) = current
            else {
                tx.commit().await?;
                return Ok(None);
            };
            let active_quorum_pending = attempt_state == "quorum_stop_pending"
                && matches!(task_status.as_str(), "ASSIGNED" | "RUNNING");
            if current_attempt_id != Some(attempt_id)
                || !matches!(
                    attempt_state.as_str(),
                    "stop_pending"
                        | "cancel_pending"
                        | "quorum_stop_pending"
                        | "shadow_stop_pending"
                )
                || (!active_quorum_pending
                    && !matches!(
                        task_status.as_str(),
                        "FAILED" | "CANCELLED" | "COMPLETED" | "OBSERVED"
                    ))
            {
                tx.commit().await?;
                return Ok(None);
            }
            let expected_replica_count: i64 = sqlx::query_scalar(
                "SELECT replica_count::BIGINT FROM managed_consensus_attempts
                 WHERE id = $1 AND task_id = $2",
            )
            .bind(attempt_id)
            .bind(task_id)
            .fetch_one(&mut *tx)
            .await?;
            let (replica_count, unconfirmed_count): (i64, i64) = sqlx::query_as(
                "SELECT COUNT(*)::BIGINT,
                        COUNT(*) FILTER (
                            WHERE state NOT IN ('reported', 'failed', 'stopped', 'cancelled', 'superseded')
                        )::BIGINT
                 FROM managed_consensus_replicas
                 WHERE task_id = $1 AND attempt_id = $2",
            )
            .bind(task_id)
            .bind(attempt_id)
            .fetch_one(&mut *tx)
            .await?;
            // An attempt with a persisted replica count must match it exactly. Older attempts
            // keep the bound on replica_count, because lazily added replicas leave fewer rows.
            // Rows still awaiting a stop also block finalization.
            let rows_match = match persisted_replica_rows(&mut tx, attempt_id).await? {
                Some(expected) => replica_count == expected,
                None => replica_count != 0 && replica_count <= expected_replica_count,
            };
            if !rows_match || unconfirmed_count != 0 {
                tx.commit().await?;
                return Ok(None);
            }
            if attempt_state == "quorum_stop_pending" && try_quorum_certificate {
                tx.commit().await?;
                if hivemind_models::is_usage_settled(runtime.as_deref()) {
                    if let Some((certificate, output)) = self
                        .load_managed_consensus_pending_certificate(task_id, attempt_id)
                        .await?
                    {
                        // The enclosing finalization already retries deadlocks, so the
                        // settlement runs once per attempt here. Nested retries would
                        // multiply the attempts past the three-attempt limit.
                        if self
                            .complete_managed_consensus_v1_once(
                                &certificate,
                                &output,
                                true,
                                false,
                                Some(attempt_id),
                            )
                            .await?
                        {
                            return self.find_by_task_id(task_id).await;
                        }
                        // The certificate exists but its settlement did not complete. The
                        // attempt stays pending. Falling through would settle it as no-quorum.
                        return Ok(None);
                    }
                }
                try_quorum_certificate = false;
                continue;
            }
            sqlx::query(
                "UPDATE managed_consensus_replicas
                 SET state = 'cancelled', rejection_reason = 'worker stop confirmed'
                 WHERE attempt_id = $1
                   AND state IN ('assigned', 'running', 'stop_pending', 'cancel_pending')",
            )
            .bind(attempt_id)
            .execute(&mut *tx)
            .await?;
            let final_attempt_state = if task_status == "CANCELLED" {
                "cancelled"
            } else if attempt_state == "quorum_stop_pending"
                && task_status == "COMPLETED"
                && !hivemind_models::is_usage_settled(runtime.as_deref())
            {
                "quorum_reached"
            } else if attempt_state == "quorum_stop_pending" {
                "no_quorum"
            } else if attempt_state == "shadow_stop_pending" {
                if winning_votes > 0 {
                    "shadow_quorum_reached"
                } else {
                    "shadow_no_quorum"
                }
            } else {
                "no_quorum"
            };
            sqlx::query(
                "UPDATE managed_consensus_attempts
                 SET state = $2, updated_at = NOW(), completed_at = NOW()
                 WHERE id = $1
                   AND state IN ('stop_pending', 'cancel_pending', 'quorum_stop_pending', 'shadow_stop_pending')",
            )
            .bind(attempt_id)
            .bind(final_attempt_state)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE managed_consensus_worker_reservations
                 SET state = 'released', released_at = NOW()
                 WHERE attempt_id = $1 AND state = 'active'",
            )
            .bind(attempt_id)
            .execute(&mut *tx)
            .await?;
            settle_managed_v1_hold_without_certificate(
                &mut tx,
                task_id,
                attempt_id,
                final_attempt_state,
            )
            .await?;
            let task = sqlx::query_as::<_, Task>(
                "UPDATE tasks SET status = CASE
                        WHEN $2 = 'no_quorum' AND (
                            status IN ('ASSIGNED', 'RUNNING') OR
                            (status = 'COMPLETED' AND managed_consensus_state = 'quorum_stop_pending')
                        ) THEN 'FAILED'
                        ELSE status END,
                    output = CASE
                        WHEN $2 = 'no_quorum' AND status = 'COMPLETED'
                          AND managed_consensus_state = 'quorum_stop_pending' THEN NULL
                        ELSE output END,
                    managed_result_digest = CASE
                        WHEN $2 = 'no_quorum' AND status = 'COMPLETED'
                          AND managed_consensus_state = 'quorum_stop_pending' THEN NULL
                        ELSE managed_result_digest END,
                    managed_certificate_id = CASE
                        WHEN $2 = 'no_quorum' AND status = 'COMPLETED'
                          AND managed_consensus_state = 'quorum_stop_pending' THEN NULL
                        ELSE managed_certificate_id END,
                    status_message = CASE
                        WHEN $2 = 'no_quorum' AND status = 'COMPLETED'
                          AND managed_consensus_state = 'quorum_stop_pending'
                            THEN 'managed consensus settlement certificate was unavailable'
                        ELSE status_message END,
                    completed_at = CASE
                        WHEN $2 = 'no_quorum' AND (
                            status IN ('ASSIGNED', 'RUNNING') OR
                            (status = 'COMPLETED' AND managed_consensus_state = 'quorum_stop_pending')
                        ) THEN NOW()
                        ELSE completed_at END,
                    managed_consensus_state = CASE
                        WHEN status = 'CANCELLED' THEN 'cancelled'
                        ELSE $2 END,
                    managed_consensus_updated_at = NOW(), last_update = NOW()
                 WHERE task_id = $1
                 RETURNING *",
            )
            .bind(task_id)
            .bind(final_attempt_state)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(task);
        }
    }

    pub(crate) async fn managed_consensus_attempt_for_task(
        &self,
        task_id: &str,
    ) -> Result<Option<ManagedConsensusAttempt>> {
        sqlx::query_as::<_, ManagedConsensusAttempt>(
            "SELECT a.id, a.task_id, a.execution_id, a.round_id, a.request_digest,
                    a.replica_count, a.quorum, a.mode, a.state, a.deadline
             FROM managed_consensus_attempts a
             JOIN tasks t ON t.managed_consensus_attempt_id = a.id
             WHERE t.task_id = $1 AND t.status IN ('ASSIGNED', 'RUNNING')
               AND a.state IN ('dispatching', 'running')",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub(crate) async fn managed_consensus_policy(
        &self,
        task_id: &str,
    ) -> Result<Option<ManagedConsensusPolicy>> {
        let row: Option<(i32, i32, i32, String)> = sqlx::query_as(
            "SELECT protocol_version, replica_count, quorum, mode
             FROM managed_consensus_policies WHERE task_id = $1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(protocol_version, replica_count, quorum, mode)| {
            Ok(ManagedConsensusPolicy {
                protocol_version: u16::try_from(protocol_version)
                    .map_err(|_| anyhow::anyhow!("stored consensus protocol version is invalid"))?,
                replica_count: u16::try_from(replica_count)
                    .map_err(|_| anyhow::anyhow!("stored consensus replica count is invalid"))?,
                quorum: u16::try_from(quorum)
                    .map_err(|_| anyhow::anyhow!("stored consensus quorum is invalid"))?,
                mode,
            })
        })
        .transpose()
    }
    pub(crate) async fn managed_v1_replica_allowance_for_attempt(
        &self,
        attempt_id: Uuid,
    ) -> Result<i64> {
        let hold: Option<ManagedV1ReplicaAllowanceForAttemptRow> = sqlx::query_as(
            "SELECT h.max_cpt AS replica_allowance_cpt, h.replica_count,
                    h.reserved_usage_cpt, h.reserved_fee_cpt, h.held_total_cpt,
                    h.billing_version, h.cost_model_version, h.settlement_basis,
                    t.max_cpt AS task_max_cpt, t.billed_amount
             FROM managed_consensus_usage_holds h
             JOIN managed_consensus_attempts a ON a.id = h.attempt_id
             JOIN tasks t ON t.task_id = h.task_id
             WHERE h.attempt_id = $1 AND h.state = 'held'
               AND h.replica_count = a.replica_count AND a.mode = 'enforce'
               AND a.state IN ('dispatching', 'running')
               AND t.runtime IN ('hcode', 'wasm-wasi-v1')
               AND t.managed_consensus_attempt_id = a.id
               AND t.status IN ('ASSIGNED', 'RUNNING')",
        )
        .bind(attempt_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(hold) = hold else {
            anyhow::bail!("managed v1 held allowance is missing or inactive");
        };
        let allowance = validate_managed_v1_held_allowance(hold.held_allowance())?;
        validate_managed_v1_hold_budget_values(
            hold.task_max_cpt,
            hold.billed_amount,
            allowance,
            hold.held_total_cpt,
            &hold.billing_version,
        )?;
        Ok(allowance)
    }

    pub(crate) async fn create_managed_consensus_attempt(
        &self,
        task: &Task,
        workers: &[WorkerNode],
        replica_count: u16,
        quorum: u16,
        timeout_secs: u64,
        mode: &str,
    ) -> Result<Option<(ManagedConsensusAttempt, Vec<ManagedConsensusAssignment>)>> {
        if !matches!(mode, "observe" | "enforce") {
            anyhow::bail!("managed consensus mode must be observe or enforce");
        }
        let policy = QuorumPolicy::new(replica_count, quorum)
            .map_err(|error| anyhow::anyhow!("invalid managed consensus policy: {error}"))?;
        // Enforce-mode hcode dispatches a quorum up front and adds replicas on demand.
        // Every other managed attempt dispatches its full replica set.
        let lazy_v1 =
            mode == "enforce" && hivemind_models::is_usage_settled(task.runtime.as_deref());
        let minimum = if lazy_v1 {
            usize::from(policy.required_quorum)
        } else {
            usize::from(policy.replica_count)
        };
        if workers.len() < minimum || workers.len() > usize::from(policy.replica_count) {
            anyhow::bail!(
                "managed consensus requires {} to {} distinct Workers, received {}",
                minimum,
                policy.replica_count,
                workers.len()
            );
        }
        if !matches!(
            task.runtime.as_deref().map(str::trim),
            Some("hcode" | "production_sandboxed_dsl" | "wasm-wasi-v1")
        ) {
            anyhow::bail!("managed consensus requires an active managed DSL runtime");
        }
        if !task.deterministic || task.side_effects {
            anyhow::bail!("managed consensus requires a deterministic side-effect-free task");
        }
        let mut worker_ids = std::collections::HashSet::new();
        if workers
            .iter()
            .any(|worker| !worker_ids.insert(worker.worker_id.as_str()))
        {
            anyhow::bail!("managed consensus assignments require distinct Worker identities");
        }
        if workers
            .iter()
            .any(|worker| worker.username.trim().is_empty() || worker.ip.trim().is_empty())
        {
            anyhow::bail!(
                "managed consensus assignments require Worker endpoint and provider identities"
            );
        }
        if !self.hcode_artifacts_ready(task).await? {
            return Ok(None);
        }
        let stable_task = task.id.simple().to_string();
        let execution_id = format!("managed-execution-v1:{stable_task}");
        let round_id = format!(
            "managed-consensus-round-v1:{stable_task}:{}",
            task.retry_count
        );
        let request_digest = consensus_request_digest(task, &execution_id, &round_id);
        let deadline = Utc::now()
            + chrono::Duration::seconds(
                i64::try_from(timeout_secs)
                    .map_err(|_| anyhow::anyhow!("managed consensus timeout is too large"))?,
            );
        let mut tx = self.pool.begin().await?;
        let current: Option<(String, Option<String>, i64, i64, String)> = sqlx::query_as(
            "SELECT status, runtime, max_cpt, billed_amount, owner
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(&task.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, persisted_runtime, persisted_max_cpt, billed_amount, persisted_owner)) =
            current
        else {
            anyhow::bail!("managed consensus task was not found");
        };
        if !matches!(status.as_str(), "PENDING" | "QUEUED") {
            tx.commit().await?;
            return Ok(None);
        }
        let managed_v1_task = hivemind_models::is_usage_settled(persisted_runtime.as_deref());
        if task.owner != persisted_owner
            || task.max_cpt != persisted_max_cpt
            || task.runtime != persisted_runtime
        {
            anyhow::bail!("managed consensus task snapshot changed before attempt creation");
        }
        let managed_v1_enforce = managed_v1_task && mode == "enforce";
        let v1_hold = if managed_v1_enforce {
            if persisted_max_cpt <= 0 {
                anyhow::bail!("the task requires a positive max_cpt");
            }
            let prior_enforce_attempt_exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM managed_consensus_attempts
                    WHERE task_id = $1 AND mode = 'enforce'
                 )",
            )
            .bind(&task.task_id)
            .fetch_one(&mut *tx)
            .await?;
            if prior_enforce_attempt_exists {
                sqlx::query(
                    "UPDATE tasks SET status = 'FAILED', worker_id = NULL, worker_ip = NULL,
                        managed_consensus_state = 'no_quorum',
                        managed_consensus_updated_at = NOW(), last_update = NOW(),
                        status_message = 'hcode retry disabled after prior owner-funded attempt'
                     WHERE task_id = $1 AND status IN ('PENDING', 'QUEUED')",
                )
                .bind(&task.task_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(None);
            }
            if billed_amount < 0 || billed_amount >= persisted_max_cpt {
                anyhow::bail!("hcode task has no remaining owner-funded budget");
            }
            let maximum_remaining_hold = persisted_max_cpt
                .checked_sub(billed_amount)
                .ok_or_else(|| anyhow::anyhow!("hcode budget calculation underflowed"))?;
            let (replica_allowance_cpt, reserved_usage_cpt, reserved_fee_cpt, held_total_cpt) =
                managed_v1_total_budget_hold(maximum_remaining_hold, policy.replica_count)?;
            if held_total_cpt > maximum_remaining_hold {
                anyhow::bail!("hcode hold exceeds the remaining task budget");
            }
            let balance: Option<i64> = sqlx::query_scalar(
                "SELECT balance FROM users WHERE username = $1 AND is_active = true FOR UPDATE",
            )
            .bind(&persisted_owner)
            .fetch_optional(&mut *tx)
            .await?;
            if balance.is_none_or(|balance| balance < held_total_cpt) {
                anyhow::bail!("managed v1 payer has insufficient balance for the worst-case hold");
            }
            Some((
                replica_allowance_cpt,
                reserved_usage_cpt,
                reserved_fee_cpt,
                held_total_cpt,
            ))
        } else {
            None
        };
        sqlx::query(
            "INSERT INTO managed_consensus_policies
                (task_id, protocol_version, replica_count, quorum, deterministic_required, mode)
             VALUES ($1, 1, $2, $3, true, $4)
             ON CONFLICT (task_id) DO UPDATE SET
                protocol_version = EXCLUDED.protocol_version,
                replica_count = EXCLUDED.replica_count,
                quorum = EXCLUDED.quorum,
                deterministic_required = EXCLUDED.deterministic_required,
                mode = EXCLUDED.mode",
        )
        .bind(&task.task_id)
        .bind(i32::from(policy.replica_count))
        .bind(i32::from(policy.required_quorum))
        .bind(mode)
        .execute(&mut *tx)
        .await?;
        let mut lock_worker_ids: Vec<&str> = workers
            .iter()
            .map(|worker| worker.worker_id.as_str())
            .collect();
        lock_worker_ids.sort_unstable();
        for worker_id in lock_worker_ids {
            ensure_consensus_worker_slot(&mut tx, worker_id).await?;
        }
        let attempt = sqlx::query_as::<_, ManagedConsensusAttempt>(
            "INSERT INTO managed_consensus_attempts
                (task_id, execution_id, round_id, request_digest, replica_count, quorum, mode, state, deadline,
                 initial_replicas)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'dispatching', $8, $9)
             RETURNING id, task_id, execution_id, round_id, request_digest,
                       replica_count, quorum, mode, state, deadline",
        )
        .bind(&task.task_id)
        .bind(&execution_id)
        .bind(&round_id)
        .bind(&request_digest)
        .bind(i32::from(policy.replica_count))
        .bind(i32::from(policy.required_quorum))
        .bind(mode)
        .bind(deadline)
        .bind(i32::try_from(workers.len()).map_err(|_| {
            anyhow::anyhow!("managed consensus worker count is out of range")
        })?)
        .fetch_one(&mut *tx)
        .await?;
        if let Some((replica_allowance_cpt, reserved_usage_cpt, reserved_fee_cpt, held_total_cpt)) =
            v1_hold
        {
            let charged = sqlx::query(
                "UPDATE users SET balance = balance - $1, updated_at = NOW()
                 WHERE username = $2 AND is_active = true AND balance >= $1",
            )
            .bind(held_total_cpt)
            .bind(&task.owner)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if !charged {
                anyhow::bail!("managed v1 payer has insufficient balance for the worst-case hold");
            }
            sqlx::query(
                "INSERT INTO managed_consensus_usage_holds
                    (task_id, attempt_id, owner, max_cpt, replica_count,
                     reserved_usage_cpt, reserved_fee_cpt, held_total_cpt,
                     terminal_outcome, billing_version, cost_model_version, settlement_basis)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending', $9, $10, $11)",
            )
            .bind(&task.task_id)
            .bind(attempt.id)
            .bind(&task.owner)
            .bind(replica_allowance_cpt)
            .bind(i32::from(policy.replica_count))
            .bind(reserved_usage_cpt)
            .bind(reserved_fee_cpt)
            .bind(held_total_cpt)
            .bind(MANAGED_CONSENSUS_V2_BILLING_VERSION)
            .bind(MANAGED_CONSENSUS_V2_COST_MODEL_VERSION)
            .bind(MANAGED_CONSENSUS_V1_SETTLEMENT_BASIS)
            .execute(&mut *tx)
            .await?;
        }
        for worker in workers {
            sqlx::query(
                "INSERT INTO managed_consensus_worker_reservations (attempt_id, worker_id)
                 VALUES ($1, $2)",
            )
            .bind(attempt.id)
            .bind(&worker.worker_id)
            .execute(&mut *tx)
            .await?;
        }
        let mut assignments = Vec::with_capacity(workers.len());
        for (index, worker) in workers.iter().enumerate() {
            let replica_id = format!("replica-{}", index + 1);
            let worker_attempt_id = format!("{round_id}:{replica_id}");
            sqlx::query(
                "INSERT INTO managed_consensus_replicas
                    (task_id, attempt_id, replica_id, worker_id, worker_ip, provider_user, execution_id,
                     worker_attempt_id, request_digest, state)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'assigned')",
            )
            .bind(&task.task_id)
            .bind(attempt.id)
            .bind(&replica_id)
            .bind(&worker.worker_id)
            .bind(&worker.ip)
            .bind(&worker.username)
            .bind(&execution_id)
            .bind(&worker_attempt_id)
            .bind(&request_digest)
            .execute(&mut *tx)
            .await?;
            assignments.push(ManagedConsensusAssignment {
                replica_id,
                worker_id: worker.worker_id.clone(),
                worker_ip: worker.ip.clone(),
                attempt_id: attempt.id,
                execution_id: execution_id.clone(),
                round_id: round_id.clone(),
                worker_attempt_id,
                request_digest: request_digest.clone(),
            });
        }
        let primary = workers
            .first()
            .ok_or_else(|| anyhow::anyhow!("managed consensus worker set is empty"))?;
        sqlx::query(
            "UPDATE tasks SET
                status = 'ASSIGNED', worker_id = $2, worker_ip = $3,
                managed_consensus_version = 1, managed_consensus_mode = $4,
                managed_replica_count = $5, managed_quorum = $6,
                managed_consensus_state = 'dispatching',
                managed_consensus_attempt_id = $7,
                managed_result_digest = NULL, managed_certificate_id = NULL,
                managed_votes_received = 0, managed_winning_votes = 0,
                managed_consensus_updated_at = NOW(), last_update = NOW()
             WHERE task_id = $1",
        )
        .bind(&task.task_id)
        .bind(&primary.worker_id)
        .bind(&primary.ip)
        .bind(mode)
        .bind(i32::from(policy.replica_count))
        .bind(i32::from(policy.required_quorum))
        .bind(attempt.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some((attempt, assignments)))
    }

    /// Adds the next replica to an active enforce-mode hcode attempt. Lazy
    /// dispatch calls this only after the dispatched replicas cannot reach quorum
    /// or the deadline passes.
    ///
    /// Returns `None` without side effects when the task or attempt is no longer
    /// active, the replica budget is spent, the Worker is already assigned, the
    /// owner rule refuses the owner, or the escalated deadline has no window left.
    /// A Worker without a free slot is an error, so the caller tries the next one.
    pub(crate) async fn add_managed_consensus_replica(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        worker: &WorkerNode,
        timeout_secs: u64,
        owner_rule: crate::scheduler::OwnerRule,
        extend_deadline: bool,
    ) -> Result<Option<(ManagedConsensusAssignment, DateTime<Utc>)>> {
        if worker.worker_id.trim().is_empty()
            || worker.username.trim().is_empty()
            || worker.ip.trim().is_empty()
        {
            return Ok(None);
        }
        let timeout = chrono::Duration::seconds(
            i64::try_from(timeout_secs)
                .map_err(|_| anyhow::anyhow!("managed consensus timeout is too large"))?,
        );
        let owner = worker.username.trim();
        let mut tx = self.pool.begin().await?;
        let task: Option<(String, Option<String>, Option<Uuid>)> = sqlx::query_as(
            "SELECT status, runtime, managed_consensus_attempt_id
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, runtime, current_attempt_id)) = task else {
            tx.commit().await?;
            return Ok(None);
        };
        if !matches!(status.as_str(), "ASSIGNED" | "RUNNING")
            || !hivemind_models::is_usage_settled(runtime.as_deref())
            || current_attempt_id != Some(attempt_id)
        {
            tx.commit().await?;
            return Ok(None);
        }
        type AttemptRow = (
            String,
            String,
            String,
            String,
            i32,
            String,
            String,
            DateTime<Utc>,
            DateTime<Utc>,
        );
        let attempt: Option<AttemptRow> = sqlx::query_as(
            "SELECT task_id, execution_id, round_id, request_digest, replica_count, mode,
                    state, deadline, created_at
             FROM managed_consensus_attempts WHERE id = $1 FOR UPDATE",
        )
        .bind(attempt_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((
            attempt_task_id,
            execution_id,
            round_id,
            request_digest,
            replica_count,
            mode,
            state,
            deadline,
            created_at,
        )) = attempt
        else {
            tx.commit().await?;
            return Ok(None);
        };
        if attempt_task_id != task_id
            || mode != "enforce"
            || !matches!(state.as_str(), "dispatching" | "running")
        {
            tx.commit().await?;
            return Ok(None);
        }
        let (assigned, worker_assigned, owner_assigned): (i64, bool, bool) = sqlx::query_as(
            "SELECT COUNT(*)::BIGINT,
                    COALESCE(BOOL_OR(worker_id = $2), FALSE),
                    COALESCE(BOOL_OR(TRIM(provider_user) = $3), FALSE)
             FROM managed_consensus_replicas WHERE attempt_id = $1",
        )
        .bind(attempt_id)
        .bind(&worker.worker_id)
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
        if assigned >= i64::from(replica_count)
            || worker_assigned
            || (owner_rule == crate::scheduler::OwnerRule::Distinct && owner_assigned)
        {
            tx.commit().await?;
            return Ok(None);
        }
        // An escalation extends the deadline. Its timeout fires at the attempt deadline, so
        // the old deadline may already have passed, and the extension gives the new replica
        // its window. A hedge fires earlier and keeps the deadline, so its spare must answer
        // inside the window the attempt already has.
        let new_deadline = if extend_deadline {
            match escalated_attempt_deadline(created_at, deadline, timeout)
                .filter(|extended| *extended > Utc::now())
            {
                Some(extended) => extended,
                None => {
                    tx.commit().await?;
                    return Ok(None);
                }
            }
        } else if deadline > Utc::now() {
            deadline
        } else {
            tx.commit().await?;
            return Ok(None);
        };

        ensure_consensus_worker_slot(&mut tx, &worker.worker_id).await?;
        sqlx::query(
            "INSERT INTO managed_consensus_worker_reservations (attempt_id, worker_id)
             VALUES ($1, $2)",
        )
        .bind(attempt_id)
        .bind(&worker.worker_id)
        .execute(&mut *tx)
        .await?;
        let replica_id = format!("replica-{}", assigned + 1);
        let worker_attempt_id = format!("{round_id}:{replica_id}");
        sqlx::query(
            "INSERT INTO managed_consensus_replicas
                (task_id, attempt_id, replica_id, worker_id, worker_ip, provider_user, execution_id,
                 worker_attempt_id, request_digest, state)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'assigned')",
        )
        .bind(task_id)
        .bind(attempt_id)
        .bind(&replica_id)
        .bind(&worker.worker_id)
        .bind(&worker.ip)
        .bind(&worker.username)
        .bind(&execution_id)
        .bind(&worker_attempt_id)
        .bind(&request_digest)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE managed_consensus_attempts
             SET deadline = $2, added_replicas = added_replicas + 1, updated_at = NOW()
             WHERE id = $1",
        )
        .bind(attempt_id)
        .bind(new_deadline)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some((
            ManagedConsensusAssignment {
                replica_id,
                worker_id: worker.worker_id.clone(),
                worker_ip: worker.ip.clone(),
                attempt_id,
                execution_id,
                round_id,
                worker_attempt_id,
                request_digest,
            },
            new_deadline,
        )))
    }

    /// Gives a replica that never reached its Worker to `worker`, in the same row: the attempt keeps
    /// its replica count, its hold and its deadline, so nothing can be paid twice.
    ///
    /// Returns `None` without side effects when the replica may have been sent, the attempt is no
    /// longer active, its deadline passed, or the attempt already uses this Worker or its owner.
    /// A Worker without a free slot is an error, so the caller tries the next one.
    pub(crate) async fn reassign_undelivered_replica(
        &self,
        undelivered: &ManagedConsensusAssignment,
        worker: &WorkerNode,
        owner_rule: crate::scheduler::OwnerRule,
    ) -> Result<Option<ManagedConsensusAssignment>> {
        let owner = worker.username.trim();
        if worker.worker_id.trim().is_empty() || owner.is_empty() || worker.ip.trim().is_empty() {
            return Ok(None);
        }
        let attempt_id = undelivered.attempt_id;
        let mut tx = self.pool.begin().await?;
        // Task before attempt before replica, as every other consensus transaction locks them.
        let active: Option<String> = sqlx::query_scalar(
            "SELECT status FROM tasks WHERE managed_consensus_attempt_id = $1 FOR UPDATE",
        )
        .bind(attempt_id)
        .fetch_optional(&mut *tx)
        .await?;
        if !matches!(active.as_deref(), Some("ASSIGNED" | "RUNNING")) {
            return Ok(None);
        }
        let open: Option<bool> = sqlx::query_scalar(
            "SELECT state IN ('dispatching', 'running') AND deadline > NOW()
             FROM managed_consensus_attempts WHERE id = $1 FOR UPDATE",
        )
        .bind(attempt_id)
        .fetch_optional(&mut *tx)
        .await?;
        if open != Some(true) {
            return Ok(None);
        }
        let (never_sent, worker_assigned, owner_assigned): (bool, bool, bool) = sqlx::query_as(
            "SELECT COALESCE(BOOL_OR(replica_id = $2 AND worker_id = $3 AND state = 'assigned'), FALSE),
                    COALESCE(BOOL_OR(worker_id = $4), FALSE),
                    COALESCE(BOOL_OR(TRIM(provider_user) = $5 AND replica_id <> $2), FALSE)
             FROM managed_consensus_replicas WHERE attempt_id = $1",
        )
        .bind(attempt_id)
        .bind(&undelivered.replica_id)
        .bind(&undelivered.worker_id)
        .bind(&worker.worker_id)
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
        if !never_sent
            || worker_assigned
            || (owner_rule == crate::scheduler::OwnerRule::Distinct && owner_assigned)
        {
            return Ok(None);
        }
        ensure_consensus_worker_slot(&mut tx, &worker.worker_id).await?;
        sqlx::query(
            "DELETE FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND worker_id = $2",
        )
        .bind(attempt_id)
        .bind(&undelivered.worker_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO managed_consensus_worker_reservations (attempt_id, worker_id)
             VALUES ($1, $2)",
        )
        .bind(attempt_id)
        .bind(&worker.worker_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE managed_consensus_replicas
             SET worker_id = $3, worker_ip = $4, provider_user = $5, assigned_at = NOW()
             WHERE attempt_id = $1 AND replica_id = $2",
        )
        .bind(attempt_id)
        .bind(&undelivered.replica_id)
        .bind(&worker.worker_id)
        .bind(&worker.ip)
        .bind(&worker.username)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(ManagedConsensusAssignment {
            worker_id: worker.worker_id.clone(),
            worker_ip: worker.ip.clone(),
            ..undelivered.clone()
        }))
    }

    /// Closes a replica that never reached its Worker, so nobody has to confirm a stop. Returns
    /// `false` when it may have been sent; the Worker then still has to confirm.
    pub(crate) async fn close_undelivered_replica(
        &self,
        undelivered: &ManagedConsensusAssignment,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE managed_consensus_replicas
             SET state = 'stopped', rejection_reason = 'the task never reached the Worker'
             WHERE attempt_id = $1 AND replica_id = $2 AND worker_id = $3 AND state = 'assigned'",
        )
        .bind(undelivered.attempt_id)
        .bind(&undelivered.replica_id)
        .bind(&undelivered.worker_id)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() == 1)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_managed_consensus_observation(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        round_id: &str,
        replica_id: &str,
        worker_id: &str,
        success: bool,
        result_digest: &str,
        output_bytes: i64,
        result_json: &[u8],
        usage_units: i64,
        executed_ops: i64,
    ) -> Result<ManagedConsensusObservationOutcome> {
        if result_json.is_empty()
            || result_json.len() > hivemind_proto::MANAGED_CONSENSUS_RESULT_MAX_BYTES
        {
            anyhow::bail!("managed consensus result is empty or exceeds the byte limit");
        }
        if output_bytes < 0 || usage_units < 0 || executed_ops < 0 {
            anyhow::bail!("managed consensus observation contains a negative value");
        }
        let result = hivemind_proto::ManagedConsensusResult::decode(result_json)
            .map_err(|error| anyhow::anyhow!("managed consensus result is malformed: {error}"))?;
        if hivemind_proto::managed_consensus_result_digest(&result) != result_digest {
            anyhow::bail!("managed consensus result digest does not match canonical bytes");
        }
        if result.encode_to_vec() != result_json
            || result.protocol_version
                != u32::from(hivemind_managed_consensus::CONSENSUS_PROTOCOL_VERSION)
            || result.output_bytes != u64::try_from(output_bytes).unwrap_or_default()
            || result.output_bytes != result.output.len() as u64
            || result.result_digest != hivemind_managed_consensus::digest_hex(&result.output)
            || (success != (result.status == "completed"))
        {
            anyhow::bail!("managed consensus observation does not match its typed result");
        }

        let mut tx = self.pool.begin().await?;
        let current = sqlx::query_as::<_, ManagedConsensusObservationTaskRow>(
            "SELECT status, managed_consensus_attempt_id, runtime, max_cpt,
                    task_source, torrent_source, managed_dsl_backend_id,
                    managed_dsl_semantics_manifest_sha256
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            anyhow::bail!("managed consensus task was not found");
        };
        let ManagedConsensusObservationTaskRow {
            status,
            managed_consensus_attempt_id: current_attempt_id,
            runtime: task_runtime,
            max_cpt,
            task_source,
            torrent_source,
            managed_dsl_backend_id: task_backend_id,
            managed_dsl_semantics_manifest_sha256: task_semantics_digest,
        } = current;
        let task_is_active = matches!(status.as_str(), "ASSIGNED" | "RUNNING");
        let task_is_stop_pending = matches!(
            status.as_str(),
            "FAILED" | "CANCELLED" | "COMPLETED" | "OBSERVED"
        );
        if current_attempt_id != Some(attempt_id) || (!task_is_active && !task_is_stop_pending) {
            anyhow::bail!("managed consensus observation belongs to a stale task attempt");
        }
        let expected_runtime = task_runtime.as_deref().unwrap_or_default();
        if hivemind_models::is_usage_settled(Some(expected_runtime)) {
            if result.runtime != expected_runtime {
                anyhow::bail!("managed consensus result runtime does not match the task");
            }
            let expected_backend =
                managed_consensus_backend_id(task_runtime.as_deref(), task_backend_id.as_deref());
            let expected_semantics = managed_consensus_semantics_digest(
                task_runtime.as_deref(),
                task_semantics_digest.as_deref(),
            );
            if result.backend_id != expected_backend
                || result.semantics_manifest_sha256 != expected_semantics
            {
                anyhow::bail!("managed consensus result semantic identity does not match the task");
            }
            if result.source_sha256
                != hivemind_managed_consensus::digest_hex(
                    task_source.as_deref().unwrap_or_default().as_bytes(),
                )
                || result.input_sha256
                    != hivemind_managed_consensus::digest_hex(
                        torrent_source.as_deref().unwrap_or_default().as_bytes(),
                    )
            {
                anyhow::bail!(
                    "managed consensus result source or input identity does not match the task"
                );
            }
            if result.usage_units != u64::try_from(usage_units).unwrap_or_default()
                || result.executed_ops != u64::try_from(executed_ops).unwrap_or_default()
                || usage_units != executed_ops
            {
                anyhow::bail!("managed consensus usage evidence is inconsistent");
            }
            let active_attempt_id = current_attempt_id
                .ok_or_else(|| anyhow::anyhow!("managed v1 consensus attempt is missing"))?;
            let attempt: Option<(String, i32)> = sqlx::query_as(
                "SELECT mode, replica_count FROM managed_consensus_attempts
                 WHERE id = $1 AND task_id = $2
                   AND state IN (
                        'dispatching', 'running', 'stop_pending', 'cancel_pending',
                        'quorum_stop_pending', 'shadow_stop_pending'
                   )
                 FOR SHARE",
            )
            .bind(active_attempt_id)
            .bind(task_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((attempt_mode, replica_count)) = attempt else {
                anyhow::bail!("managed v1 consensus attempt is missing or inactive");
            };
            let replica_allowance_cpt = if attempt_mode == "enforce" {
                let hold: Option<ManagedV1HeldAllowanceRow> = sqlx::query_as(
                    "SELECT max_cpt AS replica_allowance_cpt, replica_count,
                            reserved_usage_cpt, reserved_fee_cpt, held_total_cpt,
                            billing_version, cost_model_version, settlement_basis
                     FROM managed_consensus_usage_holds
                     WHERE attempt_id = $1 AND state = 'held' AND replica_count = $2
                     FOR SHARE",
                )
                .bind(active_attempt_id)
                .bind(replica_count)
                .fetch_optional(&mut *tx)
                .await?;
                let Some(hold) = hold else {
                    anyhow::bail!("managed v1 held allowance is missing");
                };
                validate_managed_v1_held_allowance(hold.held_allowance())?
            } else if attempt_mode == "observe" {
                let replica_count = u16::try_from(replica_count)
                    .map_err(|_| anyhow::anyhow!("managed v1 replica count is invalid"))?;
                managed_v1_total_budget_hold(max_cpt, replica_count)?.0
            } else {
                anyhow::bail!("managed v1 consensus attempt mode is invalid");
            };
            if usage_units > replica_allowance_cpt {
                anyhow::bail!("managed consensus usage exceeds the replica allowance");
            }
        }
        let existing: Option<ManagedConsensusObservationRow> = sqlx::query_as(
            "SELECT r.attempt_id, r.result_digest, r.result_json, r.success,
                    r.output_bytes, r.usage_units, r.executed_ops
             FROM managed_consensus_replicas r
             JOIN managed_consensus_attempts a ON a.id = r.attempt_id
             JOIN tasks t ON t.managed_consensus_attempt_id = a.id
             WHERE r.task_id = $1 AND r.attempt_id = $2 AND a.round_id = $3
               AND r.replica_id = $4 AND r.worker_id = $5
               AND t.task_id = $1
               AND (
                    (t.status IN ('ASSIGNED', 'RUNNING')
                     AND a.state IN ('dispatching', 'running')
                     AND a.deadline >= NOW())
                    OR (r.state IN ('stopped', 'reported', 'failed')
                        AND t.status IN ('ASSIGNED', 'RUNNING', 'FAILED', 'CANCELLED', 'COMPLETED', 'OBSERVED')
                        AND a.state IN (
                            'dispatching', 'running', 'stop_pending', 'cancel_pending',
                            'quorum_stop_pending', 'shadow_stop_pending'
                        ))
               )
             FOR UPDATE",
        )
        .bind(task_id)
        .bind(attempt_id)
        .bind(round_id)
        .bind(replica_id)
        .bind(worker_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((
            persisted_attempt_id,
            existing_digest,
            existing_json,
            existing_success,
            existing_output_bytes,
            existing_usage_units,
            existing_executed_ops,
        )) = existing
        else {
            anyhow::bail!("managed consensus replica assignment is stale or was not found");
        };
        if persisted_attempt_id != attempt_id {
            anyhow::bail!("managed consensus observation belongs to a different attempt");
        }
        if let Some(existing_digest) = existing_digest {
            if existing_digest == result_digest
                && existing_json.as_deref() == Some(result_json)
                && existing_success == Some(success)
                && existing_output_bytes == Some(output_bytes)
                && existing_usage_units == Some(usage_units)
                && existing_executed_ops == Some(executed_ops)
            {
                tx.commit().await?;
                return Ok(ManagedConsensusObservationOutcome::Duplicate);
            }
            anyhow::bail!("managed consensus replica returned conflicting results");
        }
        let updated = sqlx::query(
            "UPDATE managed_consensus_replicas r SET
                state = CASE WHEN $6 THEN 'reported' ELSE 'failed' END,
                success = $6, result_digest = $7, output_bytes = $8,
                result_json = $9, usage_units = $10, executed_ops = $11,
                reported_at = NOW()
             WHERE r.task_id = $1 AND r.attempt_id = $2 AND r.replica_id = $3
               AND r.worker_id = $4 AND r.result_digest IS NULL
               AND EXISTS (
                   SELECT 1 FROM managed_consensus_attempts a
                   JOIN tasks t ON t.managed_consensus_attempt_id = a.id
                   WHERE a.id = r.attempt_id AND a.round_id = $5
                     AND t.task_id = $1
                     AND (
                          (t.status IN ('ASSIGNED', 'RUNNING')
                           AND a.state IN ('dispatching', 'running')
                           AND a.deadline >= NOW())
                          OR (r.state IN ('stopped', 'reported', 'failed')
                              AND t.status IN ('ASSIGNED', 'RUNNING', 'FAILED', 'CANCELLED', 'COMPLETED', 'OBSERVED')
                              AND a.state IN (
                                  'dispatching', 'running', 'stop_pending', 'cancel_pending',
                                  'quorum_stop_pending', 'shadow_stop_pending'
                              ))
                     )
               )",
        )
        .bind(task_id)
        .bind(attempt_id)
        .bind(replica_id)
        .bind(worker_id)
        .bind(round_id)
        .bind(success)
        .bind(result_digest)
        .bind(output_bytes)
        .bind(result_json)
        .bind(usage_units)
        .bind(executed_ops)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            anyhow::bail!("managed consensus observation raced with another result");
        }
        sqlx::query(
            "UPDATE tasks SET
                managed_votes_received = (
                    SELECT COUNT(*) FROM managed_consensus_replicas
                    WHERE attempt_id = $2 AND result_digest IS NOT NULL
                )::INTEGER,
                managed_consensus_state = 'collecting',
                managed_consensus_updated_at = NOW(), last_update = NOW()
             WHERE task_id = $1 AND managed_consensus_attempt_id = $2
               AND status IN ('ASSIGNED', 'RUNNING')",
        )
        .bind(task_id)
        .bind(attempt_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE managed_consensus_attempts
             SET state = 'running', updated_at = NOW()
             WHERE id = $1 AND state = 'dispatching'",
        )
        .bind(attempt_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ManagedConsensusObservationOutcome::Recorded)
    }

    /// Records that `worker_id` is about to receive the replica. Call it with an open connection
    /// and before the request is sent: a replica still `assigned` was then never sent to anyone.
    pub(crate) async fn mark_managed_consensus_replica_running(
        &self,
        attempt_id: Uuid,
        replica_id: &str,
        worker_id: &str,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let current: Option<(String, Option<Uuid>)> = sqlx::query_as(
            "SELECT t.status, t.managed_consensus_attempt_id
             FROM tasks t
             JOIN managed_consensus_attempts a ON a.id = t.managed_consensus_attempt_id
             WHERE a.id = $1 FOR UPDATE",
        )
        .bind(attempt_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((task_status, current_attempt_id)) = current else {
            tx.commit().await?;
            return Ok(false);
        };
        if !matches!(task_status.as_str(), "ASSIGNED" | "RUNNING")
            || current_attempt_id != Some(attempt_id)
        {
            tx.commit().await?;
            return Ok(false);
        }
        let attempt_state: Option<(String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT state, deadline FROM managed_consensus_attempts
             WHERE id = $1 FOR UPDATE",
        )
        .bind(attempt_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((state, deadline)) = attempt_state else {
            tx.commit().await?;
            return Ok(false);
        };
        if !matches!(state.as_str(), "dispatching" | "running") || deadline < Utc::now() {
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query(
            "UPDATE managed_consensus_attempts
             SET state = 'running', updated_at = NOW()
             WHERE id = $1 AND state = 'dispatching'",
        )
        .bind(attempt_id)
        .execute(&mut *tx)
        .await?;
        let updated = sqlx::query(
            "UPDATE managed_consensus_replicas
             SET state = 'running'
             WHERE attempt_id = $1 AND replica_id = $2 AND worker_id = $3
               AND state IN ('assigned', 'running')",
        )
        .bind(attempt_id)
        .bind(replica_id)
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query(
            "UPDATE tasks SET status = 'RUNNING', managed_consensus_state = 'running',
                managed_consensus_updated_at = NOW(), last_update = NOW()
             WHERE managed_consensus_attempt_id = $1 AND status = 'ASSIGNED'",
        )
        .bind(attempt_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub(crate) async fn mark_managed_consensus_no_quorum(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        reason: &str,
        retry_limit: i32,
    ) -> Result<Option<Task>> {
        retry_on_deadlock(SETTLEMENT_DEADLOCK_ATTEMPTS, || {
            self.mark_managed_consensus_no_quorum_once(
                task_id,
                attempt_id,
                None,
                reason,
                retry_limit,
            )
        })
        .await
    }

    /// Ends an attempt whose deadline an expiry claimed. The attempt is marked only
    /// while its persisted deadline still equals the claimed value, so an escalation
    /// that extended the deadline after the claim keeps the attempt running.
    pub(crate) async fn mark_managed_consensus_expired_no_quorum(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        claimed_deadline: DateTime<Utc>,
        reason: &str,
        retry_limit: i32,
    ) -> Result<Option<Task>> {
        retry_on_deadlock(SETTLEMENT_DEADLOCK_ATTEMPTS, || {
            self.mark_managed_consensus_no_quorum_once(
                task_id,
                attempt_id,
                Some(claimed_deadline),
                reason,
                retry_limit,
            )
        })
        .await
    }

    async fn mark_managed_consensus_no_quorum_once(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        claimed_deadline: Option<DateTime<Utc>>,
        reason: &str,
        retry_limit: i32,
    ) -> Result<Option<Task>> {
        if retry_limit < 0 {
            anyhow::bail!("managed consensus retry limit must not be negative");
        }
        let mut tx = self.pool.begin().await?;
        let current: Option<(String, Option<Uuid>, Option<String>)> = sqlx::query_as(
            "SELECT status, managed_consensus_attempt_id, runtime
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, current_attempt_id, task_runtime)) = current else {
            tx.commit().await?;
            return Ok(None);
        };
        let managed_v1_retry_disabled = hivemind_models::is_usage_settled(task_runtime.as_deref());
        let effective_retry_limit = if managed_v1_retry_disabled {
            0
        } else {
            retry_limit
        };
        if !matches!(status.as_str(), "ASSIGNED" | "RUNNING")
            || current_attempt_id != Some(attempt_id)
        {
            tx.commit().await?;
            return Ok(None);
        }
        let attempt = sqlx::query(
            "UPDATE managed_consensus_attempts
             SET state = 'no_quorum', failure_reason = $2, updated_at = NOW(), completed_at = NOW()
             WHERE id = $1 AND task_id = $3 AND state IN ('dispatching', 'running')
               AND ($4::timestamptz IS NULL OR deadline = $4)",
        )
        .bind(attempt_id)
        .bind(reason)
        .bind(task_id)
        .bind(claimed_deadline)
        .execute(&mut *tx)
        .await?;
        if attempt.rows_affected() != 1 {
            tx.commit().await?;
            return Ok(None);
        }
        sqlx::query(
            "UPDATE managed_consensus_worker_reservations
             SET state = 'released', released_at = NOW()
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE managed_consensus_replicas
             SET state = CASE WHEN result_digest IS NULL THEN 'timed_out' ELSE state END,
                 rejection_reason = CASE WHEN result_digest IS NULL THEN $2 ELSE rejection_reason END
             WHERE task_id = $1 AND attempt_id = $3
               AND state IN ('assigned', 'running')",
        )
        .bind(task_id)
        .bind(reason)
        .bind(attempt_id)
        .execute(&mut *tx)
        .await?;
        settle_managed_v1_hold_without_certificate(&mut tx, task_id, attempt_id, "no_quorum")
            .await?;
        let updated = sqlx::query_as::<_, Task>(
            "UPDATE tasks SET
                status = CASE WHEN retry_count < $4 THEN 'PENDING' ELSE 'FAILED' END,
                worker_id = NULL, worker_ip = NULL,
                managed_consensus_state = CASE WHEN retry_count < $4 THEN 'retry_pending' ELSE 'no_quorum' END,
                managed_consensus_updated_at = NOW(), last_update = NOW(),
                retry_count = retry_count + CASE WHEN $5 THEN 0 ELSE 1 END,
                status_message = $2
             WHERE task_id = $1 AND managed_consensus_attempt_id = $3
               AND status IN ('ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(task_id)
        .bind(reason)
        .bind(attempt_id)
        .bind(effective_retry_limit)
        .bind(managed_v1_retry_disabled)
        .fetch_optional(&mut *tx)
        .await?;
        if updated.is_none() {
            tx.commit().await?;
            return Ok(None);
        }
        tx.commit().await?;
        Ok(updated)
    }

    pub(crate) async fn active_managed_consensus_attempts(
        &self,
    ) -> Result<Vec<ManagedConsensusAttempt>> {
        sqlx::query_as::<_, ManagedConsensusAttempt>(
            "SELECT a.id, a.task_id, a.execution_id, a.round_id, a.request_digest,
                    a.replica_count, a.quorum, a.mode, a.state, a.deadline
             FROM managed_consensus_attempts a
             JOIN tasks t ON t.managed_consensus_attempt_id = a.id
             WHERE a.state IN ('dispatching', 'running')
               AND t.status IN ('ASSIGNED', 'RUNNING')
             ORDER BY a.created_at",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub(crate) async fn expired_managed_consensus_attempts(
        &self,
    ) -> Result<Vec<(Task, ManagedConsensusAttempt)>> {
        let now = Utc::now();
        let mut expired = Vec::new();
        for attempt in self.active_managed_consensus_attempts().await? {
            if attempt.deadline <= now {
                if let Some(task) = self.find_by_task_id(&attempt.task_id).await? {
                    if matches!(task.status, TaskStatus::Assigned | TaskStatus::Running) {
                        expired.push((task, attempt));
                    }
                }
            }
        }
        Ok(expired)
    }

    pub(crate) async fn managed_consensus_assignments_for_attempt(
        &self,
        attempt_id: Uuid,
    ) -> Result<Vec<ManagedConsensusAssignment>> {
        let rows: Vec<(String, String, String, String, String, String, String)> = sqlx::query_as(
            "SELECT r.replica_id, r.worker_id, r.worker_ip,
                    r.execution_id, a.round_id, r.worker_attempt_id,
                    r.request_digest
             FROM managed_consensus_replicas r
             JOIN managed_consensus_attempts a ON a.id = r.attempt_id
             JOIN tasks t ON t.managed_consensus_attempt_id = a.id
             WHERE r.attempt_id = $1 AND r.state IN ('assigned', 'running')
             ORDER BY r.replica_id",
        )
        .bind(attempt_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    replica_id,
                    worker_id,
                    worker_ip,
                    execution_id,
                    round_id,
                    worker_attempt_id,
                    request_digest,
                )| ManagedConsensusAssignment {
                    replica_id,
                    worker_id,
                    worker_ip,
                    attempt_id,
                    execution_id,
                    round_id,
                    worker_attempt_id,
                    request_digest,
                },
            )
            .collect())
    }

    pub(crate) async fn managed_consensus_replicas(
        &self,
        task_id: &str,
        round_id: &str,
    ) -> Result<Vec<ManagedConsensusReplica>> {
        Ok(sqlx::query_as::<_, ManagedConsensusReplica>(
            "SELECT r.id, r.task_id, r.attempt_id, r.replica_id, r.worker_id,
                    r.worker_ip, r.provider_user, r.execution_id, r.worker_attempt_id, r.request_digest,
                    r.transfer_generation, r.state, r.success, r.result_digest,
                    r.output_bytes, r.result_json, r.usage_units, r.executed_ops
             FROM managed_consensus_replicas r
             JOIN managed_consensus_attempts a ON a.id = r.attempt_id
             WHERE r.task_id = $1 AND a.round_id = $2
             ORDER BY r.replica_id",
        )
        .bind(task_id)
        .bind(round_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Finalize an observe-only round without writing output, billing, or
    /// enforce settlement evidence. Unconfirmed stops keep reservations fenced.
    pub(crate) async fn complete_managed_consensus_observe(
        &self,
        task_id: &str,
        attempt_id: Uuid,
        certificate: Option<&ConsensusCertificate>,
        stops_confirmed: bool,
    ) -> Result<bool> {
        let (result_digest, matching_votes, round_id, execution_id, request_digest) =
            if let Some(certificate) = certificate {
                if certificate.protocol_version
                    != hivemind_managed_consensus::CONSENSUS_PROTOCOL_VERSION
                    || certificate.evidence_level
                        != hivemind_managed_consensus::CONSENSUS_EVIDENCE_LEVEL
                    || certificate.certificate_digest
                        != hivemind_managed_consensus::certificate_digest(certificate)
                    || certificate.participants.is_empty()
                    || certificate.matching_count as usize != certificate.participants.len()
                    || certificate.matching_count < certificate.required_quorum
                {
                    anyhow::bail!("managed consensus observe certificate is invalid");
                }
                (
                    Some(format!("sha256:{}", hex::encode(certificate.result_digest))),
                    i32::from(certificate.matching_count),
                    certificate.binding.round_id.clone(),
                    certificate.binding.execution_id.clone(),
                    certificate.binding.request_digest.clone(),
                )
            } else {
                (None, 0, String::new(), String::new(), String::new())
            };
        let mut tx = self.pool.begin().await?;
        let task: Option<(String, Option<Uuid>)> = sqlx::query_as(
            "SELECT status, managed_consensus_attempt_id
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, current_attempt_id)) = task else {
            tx.commit().await?;
            return Ok(false);
        };
        if !matches!(status.as_str(), "ASSIGNED" | "RUNNING")
            || current_attempt_id != Some(attempt_id)
        {
            tx.commit().await?;
            return Ok(false);
        }
        let attempt = sqlx::query_as::<_, ManagedConsensusAttempt>(
            "SELECT id, task_id, execution_id, round_id, request_digest,
                    replica_count, quorum, mode, state, deadline
             FROM managed_consensus_attempts WHERE id = $1 FOR UPDATE",
        )
        .bind(attempt_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(attempt) = attempt else {
            anyhow::bail!("managed consensus observe attempt was not found");
        };
        if attempt.mode != "observe" || !matches!(attempt.state.as_str(), "dispatching" | "running")
        {
            anyhow::bail!("managed consensus attempt is not an observe attempt");
        }
        if certificate.is_some()
            && (certificate
                .expect("certificate presence was checked")
                .binding
                .task_id
                != task_id
                || round_id != attempt.round_id
                || execution_id != attempt.execution_id
                || request_digest != attempt.request_digest)
        {
            anyhow::bail!("managed consensus observe certificate is not bound to the attempt");
        }
        let policy: Option<(i32, i32, String)> = sqlx::query_as(
            "SELECT replica_count, quorum, mode
             FROM managed_consensus_policies WHERE task_id = $1 FOR SHARE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((policy_replicas, policy_quorum, policy_mode)) = policy else {
            anyhow::bail!("managed consensus observe policy is missing");
        };
        if policy_mode != "observe"
            || policy_replicas != attempt.replica_count
            || policy_quorum != attempt.quorum
            || certificate.as_ref().is_some_and(|certificate| {
                certificate.replica_count != attempt.replica_count as u16
                    || certificate.required_quorum != attempt.quorum as u16
            })
        {
            anyhow::bail!("managed consensus observe policy binding is invalid");
        }
        let replicas = sqlx::query_as::<_, ManagedConsensusReplica>(
            "SELECT r.id, r.task_id, r.attempt_id, r.replica_id, r.worker_id,
                    r.worker_ip, r.provider_user, r.execution_id, r.worker_attempt_id, r.request_digest,
                    r.transfer_generation, r.state, r.success, r.result_digest,
                    r.output_bytes, r.result_json, r.usage_units, r.executed_ops
             FROM managed_consensus_replicas r WHERE r.attempt_id = $1
             ORDER BY r.replica_id FOR UPDATE",
        )
        .bind(attempt_id)
        .fetch_all(&mut *tx)
        .await?;
        let participant_replica_ids: HashSet<&str> = certificate
            .map(|certificate| {
                certificate
                    .participants
                    .iter()
                    .map(|participant| participant.replica_id.as_str())
                    .collect()
            })
            .unwrap_or_default();
        if let Some(certificate) = certificate {
            let mut participant_workers = HashSet::new();
            if certificate.participants.iter().any(|participant| {
                !participant_workers.insert(participant.worker_id.as_str())
                    || !replicas.iter().any(|replica| {
                        replica.replica_id == participant.replica_id
                            && replica.worker_id == participant.worker_id
                            && replica.worker_attempt_id == participant.attempt_id
                            && replica.execution_id == attempt.execution_id
                            && replica.request_digest == attempt.request_digest
                            && replica.state == "reported"
                            && replica.success == Some(true)
                            && replica.result_digest.as_deref()
                                == Some(
                                    format!("sha256:{}", hex::encode(participant.result_digest))
                                        .as_str(),
                                )
                            && replica.output_bytes
                                == Some(i64::try_from(participant.output_bytes).unwrap_or(-1))
                    })
            }) {
                anyhow::bail!("observe certificate participant is not persisted evidence");
            }
        }
        let final_state = if stops_confirmed {
            if certificate.is_some() {
                "shadow_quorum_reached"
            } else {
                "shadow_no_quorum"
            }
        } else {
            "shadow_stop_pending"
        };
        let attempt_state = if stops_confirmed {
            final_state
        } else {
            "shadow_stop_pending"
        };
        if stops_confirmed {
            sqlx::query(
                "UPDATE managed_consensus_worker_reservations
                 SET state = 'released', released_at = NOW()
                 WHERE attempt_id = $1 AND state = 'active'",
            )
            .bind(attempt_id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE managed_consensus_attempts
             SET state = $2, updated_at = NOW(),
                 completed_at = CASE WHEN $3 THEN NOW() ELSE NULL END
             WHERE id = $1 AND state IN ('dispatching', 'running')",
        )
        .bind(attempt_id)
        .bind(attempt_state)
        .bind(stops_confirmed)
        .execute(&mut *tx)
        .await?;
        let observed = sqlx::query_as::<_, Task>(
            "UPDATE tasks SET status = 'OBSERVED', output = NULL, result_torrent = NULL,
                billing_settled = false, billed_amount = 0,
                managed_consensus_state = $2, managed_result_digest = $3,
                managed_votes_received = (
                    SELECT COUNT(*) FROM managed_consensus_replicas
                    WHERE attempt_id = $4 AND result_digest IS NOT NULL
                )::INTEGER,
                managed_winning_votes = $5, managed_output_bytes = 0,
                managed_receipt_json = NULL, completed_at = NOW(), last_update = NOW()
             WHERE task_id = $1 AND managed_consensus_attempt_id = $4
               AND status IN ('ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(task_id)
        .bind(final_state)
        .bind(result_digest)
        .bind(attempt_id)
        .bind(matching_votes)
        .fetch_optional(&mut *tx)
        .await?;
        if observed.is_none() {
            tx.commit().await?;
            return Ok(false);
        }
        for replica in &replicas {
            if !participant_replica_ids.contains(replica.replica_id.as_str()) {
                sqlx::query(
                    "UPDATE managed_consensus_replicas
                     SET state = CASE
                             WHEN NOT $2 AND state IN ('assigned', 'running') THEN 'stop_pending'
                             WHEN result_digest IS NULL THEN 'cancelled' ELSE 'superseded' END,
                         rejection_reason = 'observe round finalized'
                     WHERE id = $1 AND state IN ('assigned', 'running', 'reported', 'failed')",
                )
                .bind(replica.id)
                .bind(stops_confirmed)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn complete_managed_consensus_v1(
        &self,
        certificate: &ConsensusCertificate,
        output: &str,
        stops_confirmed: bool,
        pending_only: bool,
        expected_attempt_id: Option<Uuid>,
    ) -> Result<bool> {
        retry_on_deadlock(SETTLEMENT_DEADLOCK_ATTEMPTS, || {
            self.complete_managed_consensus_v1_once(
                certificate,
                output,
                stops_confirmed,
                pending_only,
                expected_attempt_id,
            )
        })
        .await
    }

    async fn complete_managed_consensus_v1_once(
        &self,
        certificate: &ConsensusCertificate,
        output: &str,
        stops_confirmed: bool,
        pending_only: bool,
        expected_attempt_id: Option<Uuid>,
    ) -> Result<bool> {
        let certificate_json = serde_json::to_vec(certificate)?;
        if certificate_json.len() > hivemind_proto::MANAGED_CONSENSUS_CERTIFICATE_MAX_BYTES {
            anyhow::bail!("managed consensus certificate exceeds the byte limit");
        }
        let certificate_digest = format!("sha256:{}", hex::encode(certificate.certificate_digest));
        let output_bytes = i64::try_from(certificate.output_bytes)
            .map_err(|_| anyhow::anyhow!("consensus output length exceeds database range"))?;
        let expected_result_digest = format!("sha256:{}", hex::encode(certificate.result_digest));
        let participant_worker_ids: Vec<String> = certificate
            .participants
            .iter()
            .map(|participant| participant.worker_id.clone())
            .collect();
        let participant_replica_ids: Vec<String> = certificate
            .participants
            .iter()
            .map(|participant| participant.replica_id.clone())
            .collect();
        let mut worker_ids = HashSet::new();
        let mut replica_ids = HashSet::new();
        if certificate.participants.iter().any(|participant| {
            !worker_ids.insert(participant.worker_id.as_str())
                || !replica_ids.insert(participant.replica_id.as_str())
        }) {
            anyhow::bail!("managed consensus certificate contains duplicate participants");
        }

        let mut tx = self.pool.begin().await?;
        let task = sqlx::query_as::<_, ManagedV1TaskSettlementRow>(
            "SELECT id, status, owner, max_cpt, billed_amount, billing_settled,
                    managed_consensus_attempt_id, runtime, task_source, torrent_source,
                    managed_dsl_backend_id, managed_dsl_semantics_manifest_sha256,
                    managed_certificate_id, managed_result_digest, output,
                    managed_executed_ops
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(&certificate.binding.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(task) = task else {
            tx.commit().await?;
            return Ok(false);
        };
        let quorum_pending_replay = !pending_only
            && expected_attempt_id.is_some()
            && task.status == "COMPLETED"
            && task.managed_consensus_attempt_id == expected_attempt_id
            && task.managed_result_digest.as_deref() == Some(expected_result_digest.as_str())
            && task.output.as_deref() == Some(output)
            && task.managed_certificate_id.is_some();
        if !matches!(task.status.as_str(), "ASSIGNED" | "RUNNING") && !quorum_pending_replay {
            let exact_replay = task.status == "COMPLETED"
                && task.managed_result_digest.as_deref() == Some(expected_result_digest.as_str())
                && task.output.as_deref() == Some(output)
                && task.managed_certificate_id.is_some();
            if exact_replay && expected_attempt_id.is_none() {
                tx.commit().await?;
                return Ok(true);
            }
            anyhow::bail!(
                "managed v1 consensus settlement replay does not match the terminal task"
            );
        }
        if !hivemind_models::is_usage_settled(task.runtime.as_deref()) {
            anyhow::bail!("managed v1 settlement requires a task settled by usage");
        }
        let attempt = sqlx::query_as::<_, ManagedConsensusAttempt>(
            "SELECT id, task_id, execution_id, round_id, request_digest,
                    replica_count, quorum, mode, state, deadline
             FROM managed_consensus_attempts
             WHERE task_id = $1 AND round_id = $2
             FOR UPDATE",
        )
        .bind(&certificate.binding.task_id)
        .bind(&certificate.binding.round_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(attempt) = attempt else {
            anyhow::bail!("managed v1 certificate attempt was not found");
        };
        if task.managed_consensus_attempt_id != Some(attempt.id)
            || expected_attempt_id.is_some_and(|expected| expected != attempt.id)
            || attempt.mode != "enforce"
            || !(matches!(attempt.state.as_str(), "dispatching" | "running")
                || (!pending_only && attempt.state == "quorum_stop_pending"))
            || attempt.execution_id != certificate.binding.execution_id
            || attempt.request_digest != certificate.binding.request_digest
        {
            anyhow::bail!("managed v1 certificate is not for the active attempt");
        }
        let policy: Option<(i32, i32, i32, String, bool)> = sqlx::query_as(
            "SELECT protocol_version, replica_count, quorum, mode, deterministic_required
             FROM managed_consensus_policies WHERE task_id = $1 FOR SHARE",
        )
        .bind(&certificate.binding.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((
            policy_version,
            policy_replicas,
            policy_quorum,
            policy_mode,
            deterministic_required,
        )) = policy
        else {
            anyhow::bail!("managed v1 consensus policy is missing");
        };
        if policy_mode != "enforce"
            || !deterministic_required
            || policy_version != i32::from(certificate.protocol_version)
            || policy_replicas != attempt.replica_count
            || policy_quorum != attempt.quorum
            || certificate.replica_count != u16::try_from(attempt.replica_count).unwrap_or(0)
            || certificate.required_quorum != u16::try_from(attempt.quorum).unwrap_or(0)
            || certificate.matching_count < certificate.required_quorum
            || certificate.matching_count > certificate.replica_count
            || certificate.output_bytes != output.len() as u64
        {
            anyhow::bail!("managed v1 certificate quorum or policy binding is invalid");
        }
        let expected_idempotency_key = format!("managed-consensus-v1:{}", task.id.simple());
        let expected_source_digest = hivemind_managed_consensus::digest_hex(
            task.task_source.as_deref().unwrap_or_default().as_bytes(),
        );
        let expected_input_digest = hivemind_managed_consensus::digest_hex(
            task.torrent_source
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        if certificate.binding.idempotency_key != expected_idempotency_key
            || Some(certificate.binding.runtime.as_str()) != task.runtime.as_deref().map(str::trim)
            || certificate.binding.backend_id
                != managed_consensus_backend_id(
                    task.runtime.as_deref(),
                    task.managed_dsl_backend_id.as_deref(),
                )
            || certificate.binding.semantics_digest
                != managed_consensus_semantics_digest(
                    task.runtime.as_deref(),
                    task.managed_dsl_semantics_manifest_sha256.as_deref(),
                )
            || certificate.binding.source_digest != expected_source_digest
            || certificate.binding.input_digest != expected_input_digest
        {
            anyhow::bail!("managed v1 certificate semantic binding is invalid");
        }
        let hold = sqlx::query_as::<_, ManagedV1UsageHoldRow>(
            "SELECT id, task_id, attempt_id, owner, max_cpt, replica_count,
                    reserved_usage_cpt, reserved_fee_cpt, held_total_cpt, state,
                    certificate_id, billing_version, cost_model_version, settlement_basis,
                    terminal_outcome, settlement_plan_hash
             FROM managed_consensus_usage_holds
             WHERE task_id = $1 AND attempt_id = $2
             FOR UPDATE",
        )
        .bind(&certificate.binding.task_id)
        .bind(attempt.id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow::anyhow!("managed v1 usage hold is missing"))?;
        if hold.state != "held"
            || hold.task_id != certificate.binding.task_id
            || hold.attempt_id != attempt.id
            || hold.owner != task.owner
            || hold.max_cpt <= 0
            || hold.replica_count != attempt.replica_count
        {
            anyhow::bail!("managed v1 usage hold is not active or is not bound to the task");
        }
        validate_managed_v1_held_allowance(hold.held_allowance())?;
        validate_managed_v1_hold_budget(&task, &hold)?;

        let replicas = sqlx::query_as::<_, ManagedConsensusReplica>(
            "SELECT r.id, r.task_id, r.attempt_id, r.replica_id, r.worker_id,
                    r.worker_ip, r.provider_user, r.execution_id, r.worker_attempt_id, r.request_digest,
                    r.transfer_generation, r.state, r.success, r.result_digest,
                    r.output_bytes, r.result_json, r.usage_units, r.executed_ops
             FROM managed_consensus_replicas r
             WHERE r.task_id = $1 AND r.attempt_id = $2
             ORDER BY r.replica_id
             FOR UPDATE",
        )
        .bind(&certificate.binding.task_id)
        .bind(attempt.id)
        .fetch_all(&mut *tx)
        .await?;
        // A certificate needs at least a quorum of dispatched replicas. An attempt with a
        // persisted replica count must match it exactly. Older attempts keep the relaxed
        // bounds, because replicas that were never dispatched have no row.
        let rows_match = match persisted_replica_rows(&mut tx, attempt.id).await? {
            Some(expected) => i64::try_from(replicas.len()).ok() == Some(expected),
            None => {
                replicas.len() <= usize::try_from(attempt.replica_count).unwrap_or(0)
                    && replicas.len() >= usize::try_from(attempt.quorum).unwrap_or(usize::MAX)
            }
        };
        if !rows_match || replicas.len() > hivemind_managed_consensus::MAX_CERTIFICATE_OBSERVATIONS
        {
            anyhow::bail!("managed v1 attempt does not contain the assigned replica set");
        }
        let replicas_by_id: HashMap<&str, &ManagedConsensusReplica> = replicas
            .iter()
            .map(|replica| (replica.replica_id.as_str(), replica))
            .collect();
        let mut evidence = Vec::with_capacity(replicas.len());
        let mut valid_by_id = HashMap::new();
        let mut results_by_id = HashMap::new();
        for replica in &replicas {
            let mut valid = true;
            let mut rejection_reason = None;
            let mut result_status = None;
            let mut decoded = None;
            let usage_units = replica.usage_units.unwrap_or(0);
            if !managed_v1_replica_assignment_identity_matches(
                &certificate.binding.task_id,
                &attempt,
                replica,
            ) {
                reject_managed_v1_evidence(
                    &mut valid,
                    &mut rejection_reason,
                    "replica assignment identity is stale or inconsistent",
                );
            }
            if !matches!(replica.state.as_str(), "reported" | "failed") {
                reject_managed_v1_evidence(
                    &mut valid,
                    &mut rejection_reason,
                    "replica did not report a terminal result",
                );
            }
            let Some(result_json) = replica.result_json.as_deref() else {
                reject_managed_v1_evidence(
                    &mut valid,
                    &mut rejection_reason,
                    "replica result is missing",
                );
                evidence.push(ManagedV1ReplicaEvidence {
                    replica_id: replica.replica_id.clone(),
                    worker_id: replica.worker_id.clone(),
                    provider_user: (!replica.provider_user.trim().is_empty())
                        .then(|| replica.provider_user.trim().to_owned()),
                    usage_units,
                    result_digest: replica.result_digest.clone(),
                    result_status,
                    valid,
                    rejection_reason,
                });
                valid_by_id.insert(replica.replica_id.clone(), valid);
                continue;
            };
            if result_json.len() > hivemind_proto::MANAGED_CONSENSUS_RESULT_MAX_BYTES {
                reject_managed_v1_evidence(
                    &mut valid,
                    &mut rejection_reason,
                    "replica result exceeds the byte limit",
                );
            }
            match hivemind_proto::ManagedConsensusResult::decode(result_json) {
                Ok(result) => {
                    result_status = Some(result.status.clone());
                    decoded = Some(result);
                }
                Err(_) => reject_managed_v1_evidence(
                    &mut valid,
                    &mut rejection_reason,
                    "replica result is malformed",
                ),
            }
            if let Some(result) = decoded.as_ref() {
                let completed = result.status == "completed";
                let result_digest = hivemind_proto::managed_consensus_result_digest(result);
                let output_digest = hivemind_managed_consensus::digest_hex(&result.output);
                let usage_matches = replica.usage_units.is_some()
                    && replica.executed_ops.is_some()
                    && usage_units >= 0
                    && replica.executed_ops == replica.usage_units
                    && u64::try_from(usage_units).ok() == Some(result.usage_units)
                    && u64::try_from(usage_units).ok() == Some(result.executed_ops);
                if result.encode_to_vec() != result_json
                    || result.protocol_version
                        != u32::from(hivemind_managed_consensus::CONSENSUS_PROTOCOL_VERSION)
                    || !matches!(result.status.as_str(), "completed" | "failed")
                    || replica.success != Some(completed)
                    || (completed && replica.state != "reported")
                    || (!completed && replica.state != "failed")
                    || result.output_bytes != result.output.len() as u64
                    || replica.output_bytes != i64::try_from(result.output_bytes).ok()
                    || replica.result_digest.as_deref() != Some(result_digest.as_str())
                    || result.result_digest != output_digest
                    || result.runtime != certificate.binding.runtime
                    || result.backend_id != certificate.binding.backend_id
                    || result.semantics_manifest_sha256 != certificate.binding.semantics_digest
                    || result.source_sha256 != certificate.binding.source_digest
                    || result.input_sha256 != certificate.binding.input_digest
                    || !usage_matches
                    || usage_units > hold.max_cpt
                {
                    reject_managed_v1_evidence(
                        &mut valid,
                        &mut rejection_reason,
                        "replica result evidence is invalid",
                    );
                }
                if valid {
                    results_by_id.insert(replica.replica_id.clone(), result.clone());
                }
            }
            evidence.push(ManagedV1ReplicaEvidence {
                replica_id: replica.replica_id.clone(),
                worker_id: replica.worker_id.clone(),
                provider_user: (!replica.provider_user.trim().is_empty())
                    .then(|| replica.provider_user.trim().to_owned()),
                usage_units,
                result_digest: replica.result_digest.clone(),
                result_status,
                valid,
                rejection_reason,
            });
            valid_by_id.insert(replica.replica_id.clone(), valid);
        }
        for participant in &certificate.participants {
            let replica = replicas_by_id
                .get(participant.replica_id.as_str())
                .copied()
                .ok_or_else(|| {
                    anyhow::anyhow!("certificate participant replica is not assigned")
                })?;
            let result = results_by_id
                .get(&participant.replica_id)
                .ok_or_else(|| anyhow::anyhow!("certificate participant evidence is invalid"))?;
            let participant_result_digest =
                format!("sha256:{}", hex::encode(participant.result_digest));
            let participant_output_digest =
                format!("sha256:{}", hex::encode(participant.output_digest));
            if !valid_by_id
                .get(&participant.replica_id)
                .copied()
                .unwrap_or(false)
                || replica.worker_id != participant.worker_id
                || replica.execution_id != attempt.execution_id
                || replica.worker_attempt_id != participant.attempt_id
                || replica.request_digest != attempt.request_digest
                || participant_result_digest != expected_result_digest
                || replica.result_digest.as_deref() != Some(participant_result_digest.as_str())
                || participant_output_digest != result.result_digest
                || result.status != "completed"
                || result.output != output.as_bytes()
                || result.output_bytes != certificate.output_bytes
                || result.runtime != certificate.binding.runtime
                || result.backend_id != certificate.binding.backend_id
                || result.semantics_manifest_sha256 != certificate.binding.semantics_digest
                || result.source_sha256 != certificate.binding.source_digest
                || result.input_sha256 != certificate.binding.input_digest
            {
                anyhow::bail!("certificate participant does not match persisted v1 evidence");
            }
        }
        let plan = plan_managed_v1_settlement(
            hold.max_cpt,
            attempt.replica_count,
            "quorum_reached",
            Some(&certificate_digest),
            &evidence,
            &hold.cost_model_version,
        )?;
        if hold.reserved_usage_cpt != plan.reserved_usage_cpt
            || hold.reserved_fee_cpt != plan.reserved_fee_cpt
            || hold.held_total_cpt != plan.held_total_cpt
        {
            anyhow::bail!("managed v1 usage hold does not match the settlement plan");
        }
        let certificate_id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO managed_consensus_certificates
                (task_id, attempt_id, execution_id, round_id, protocol_version,
                 request_digest, result_digest, output_bytes, quorum, matching_votes,
                 participant_worker_ids, participant_replica_ids, certificate_digest,
                 evidence_level, mode, settlement_authorized)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
             ON CONFLICT (task_id) DO UPDATE
             SET settlement_authorized = EXCLUDED.settlement_authorized
             WHERE managed_consensus_certificates.attempt_id = EXCLUDED.attempt_id
               AND managed_consensus_certificates.execution_id = EXCLUDED.execution_id
               AND managed_consensus_certificates.round_id = EXCLUDED.round_id
               AND managed_consensus_certificates.protocol_version = EXCLUDED.protocol_version
               AND managed_consensus_certificates.request_digest = EXCLUDED.request_digest
               AND managed_consensus_certificates.result_digest = EXCLUDED.result_digest
               AND managed_consensus_certificates.output_bytes = EXCLUDED.output_bytes
               AND managed_consensus_certificates.quorum = EXCLUDED.quorum
               AND managed_consensus_certificates.matching_votes = EXCLUDED.matching_votes
               AND managed_consensus_certificates.participant_worker_ids = EXCLUDED.participant_worker_ids
               AND managed_consensus_certificates.participant_replica_ids = EXCLUDED.participant_replica_ids
               AND managed_consensus_certificates.certificate_digest = EXCLUDED.certificate_digest
               AND managed_consensus_certificates.evidence_level = EXCLUDED.evidence_level
               AND managed_consensus_certificates.mode = EXCLUDED.mode
             RETURNING id",
        )
        .bind(&certificate.binding.task_id)
        .bind(attempt.id)
        .bind(&certificate.binding.execution_id)
        .bind(&certificate.binding.round_id)
        .bind(i32::from(certificate.protocol_version))
        .bind(&certificate.binding.request_digest)
        .bind(&expected_result_digest)
        .bind(output_bytes)
        .bind(i32::from(certificate.required_quorum))
        .bind(i32::from(certificate.matching_count))
        .bind(serde_json::to_value(&participant_worker_ids)?)
        .bind(serde_json::to_value(&participant_replica_ids)?)
        .bind(&certificate_digest)
        .bind(&certificate.evidence_level)
        .bind(&attempt.mode)
        .bind(true)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(certificate_id) = certificate_id else {
            anyhow::bail!("managed v1 certificate already exists with a conflicting settlement");
        };
        if pending_only {
            let updated = sqlx::query(
                "UPDATE tasks SET status = 'COMPLETED', output = $2,
                    managed_consensus_state = 'quorum_stop_pending',
                    managed_result_digest = $3, managed_certificate_id = $4,
                    managed_votes_received = (
                        SELECT COUNT(*) FROM managed_consensus_replicas
                        WHERE attempt_id = $5 AND result_digest IS NOT NULL
                    )::INTEGER,
                    managed_winning_votes = $6, managed_output_bytes = $7,
                    managed_receipt_json = NULL, completed_at = NOW(), last_update = NOW()
                 WHERE task_id = $1 AND managed_consensus_attempt_id = $5
                   AND status IN ('ASSIGNED', 'RUNNING')",
            )
            .bind(&certificate.binding.task_id)
            .bind(output)
            .bind(&expected_result_digest)
            .bind(certificate_id)
            .bind(attempt.id)
            .bind(i32::from(certificate.matching_count))
            .bind(output_bytes)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 1 {
                anyhow::bail!("managed v1 task changed before quorum stop was recorded");
            }
            let attempt_updated = sqlx::query(
                "UPDATE managed_consensus_attempts SET state = 'quorum_stop_pending',
                    updated_at = NOW(), completed_at = NULL
                 WHERE id = $1 AND state IN ('dispatching', 'running')",
            )
            .bind(attempt.id)
            .execute(&mut *tx)
            .await?;
            if attempt_updated.rows_affected() != 1 {
                anyhow::bail!("managed v1 attempt changed before quorum stop was recorded");
            }
            for replica in &replicas {
                if !replica_ids.contains(replica.replica_id.as_str()) {
                    sqlx::query(
                        "UPDATE managed_consensus_replicas
                         SET state = CASE
                                 WHEN state IN ('assigned', 'running') THEN 'stop_pending'
                                 WHEN result_digest IS NULL THEN 'cancelled' ELSE 'superseded' END,
                             rejection_reason = 'quorum reached'
                         WHERE id = $1 AND state IN ('assigned', 'running', 'reported', 'failed')",
                    )
                    .bind(replica.id)
                    .execute(&mut *tx)
                    .await?;
                }
            }
            tx.commit().await?;
            return Ok(true);
        }
        let accounts = settlement_account_names(&task.owner, &plan);
        hivemind_database::postgres::lock_user_accounts(&mut tx, &accounts).await?;
        let key_prefix = format!("hcode:{}:{}", task.id.simple(), attempt.id.simple());
        if plan.charged_amount_cpt > 0 {
            insert_managed_v1_ledger_entry(
                &mut tx,
                &ManagedV1LedgerEntry {
                    task_id: &certificate.binding.task_id,
                    payer_user: &task.owner,
                    provider_worker_id: None,
                    provider_user: None,
                    kind: "payer_debit",
                    amount_cpt: plan.charged_amount_cpt,
                    idempotency_key: format!("{key_prefix}:payer-debit"),
                },
            )
            .await?;
        }
        if plan.actual_fee_cpt > 0 {
            insert_managed_v1_ledger_entry(
                &mut tx,
                &ManagedV1LedgerEntry {
                    task_id: &certificate.binding.task_id,
                    payer_user: &task.owner,
                    provider_worker_id: None,
                    provider_user: None,
                    kind: "platform_fee",
                    amount_cpt: plan.actual_fee_cpt,
                    idempotency_key: format!("{key_prefix}:platform-fee"),
                },
            )
            .await?;
        }
        for payout in &plan.payouts {
            let payout_key = format!("{key_prefix}:{}:provider-credit", payout.replica_id);
            insert_managed_v1_replica_payout(
                &mut tx,
                hold.id,
                &certificate.binding.task_id,
                attempt.id,
                payout,
                &payout_key,
            )
            .await?;
            if payout.eligible && payout.payout_amount_cpt > 0 {
                let provider_user = payout.provider_user.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "managed v1 provider account is missing for Worker {}",
                        payout.worker_id
                    )
                })?;
                let provider_balance_limit = i64::MAX - payout.payout_amount_cpt;
                let credited = sqlx::query(
                    "UPDATE users SET balance = balance + $1, updated_at = NOW()
                     WHERE username = $2 AND is_active = true AND balance <= $3",
                )
                .bind(payout.payout_amount_cpt)
                .bind(provider_user)
                .bind(provider_balance_limit)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1;
                if !credited {
                    anyhow::bail!("managed v1 provider account is unavailable");
                }
                insert_managed_v1_ledger_entry(
                    &mut tx,
                    &ManagedV1LedgerEntry {
                        task_id: &certificate.binding.task_id,
                        payer_user: &task.owner,
                        provider_worker_id: Some(&payout.worker_id),
                        provider_user: Some(provider_user),
                        kind: "provider_credit",
                        amount_cpt: payout.payout_amount_cpt,
                        idempotency_key: payout_key.clone(),
                    },
                )
                .await?;
            }
        }
        if plan.refund_cpt > 0 {
            let owner_balance_limit = i64::MAX - plan.refund_cpt;
            let refunded = sqlx::query(
                "UPDATE users SET balance = balance + $1, updated_at = NOW()
                 WHERE username = $2 AND is_active = true AND balance <= $3",
            )
            .bind(plan.refund_cpt)
            .bind(&task.owner)
            .bind(owner_balance_limit)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if !refunded {
                anyhow::bail!("managed v1 payer account is unavailable for hold refund");
            }
            insert_managed_v1_ledger_entry(
                &mut tx,
                &ManagedV1LedgerEntry {
                    task_id: &certificate.binding.task_id,
                    payer_user: &task.owner,
                    provider_worker_id: None,
                    provider_user: None,
                    kind: "payer_refund",
                    amount_cpt: plan.refund_cpt,
                    idempotency_key: format!("{key_prefix}:payer-refund"),
                },
            )
            .await?;
        }
        let hold_updated = sqlx::query(
            "UPDATE managed_consensus_usage_holds
             SET actual_usage_cpt = $2, actual_fee_cpt = $3,
                 charged_amount_cpt = $4, refund_cpt = $5,
                 state = 'settled', terminal_outcome = $6,
                 certificate_id = $7, settlement_plan_hash = $8, settled_at = NOW()
             WHERE id = $1 AND state = 'held'",
        )
        .bind(hold.id)
        .bind(plan.actual_usage_cpt)
        .bind(plan.actual_fee_cpt)
        .bind(plan.charged_amount_cpt)
        .bind(plan.refund_cpt)
        .bind(&plan.terminal_outcome)
        .bind(certificate_id)
        .bind(&plan.plan_hash)
        .execute(&mut *tx)
        .await?;
        if hold_updated.rows_affected() != 1 {
            anyhow::bail!("managed v1 usage hold changed before settlement");
        }
        let billed_amount = task
            .billed_amount
            .checked_add(plan.charged_amount_cpt)
            .ok_or_else(|| anyhow::anyhow!("managed v1 billed amount overflowed"))?;
        let executed_ops = task
            .managed_executed_ops
            .checked_add(plan.actual_usage_cpt)
            .ok_or_else(|| anyhow::anyhow!("managed v1 executed usage overflowed"))?;
        let updated = sqlx::query(
            "UPDATE tasks SET status = 'COMPLETED', output = $2,
                billing_settled = true, billed_amount = $3,
                managed_executed_ops = $4,
                managed_consensus_state = CASE WHEN $8 THEN 'quorum_reached' ELSE 'quorum_stop_pending' END,
                managed_result_digest = $5, managed_certificate_id = $6,
                managed_votes_received = (
                    SELECT COUNT(*) FROM managed_consensus_replicas
                    WHERE attempt_id = $7 AND result_digest IS NOT NULL
                )::INTEGER,
                managed_winning_votes = $9, managed_output_bytes = $10,
                managed_receipt_json = NULL, completed_at = NOW(), last_update = NOW()
             WHERE task_id = $1 AND managed_consensus_attempt_id = $7
               AND (status IN ('ASSIGNED', 'RUNNING') OR (
                    status = 'COMPLETED' AND managed_certificate_id = $6
                    AND managed_result_digest = $5 AND output = $2
               ))",
        )
        .bind(&certificate.binding.task_id)
        .bind(output)
        .bind(billed_amount)
        .bind(executed_ops)
        .bind(&expected_result_digest)
        .bind(certificate_id)
        .bind(attempt.id)
        .bind(stops_confirmed)
        .bind(i32::from(certificate.matching_count))
        .bind(output_bytes)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            anyhow::bail!("managed v1 consensus task changed before completion");
        }
        let attempt_updated = sqlx::query(
            "UPDATE managed_consensus_attempts SET
                state = CASE WHEN $2 THEN 'quorum_reached' ELSE 'quorum_stop_pending' END,
                updated_at = NOW(), completed_at = CASE WHEN $2 THEN NOW() ELSE NULL END
             WHERE id = $1 AND state IN ('dispatching', 'running', 'quorum_stop_pending')",
        )
        .bind(attempt.id)
        .bind(stops_confirmed)
        .execute(&mut *tx)
        .await?;
        if attempt_updated.rows_affected() != 1 {
            anyhow::bail!("managed v1 consensus attempt changed before completion");
        }
        if stops_confirmed {
            sqlx::query(
                "UPDATE managed_consensus_worker_reservations
                 SET state = 'released', released_at = NOW()
                 WHERE attempt_id = $1 AND state = 'active'",
            )
            .bind(attempt.id)
            .execute(&mut *tx)
            .await?;
        }
        for replica in &replicas {
            if !replica_ids.contains(replica.replica_id.as_str()) {
                sqlx::query(
                    "UPDATE managed_consensus_replicas
                     SET state = CASE
                             WHEN NOT $2 AND state IN ('assigned', 'running') THEN 'stop_pending'
                             WHEN result_digest IS NULL THEN 'cancelled' ELSE 'superseded' END,
                         rejection_reason = 'quorum reached'
                     WHERE id = $1 AND state IN ('assigned', 'running', 'reported', 'failed')",
                )
                .bind(replica.id)
                .bind(stops_confirmed)
                .execute(&mut *tx)
                .await?;
            }
        }
        for participant in &certificate.participants {
            increment_worker_success(&mut tx, &participant.worker_id).await?;
            insert_task_attestation(
                &mut tx,
                &certificate.binding.task_id,
                &participant.worker_id,
                "consensus_accepted",
                100,
                &format!("quorum certificate {certificate_digest}"),
            )
            .await?;
        }
        self.revoke_general_compute_transfer_lease(&mut tx, &certificate.binding.task_id)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Commit an enforce-mode certificate and settlement after its persisted
    /// observations validate. Unconfirmed replica stops keep the round fenced.
    pub(crate) async fn complete_managed_consensus(
        &self,
        certificate: &ConsensusCertificate,
        output: &str,
        stops_confirmed: bool,
    ) -> Result<bool> {
        if certificate.protocol_version != hivemind_managed_consensus::CONSENSUS_PROTOCOL_VERSION
            || certificate.evidence_level != hivemind_managed_consensus::CONSENSUS_EVIDENCE_LEVEL
            || certificate.certificate_digest
                != hivemind_managed_consensus::certificate_digest(certificate)
            || hivemind_managed_consensus::output_digest(output.as_bytes())
                != certificate.output_digest
            || output.len() > hivemind_proto::MANAGED_CONSENSUS_RESULT_MAX_BYTES
            || certificate.participants.is_empty()
            || certificate.matching_count as usize != certificate.participants.len()
        {
            anyhow::bail!(
                "managed consensus certificate protocol, digest, or output binding is invalid"
            );
        }
        if hivemind_models::is_usage_settled(Some(&certificate.binding.runtime)) {
            if !stops_confirmed {
                anyhow::bail!("managed v1 cannot settle before all Worker stops are confirmed");
            }
            return self
                .complete_managed_consensus_v1(certificate, output, true, false, None)
                .await;
        }
        retry_on_deadlock(SETTLEMENT_DEADLOCK_ATTEMPTS, || {
            self.complete_managed_consensus_once(certificate, output, stops_confirmed)
        })
        .await
    }

    async fn complete_managed_consensus_once(
        &self,
        certificate: &ConsensusCertificate,
        output: &str,
        stops_confirmed: bool,
    ) -> Result<bool> {
        let certificate_json = serde_json::to_vec(certificate)?;
        if certificate_json.len() > hivemind_proto::MANAGED_CONSENSUS_CERTIFICATE_MAX_BYTES {
            anyhow::bail!("managed consensus certificate exceeds the byte limit");
        }
        let certificate_digest = format!("sha256:{}", hex::encode(certificate.certificate_digest));
        let output_bytes = i64::try_from(certificate.output_bytes)
            .map_err(|_| anyhow::anyhow!("consensus output length exceeds database range"))?;
        let participant_worker_ids: Vec<String> = certificate
            .participants
            .iter()
            .map(|participant| participant.worker_id.clone())
            .collect();
        let participant_replica_ids: Vec<String> = certificate
            .participants
            .iter()
            .map(|participant| participant.replica_id.clone())
            .collect();
        let mut worker_ids = HashSet::new();
        let mut replica_ids = HashSet::new();
        if certificate.participants.iter().any(|participant| {
            !worker_ids.insert(participant.worker_id.as_str())
                || !replica_ids.insert(participant.replica_id.as_str())
        }) {
            anyhow::bail!("managed consensus certificate contains duplicate participants");
        }

        let mut tx = self.pool.begin().await?;
        let task: Option<ManagedConsensusTaskRow> = sqlx::query_as(
            "SELECT id, status, owner, max_cpt, billing_settled,
                    managed_consensus_attempt_id, runtime, task_source, torrent_source,
                    managed_dsl_backend_id, managed_dsl_semantics_manifest_sha256
             FROM tasks WHERE task_id = $1 FOR UPDATE",
        )
        .bind(&certificate.binding.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((
            task_uuid,
            status,
            owner,
            max_cpt,
            billing_settled,
            current_attempt_id,
            runtime,
            task_source,
            torrent_source,
            backend_id,
            semantics_digest,
        )) = task
        else {
            tx.commit().await?;
            return Ok(false);
        };
        if !matches!(status.as_str(), "ASSIGNED" | "RUNNING") {
            tx.commit().await?;
            return Ok(false);
        }
        let attempt = sqlx::query_as::<_, ManagedConsensusAttempt>(
            "SELECT id, task_id, execution_id, round_id, request_digest,
                    replica_count, quorum, mode, state, deadline
             FROM managed_consensus_attempts
             WHERE task_id = $1 AND round_id = $2
             FOR UPDATE",
        )
        .bind(&certificate.binding.task_id)
        .bind(&certificate.binding.round_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(attempt) = attempt else {
            anyhow::bail!("managed consensus certificate attempt was not found");
        };
        if current_attempt_id != Some(attempt.id)
            || attempt.mode != "enforce"
            || attempt.state != "dispatching" && attempt.state != "running"
            || attempt.execution_id != certificate.binding.execution_id
            || attempt.request_digest != certificate.binding.request_digest
        {
            anyhow::bail!("managed consensus certificate is not for the active attempt");
        }
        let policy: Option<(i32, i32, i32, String, bool)> = sqlx::query_as(
            "SELECT protocol_version, replica_count, quorum, mode, deterministic_required
             FROM managed_consensus_policies WHERE task_id = $1 FOR SHARE",
        )
        .bind(&certificate.binding.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((
            policy_version,
            policy_replicas,
            policy_quorum,
            policy_mode,
            deterministic_required,
        )) = policy
        else {
            anyhow::bail!("managed consensus policy is missing");
        };
        if policy_mode != "enforce"
            || !deterministic_required
            || policy_version != i32::from(certificate.protocol_version)
            || policy_replicas != attempt.replica_count
            || policy_quorum != attempt.quorum
            || certificate.replica_count != u16::try_from(attempt.replica_count).unwrap_or(0)
            || certificate.required_quorum != u16::try_from(attempt.quorum).unwrap_or(0)
            || certificate.matching_count < certificate.required_quorum
            || certificate.matching_count > certificate.replica_count
            || certificate.output_bytes != output.len() as u64
        {
            anyhow::bail!("managed consensus certificate quorum or policy binding is invalid");
        }
        let expected_idempotency_key = format!("managed-consensus-v1:{}", task_uuid.simple());
        let expected_source_digest = hivemind_managed_consensus::digest_hex(
            task_source.as_deref().unwrap_or_default().as_bytes(),
        );
        let expected_input_digest = hivemind_managed_consensus::digest_hex(
            torrent_source.as_deref().unwrap_or_default().as_bytes(),
        );
        if certificate.binding.idempotency_key != expected_idempotency_key
            || certificate.binding.runtime != runtime.clone().unwrap_or_default()
            || certificate.binding.backend_id
                != managed_consensus_backend_id(runtime.as_deref(), backend_id.as_deref())
            || certificate.binding.semantics_digest
                != managed_consensus_semantics_digest(
                    runtime.as_deref(),
                    semantics_digest.as_deref(),
                )
            || certificate.binding.source_digest != expected_source_digest
            || certificate.binding.input_digest != expected_input_digest
        {
            anyhow::bail!("managed consensus certificate semantic binding is invalid");
        }

        let replicas = sqlx::query_as::<_, ManagedConsensusReplica>(
            "SELECT r.id, r.task_id, r.attempt_id, r.replica_id, r.worker_id,
                    r.worker_ip, r.provider_user, r.execution_id, r.worker_attempt_id, r.request_digest,
                    r.transfer_generation, r.state, r.success, r.result_digest,
                    r.output_bytes, r.result_json, r.usage_units, r.executed_ops
             FROM managed_consensus_replicas r
             WHERE r.task_id = $1 AND r.attempt_id = $2
             ORDER BY r.replica_id
             FOR UPDATE",
        )
        .bind(&certificate.binding.task_id)
        .bind(attempt.id)
        .fetch_all(&mut *tx)
        .await?;
        if replicas.len() > hivemind_managed_consensus::MAX_CERTIFICATE_OBSERVATIONS {
            anyhow::bail!("managed consensus attempt has too many replica rows");
        }
        let replicas_by_id: HashMap<&str, &ManagedConsensusReplica> = replicas
            .iter()
            .map(|replica| (replica.replica_id.as_str(), replica))
            .collect();
        let expected_result_digest = format!("sha256:{}", hex::encode(certificate.result_digest));
        for participant in &certificate.participants {
            let replica = replicas_by_id
                .get(participant.replica_id.as_str())
                .copied()
                .ok_or_else(|| {
                    anyhow::anyhow!("certificate participant replica is not assigned")
                })?;
            let result_json = replica.result_json.as_deref().ok_or_else(|| {
                anyhow::anyhow!("certificate participant has no persisted result")
            })?;
            let persisted_result_digest = replica
                .result_digest
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("certificate participant has no result digest"))?;
            let participant_result_digest =
                format!("sha256:{}", hex::encode(participant.result_digest));
            let participant_output_digest =
                format!("sha256:{}", hex::encode(participant.output_digest));
            let result =
                hivemind_proto::ManagedConsensusResult::decode(result_json).map_err(|error| {
                    anyhow::anyhow!("persisted consensus result is malformed: {error}")
                })?;
            if replica.worker_id != participant.worker_id
                || replica.execution_id != attempt.execution_id
                || replica.worker_attempt_id != participant.attempt_id
                || replica.request_digest != attempt.request_digest
                || replica.state != "reported"
                || replica.success != Some(true)
                || persisted_result_digest != participant_result_digest.as_str()
                || persisted_result_digest != expected_result_digest.as_str()
                || replica.output_bytes != Some(output_bytes)
                || participant.output_bytes != certificate.output_bytes
                || hivemind_proto::managed_consensus_result_digest(&result)
                    != *persisted_result_digest
            {
                anyhow::bail!("certificate participant does not match persisted replica evidence");
            }
            if result.encode_to_vec() != result_json
                || result.protocol_version != u32::from(certificate.protocol_version)
                || result.status != "completed"
                || result.output_bytes != certificate.output_bytes
                || result.output != output.as_bytes()
                || result.result_digest != participant_output_digest
                || result.runtime != certificate.binding.runtime
                || result.backend_id != certificate.binding.backend_id
                || result.semantics_manifest_sha256 != certificate.binding.semantics_digest
                || result.source_sha256 != certificate.binding.source_digest
                || result.input_sha256 != certificate.binding.input_digest
                || replica.usage_units
                    != Some(i64::try_from(result.usage_units).map_err(|_| {
                        anyhow::anyhow!("persisted consensus usage exceeds database range")
                    })?)
                || replica.executed_ops
                    != Some(i64::try_from(result.executed_ops).map_err(|_| {
                        anyhow::anyhow!(
                            "persisted consensus operation count exceeds database range"
                        )
                    })?)
            {
                anyhow::bail!("persisted consensus result does not match the certificate");
            }
        }

        let certificate_id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO managed_consensus_certificates
                (task_id, attempt_id, execution_id, round_id, protocol_version,
                 request_digest, result_digest, output_bytes, quorum, matching_votes,
                 participant_worker_ids, participant_replica_ids, certificate_digest,
                 evidence_level, mode, settlement_authorized)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
             ON CONFLICT (task_id) DO UPDATE
             SET settlement_authorized = EXCLUDED.settlement_authorized
             WHERE managed_consensus_certificates.attempt_id = EXCLUDED.attempt_id
               AND managed_consensus_certificates.execution_id = EXCLUDED.execution_id
               AND managed_consensus_certificates.round_id = EXCLUDED.round_id
               AND managed_consensus_certificates.protocol_version = EXCLUDED.protocol_version
               AND managed_consensus_certificates.request_digest = EXCLUDED.request_digest
               AND managed_consensus_certificates.result_digest = EXCLUDED.result_digest
               AND managed_consensus_certificates.output_bytes = EXCLUDED.output_bytes
               AND managed_consensus_certificates.quorum = EXCLUDED.quorum
               AND managed_consensus_certificates.matching_votes = EXCLUDED.matching_votes
               AND managed_consensus_certificates.participant_worker_ids = EXCLUDED.participant_worker_ids
               AND managed_consensus_certificates.participant_replica_ids = EXCLUDED.participant_replica_ids
               AND managed_consensus_certificates.certificate_digest = EXCLUDED.certificate_digest
               AND managed_consensus_certificates.evidence_level = EXCLUDED.evidence_level
               AND managed_consensus_certificates.mode = EXCLUDED.mode
             RETURNING id",
        )
        .bind(&certificate.binding.task_id)
        .bind(attempt.id)
        .bind(&certificate.binding.execution_id)
        .bind(&certificate.binding.round_id)
        .bind(i32::from(certificate.protocol_version))
        .bind(&certificate.binding.request_digest)
        .bind(&expected_result_digest)
        .bind(output_bytes)
        .bind(i32::from(certificate.required_quorum))
        .bind(i32::from(certificate.matching_count))
        .bind(serde_json::to_value(&participant_worker_ids)?)
        .bind(serde_json::to_value(&participant_replica_ids)?)
        .bind(&certificate_digest)
        .bind(&certificate.evidence_level)
        .bind(&attempt.mode)
        .bind(true)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(certificate_id) = certificate_id else {
            tx.commit().await?;
            return Ok(false);
        };

        if max_cpt < 0 {
            anyhow::bail!("managed consensus reservation cannot be negative");
        }
        let platform_fee_cpt = if max_cpt > 0 {
            max_cpt
                .checked_mul(PLATFORM_FEE_BPS)
                .ok_or_else(|| anyhow::anyhow!("managed consensus fee calculation overflowed"))?
                / 10_000
        } else {
            0
        };
        let provider_total = max_cpt
            .checked_sub(platform_fee_cpt)
            .ok_or_else(|| anyhow::anyhow!("managed consensus settlement underflowed"))?;
        let settlement_inserted: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO managed_consensus_settlements (
                task_id, certificate_id, payer_user, amount_cpt, platform_fee_cpt,
                provider_total_cpt, billing_version, cost_model_version, settlement_basis
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (task_id) DO NOTHING
             RETURNING id",
        )
        .bind(&certificate.binding.task_id)
        .bind(certificate_id)
        .bind(&owner)
        .bind(max_cpt)
        .bind(platform_fee_cpt)
        .bind(provider_total)
        .bind(MANAGED_CONSENSUS_BILLING_VERSION)
        .bind(MANAGED_CONSENSUS_COST_MODEL_VERSION)
        .bind(MANAGED_CONSENSUS_SETTLEMENT_BASIS)
        .fetch_optional(&mut *tx)
        .await?;
        if settlement_inserted.is_none() {
            anyhow::bail!("managed consensus settlement already exists");
        }
        if max_cpt > 0 && !billing_settled {
            // The payer and every participant provider are updated below. Lock them in
            // name order first so that concurrent settlements cannot form a cycle.
            let mut account_names = vec![owner.as_str()];
            account_names.extend(
                certificate
                    .participants
                    .iter()
                    .filter_map(|participant| replicas_by_id.get(participant.replica_id.as_str()))
                    .map(|replica| replica.provider_user.trim())
                    .filter(|provider| !provider.is_empty()),
            );
            hivemind_database::postgres::lock_user_accounts(&mut tx, &account_names).await?;
            let charged = sqlx::query(
                "UPDATE users SET balance = balance - $1, updated_at = NOW()
                 WHERE username = $2 AND is_active = true AND balance >= $1",
            )
            .bind(max_cpt)
            .bind(&owner)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if !charged {
                anyhow::bail!("managed consensus payer has insufficient funds");
            }
            insert_ledger_entry(
                &mut tx,
                &certificate.binding.task_id,
                &owner,
                None,
                None,
                "consensus_payer_debit",
                max_cpt,
            )
            .await?;
            insert_ledger_entry(
                &mut tx,
                &certificate.binding.task_id,
                &owner,
                None,
                None,
                "consensus_platform_fee",
                platform_fee_cpt,
            )
            .await?;
            let participant_count = i64::try_from(certificate.participants.len())
                .map_err(|_| anyhow::anyhow!("managed consensus participant count overflowed"))?;
            let base_credit = provider_total / participant_count;
            let remainder = provider_total % participant_count;
            for (index, participant) in certificate.participants.iter().enumerate() {
                let replica = replicas_by_id
                    .get(participant.replica_id.as_str())
                    .copied()
                    .ok_or_else(|| {
                        anyhow::anyhow!("certificate participant replica is not assigned")
                    })?;
                let share = base_credit
                    + if i64::try_from(index).unwrap_or(i64::MAX) < remainder {
                        1
                    } else {
                        0
                    };
                let provider_user = (!replica.provider_user.trim().is_empty())
                    .then(|| replica.provider_user.trim().to_owned())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "managed consensus provider account is missing for Worker {}",
                            participant.worker_id
                        )
                    })?;
                let credited = sqlx::query(
                    "UPDATE users SET balance = balance + $1, updated_at = NOW()
                     WHERE username = $2 AND is_active = true",
                )
                .bind(share)
                .bind(&provider_user)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1;
                if !credited {
                    anyhow::bail!("managed consensus provider account is unavailable");
                }
                insert_ledger_entry(
                    &mut tx,
                    &certificate.binding.task_id,
                    &owner,
                    Some(&participant.worker_id),
                    Some(&provider_user),
                    &format!("consensus_provider_credit_{index}"),
                    share,
                )
                .await?;
            }
            sqlx::query(
                "UPDATE tasks SET billing_settled = true, billed_amount = $1,
                    last_update = NOW() WHERE task_id = $2",
            )
            .bind(max_cpt)
            .bind(&certificate.binding.task_id)
            .execute(&mut *tx)
            .await?;
        }

        let updated = sqlx::query(
            "UPDATE tasks SET status = 'COMPLETED', output = $2,
                managed_consensus_state = CASE WHEN $8 THEN 'quorum_reached' ELSE 'quorum_stop_pending' END,
                managed_result_digest = $3, managed_certificate_id = $4,
                managed_votes_received = (
                    SELECT COUNT(*) FROM managed_consensus_replicas
                    WHERE attempt_id = $5 AND result_digest IS NOT NULL
                )::INTEGER,
                managed_winning_votes = $6, managed_output_bytes = $7,
                managed_receipt_json = NULL, completed_at = NOW(), last_update = NOW()
             WHERE task_id = $1 AND managed_consensus_attempt_id = $5
               AND status IN ('ASSIGNED', 'RUNNING')",
        )
        .bind(&certificate.binding.task_id)
        .bind(output)
        .bind(&expected_result_digest)
        .bind(certificate_id)
        .bind(attempt.id)
        .bind(i32::from(certificate.matching_count))
        .bind(output_bytes)
        .bind(stops_confirmed)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            anyhow::bail!("managed consensus task changed before completion");
        }
        let attempt_updated = sqlx::query(
            "UPDATE managed_consensus_attempts SET
                state = CASE WHEN $2 THEN 'quorum_reached' ELSE 'quorum_stop_pending' END,
                updated_at = NOW(), completed_at = CASE WHEN $2 THEN NOW() ELSE NULL END
             WHERE id = $1 AND state IN ('dispatching', 'running', 'quorum_stop_pending')",
        )
        .bind(attempt.id)
        .bind(stops_confirmed)
        .execute(&mut *tx)
        .await?;
        if attempt_updated.rows_affected() != 1 {
            anyhow::bail!("managed consensus attempt changed before completion");
        }
        if stops_confirmed {
            sqlx::query(
                "UPDATE managed_consensus_worker_reservations
             SET state = 'released', released_at = NOW()
             WHERE attempt_id = $1 AND state = 'active'",
            )
            .bind(attempt.id)
            .execute(&mut *tx)
            .await?;
        }
        for replica in &replicas {
            if !replica_ids.contains(replica.replica_id.as_str()) {
                sqlx::query(
                    "UPDATE managed_consensus_replicas
                     SET state = CASE
                             WHEN NOT $2 AND state IN ('assigned', 'running') THEN 'stop_pending'
                             WHEN result_digest IS NULL THEN 'cancelled' ELSE 'superseded' END,
                         rejection_reason = 'quorum reached'
                     WHERE id = $1 AND state IN ('assigned', 'running', 'reported', 'failed')",
                )
                .bind(replica.id)
                .bind(stops_confirmed)
                .execute(&mut *tx)
                .await?;
            }
        }
        for participant in &certificate.participants {
            increment_worker_success(&mut tx, &participant.worker_id).await?;
            insert_task_attestation(
                &mut tx,
                &certificate.binding.task_id,
                &participant.worker_id,
                "consensus_accepted",
                100,
                &format!("quorum certificate {certificate_digest}"),
            )
            .await?;
        }
        self.revoke_general_compute_transfer_lease(&mut tx, &certificate.binding.task_id)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn create(&self, task: &Task) -> Result<Task> {
        let runtime = task
            .runtime
            .as_deref()
            .map(str::trim)
            .filter(|runtime| !runtime.is_empty());
        match runtime {
            Some("managed-function-v1") => {
                anyhow::bail!("managed-function-v1 has been retired; use hcode");
            }
            Some("managed-function-gpu-v1") => {
                anyhow::bail!("managed-function-gpu-v1 has been retired; use hcode-gpu");
            }
            _ => {}
        }
        let general_compute_manifest = task
            .general_compute_manifest_json
            .as_deref()
            .filter(|manifest| !manifest.is_empty());
        let managed_gpu_manifest = task
            .managed_gpu_manifest_json
            .as_deref()
            .filter(|manifest| !manifest.is_empty());
        if general_compute_manifest.is_some() && managed_gpu_manifest.is_some() {
            anyhow::bail!("general-compute and managed GPU manifests cannot be combined");
        }
        if general_compute_manifest.is_some()
            && runtime != Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION)
        {
            anyhow::bail!(
                "general-compute request manifest requires runtime general-compute-v1alpha1"
            );
        }
        if managed_gpu_manifest.is_some() && runtime != Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!("managed GPU request manifest requires runtime hcode-gpu");
        }
        if runtime == Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION)
            && general_compute_manifest.is_none()
        {
            anyhow::bail!("general-compute request manifest is missing");
        }
        if runtime == Some(MANAGED_GPU_RUNTIME_VERSION) {
            let manifest = managed_gpu_manifest
                .ok_or_else(|| anyhow::anyhow!("managed GPU request manifest is missing"))?;
            if manifest.len() > hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES {
                anyhow::bail!("managed GPU request manifest exceeds the byte limit");
            }
            let request: ManagedGpuRequest = serde_json::from_slice(manifest)
                .map_err(|error| anyhow::anyhow!("managed GPU request is malformed: {error}"))?;
            request
                .validate()
                .map_err(|error| anyhow::anyhow!("managed GPU request is invalid: {error:?}"))?;
            if u64::try_from(task.max_cpt).ok() != Some(request.reservation_cpt) {
                anyhow::bail!("managed GPU task max_cpt must equal reservation_cpt");
            }
            if task
                .task_source
                .as_deref()
                .is_some_and(|source| !source.trim().is_empty())
                || task
                    .torrent_source
                    .as_deref()
                    .is_some_and(|source| !source.trim().is_empty())
                || task
                    .expected_btih
                    .as_deref()
                    .is_some_and(|btih| !btih.trim().is_empty())
            {
                anyhow::bail!("managed GPU tasks cannot carry legacy source fields");
            }
            if task
                .managed_dsl_backend_id
                .as_deref()
                .is_some_and(|backend_id| !backend_id.trim().is_empty())
                || task
                    .managed_dsl_semantics_manifest_sha256
                    .as_deref()
                    .is_some_and(|digest| !digest.trim().is_empty())
                || task
                    .managed_receipt_json
                    .as_deref()
                    .is_some_and(|receipt| !receipt.trim().is_empty())
            {
                anyhow::bail!(
                    "managed GPU tasks cannot carry managed DSL or legacy receipt fields"
                );
            }
        }
        if runtime == Some(hivemind_wasm_runtime::RUNTIME) {
            let source = task.task_source.as_deref().unwrap_or_default();
            hivemind_wasm_runtime::decode_module(source)?;
            let input = task.torrent_source.as_deref().unwrap_or_default();
            if input.len() > hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES
                || serde_json::from_str::<serde_json::Value>(input).is_err()
            {
                anyhow::bail!("wasm-wasi-v1 needs a JSON input within the size limit");
            }
            if task.max_cpt <= 0
                || task.general_compute_manifest_json.is_some()
                || task.managed_gpu_manifest_json.is_some()
                || task.managed_dsl_backend_id.is_some()
                || task.managed_dsl_semantics_manifest_sha256.is_some()
            {
                anyhow::bail!("wasm-wasi-v1 needs a budget and takes no manifest");
            }
        }
        if runtime == Some(general_compute_runtime::MANAGED_DSL_V1_RUNTIME_VERSION) {
            let source = task
                .task_source
                .as_deref()
                .filter(|source| !source.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("hcode requires non-empty task_source"))?;
            if source.len() > hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES {
                anyhow::bail!("hcode task_source exceeds the byte limit");
            }
            let input = task
                .torrent_source
                .as_deref()
                .filter(|input| !input.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("hcode requires non-empty JSON input"))?;
            if input.len() > hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES {
                anyhow::bail!("hcode JSON input exceeds the byte limit");
            }
            if task.max_cpt <= 0 {
                anyhow::bail!("hcode budget must be positive");
            }
            if general_compute_manifest.is_some() || managed_gpu_manifest.is_some() {
                anyhow::bail!("hcode cannot carry an execution manifest");
            }
            if task
                .expected_btih
                .as_deref()
                .is_some_and(|btih| !btih.trim().is_empty())
            {
                anyhow::bail!("hcode cannot carry a torrent identity");
            }
            if task
                .managed_dsl_backend_id
                .as_deref()
                .is_some_and(|backend_id| {
                    !backend_id.trim().is_empty()
                        && backend_id.trim()
                            != general_compute_runtime::MANAGED_DSL_V1_RUNTIME_VERSION
                })
                || task
                    .managed_dsl_semantics_manifest_sha256
                    .as_deref()
                    .is_some_and(|digest| {
                        !digest.trim().is_empty()
                            && digest.trim()
                                != general_compute_runtime::MANAGED_DSL_V1_SEMANTICS_MANIFEST_SHA256
                    })
            {
                anyhow::bail!("hcode identity is invalid");
            }
        }
        if runtime != Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION)
            && general_compute_manifest.is_some()
        {
            anyhow::bail!("general-compute manifest is not valid for this runtime");
        }
        if task.retry_count != 0 {
            anyhow::bail!("new tasks must start with retry_count zero");
        }
        if task.max_retries < 0 {
            anyhow::bail!("max_retries must not be negative");
        }

        let hcode_inputs = if runtime == Some("hcode") {
            general_compute_runtime::hcode_artifacts::parse_input(
                task.torrent_source.as_deref().unwrap_or("null"),
            )
            .map_err(anyhow::Error::msg)?
        } else {
            None
        };
        let artifact_deadline = hcode_inputs
            .as_ref()
            .map(|_| {
                let maximum = Utc::now() + chrono::Duration::hours(24);
                task.deadline
                    .map_or(maximum, |deadline| deadline.min(maximum))
            })
            .or(task.deadline);
        let mut tx = self.pool.begin().await?;
        let artifact_owner_id = if let Some(inputs) = &hcode_inputs {
            // Serialize storage reservations and pin the account UUID. A later
            // account with the same username must not inherit P2P source rights.
            let owner_id: Uuid =
                sqlx::query_scalar("SELECT id FROM users WHERE username = $1 FOR UPDATE")
                    .bind(&task.owner)
                    .fetch_one(&mut *tx)
                    .await?;
            for statement in [
                "DELETE FROM general_compute_artifact_chunks c USING general_compute_artifacts a, tasks t
                 WHERE c.task_id = a.task_id AND c.artifact_id = a.artifact_id
                   AND t.task_id = a.task_id AND t.owner = $1 AND t.runtime = 'hcode'
                   AND a.expires_at <= NOW()",
                "DELETE FROM general_compute_artifact_sources c USING general_compute_artifacts a, tasks t
                 WHERE c.task_id = a.task_id AND c.artifact_id = a.artifact_id
                   AND t.task_id = a.task_id AND t.owner = $1 AND t.runtime = 'hcode'
                   AND a.expires_at <= NOW()",
            ] {
                sqlx::query(statement)
                .bind(&task.owner)
                .execute(&mut *tx)
                .await?;
            }
            let reserved: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(a.size_bytes), 0)::BIGINT
                 FROM general_compute_artifacts a JOIN tasks t ON t.task_id = a.task_id
                 WHERE t.owner = $1 AND (a.expires_at IS NULL OR a.expires_at > NOW())
                   AND (t.status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')
                        OR EXISTS (SELECT 1 FROM general_compute_artifact_chunks c
                                   WHERE c.task_id = a.task_id AND c.artifact_id = a.artifact_id))",
            )
            .bind(&task.owner)
            .fetch_one(&mut *tx)
            .await?;
            let requested = inputs
                .artifacts
                .iter()
                .map(|a| a.size_bytes as i64)
                .sum::<i64>();
            if reserved.saturating_add(requested)
                > general_compute_runtime::hcode_artifacts::OWNER_STORAGE_QUOTA_BYTES
            {
                anyhow::bail!("hcode artifact owner storage quota exceeded");
            }
            Some(owner_id)
        } else {
            None
        };
        if runtime == Some("production_sandboxed_dsl")
            && (task
                .managed_dsl_backend_id
                .as_deref()
                .is_none_or(|backend_id| backend_id.trim().is_empty())
                || task.managed_dsl_semantics_manifest_sha256.as_deref()
                    != Some(general_compute_runtime::MANAGED_DSL_SEMANTICS_MANIFEST_SHA256))
        {
            anyhow::bail!("production_sandboxed_dsl task identity is incomplete or invalid");
        }
        let created = sqlx::query_as::<_, Task>(
            "INSERT INTO tasks (task_id, owner, status, status_message, torrent_source, runtime, task_source, general_compute_manifest_json, managed_gpu_manifest_json, managed_dsl_backend_id, managed_dsl_semantics_manifest_sha256, expected_btih,
             req_cpu_score, req_gpu_score, req_memory_gb, req_gpu_memory_gb, req_storage_gb,
             host_count, max_cpt, max_retries, deadline,
             deterministic, side_effects, priority, created_at, last_update)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,NOW(),NOW()) RETURNING *",
        )
        .bind(&task.task_id).bind(&task.owner)
        .bind(task.status.as_str()).bind(&task.status_message)
        .bind(&task.torrent_source).bind(runtime).bind(&task.task_source)
        .bind(&task.general_compute_manifest_json)
        .bind(&task.managed_gpu_manifest_json)
        .bind(&task.managed_dsl_backend_id)
        .bind(&task.managed_dsl_semantics_manifest_sha256)
        .bind(&task.expected_btih)
        .bind(task.req_cpu_score).bind(task.req_gpu_score)
        .bind(task.req_memory_gb.max(i32::from(hcode_inputs.is_some()))).bind(task.req_gpu_memory_gb)
        .bind(task.req_storage_gb)
        .bind(task.host_count).bind(task.max_cpt).bind(task.max_retries)
        .bind(artifact_deadline).bind(task.deterministic).bind(task.side_effects).bind(task.priority)
        .fetch_one(&mut *tx).await?;

        let persisted_artifacts = if runtime
            == Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION)
        {
            let manifest = task
                .general_compute_manifest_json
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("general-compute request manifest is missing"))?;
            let request: GeneralComputeRequest = serde_json::from_slice(manifest)
                .map_err(|_| anyhow::anyhow!("general-compute request manifest is malformed"))?;
            request.validate().map_err(|error| {
                anyhow::anyhow!("general-compute request manifest is invalid: {error:?}")
            })?;
            std::iter::once(request.source_artifact)
                .chain(request.input_artifacts)
                .collect::<Vec<_>>()
        } else {
            hcode_inputs.map_or_else(Vec::new, |inputs| inputs.artifacts)
        };
        {
            for artifact in &persisted_artifacts {
                let artifact_size = i64::try_from(artifact.size_bytes).map_err(|_| {
                    anyhow::anyhow!("general-compute artifact size exceeds database range")
                })?;
                let expected_chunk_count = i64::try_from(artifact.chunks.len()).map_err(|_| {
                    anyhow::anyhow!("general-compute artifact chunk count exceeds database range")
                })?;
                sqlx::query(
                    "INSERT INTO general_compute_artifacts
                        (task_id, artifact_id, sha256, size_bytes, expected_chunk_count,
                         availability_status, complete, expires_at, owner_user_id)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                )
                .bind(&task.task_id)
                .bind(&artifact.artifact_id)
                .bind(&artifact.sha256)
                .bind(artifact_size)
                .bind(expected_chunk_count)
                .bind(if artifact.inline_bytes.is_some() {
                    "available"
                } else {
                    "pending"
                })
                .bind(artifact.inline_bytes.is_some())
                .bind(artifact_deadline)
                .bind(artifact_owner_id)
                .execute(&mut *tx)
                .await?;
                for chunk in &artifact.chunks {
                    sqlx::query(
                        "INSERT INTO general_compute_artifact_manifest_chunks
                            (task_id, artifact_id, offset_bytes, size_bytes, sha256)
                         VALUES ($1, $2, $3, $4, $5)",
                    )
                    .bind(&task.task_id)
                    .bind(&artifact.artifact_id)
                    .bind(i64::try_from(chunk.offset).map_err(|_| {
                        anyhow::anyhow!("general-compute chunk offset exceeds database range")
                    })?)
                    .bind(i64::try_from(chunk.size_bytes).map_err(|_| {
                        anyhow::anyhow!("general-compute chunk size exceeds database range")
                    })?)
                    .bind(&chunk.sha256)
                    .execute(&mut *tx)
                    .await?;
                }
                let Some(bytes) = artifact.inline_bytes.as_deref() else {
                    continue;
                };
                sqlx::query(
                    "INSERT INTO general_compute_artifact_sources
                        (task_id, artifact_id, sha256, size_bytes, content, expires_at)
                     VALUES ($1, $2, $3, $4, $5, $6)",
                )
                .bind(&task.task_id)
                .bind(&artifact.artifact_id)
                .bind(&artifact.sha256)
                .bind(artifact_size)
                .bind(bytes)
                .bind(artifact_deadline)
                .execute(&mut *tx)
                .await?;
                for chunk in &artifact.chunks {
                    let start = usize::try_from(chunk.offset).map_err(|_| {
                        anyhow::anyhow!("general-compute chunk offset is too large")
                    })?;
                    let end = start
                        .checked_add(usize::try_from(chunk.size_bytes).map_err(|_| {
                            anyhow::anyhow!("general-compute chunk size is too large")
                        })?)
                        .ok_or_else(|| anyhow::anyhow!("general-compute chunk range overflows"))?;
                    let chunk_bytes = bytes.get(start..end).ok_or_else(|| {
                        anyhow::anyhow!("general-compute chunk range exceeds inline bytes")
                    })?;
                    sqlx::query(
                        "INSERT INTO general_compute_artifact_chunks
                            (task_id, artifact_id, offset_bytes, size_bytes, sha256, content)
                         VALUES ($1, $2, $3, $4, $5, $6)",
                    )
                    .bind(&task.task_id)
                    .bind(&artifact.artifact_id)
                    .bind(i64::try_from(chunk.offset).map_err(|_| {
                        anyhow::anyhow!("general-compute chunk offset exceeds database range")
                    })?)
                    .bind(i64::try_from(chunk.size_bytes).map_err(|_| {
                        anyhow::anyhow!("general-compute chunk size exceeds database range")
                    })?)
                    .bind(&chunk.sha256)
                    .bind(chunk_bytes)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        tx.commit().await?;
        if created.status == TaskStatus::Pending {
            // A pending task waits for a dispatch pass. Wake the dispatch loop now rather
            // than letting the task wait for its next tick.
            crate::dispatcher::DISPATCH_WAKEUP.notify_one();
        }
        Ok(created)
    }

    /// No execution hold or replica assignment is created until all declared
    /// tensor inputs are complete and still match the task-bound identities.
    pub async fn hcode_artifacts_ready(&self, task: &Task) -> Result<bool> {
        if task.runtime.as_deref() != Some("hcode") {
            return Ok(true);
        }
        let Some(inputs) = general_compute_runtime::hcode_artifacts::parse_input(
            task.torrent_source.as_deref().unwrap_or("null"),
        )
        .map_err(anyhow::Error::msg)?
        else {
            return Ok(true);
        };
        let peer_served = self.hcode_task_uses_p2p(&task.task_id).await?;
        for artifact in inputs.artifacts {
            if !self
                .general_compute_artifact_coordinates_match(
                    &task.task_id,
                    &artifact.artifact_id,
                    artifact.size_bytes,
                    &artifact.sha256,
                    &artifact.chunks,
                )
                .await?
            {
                return Ok(false);
            }
            if !self
                .general_compute_artifact_state(&task.task_id, &artifact.artifact_id)
                .await?
                .is_some_and(|state| {
                    // Nodepool never receives a peer-served file, so its live sources stand in
                    // for the upload. They are checked below.
                    (peer_served && state.availability_status != "expired")
                        || (state.complete && state.availability_status == "available")
                })
            {
                return Ok(false);
            }
        }
        self.hcode_p2p_sources_live(&task.task_id).await
    }

    /// True when every p2p artifact of the task has a live, probed source.
    /// Central-mode artifacts impose no source requirement.
    pub async fn hcode_p2p_sources_live(&self, task_id: &str) -> Result<bool> {
        let available = crate::hcode_probes::available_sources_sql();
        let sql = format!(
            "SELECT NOT EXISTS (
                SELECT 1 FROM general_compute_artifacts a
                WHERE a.task_id = $1 AND a.transport_mode = 'p2p'
                  AND NOT EXISTS (SELECT 1 FROM ({available}) live WHERE live.artifact_row_id = a.id)
            )"
        );
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(task_id)
            .fetch_one(&self.pool)
            .await?)
    }

    /// The tensors a task kept, as certified by its consensus quorum.
    ///
    /// Claims are part of every replica's result digest, so replicas that
    /// disagree on them never share a quorum. This reads the certificate's
    /// participants and returns their common claims. If persisted evidence
    /// ever disagrees it is an error rather than a guess. A task with no
    /// certificate has no output artifacts.
    pub async fn task_output_artifacts(&self, task_id: &str) -> Result<Vec<TaskOutputArtifact>> {
        let certificate: Option<(Uuid, serde_json::Value)> = sqlx::query_as(
            "SELECT attempt_id, participant_replica_ids
             FROM managed_consensus_certificates WHERE task_id = $1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((attempt_id, replica_ids)) = certificate else {
            return Ok(Vec::new());
        };
        let replica_ids: Vec<String> = serde_json::from_value(replica_ids)?;
        let mut agreed: Option<Vec<hivemind_proto::OutputArtifactClaim>> = None;
        let mut holders = Vec::new();
        for replica_id in &replica_ids {
            let row: Option<(String, Option<Vec<u8>>)> = sqlx::query_as(
                "SELECT worker_id, result_json FROM managed_consensus_replicas
                 WHERE attempt_id = $1 AND replica_id = $2
                   AND state = 'reported' AND success IS TRUE",
            )
            .bind(attempt_id)
            .bind(replica_id)
            .fetch_optional(&self.pool)
            .await?;
            let Some((worker_id, Some(result_json))) = row else {
                anyhow::bail!("certified replica {replica_id} has no reported result");
            };
            let result = hivemind_proto::ManagedConsensusResult::decode(result_json.as_slice())?;
            hivemind_proto::validate_output_artifact_claims(&result.output_artifacts)
                .map_err(anyhow::Error::msg)?;
            match &agreed {
                None => agreed = Some(result.output_artifacts),
                Some(first) if *first == result.output_artifacts => {}
                Some(_) => anyhow::bail!("certified replicas disagree on output artifacts"),
            }
            holders.push(worker_id);
        }
        holders.sort();
        Ok(agreed
            .unwrap_or_default()
            .into_iter()
            .map(|claim| TaskOutputArtifact {
                name: claim.name,
                sha256: claim.sha256,
                size_bytes: claim.size_bytes,
                shard_sha256: claim.shard_sha256,
                holder_worker_ids: holders.clone(),
            })
            .collect())
    }

    /// The key and salt the task's owner asked its outputs to be sealed with.
    pub async fn task_output_key(&self, task_id: &str) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        Ok(sqlx::query_as(
            "SELECT k.recipient_key, k.salt FROM task_output_keys k
             JOIN tasks t ON t.task_id = k.task_id AND t.owner = k.owner
             WHERE k.task_id = $1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// True when any tensor artifact of the task is served by peers only.
    pub async fn hcode_task_uses_p2p(&self, task_id: &str) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM general_compute_artifacts
                            WHERE task_id = $1 AND transport_mode = 'p2p')",
        )
        .bind(task_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Marks the task's artifacts as p2p-only. Allowed only before dispatch, so a
    /// running task never changes where its bytes come from.
    pub async fn set_hcode_artifact_transport(&self, task_id: &str, p2p: bool) -> Result<u64> {
        let mode = if p2p { "p2p" } else { "central" };
        Ok(sqlx::query(
            "UPDATE general_compute_artifacts a SET transport_mode = $2, updated_at = NOW()
             FROM tasks t WHERE t.task_id = a.task_id AND a.task_id = $1
               AND t.runtime = 'hcode' AND t.status IN ('PENDING', 'QUEUED')",
        )
        .bind(task_id)
        .bind(mode)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    /// Read only a persisted chunk for a live, authenticated replica. Callers
    /// must verify the Nodepool execution signature before passing these claims.
    pub async fn hcode_artifact_chunk_for_replica(
        &self,
        claims: &hivemind_auth::worker_execution::WorkerExecutionClaims,
        artifact_id: &str,
        offset: i64,
    ) -> Result<Option<Vec<u8>>> {
        if claims.claims.role.as_deref() != Some("worker-execution") || offset < 0 {
            return Ok(None);
        }
        let row: Option<(Vec<u8>, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(
            hcode_artifact_chunk_sql(HcodeChunkRead::Bytes),
        ))
        .bind(&claims.claims.task_id)
        .bind(&claims.claims.sub)
        .bind(&claims.claims.worker_id)
        .bind(&claims.execution_id)
        .bind(&claims.attempt_id)
        .bind(&claims.request_digest)
        .bind(&claims.idempotency_key)
        .bind(artifact_id)
        .bind(offset)
        .bind(&claims.consensus_round_id)
        .bind(&claims.replica_id)
        .bind(claims.consensus_protocol_version.map(i32::from))
        .bind(claims.transfer_generation)
        .fetch_optional(&self.pool)
        .await?;
        let Some((bytes, sha256, size)) = row else {
            return Ok(None);
        };
        if bytes.len() as i64 != size || general_compute_runtime::sha256_digest(&bytes) != sha256 {
            anyhow::bail!("persisted hcode artifact chunk digest mismatch");
        }
        Ok(Some(bytes))
    }

    /// Authorize one hcode artifact chunk with metadata only. This re-runs the
    /// exact same live assignment gates as the byte download through the shared
    /// `hcode_artifact_chunk_sql` body, but reads only the immutable manifest
    /// identity, never chunk content rows. A successful reply is not an
    /// offline-reusable lease: the later download passes its own live gate.
    pub async fn authorize_hcode_artifact_chunk(
        &self,
        claims: &hivemind_auth::worker_execution::WorkerExecutionClaims,
        artifact_id: &str,
        offset: i64,
    ) -> Result<Option<HcodeArtifactChunkAuthorization>> {
        if claims.claims.role.as_deref() != Some("worker-execution") || offset < 0 {
            return Ok(None);
        }
        let row: Option<(String, i64, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(
            hcode_artifact_chunk_sql(HcodeChunkRead::Metadata),
        ))
        .bind(&claims.claims.task_id)
        .bind(&claims.claims.sub)
        .bind(&claims.claims.worker_id)
        .bind(&claims.execution_id)
        .bind(&claims.attempt_id)
        .bind(&claims.request_digest)
        .bind(&claims.idempotency_key)
        .bind(artifact_id)
        .bind(offset)
        .bind(&claims.consensus_round_id)
        .bind(&claims.replica_id)
        .bind(claims.consensus_protocol_version.map(i32::from))
        .bind(claims.transfer_generation)
        .fetch_optional(&self.pool)
        .await?;
        let authorization = row.map(
            |(artifact_sha256, artifact_size_bytes, chunk_sha256, chunk_size_bytes)| {
                HcodeArtifactChunkAuthorization {
                    artifact_sha256,
                    artifact_size_bytes,
                    chunk_sha256,
                    chunk_size_bytes,
                }
            },
        );
        Ok(authorization)
    }

    /// Read a Nodepool-owned inline artifact source only when its immutable
    /// manifest coordinates match the persisted source row. This is the sole
    /// scheduler raw-byte source for repopulating a Worker CAS.
    #[allow(clippy::type_complexity)]
    pub async fn general_compute_artifact_bytes(
        &self,
        task_id: &str,
        artifact_id: &str,
        sha256: &str,
        size_bytes: u64,
    ) -> Result<Option<Vec<u8>>> {
        self.expire_general_compute_artifact(task_id, artifact_id)
            .await?;
        let Some(state) = self
            .general_compute_artifact_state(task_id, artifact_id)
            .await?
        else {
            return Ok(None);
        };
        if !state.complete
            || state.availability_status != "available"
            || state.sha256 != sha256
            || state.size_bytes != size_bytes
        {
            return Ok(None);
        }
        let expected_size = i64::try_from(size_bytes)
            .map_err(|_| anyhow::anyhow!("general-compute artifact size exceeds database range"))?;
        let row: Option<(String, i64, Vec<u8>, Option<DateTime<Utc>>)> = sqlx::query_as(
            "SELECT sha256, size_bytes, content, expires_at
             FROM general_compute_artifact_sources
             WHERE task_id = $1 AND artifact_id = $2",
        )
        .bind(task_id)
        .bind(artifact_id)
        .fetch_optional(&self.pool)
        .await?;
        if let Some((stored_sha256, stored_size, content, expires_at)) = row {
            if stored_sha256 != sha256
                || stored_size != expected_size
                || expires_at.is_some_and(|expiry| expiry <= Utc::now())
            {
                return Ok(None);
            }
            let digest = general_compute_runtime::sha256_digest(&content);
            return Ok((content.len() as u64 == size_bytes && digest == sha256).then_some(content));
        }

        let chunks: Vec<(i64, i64, String, Vec<u8>)> = sqlx::query_as(
            "SELECT offset_bytes, size_bytes, sha256, content
             FROM general_compute_artifact_chunks
             WHERE task_id = $1 AND artifact_id = $2
             ORDER BY offset_bytes ASC",
        )
        .bind(task_id)
        .bind(artifact_id)
        .fetch_all(&self.pool)
        .await?;
        if chunks.is_empty() {
            let manifest: Option<(Vec<u8>,)> = sqlx::query_as(
                "SELECT general_compute_manifest_json
                 FROM tasks
                 WHERE task_id = $1 AND runtime = $2",
            )
            .bind(task_id)
            .bind(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION)
            .fetch_optional(&self.pool)
            .await?;
            let Some((manifest,)) = manifest else {
                return Ok(None);
            };
            let request: GeneralComputeRequest = serde_json::from_slice(&manifest)
                .map_err(|_| anyhow::anyhow!("general-compute task manifest is malformed"))?;
            request.validate().map_err(|error| {
                anyhow::anyhow!("general-compute task manifest is invalid: {error:?}")
            })?;
            let Some(artifact) = std::iter::once(&request.source_artifact)
                .chain(request.input_artifacts.iter())
                .find(|artifact| artifact.artifact_id == artifact_id)
            else {
                return Ok(None);
            };
            if artifact.sha256 != sha256 || artifact.size_bytes != size_bytes {
                return Ok(None);
            }
            let Some(content) = artifact.inline_bytes.clone() else {
                return Ok(None);
            };
            return Ok((content.len() as u64 == size_bytes
                && general_compute_runtime::sha256_digest(&content) == sha256)
                .then_some(content));
        }
        let mut assembled = Vec::with_capacity(size_bytes as usize);
        let mut expected_offset = 0u64;
        for (offset, chunk_size, chunk_sha256, content) in chunks {
            let offset =
                u64::try_from(offset).map_err(|_| anyhow::anyhow!("negative chunk offset"))?;
            let chunk_size =
                u64::try_from(chunk_size).map_err(|_| anyhow::anyhow!("negative chunk size"))?;
            if offset != expected_offset
                || chunk_size != content.len() as u64
                || general_compute_runtime::sha256_digest(&content) != chunk_sha256
            {
                return Ok(None);
            }
            expected_offset = expected_offset
                .checked_add(chunk_size)
                .ok_or_else(|| anyhow::anyhow!("general-compute artifact size overflows"))?;
            assembled.extend_from_slice(&content);
        }
        Ok((expected_offset == size_bytes
            && general_compute_runtime::sha256_digest(&assembled) == sha256)
            .then_some(assembled))
    }

    /// Read the immutable Nodepool-owned artifact identity and its persisted
    /// availability state. Expiry is materialized before the row is returned
    /// so callers never treat an expired source as available.
    #[allow(clippy::type_complexity)]
    pub async fn general_compute_artifact_state(
        &self,
        task_id: &str,
        artifact_id: &str,
    ) -> Result<Option<GeneralComputeArtifactState>> {
        self.expire_general_compute_artifact(task_id, artifact_id)
            .await?;
        let row: Option<(
            String,
            String,
            i64,
            i64,
            String,
            bool,
            Option<DateTime<Utc>>,
        )> = sqlx::query_as(
            "SELECT artifact_id, sha256, size_bytes, expected_chunk_count,
                        availability_status, complete, expires_at
                 FROM general_compute_artifacts
                 WHERE task_id = $1 AND artifact_id = $2",
        )
        .bind(task_id)
        .bind(artifact_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(
            |(
                artifact_id,
                sha256,
                size_bytes,
                expected_chunk_count,
                availability_status,
                complete,
                expires_at,
            )| {
                Ok(GeneralComputeArtifactState {
                    artifact_id,
                    sha256,
                    size_bytes: u64::try_from(size_bytes)
                        .map_err(|_| anyhow::anyhow!("negative general-compute artifact size"))?,
                    expected_chunk_count: u64::try_from(expected_chunk_count)
                        .map_err(|_| anyhow::anyhow!("negative general-compute chunk count"))?,
                    availability_status,
                    complete,
                    expires_at,
                })
            },
        )
        .transpose()
    }

    /// Verify that a current attempt's artifact coordinates still match the
    /// task-bound immutable identity and chunk manifest. The attempt may
    /// rotate, but it cannot redefine which bytes an upload refers to.
    pub async fn general_compute_artifact_coordinates_match(
        &self,
        task_id: &str,
        artifact_id: &str,
        size_bytes: u64,
        sha256: &str,
        chunks: &[general_compute_runtime::ArtifactChunk],
    ) -> Result<bool> {
        let state = if let Some(state) = self
            .general_compute_artifact_state(task_id, artifact_id)
            .await?
        {
            state
        } else {
            self.ensure_general_compute_artifact_identity(task_id, artifact_id)
                .await?;
            let Some(state) = self
                .general_compute_artifact_state(task_id, artifact_id)
                .await?
            else {
                return Ok(false);
            };
            if state.size_bytes != size_bytes
                || state.sha256 != sha256
                || state.expected_chunk_count != chunks.len() as u64
                || state.availability_status == "expired"
            {
                return Ok(false);
            }
            state
        };
        if state.size_bytes != size_bytes
            || state.sha256 != sha256
            || state.expected_chunk_count != chunks.len() as u64
            || state.availability_status == "expired"
        {
            return Ok(false);
        }
        let persisted: Vec<(i64, i64, String)> = sqlx::query_as(
            "SELECT offset_bytes, size_bytes, sha256
             FROM general_compute_artifact_manifest_chunks
             WHERE task_id = $1 AND artifact_id = $2
             ORDER BY offset_bytes ASC",
        )
        .bind(task_id)
        .bind(artifact_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(persisted.len() == chunks.len()
            && persisted
                .iter()
                .zip(chunks.iter())
                .all(|((offset, size, digest), chunk)| {
                    u64::try_from(*offset).ok() == Some(chunk.offset)
                        && u64::try_from(*size).ok() == Some(chunk.size_bytes)
                        && digest == &chunk.sha256
                }))
    }

    async fn expire_general_compute_artifact(
        &self,
        task_id: &str,
        artifact_id: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE general_compute_artifacts
             SET availability_status = 'expired', complete = false, updated_at = NOW()
             WHERE task_id = $1 AND artifact_id = $2
               AND expires_at IS NOT NULL AND expires_at <= NOW()
               AND availability_status <> 'expired'",
        )
        .bind(task_id)
        .bind(artifact_id)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "UPDATE general_compute_artifact_sources
             SET expires_at = COALESCE(expires_at, (
                 SELECT expires_at FROM general_compute_artifacts
                 WHERE task_id = $1 AND artifact_id = $2
             ))
             WHERE task_id = $1 AND artifact_id = $2",
        )
        .bind(task_id)
        .bind(artifact_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Persist one Nodepool-owned, manifest-bound chunk. Identical retries are
    /// idempotent; a conflicting payload is rejected before later resume.
    pub async fn put_general_compute_artifact_chunk(
        &self,
        task_id: &str,
        artifact_id: &str,
        offset: u64,
        size_bytes: u64,
        sha256: &str,
        content: &[u8],
    ) -> Result<()> {
        self.expire_general_compute_artifact(task_id, artifact_id)
            .await?;
        let state = sqlx::query_as::<
            _,
            (
                String,
                String,
                i64,
                i64,
                String,
                bool,
                Option<DateTime<Utc>>,
            ),
        >(
            "SELECT artifact_id, sha256, size_bytes, expected_chunk_count,
                    availability_status, complete, expires_at
             FROM general_compute_artifacts
             WHERE task_id = $1 AND artifact_id = $2",
        )
        .bind(task_id)
        .bind(artifact_id)
        .fetch_optional(&self.pool)
        .await?;
        if state.is_none() {
            self.ensure_general_compute_artifact_identity(task_id, artifact_id)
                .await?;
        }
        let mut tx = self.pool.begin().await?;
        let state = sqlx::query_as::<
            _,
            (
                String,
                String,
                i64,
                i64,
                String,
                bool,
                Option<DateTime<Utc>>,
            ),
        >(
            "SELECT artifact_id, sha256, size_bytes, expected_chunk_count,
                    availability_status, complete, expires_at
             FROM general_compute_artifacts
             WHERE task_id = $1 AND artifact_id = $2
             FOR UPDATE",
        )
        .bind(task_id)
        .bind(artifact_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((
            _artifact_id,
            expected_sha256,
            expected_size,
            expected_chunk_count,
            status,
            complete,
            expires_at,
        )) = state
        else {
            anyhow::bail!("general-compute artifact identity is missing");
        };
        if status == "expired" || expires_at.is_some_and(|expires_at| expires_at <= Utc::now()) {
            anyhow::bail!("general-compute artifact is expired");
        }
        if expected_sha256.trim().is_empty() {
            anyhow::bail!("general-compute artifact identity is invalid");
        }
        let expected_size = u64::try_from(expected_size)
            .map_err(|_| anyhow::anyhow!("negative general-compute artifact size"))?;
        if size_bytes > expected_size {
            anyhow::bail!("general-compute artifact chunk exceeds artifact size");
        }
        let chunk: Option<(i64, i64, String)> =
            sqlx::query_as(
                "SELECT offset_bytes, size_bytes, sha256
             FROM general_compute_artifact_manifest_chunks
             WHERE task_id = $1 AND artifact_id = $2 AND offset_bytes = $3",
            )
            .bind(task_id)
            .bind(artifact_id)
            .bind(i64::try_from(offset).map_err(|_| {
                anyhow::anyhow!("general-compute chunk offset exceeds database range")
            })?)
            .fetch_optional(&mut *tx)
            .await?;
        let Some((manifest_offset, manifest_size, manifest_sha256)) = chunk else {
            anyhow::bail!("artifact chunk coordinates do not match immutable manifest");
        };
        if u64::try_from(manifest_offset).ok() != Some(offset)
            || u64::try_from(manifest_size).ok() != Some(size_bytes)
            || manifest_sha256 != sha256
        {
            anyhow::bail!("artifact chunk coordinates do not match immutable manifest");
        }
        if size_bytes > general_compute_runtime::transport::MAX_CHUNK_UPLOAD_BYTES as u64 {
            anyhow::bail!("general-compute artifact chunk exceeds the upload limit");
        }
        let size = i64::try_from(size_bytes)
            .map_err(|_| anyhow::anyhow!("general-compute chunk size exceeds database range"))?;
        if content.len() as u64 != size_bytes
            || general_compute_runtime::sha256_digest(content) != sha256
        {
            anyhow::bail!("general-compute artifact chunk content does not match its digest");
        }
        let offset = i64::try_from(offset)
            .map_err(|_| anyhow::anyhow!("general-compute chunk offset exceeds database range"))?;
        sqlx::query(
            "INSERT INTO general_compute_artifact_chunks
                (task_id, artifact_id, offset_bytes, size_bytes, sha256, content)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (task_id, artifact_id, offset_bytes) DO NOTHING",
        )
        .bind(task_id)
        .bind(artifact_id)
        .bind(offset)
        .bind(size)
        .bind(sha256)
        .bind(content)
        .execute(&mut *tx)
        .await?;
        let existing: Option<(String, i64, Vec<u8>)> = sqlx::query_as(
            "SELECT sha256, size_bytes, content
             FROM general_compute_artifact_chunks
             WHERE task_id = $1 AND artifact_id = $2 AND offset_bytes = $3",
        )
        .bind(task_id)
        .bind(artifact_id)
        .bind(offset)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((existing_sha256, existing_size, existing_content)) = existing else {
            anyhow::bail!("general-compute artifact chunk was not persisted");
        };
        if existing_sha256 != sha256 || existing_size != size || existing_content != content {
            anyhow::bail!("general-compute artifact chunk conflicts with persisted content");
        }
        let stored_chunks: Vec<(i64, i64, String, Vec<u8>)> = sqlx::query_as(
            "SELECT offset_bytes, size_bytes, sha256, content
             FROM general_compute_artifact_chunks
             WHERE task_id = $1 AND artifact_id = $2
             ORDER BY offset_bytes ASC",
        )
        .bind(task_id)
        .bind(artifact_id)
        .fetch_all(&mut *tx)
        .await?;
        let expected_chunks: Vec<(i64, i64, String)> = sqlx::query_as(
            "SELECT offset_bytes, size_bytes, sha256
             FROM general_compute_artifact_manifest_chunks
             WHERE task_id = $1 AND artifact_id = $2
             ORDER BY offset_bytes ASC",
        )
        .bind(task_id)
        .bind(artifact_id)
        .fetch_all(&mut *tx)
        .await?;
        let is_complete = expected_chunk_count
            == i64::try_from(expected_chunks.len()).unwrap_or(-1)
            && expected_chunks.len() == stored_chunks.len()
            && expected_chunks.iter().zip(stored_chunks.iter()).all(
                |((expected_offset, expected_size, expected_sha), (offset, size, sha, bytes))| {
                    expected_offset == offset
                        && expected_size == size
                        && expected_sha == sha
                        && u64::try_from(*size).ok() == Some(bytes.len() as u64)
                        && general_compute_runtime::sha256_digest(bytes) == *sha
                },
            );
        let content_complete = if is_complete {
            let mut assembled = Vec::with_capacity(expected_size as usize);
            for (_, _, _, bytes) in &stored_chunks {
                assembled.extend_from_slice(bytes);
            }
            assembled.len() as u64 == expected_size
                && general_compute_runtime::sha256_digest(&assembled) == expected_sha256
        } else {
            false
        };
        sqlx::query(
            "UPDATE general_compute_artifacts
             SET complete = complete OR $1,
                 availability_status = CASE
                     WHEN complete OR $1 THEN 'available'
                     ELSE 'pending'
                 END,
                 updated_at = NOW()
             WHERE task_id = $2 AND artifact_id = $3 AND availability_status <> 'expired'",
        )
        .bind(content_complete || complete)
        .bind(task_id)
        .bind(artifact_id)
        .execute(&mut *tx)
        .await?;
        // An owner whose machine Workers cannot reach may upload every file instead. The task
        // then stops waiting for a peer source.
        sqlx::query(
            "UPDATE general_compute_artifacts a SET transport_mode = 'central', updated_at = NOW()
             FROM tasks t
             WHERE t.task_id = a.task_id AND a.task_id = $1 AND a.transport_mode = 'p2p'
               AND t.status IN ('PENDING', 'QUEUED')
               AND NOT EXISTS (SELECT 1 FROM general_compute_artifacts other
                               WHERE other.task_id = a.task_id AND NOT other.complete)",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Backfill the immutable identity for a task written by an older schema
    /// or an operator migration that populated the task manifest directly.
    /// Normal task creation writes this row in the same transaction; this
    /// fallback only establishes it once, and never replaces an existing row.
    async fn ensure_general_compute_artifact_identity(
        &self,
        task_id: &str,
        artifact_id: &str,
    ) -> Result<()> {
        let manifest: Option<(Vec<u8>, Option<DateTime<Utc>>)> = sqlx::query_as(
            "SELECT general_compute_manifest_json, deadline
             FROM tasks
             WHERE task_id = $1 AND runtime = $2",
        )
        .bind(task_id)
        .bind(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION)
        .fetch_optional(&self.pool)
        .await?;
        let Some((manifest, deadline)) = manifest else {
            anyhow::bail!("general-compute task manifest is missing");
        };
        let request: GeneralComputeRequest = serde_json::from_slice(&manifest)
            .map_err(|_| anyhow::anyhow!("general-compute task manifest is malformed"))?;
        request.validate().map_err(|error| {
            anyhow::anyhow!("general-compute task manifest is invalid: {error:?}")
        })?;
        let artifact = std::iter::once(&request.source_artifact)
            .chain(request.input_artifacts.iter())
            .find(|artifact| artifact.artifact_id == artifact_id)
            .ok_or_else(|| anyhow::anyhow!("artifact is not present in task manifest"))?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO general_compute_artifacts
                (task_id, artifact_id, sha256, size_bytes, expected_chunk_count,
                 availability_status, complete, expires_at)
             VALUES ($1, $2, $3, $4, $5, 'pending', false, $6)
             ON CONFLICT (task_id, artifact_id) DO NOTHING",
        )
        .bind(task_id)
        .bind(&artifact.artifact_id)
        .bind(&artifact.sha256)
        .bind(
            i64::try_from(artifact.size_bytes).map_err(|_| {
                anyhow::anyhow!("general-compute artifact size exceeds database range")
            })?,
        )
        .bind(i64::try_from(artifact.chunks.len()).map_err(|_| {
            anyhow::anyhow!("general-compute artifact chunk count exceeds database range")
        })?)
        .bind(deadline)
        .execute(&mut *tx)
        .await?;
        for chunk in &artifact.chunks {
            sqlx::query(
                "INSERT INTO general_compute_artifact_manifest_chunks
                    (task_id, artifact_id, offset_bytes, size_bytes, sha256)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (task_id, artifact_id, offset_bytes) DO NOTHING",
            )
            .bind(task_id)
            .bind(&artifact.artifact_id)
            .bind(i64::try_from(chunk.offset).map_err(|_| {
                anyhow::anyhow!("general-compute chunk offset exceeds database range")
            })?)
            .bind(i64::try_from(chunk.size_bytes).map_err(|_| {
                anyhow::anyhow!("general-compute chunk size exceeds database range")
            })?)
            .bind(&chunk.sha256)
            .execute(&mut *tx)
            .await?;
        }
        let inline_source: Option<(Vec<u8>,)> =
            sqlx::query_as(
                "SELECT content
             FROM general_compute_artifact_sources
             WHERE task_id = $1 AND artifact_id = $2
               AND sha256 = $3 AND size_bytes = $4
               AND (expires_at IS NULL OR expires_at > NOW())",
            )
            .bind(task_id)
            .bind(&artifact.artifact_id)
            .bind(&artifact.sha256)
            .bind(i64::try_from(artifact.size_bytes).map_err(|_| {
                anyhow::anyhow!("general-compute artifact size exceeds database range")
            })?)
            .fetch_optional(&mut *tx)
            .await?;
        let verified_inline = inline_source.as_ref().is_some_and(|(content,)| {
            content.len() as u64 == artifact.size_bytes
                && general_compute_runtime::sha256_digest(content) == artifact.sha256
        });
        let stored_chunks: Vec<(i64, i64, String, Vec<u8>)> = sqlx::query_as(
            "SELECT offset_bytes, size_bytes, sha256, content
             FROM general_compute_artifact_chunks
             WHERE task_id = $1 AND artifact_id = $2
             ORDER BY offset_bytes ASC",
        )
        .bind(task_id)
        .bind(&artifact.artifact_id)
        .fetch_all(&mut *tx)
        .await?;
        let verified_chunks = artifact.chunks.len() == stored_chunks.len()
            && artifact.chunks.iter().zip(stored_chunks.iter()).all(
                |(expected, (offset, size, sha256, content))| {
                    u64::try_from(*offset).ok() == Some(expected.offset)
                        && u64::try_from(*size).ok() == Some(expected.size_bytes)
                        && sha256 == &expected.sha256
                        && content.len() as u64 == expected.size_bytes
                        && general_compute_runtime::sha256_digest(content) == expected.sha256
                },
            );
        let verified_chunk_content = if verified_chunks {
            let mut assembled = Vec::with_capacity(artifact.size_bytes as usize);
            for (_, _, _, content) in &stored_chunks {
                assembled.extend_from_slice(content);
            }
            assembled.len() as u64 == artifact.size_bytes
                && general_compute_runtime::sha256_digest(&assembled) == artifact.sha256
        } else {
            false
        };
        if verified_inline || verified_chunk_content {
            sqlx::query(
                "UPDATE general_compute_artifacts
                 SET availability_status = 'available', complete = true, updated_at = NOW()
                 WHERE task_id = $1 AND artifact_id = $2",
            )
            .bind(task_id)
            .bind(&artifact.artifact_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn general_compute_artifact_chunks(
        &self,
        task_id: &str,
        artifact_id: &str,
    ) -> Result<Vec<(u64, u64, String, Vec<u8>)>> {
        let rows: Vec<(i64, i64, String, Vec<u8>)> = sqlx::query_as(
            "SELECT offset_bytes, size_bytes, sha256, content
             FROM general_compute_artifact_chunks
             WHERE task_id = $1 AND artifact_id = $2
             ORDER BY offset_bytes ASC",
        )
        .bind(task_id)
        .bind(artifact_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(offset, size, sha256, content)| {
                Ok((
                    u64::try_from(offset).map_err(|_| anyhow::anyhow!("negative chunk offset"))?,
                    u64::try_from(size).map_err(|_| anyhow::anyhow!("negative chunk size"))?,
                    sha256,
                    content,
                ))
            })
            .collect()
    }

    /// Deletes staged input bytes that are no longer needed: when they expire, or once their task has ended.
    /// Nodepool holds these only until delivery. Inputs of an `hcode` task stay ten minutes more, for replicas
    /// that are still stopping, and while a spot check of the task is due.
    ///
    /// A general-compute manifest can carry files inline, so those leave it at the same time. That waits ten
    /// minutes after the task ended, because a Worker repeating its last result is matched by the manifest.
    pub async fn purge_staged_inputs(&self) -> Result<u64> {
        let mut removed = self.strip_inline_manifests().await? + self.strip_programs().await?;
        for table in [
            "general_compute_artifact_chunks",
            "general_compute_artifact_sources",
        ] {
            removed += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} c USING tasks t
                 WHERE t.task_id = c.task_id
                   AND (EXISTS (SELECT 1 FROM general_compute_artifacts a
                                WHERE a.task_id = c.task_id AND a.artifact_id = c.artifact_id
                                  AND a.expires_at <= NOW())
                        OR (t.status IN ('COMPLETED', 'FAILED', 'CANCELLED')
                            AND (t.runtime IS DISTINCT FROM 'hcode'
                                 OR (COALESCE(t.completed_at, t.last_update) <= NOW() - INTERVAL '10 minutes'
                                     AND NOT EXISTS (SELECT 1 FROM managed_consensus_attempts m
                                                     WHERE m.task_id = t.task_id AND m.completed_at IS NULL)
                                     AND NOT EXISTS (SELECT 1 FROM managed_spot_checks s
                                                     WHERE s.task_id = t.task_id AND s.sampled
                                                       AND s.verdict IS NULL)))))"
            )))
            .execute(&self.pool)
            .await?
            .rows_affected();
        }
        Ok(removed)
    }

    /// Removes inline files from the manifests of ended tasks.
    ///
    /// The digests, sizes and the original request digest stay, so the record still names what ran. The manifest
    /// no longer matches that request digest, so it can never be run again.
    async fn strip_inline_manifests(&self) -> Result<u64> {
        let mut removed = 0;
        loop {
            let mut tx = self.pool.begin().await?;
            let task: Option<(String, Option<Vec<u8>>)> = sqlx::query_as(
                "SELECT t.task_id, t.general_compute_manifest_json FROM tasks t
                 WHERE t.general_compute_manifest_json IS NOT NULL AND NOT t.manifest_stripped
                   AND t.status IN ('COMPLETED', 'FAILED', 'CANCELLED')
                   AND COALESCE(t.completed_at, t.last_update) <= NOW() - INTERVAL '10 minutes'
                 LIMIT 1 FOR UPDATE OF t SKIP LOCKED",
            )
            .fetch_optional(&mut *tx)
            .await?;
            let Some((task_id, manifest)) = task else {
                return Ok(removed);
            };
            // A manifest that cannot be read cannot be trusted to hold no files, so it is dropped whole.
            let stripped = manifest
                .as_deref()
                .and_then(|bytes| serde_json::from_slice::<GeneralComputeRequest>(bytes).ok())
                .map(|mut request| {
                    request.source_artifact.inline_bytes = None;
                    for artifact in &mut request.input_artifacts {
                        artifact.inline_bytes = None;
                    }
                    serde_json::to_vec(&request)
                })
                .transpose()?;
            // A pipeline recognises its task by the digest of the stored manifest.
            sqlx::query(
                "UPDATE job_items SET node_manifest_sha256 = encode(sha256($2), 'hex')
                 WHERE task_id = $1 AND node_manifest_sha256 = encode(sha256($3), 'hex')",
            )
            .bind(&task_id)
            .bind(&stripped)
            .bind(&manifest)
            .execute(&mut *tx)
            .await?;
            removed += sqlx::query(
                "UPDATE tasks SET general_compute_manifest_json = $2, manifest_stripped = TRUE
                 WHERE task_id = $1",
            )
            .bind(&task_id)
            .bind(&stripped)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            tx.commit().await?;
        }
    }

    /// Replaces the compiled programs of ended tasks by their digests. The program is a file, unlike the source of an
    /// `hcode` task, and nothing runs it again once its replicas have stopped and its spot check is over.
    async fn strip_programs(&self) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let digest = "'sha256:' || encode(sha256(convert_to(PROGRAM, 'UTF8')), 'hex')";
        let tasks = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "UPDATE tasks t SET task_source = {}
             WHERE t.runtime = 'wasm-wasi-v1' AND t.task_source NOT LIKE 'sha256:%'
               AND t.status IN ('COMPLETED', 'FAILED', 'CANCELLED')
               AND COALESCE(t.completed_at, t.last_update) <= NOW() - INTERVAL '10 minutes'
               AND NOT EXISTS (SELECT 1 FROM managed_consensus_attempts a
                               WHERE a.task_id = t.task_id AND a.completed_at IS NULL)
               AND NOT EXISTS (SELECT 1 FROM managed_spot_checks s
                               WHERE s.task_id = t.task_id AND s.sampled AND s.verdict IS NULL
                                 AND s.created_at > NOW() - INTERVAL '7 days')
             RETURNING t.task_id",
            digest.replace("PROGRAM", "t.task_source")
        )))
        .fetch_all(&mut *tx)
        .await?;
        // A pipeline recognises its task by the program, so both change together. A step that never ran has no task.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE job_items i SET node_source = {}
             WHERE i.node_runtime = 'wasm-wasi-v1' AND i.node_source NOT LIKE 'sha256:%'
               AND (i.task_id = ANY($1)
                    OR (NOT EXISTS (SELECT 1 FROM tasks t WHERE t.task_id = i.task_id)
                        AND EXISTS (SELECT 1 FROM jobs j WHERE j.id = i.job_id
                                    AND j.state NOT IN ('running', 'cancelling'))))",
            digest.replace("PROGRAM", "i.node_source")
        )))
        .bind(&tasks)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(tasks.len() as u64)
    }

    pub async fn find_by_task_id(&self, task_id: &str) -> Result<Option<Task>> {
        sqlx::query_as::<_, Task>("SELECT * FROM tasks WHERE task_id = $1")
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(Into::into)
    }

    /// Return the Nodepool-validated managed GPU result for the task's current
    /// attempt. The task row and typed result are read in one transaction so a
    /// public result read cannot combine a terminal task with a stale attempt.
    /// No settlement or other state transition occurs on this path.
    pub async fn managed_gpu_result_for_task(&self, task_id: &str) -> Result<Option<Vec<u8>>> {
        let mut tx = self.pool.begin().await?;
        let task = sqlx::query_as::<_, Task>("SELECT * FROM tasks WHERE task_id = $1 FOR SHARE")
            .bind(task_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(task) = task else {
            tx.commit().await?;
            return Ok(None);
        };
        if task.runtime.as_deref().map(str::trim) != Some(MANAGED_GPU_RUNTIME_VERSION) {
            tx.commit().await?;
            return Ok(None);
        }
        let manifest = task
            .managed_gpu_manifest_json
            .as_deref()
            .filter(|manifest| !manifest.is_empty())
            .ok_or_else(|| anyhow::anyhow!("managed GPU task has no persisted request manifest"))?;
        if manifest.len() > hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES {
            anyhow::bail!("managed GPU request manifest exceeds the byte limit");
        }
        let request = serde_json::from_slice::<ManagedGpuRequest>(manifest)
            .map_err(|error| anyhow::anyhow!("managed GPU request is malformed: {error}"))?;
        request
            .validate()
            .map_err(|error| anyhow::anyhow!("managed GPU request is invalid: {error:?}"))?;
        let attempt_generation = i64::from(task.retry_count)
            .checked_add(1)
            .filter(|generation| *generation > 0)
            .ok_or_else(|| anyhow::anyhow!("managed GPU attempt generation is invalid"))?;
        let Some(worker_id) = task.worker_id.as_deref().filter(|id| !id.trim().is_empty()) else {
            tx.commit().await?;
            return Ok(None);
        };
        let row: Option<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT worker_id, attempt_id, result_json
             FROM managed_gpu_results
             WHERE task_id = $1 AND attempt_generation = $2
             FOR SHARE",
        )
        .bind(task_id)
        .bind(attempt_generation)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((persisted_worker_id, persisted_attempt_id, result_json)) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        if persisted_worker_id != worker_id || persisted_attempt_id != request.attempt_id {
            anyhow::bail!("managed GPU result does not match the current task assignment");
        }
        if result_json.is_empty()
            || result_json.len() > hivemind_proto::MANAGED_GPU_RESULT_MAX_BYTES
        {
            anyhow::bail!("managed GPU result is outside the byte limit");
        }
        let result = serde_json::from_slice::<ManagedGpuResult>(&result_json).map_err(|error| {
            anyhow::anyhow!("persisted managed GPU result is malformed: {error}")
        })?;
        let binding =
            managed_gpu_attempt_binding_tx(&mut tx, task_id, worker_id, attempt_generation)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("managed GPU result assignment binding is missing")
                })?;
        let registration = serde_json::from_str::<TrustedWorkerCapabilityRegistration>(
            &binding.capability_snapshot_json,
        )
        .map_err(|error| {
            anyhow::anyhow!("managed GPU capability snapshot is malformed: {error}")
        })?;
        result
            .validate_against(&request, &registration)
            .map_err(|error| {
                anyhow::anyhow!("persisted managed GPU result is not trusted: {error:?}")
            })?;
        if result.selected_gpu != binding.selected_gpu {
            anyhow::bail!("persisted managed GPU result does not match the assignment device");
        }
        let reservation_cpt = i64::try_from(request.reservation_cpt)
            .map_err(|_| anyhow::anyhow!("managed GPU reservation exceeds database range"))?;
        match result.status {
            ManagedGpuStatus::Completed => {
                if task.status != TaskStatus::Completed
                    || !task.billing_settled
                    || task.billed_amount != reservation_cpt
                {
                    anyhow::bail!("completed managed GPU result is not atomically settled");
                }
            }
            ManagedGpuStatus::Failed
            | ManagedGpuStatus::Cancelled
            | ManagedGpuStatus::TimedOut
            | ManagedGpuStatus::ResourceExhausted
            | ManagedGpuStatus::BackendUnavailable => {
                if task.status == TaskStatus::Completed
                    || task.billing_settled
                    || task.billed_amount != 0
                {
                    anyhow::bail!("non-success managed GPU result has unexpected settlement state");
                }
            }
        }
        let canonical_result = serde_json::to_vec(&result)?;
        tx.commit().await?;
        Ok(Some(canonical_result))
    }

    pub async fn general_compute_capability_snapshot(
        &self,
        worker_id: &str,
    ) -> Result<Option<String>> {
        let row = sqlx::query_as::<_, (Option<String>,)>(
            "SELECT CASE WHEN admission_mode = 'private_static'
                         THEN general_compute_capabilities_json
                         ELSE NULL END
             FROM worker_nodes
             WHERE worker_id = $1",
        )
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.and_then(|(snapshot,)| snapshot))
    }

    /// Load the immutable capability binding captured for one managed GPU
    /// attempt. This deliberately does not consult the Worker registration,
    /// which may have changed or disappeared since assignment.
    pub async fn managed_gpu_attempt_binding(
        &self,
        task_id: &str,
        worker_id: &str,
        attempt_generation: i64,
    ) -> Result<Option<ManagedGpuAttemptBinding>> {
        let row: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
            "SELECT capability_snapshot_json, selected_gpu_json
             FROM managed_gpu_attempt_bindings
             WHERE task_id = $1 AND attempt_generation = $2 AND worker_id = $3",
        )
        .bind(task_id)
        .bind(attempt_generation)
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((snapshot_json, selected_gpu_json)) = row else {
            return Ok(None);
        };
        decode_managed_gpu_attempt_binding(snapshot_json, selected_gpu_json)
            .map(Some)
            .map_err(Into::into)
    }

    pub async fn managed_dsl_capability_snapshot(&self, worker_id: &str) -> Result<Option<String>> {
        let row = sqlx::query_as::<_, (Option<String>, Option<String>, String)>(
            "SELECT CASE
                         WHEN admission_mode = 'public_dynamic'
                              AND dynamic_admission_ready
                              AND dynamic_observed_at IS NOT NULL
                              AND dynamic_observed_at <= NOW()
                              AND dynamic_observed_at >= NOW() - ($2 * INTERVAL '1 second')
                           THEN dynamic_capabilities_json
                         WHEN admission_mode = 'private_static'
                           THEN managed_dsl_capabilities_json
                         ELSE NULL
                       END,
                       CASE WHEN admission_mode = 'public_dynamic'
                            THEN dynamic_capabilities_digest
                            ELSE NULL
                       END,
                       admission_mode
             FROM worker_nodes
             WHERE worker_id = $1",
        )
        .bind(worker_id)
        .bind(PUBLIC_DYNAMIC_CAPABILITY_MAX_AGE_SECS)
        .fetch_optional(&self.pool)
        .await?;
        let Some((snapshot, digest, admission_mode)) =
            row.and_then(|(snapshot, digest, admission_mode)| {
                snapshot.map(|value| (value, digest, admission_mode))
            })
        else {
            return Ok(None);
        };
        if admission_mode == PUBLIC_DYNAMIC_ADMISSION_MODE {
            let Some(digest) = digest else {
                return Ok(None);
            };
            let expected_digest = format!("sha256:{:x}", Sha256::digest(snapshot.as_bytes()));
            if digest != expected_digest {
                return Ok(None);
            }
        }
        Ok(Some(snapshot))
    }

    pub async fn find_by_owner(&self, owner: &str) -> Result<Vec<Task>> {
        sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks WHERE owner = $1 ORDER BY created_at DESC LIMIT 100",
        )
        .bind(owner)
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn find_owned_task_ids(&self, owner: &str, task_ids: &[String]) -> Result<Vec<Task>> {
        anyhow::ensure!(
            task_ids.len() <= 100,
            "at most 100 task IDs may be requested"
        );
        sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks WHERE owner = $1 AND task_id = ANY($2) ORDER BY created_at DESC LIMIT 100",
        )
        .bind(owner)
        .bind(task_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn find_pending(&self) -> Result<Vec<Task>> {
        // Unstarted uploads must not wait forever after their pinned bytes expire.
        // In-flight replicas and held balances remain on the normal stop/settlement path.
        sqlx::query(
            "UPDATE tasks t SET status = 'FAILED', status_message = 'hcode tensor inputs expired',
                    completed_at = NOW(), last_update = NOW(), billing_settled = true
             WHERE t.runtime = 'hcode' AND t.status IN ('PENDING', 'QUEUED')
               AND EXISTS (SELECT 1 FROM general_compute_artifacts a
                           WHERE a.task_id = t.task_id AND a.expires_at <= NOW())
               AND NOT EXISTS (SELECT 1 FROM managed_consensus_usage_holds h
                               WHERE h.task_id = t.task_id AND h.state = 'held')
               AND NOT EXISTS (SELECT 1 FROM managed_consensus_worker_reservations r
                               JOIN managed_consensus_attempts m ON m.id = r.attempt_id
                               WHERE m.task_id = t.task_id AND r.state = 'active')",
        )
        .execute(&self.pool)
        .await?;
        // A p2p artifact needs a live, probed source on top of the usual checks;
        // when none is live the task waits instead of reading Nodepool bytes.
        let available = crate::hcode_probes::available_sources_sql();
        let sql = format!(
            "SELECT * FROM tasks
             WHERE status IN ('PENDING', 'QUEUED')
               AND NOT EXISTS (
                   SELECT 1 FROM general_compute_artifacts a
                   WHERE a.task_id = tasks.task_id AND tasks.runtime = 'hcode'
                     AND (a.expires_at <= NOW()
                          OR (a.transport_mode = 'central'
                              AND (NOT a.complete OR a.availability_status <> 'available'))
                          OR (a.transport_mode = 'p2p' AND NOT EXISTS (
                              SELECT 1 FROM ({available}) live WHERE live.artifact_row_id = a.id)))
               )
               AND retry_count >= 0
               AND max_retries >= 0
               AND retry_count <= max_retries
             ORDER BY priority DESC, created_at ASC LIMIT 100"
        );
        sqlx::query_as::<_, Task>(sqlx::AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await
            .map_err(Into::into)
    }

    pub async fn update_status(
        &self,
        task_id: &str,
        status: TaskStatus,
        message: Option<&str>,
    ) -> Result<Task> {
        sqlx::query_as::<_, Task>(
            "UPDATE tasks SET status = $1, status_message = $2, last_update = NOW() WHERE task_id = $3 RETURNING *"
        ).bind(status.as_str()).bind(message).bind(task_id).fetch_one(&self.pool).await.map_err(Into::into)
    }

    pub async fn assign_to_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        worker_ip: &str,
    ) -> Result<Task> {
        self.assign_to_worker_with_retry_limit(task_id, worker_id, worker_ip, i32::MAX)
            .await
    }

    /// Assign a pending task while enforcing both the task retry budget and
    /// the Dispatcher safety cap. The row is locked before any capability
    /// lookup so an exhausted task cannot be revived by a concurrent caller.
    pub async fn assign_to_worker_with_retry_limit(
        &self,
        task_id: &str,
        worker_id: &str,
        worker_ip: &str,
        retry_limit: i32,
    ) -> Result<Task> {
        if retry_limit < 0 {
            anyhow::bail!("retry limit must not be negative");
        }
        let mut tx = self.pool.begin().await?;
        let current =
            sqlx::query_as::<_, Task>("SELECT * FROM tasks WHERE task_id = $1 FOR UPDATE")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?;
        if !matches!(current.status, TaskStatus::Pending | TaskStatus::Queued) {
            anyhow::bail!("task is not pending or queued");
        }
        let effective_limit = retry_limit.min(current.max_retries.max(0));
        if current.max_retries < 0
            || current.retry_count < 0
            || current.retry_count > effective_limit
        {
            let terminal = self
                .terminalize_retry_exhausted_locked(
                    &mut tx,
                    &current,
                    "Retry limit exceeded before assignment",
                )
                .await?;
            tx.commit().await?;
            anyhow::bail!(
                "task {} is retry-exhausted and was terminalized as {}",
                terminal.task_id,
                terminal.status.as_str()
            );
        }

        let managed_gpu_binding = if current.runtime.as_deref().map(str::trim)
            == Some(MANAGED_GPU_RUNTIME_VERSION)
        {
            let manifest = current
                .managed_gpu_manifest_json
                .as_deref()
                .ok_or_else(|| {
                    anyhow::anyhow!("managed GPU task is missing its request manifest")
                })?;
            let request = serde_json::from_slice::<ManagedGpuRequest>(manifest)
                .map_err(|error| anyhow::anyhow!("managed GPU request is malformed: {error}"))?;
            request
                .validate()
                .map_err(|error| anyhow::anyhow!("managed GPU request is invalid: {error:?}"))?;
            let (capability_snapshot_json, registration) =
                trusted_managed_gpu_registration_with_snapshot(&mut tx, worker_id).await?;
            let selected_gpu = registration
                .select_managed_gpu_for_request(&request)
                .map_err(|error| {
                    anyhow::anyhow!("managed GPU selection is unavailable: {error:?}")
                })?;
            Some((capability_snapshot_json, selected_gpu))
        } else {
            None
        };

        let assigned = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET worker_id = $1, worker_ip = $2, status = 'ASSIGNED', last_update = NOW()
             WHERE task_id = $3
               AND status IN ('PENDING', 'QUEUED')
               AND retry_count >= 0
               AND retry_count <= max_retries
             RETURNING *",
        )
        .bind(worker_id)
        .bind(worker_ip)
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;
        if let Some((capability_snapshot_json, selected_gpu)) = managed_gpu_binding {
            let attempt_generation = i64::from(assigned.retry_count)
                .checked_add(1)
                .filter(|generation| *generation > 0)
                .ok_or_else(|| anyhow::anyhow!("managed GPU attempt generation is invalid"))?;
            let selected_gpu_json = serde_json::to_vec(&selected_gpu)?;
            sqlx::query(
                "INSERT INTO managed_gpu_attempt_bindings (
                    task_id, attempt_generation, worker_id,
                    capability_snapshot_json, selected_gpu_json
                 ) VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(task_id)
            .bind(attempt_generation)
            .bind(worker_id)
            .bind(capability_snapshot_json.as_bytes())
            .bind(selected_gpu_json)
            .execute(&mut *tx)
            .await?;
        }
        self.activate_general_compute_transfer_lease(&mut tx, &assigned, worker_id)
            .await?;
        tx.commit().await?;
        Ok(assigned)
    }

    /// Return the active Nodepool transfer authority after materializing
    /// expiry. Revoked, expired, and terminal-task generations are never
    /// returned.
    pub async fn general_compute_transfer_lease(
        &self,
        task_id: &str,
    ) -> Result<Option<GeneralComputeTransferLease>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE general_compute_transfer_leases l
             SET state = CASE
                     WHEN l.expires_at IS NOT NULL AND l.expires_at <= NOW()
                         THEN 'expired'
                     ELSE 'revoked'
                 END,
                 updated_at = NOW()
             FROM tasks t
             WHERE l.task_id = $1 AND l.task_id = t.task_id AND l.state = 'active'
               AND (
                   (l.expires_at IS NOT NULL AND l.expires_at <= NOW())
                   OR t.status NOT IN ('ASSIGNED', 'RUNNING')
                   OR t.worker_id IS DISTINCT FROM l.worker_id
               )",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        let lease = sqlx::query_as::<_, GeneralComputeTransferLease>(
            "SELECT l.task_id, l.execution_id, l.attempt_id, l.worker_id,
                    l.generation, l.state, l.expires_at
             FROM general_compute_transfer_leases l
             JOIN tasks t ON t.task_id = l.task_id
             WHERE l.task_id = $1 AND l.state = 'active'
               AND t.status IN ('ASSIGNED', 'RUNNING')
               AND t.worker_id = l.worker_id
               AND (l.expires_at IS NULL OR l.expires_at > NOW())",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(lease)
    }

    async fn activate_general_compute_transfer_lease(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        task: &Task,
        worker_id: &str,
    ) -> Result<()> {
        if task.runtime.as_deref() != Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION)
        {
            return Ok(());
        }
        let manifest = task
            .general_compute_manifest_json
            .as_deref()
            .ok_or_else(|| {
                anyhow::anyhow!("general-compute task is missing its request manifest")
            })?;
        let request: GeneralComputeRequest = serde_json::from_slice(manifest)
            .map_err(|_| anyhow::anyhow!("general-compute request manifest is malformed"))?;
        request
            .validate()
            .map_err(|error| anyhow::anyhow!("general-compute request is invalid: {error:?}"))?;

        sqlx::query(
            "UPDATE general_compute_transfer_leases
             SET state = 'revoked', updated_at = NOW()
             WHERE task_id = $1 AND state = 'active'",
        )
        .bind(&task.task_id)
        .execute(&mut **tx)
        .await?;
        let current_generation: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(generation), 0)
             FROM general_compute_transfer_leases
             WHERE task_id = $1",
        )
        .bind(&task.task_id)
        .fetch_one(&mut **tx)
        .await?;
        let generation = current_generation
            .checked_add(1)
            .filter(|generation| *generation > 0)
            .ok_or_else(|| anyhow::anyhow!("general-compute transfer generation exhausted"))?;
        sqlx::query(
            "INSERT INTO general_compute_transfer_leases
                (task_id, execution_id, attempt_id, worker_id, generation, state, expires_at)
             VALUES ($1, $2, $3, $4, $5, 'active', $6)",
        )
        .bind(&task.task_id)
        .bind(&request.execution_id)
        .bind(&request.attempt_id)
        .bind(worker_id)
        .bind(generation)
        .bind(task.deadline)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn revoke_general_compute_transfer_lease(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        task_id: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE general_compute_transfer_leases
             SET state = 'revoked', updated_at = NOW()
             WHERE task_id = $1 AND state = 'active'",
        )
        .bind(task_id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn mark_worker_execution_running(
        &self,
        task_id: &str,
        worker_id: &str,
    ) -> Result<Option<Task>> {
        sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'RUNNING', last_update = NOW()
             WHERE task_id = $1 AND worker_id = $2
               AND status IN ('ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(task_id)
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn mark_worker_execution_running_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
    ) -> Result<Option<Task>> {
        let mut tx = self.pool.begin().await?;
        if lock_worker_attempt_snapshot(&mut tx, expected, worker_id)
            .await?
            .is_none()
        {
            tx.commit().await?;
            return Ok(None);
        }
        let updated = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'RUNNING', last_update = NOW()
             WHERE id = $1 AND task_id = $2 AND worker_id = $3
               AND status IN ('ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(expected.id)
        .bind(&expected.task_id)
        .bind(worker_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated)
    }

    pub async fn refresh_worker_endpoint(
        &self,
        task_id: &str,
        worker_id: &str,
        worker_ip: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE tasks
             SET worker_ip = $1, last_update = NOW()
             WHERE task_id = $2 AND worker_id = $3 AND status IN ('ASSIGNED', 'RUNNING')",
        )
        .bind(worker_ip)
        .bind(task_id)
        .bind(worker_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn refresh_worker_endpoint_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        worker_ip: &str,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        if lock_worker_attempt_snapshot(&mut tx, expected, worker_id)
            .await?
            .is_none()
        {
            tx.commit().await?;
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE tasks
             SET worker_ip = $1, last_update = NOW()
             WHERE id = $2 AND task_id = $3 AND worker_id = $4
               AND status IN ('ASSIGNED', 'RUNNING')",
        )
        .bind(worker_ip)
        .bind(expected.id)
        .bind(&expected.task_id)
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated.rows_affected() > 0)
    }

    pub async fn claim_pending_for_worker(
        &self,
        worker_id: &str,
        worker_ip: &str,
        limit: i64,
    ) -> Result<Vec<Task>> {
        self.terminalize_exhausted_pending().await?;
        let trust = sqlx::query_as::<_, (i32, bool)>(
            "SELECT score, banned FROM worker_reputation WHERE worker_id = $1",
        )
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?;
        match trust {
            Some((score, banned)) if Self::is_worker_trusted(score, banned) => {}
            Some((score, banned)) => {
                tracing::warn!(
                    "Worker {} blocked from claiming tasks (banned={}, score={})",
                    worker_id,
                    banned,
                    score
                );
                return Ok(vec![]);
            }
            None => {
                tracing::warn!(
                    "Worker {} blocked from claiming tasks because reputation row is missing",
                    worker_id
                );
                return Ok(vec![]);
            }
        }

        let limit = limit.max(1);
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query_as::<_, Task>(
            "WITH picked AS (
                SELECT id
                FROM tasks
                WHERE status IN ('PENDING', 'QUEUED')
                  AND retry_count >= 0
                  AND retry_count <= max_retries
                  -- PullBatch is the legacy completion surface. Modern
                  -- runtimes must be assigned by the capability-aware
                  -- dispatcher so they cannot bypass typed admission or
                  -- consensus settlement gates.
                  AND (runtime IS NULL OR BTRIM(runtime) = '')
                ORDER BY priority DESC, created_at ASC
                FOR UPDATE SKIP LOCKED
                LIMIT $3
             )
             UPDATE tasks t
             SET worker_id = $1, worker_ip = $2, status = 'ASSIGNED', last_update = NOW()
             FROM picked
             WHERE t.id = picked.id
             RETURNING t.*",
        )
        .bind(worker_id)
        .bind(worker_ip)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        for task in &claimed {
            self.activate_general_compute_transfer_lease(&mut tx, task, worker_id)
                .await?;
        }
        tx.commit().await?;
        Ok(claimed)
    }

    pub async fn complete(
        &self,
        task_id: &str,
        result_torrent: Option<&str>,
        output: Option<&str>,
    ) -> Result<Task> {
        self.complete_guarded(task_id, None, result_torrent, output, None, None, None)
            .await?
            .ok_or_else(|| anyhow::anyhow!("task changed before completion"))
    }

    pub async fn complete_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        result_torrent: Option<&str>,
        output: Option<&str>,
    ) -> Result<Task> {
        self.complete_guarded(
            task_id,
            Some(worker_id),
            result_torrent,
            output,
            None,
            None,
            None,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("task changed before completion"))
    }

    pub async fn complete_for_worker_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        result_torrent: Option<&str>,
        output: Option<&str>,
    ) -> Result<Option<Task>> {
        self.complete_guarded(
            &expected.task_id,
            Some(worker_id),
            result_torrent,
            output,
            None,
            None,
            Some(expected),
        )
        .await
    }

    pub async fn complete_general_compute_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        output: Option<&str>,
    ) -> Result<Task> {
        self.complete_guarded(
            task_id,
            Some(worker_id),
            None,
            output,
            Some(expected_manifest),
            Some(result_json),
            None,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("task changed before completion"))
    }

    pub async fn complete_general_compute_for_worker_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        output: Option<&str>,
    ) -> Result<Option<Task>> {
        self.complete_guarded(
            &expected.task_id,
            Some(worker_id),
            None,
            output,
            Some(expected_manifest),
            Some(result_json),
            Some(expected),
        )
        .await
    }

    /// Persist a validated typed general-compute failure without treating it
    /// as a billable completion. The dispatcher validates the result against
    /// the Nodepool-owned capability snapshot before calling this method; the
    /// repository still rejects a completed status so a success envelope can
    /// never be recorded on the failure path by mistake.
    pub async fn fail_general_compute_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        reason: &str,
    ) -> Result<Task> {
        self.fail_general_compute_for_worker_inner(
            task_id,
            worker_id,
            expected_manifest,
            result_json,
            reason,
            None,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("task changed before failure recording"))
    }

    pub async fn fail_general_compute_for_worker_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        reason: &str,
    ) -> Result<Option<Task>> {
        self.fail_general_compute_for_worker_inner(
            &expected.task_id,
            worker_id,
            expected_manifest,
            result_json,
            reason,
            Some(expected),
        )
        .await
    }

    async fn fail_general_compute_for_worker_inner(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        reason: &str,
        expected_snapshot: Option<&Task>,
    ) -> Result<Option<Task>> {
        let result = serde_json::from_slice::<GeneralComputeResult>(result_json)
            .map_err(|error| anyhow::anyhow!("general-compute result is malformed: {error}"))?;
        if result.status == ResultStatus::Completed {
            anyhow::bail!("completed general-compute result cannot use the failure path");
        }

        let mut tx = self.pool.begin().await?;
        if let Some(expected) = expected_snapshot {
            if lock_worker_attempt_snapshot(&mut tx, expected, worker_id)
                .await?
                .is_none()
            {
                tx.commit().await?;
                return Ok(None);
            }
        }
        let failed = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'FAILED', status_message = $1, last_update = NOW(), completed_at = NOW()
             WHERE task_id = $2 AND worker_id = $3 AND status IN ('ASSIGNED', 'RUNNING')
               AND general_compute_manifest_json = $4
             RETURNING *",
        )
        .bind(reason)
        .bind(task_id)
        .bind(worker_id)
        .bind(expected_manifest)
        .fetch_one(&mut *tx)
        .await?;

        self.revoke_general_compute_transfer_lease(&mut tx, task_id)
            .await?;

        sqlx::query(
            "INSERT INTO general_compute_results (task_id, worker_id, result_json)
             VALUES ($1, $2, $3)
             ON CONFLICT (task_id) DO UPDATE
             SET worker_id = EXCLUDED.worker_id,
                 result_json = EXCLUDED.result_json,
                 created_at = NOW()",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(result_json)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO worker_reputation (worker_id, failed_tasks, score, updated_at)
             VALUES ($1, 1, 95, NOW())
             ON CONFLICT (worker_id) DO UPDATE SET
                failed_tasks = worker_reputation.failed_tasks + 1,
                score = GREATEST(0, worker_reputation.score - 5),
                updated_at = NOW()",
        )
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;
        insert_task_attestation(&mut tx, task_id, worker_id, "rejected", 100, reason).await?;
        tx.commit().await?;
        Ok(Some(failed))
    }

    /// Complete one hcode-gpu attempt using only the canonical
    /// request manifest stored on the task and the private operator-owned
    /// capability snapshot. Billing and the typed result transition share one
    /// database transaction so a successful GPU result cannot become an
    /// unsettled COMPLETED task.
    pub async fn complete_managed_gpu_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
    ) -> Result<Task> {
        self.complete_managed_gpu_for_worker_inner(
            task_id,
            worker_id,
            expected_manifest,
            result_json,
            None,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("task changed before managed GPU completion"))
    }

    pub async fn complete_managed_gpu_for_worker_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
    ) -> Result<Option<Task>> {
        self.complete_managed_gpu_for_worker_inner(
            &expected.task_id,
            worker_id,
            expected_manifest,
            result_json,
            Some(expected),
        )
        .await
    }

    async fn complete_managed_gpu_for_worker_inner(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        expected_snapshot: Option<&Task>,
    ) -> Result<Option<Task>> {
        retry_on_deadlock(SETTLEMENT_DEADLOCK_ATTEMPTS, || {
            self.complete_managed_gpu_for_worker_inner_once(
                task_id,
                worker_id,
                expected_manifest,
                result_json,
                expected_snapshot,
            )
        })
        .await
    }

    async fn complete_managed_gpu_for_worker_inner_once(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        expected_snapshot: Option<&Task>,
    ) -> Result<Option<Task>> {
        if expected_manifest.is_empty()
            || expected_manifest.len() > hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES
        {
            anyhow::bail!("managed GPU request manifest is outside the byte limit");
        }
        if result_json.is_empty()
            || result_json.len() > hivemind_proto::MANAGED_GPU_RESULT_MAX_BYTES
        {
            anyhow::bail!("managed GPU result is outside the byte limit");
        }
        let request = serde_json::from_slice::<ManagedGpuRequest>(expected_manifest)
            .map_err(|error| anyhow::anyhow!("managed GPU request is malformed: {error}"))?;
        request
            .validate()
            .map_err(|error| anyhow::anyhow!("managed GPU request is invalid: {error:?}"))?;
        let result = serde_json::from_slice::<ManagedGpuResult>(result_json)
            .map_err(|error| anyhow::anyhow!("managed GPU result is malformed: {error}"))?;
        if result.status != ManagedGpuStatus::Completed {
            anyhow::bail!("only a completed managed GPU result can use the success path");
        }
        let reservation_cpt = i64::try_from(request.reservation_cpt)
            .map_err(|_| anyhow::anyhow!("managed GPU reservation exceeds database range"))?;

        let mut tx = self.pool.begin().await?;
        let current = if let Some(expected) = expected_snapshot {
            let Some(current) = lock_worker_attempt_snapshot(&mut tx, expected, worker_id).await?
            else {
                tx.commit().await?;
                return Ok(None);
            };
            current
        } else {
            sqlx::query_as::<_, Task>("SELECT * FROM tasks WHERE task_id = $1 FOR UPDATE")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?
        };
        if current.runtime.as_deref().map(str::trim) != Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!("task is not a hcode-gpu task");
        }
        if current.managed_gpu_manifest_json.as_deref() != Some(expected_manifest) {
            anyhow::bail!("managed GPU result does not match the persisted request manifest");
        }
        if current.max_cpt != reservation_cpt {
            anyhow::bail!("managed GPU task reservation does not match its request manifest");
        }
        let current_attempt_generation = i64::from(current.retry_count)
            .checked_add(1)
            .filter(|generation| *generation > 0)
            .ok_or_else(|| anyhow::anyhow!("managed GPU attempt generation is invalid"))?;
        let canonical_result_json = serde_json::to_vec(&result)?;
        let existing_result: Option<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT worker_id, attempt_id, result_json
             FROM managed_gpu_results
             WHERE task_id = $1 AND attempt_generation = $2
             FOR UPDATE",
        )
        .bind(task_id)
        .bind(current_attempt_generation)
        .fetch_optional(&mut *tx)
        .await?;
        let exact_result = existing_result.as_ref().is_some_and(
            |(persisted_worker, _persisted_attempt, persisted_result)| {
                persisted_worker == worker_id
                    && canonical_managed_gpu_result_bytes_equal(
                        persisted_result,
                        &canonical_result_json,
                    )
            },
        );
        if !matches!(current.status.as_str(), "ASSIGNED" | "RUNNING") {
            if current.status.as_str() == "COMPLETED"
                && exact_result
                && current.billing_settled
                && current.billed_amount == reservation_cpt
            {
                let settled: bool = sqlx::query_scalar(
                    "SELECT EXISTS(
                         SELECT 1
                         FROM managed_gpu_settlements
                         WHERE task_id = $1
                           AND worker_id = $2
                           AND execution_id = $3
                           AND attempt_id = $4
                           AND idempotency_key = $5
                           AND request_digest = $6
                           AND attempt_generation = $7
                           AND billing_version = $8
                           AND cost_model_version = $9
                           AND settlement_basis = $10
                           AND amount_cpt = $11
                     )",
                )
                .bind(task_id)
                .bind(worker_id)
                .bind(&request.execution_id)
                .bind(&request.attempt_id)
                .bind(&request.idempotency_key)
                .bind(&request.request_digest)
                .bind(current_attempt_generation)
                .bind(MANAGED_GPU_BILLING_VERSION)
                .bind(MANAGED_GPU_COST_MODEL_VERSION)
                .bind(MANAGED_GPU_SETTLEMENT_BASIS)
                .bind(reservation_cpt)
                .fetch_one(&mut *tx)
                .await?;
                if settled {
                    tx.commit().await?;
                    return Ok(Some(current));
                }
            }
            anyhow::bail!("managed GPU task is no longer active for completion");
        }
        if current.worker_id.as_deref() != Some(worker_id) {
            anyhow::bail!("managed GPU completion does not match the current Worker assignment");
        }
        if current.billing_settled || current.billed_amount != 0 {
            anyhow::bail!("managed GPU task has unexpected prior billing state");
        }
        if existing_result.is_some() {
            anyhow::bail!("managed GPU task already has a conflicting typed result");
        }

        let binding =
            managed_gpu_attempt_binding_tx(&mut tx, task_id, worker_id, current_attempt_generation)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("managed GPU assignment capability binding is missing")
                })?;
        let registration = serde_json::from_str::<TrustedWorkerCapabilityRegistration>(
            &binding.capability_snapshot_json,
        )
        .map_err(|error| anyhow::anyhow!("trusted capability snapshot is malformed: {error}"))?;
        result
            .validate_against(&request, &registration)
            .map_err(|error| anyhow::anyhow!("managed GPU result is not trusted: {error:?}"))?;
        if result.selected_gpu != binding.selected_gpu {
            anyhow::bail!("managed GPU result does not match the assignment device");
        }
        let settlement =
            managed_gpu_settlement(&request, &result, worker_id, current_attempt_generation)?;
        let output_bytes = i64::try_from(result.output.len())
            .map_err(|_| anyhow::anyhow!("managed GPU output exceeds database range"))?;
        let wall_time_ms = i64::try_from(result.usage.wall_time_ms)
            .map_err(|_| anyhow::anyhow!("managed GPU wall time exceeds database range"))?;

        sqlx::query(
            "INSERT INTO managed_gpu_results (
                task_id, attempt_id, attempt_generation, worker_id, result_json
             ) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(task_id)
        .bind(&request.attempt_id)
        .bind(current_attempt_generation)
        .bind(worker_id)
        .bind(result_json)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO managed_gpu_settlements (
                task_id, worker_id, execution_id, attempt_id, idempotency_key,
                request_digest, attempt_generation, billing_version, cost_model_version,
                usage_claim_json, evidence_level, settlement_basis, amount_cpt
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(task_id)
        .bind(&settlement.worker_id)
        .bind(&settlement.execution_id)
        .bind(&settlement.attempt_id)
        .bind(&settlement.idempotency_key)
        .bind(&settlement.request_digest)
        .bind(settlement.attempt_generation)
        .bind(&settlement.billing_version)
        .bind(&settlement.cost_model_version)
        .bind(&settlement.usage_claim_json)
        .bind(&settlement.evidence_level)
        .bind(&settlement.basis)
        .bind(settlement.amount_cpt)
        .execute(&mut *tx)
        .await?;

        let provider_user: String =
            sqlx::query_scalar("SELECT username FROM worker_nodes WHERE worker_id = $1")
                .bind(worker_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| anyhow::anyhow!("managed GPU provider account is missing"))?;
        if provider_user.trim().is_empty() {
            anyhow::bail!("managed GPU provider account is invalid");
        }
        let platform_fee_cpt = reservation_cpt
            .checked_mul(PLATFORM_FEE_BPS)
            .ok_or_else(|| anyhow::anyhow!("managed GPU platform fee overflowed"))?
            / 10_000;
        let provider_credit_cpt = reservation_cpt
            .checked_sub(platform_fee_cpt)
            .ok_or_else(|| anyhow::anyhow!("managed GPU provider credit underflowed"))?;
        let provider_balance_limit = i64::MAX
            .checked_sub(provider_credit_cpt)
            .ok_or_else(|| anyhow::anyhow!("managed GPU provider credit exceeds database range"))?;

        // Lock payer and provider accounts in a stable order. This prevents
        // opposite-direction settlements from deadlocking while they debit
        // one account and credit the other.
        let mut account_users = vec![current.owner.clone(), provider_user.clone()];
        account_users.sort_unstable();
        account_users.dedup();
        for username in account_users {
            let locked: Option<String> =
                sqlx::query_scalar("SELECT username FROM users WHERE username = $1 FOR UPDATE")
                    .bind(&username)
                    .fetch_optional(&mut *tx)
                    .await?;
            if locked.is_none() {
                anyhow::bail!("managed GPU provider account is missing: {username}");
            }
        }

        let charged = sqlx::query(
            "UPDATE users
             SET balance = balance - $1, updated_at = NOW()
             WHERE username = $2 AND balance >= $1",
        )
        .bind(reservation_cpt)
        .bind(&current.owner)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !charged {
            anyhow::bail!("payer has insufficient balance for managed GPU settlement");
        }

        let credited = sqlx::query(
            "UPDATE users
             SET balance = balance + $1, updated_at = NOW()
             WHERE username = $2 AND is_active = true AND balance <= $3",
        )
        .bind(provider_credit_cpt)
        .bind(&provider_user)
        .bind(provider_balance_limit)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !credited {
            anyhow::bail!("managed GPU provider account balance exceeds database range");
        }

        insert_ledger_entry(
            &mut tx,
            task_id,
            &current.owner,
            Some(worker_id),
            Some(&provider_user),
            "payer_debit",
            reservation_cpt,
        )
        .await?;
        insert_ledger_entry(
            &mut tx,
            task_id,
            &current.owner,
            Some(worker_id),
            Some(&provider_user),
            "provider_credit",
            provider_credit_cpt,
        )
        .await?;
        insert_ledger_entry(
            &mut tx,
            task_id,
            &current.owner,
            Some(worker_id),
            Some(&provider_user),
            "platform_fee",
            platform_fee_cpt,
        )
        .await?;

        let settled = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'COMPLETED',
                 status_message = 'managed GPU execution settled',
                 output = $1,
                 result_torrent = NULL,
                 billing_settled = true,
                 billed_amount = $2,
                 managed_output_bytes = $3,
                 wall_time_ms = $4,
                 last_update = NOW(),
                 completed_at = NOW()
             WHERE task_id = $5
               AND worker_id = $6
               AND status IN ('ASSIGNED', 'RUNNING')
               AND managed_gpu_manifest_json = $7
               AND billing_settled = false
             RETURNING *",
        )
        .bind(&result.output)
        .bind(reservation_cpt)
        .bind(output_bytes)
        .bind(wall_time_ms)
        .bind(task_id)
        .bind(worker_id)
        .bind(expected_manifest)
        .fetch_one(&mut *tx)
        .await?;
        increment_worker_success(&mut tx, worker_id).await?;
        insert_task_attestation(
            &mut tx,
            task_id,
            worker_id,
            "accepted",
            100,
            "managed GPU result settled",
        )
        .await?;
        self.revoke_general_compute_transfer_lease(&mut tx, task_id)
            .await?;
        tx.commit().await?;
        Ok(Some(settled))
    }

    /// Construct a Nodepool-owned non-success result when a Worker never
    /// returned a typed envelope. The selected device is taken from the
    /// private capability snapshot so the normal typed failure path can still
    /// enforce the same request, attempt, and capability bindings.
    pub async fn fail_managed_gpu_without_worker_result(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        status: ManagedGpuStatus,
        error_code: &str,
        reason: &str,
    ) -> Result<Task> {
        self.fail_managed_gpu_without_worker_result_inner(
            task_id,
            worker_id,
            expected_manifest,
            status,
            error_code,
            reason,
            None,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("task changed before managed GPU failure recording"))
    }

    pub async fn fail_managed_gpu_without_worker_result_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        expected_manifest: &[u8],
        status: ManagedGpuStatus,
        error_code: &str,
        reason: &str,
    ) -> Result<Option<Task>> {
        self.fail_managed_gpu_without_worker_result_inner(
            &expected.task_id,
            worker_id,
            expected_manifest,
            status,
            error_code,
            reason,
            Some(expected),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fail_managed_gpu_without_worker_result_inner(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        status: ManagedGpuStatus,
        error_code: &str,
        reason: &str,
        expected_snapshot: Option<&Task>,
    ) -> Result<Option<Task>> {
        if status == ManagedGpuStatus::Completed {
            anyhow::bail!("managed GPU scheduler failure cannot use completed status");
        }
        if error_code.trim().is_empty() {
            anyhow::bail!("managed GPU scheduler failure code must not be empty");
        }
        let request = match serde_json::from_slice::<ManagedGpuRequest>(expected_manifest) {
            Ok(request) => request,
            Err(error) => {
                tracing::error!(
                    task_id,
                    worker_id,
                    error = %error,
                    "managed GPU request manifest is malformed; quarantining without a typed result"
                );
                return match expected_snapshot {
                    Some(expected) => {
                        self.quarantine_managed_gpu_without_typed_result_snapshot(
                            expected,
                            worker_id,
                            Some(expected_manifest),
                            managed_gpu_task_status(status),
                            "managed GPU request manifest is malformed",
                        )
                        .await
                    }
                    None => self
                        .quarantine_managed_gpu_without_typed_result(
                            task_id,
                            worker_id,
                            Some(expected_manifest),
                            managed_gpu_task_status(status),
                            "managed GPU request manifest is malformed",
                        )
                        .await
                        .map(Some),
                };
            }
        };
        if let Err(error) = request.validate() {
            tracing::error!(
                task_id,
                worker_id,
                error = ?error,
                "managed GPU request manifest is invalid; quarantining without a typed result"
            );
            return match expected_snapshot {
                Some(expected) => {
                    self.quarantine_managed_gpu_without_typed_result_snapshot(
                        expected,
                        worker_id,
                        Some(expected_manifest),
                        managed_gpu_task_status(status),
                        "managed GPU request manifest is invalid",
                    )
                    .await
                }
                None => self
                    .quarantine_managed_gpu_without_typed_result(
                        task_id,
                        worker_id,
                        Some(expected_manifest),
                        managed_gpu_task_status(status),
                        "managed GPU request manifest is invalid",
                    )
                    .await
                    .map(Some),
            };
        }
        let current = if let Some(expected) = expected_snapshot {
            expected.clone()
        } else {
            self.find_by_task_id(task_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("managed GPU task does not exist"))?
        };
        let attempt_generation = i64::from(current.retry_count)
            .checked_add(1)
            .filter(|generation| *generation > 0)
            .ok_or_else(|| anyhow::anyhow!("managed GPU attempt generation is invalid"))?;
        let binding = match self
            .managed_gpu_attempt_binding(task_id, worker_id, attempt_generation)
            .await
        {
            Ok(Some(binding)) => binding,
            Ok(None) => {
                tracing::error!(
                    task_id,
                    worker_id,
                    attempt_generation,
                    "managed GPU assignment has no immutable capability binding; quarantining without a typed result"
                );
                return match expected_snapshot {
                    Some(expected) => {
                        self.quarantine_managed_gpu_without_typed_result_snapshot(
                            expected,
                            worker_id,
                            Some(expected_manifest),
                            managed_gpu_task_status(status),
                            reason,
                        )
                        .await
                    }
                    None => self
                        .quarantine_managed_gpu_without_typed_result(
                            task_id,
                            worker_id,
                            Some(expected_manifest),
                            managed_gpu_task_status(status),
                            reason,
                        )
                        .await
                        .map(Some),
                };
            }
            Err(error) if is_managed_gpu_binding_integrity_error(&error) => {
                tracing::error!(
                    task_id,
                    worker_id,
                    attempt_generation,
                    error = %error,
                    "managed GPU assignment capability binding is corrupt; quarantining without a typed result"
                );
                return match expected_snapshot {
                    Some(expected) => {
                        self.quarantine_managed_gpu_without_typed_result_snapshot(
                            expected,
                            worker_id,
                            Some(expected_manifest),
                            managed_gpu_task_status(status),
                            reason,
                        )
                        .await
                    }
                    None => self
                        .quarantine_managed_gpu_without_typed_result(
                            task_id,
                            worker_id,
                            Some(expected_manifest),
                            managed_gpu_task_status(status),
                            reason,
                        )
                        .await
                        .map(Some),
                };
            }
            Err(error) => return Err(error),
        };
        let result = ManagedGpuResult {
            protocol_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_RESULT_PROTOCOL_VERSION.into(),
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
            exit_code: (status == ManagedGpuStatus::Failed).then_some(1),
            error_code: Some(error_code.to_owned()),
            output: String::new(),
            output_sha256: general_compute_runtime::sha256_digest(b""),
            selected_gpu: binding.selected_gpu,
            usage: ManagedGpuUsage {
                source_bytes: request.source.len() as u64,
                input_bytes: request.input_json.len() as u64,
                ..ManagedGpuUsage::default()
            },
            evidence: ManagedGpuEvidence::default(),
        };
        let result_json = serde_json::to_vec(&result)?;
        self.fail_managed_gpu_for_worker_with_attribution(
            task_id,
            worker_id,
            expected_manifest,
            &result_json,
            reason,
            ManagedGpuFailureAttribution::Nodepool,
            expected_snapshot,
        )
        .await
    }

    /// Terminalize a legacy or corrupted managed GPU assignment when the
    /// immutable binding needed for a typed result is unavailable. This is a
    /// Nodepool-owned quarantine: it never charges, rewards, penalizes, or
    /// fabricates a GPU identity, and it prevents the task from remaining
    /// active indefinitely.
    pub async fn quarantine_managed_gpu_without_typed_result(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: Option<&[u8]>,
        terminal_status: &str,
        reason: &str,
    ) -> Result<Task> {
        self.quarantine_managed_gpu_without_typed_result_inner(
            task_id,
            worker_id,
            expected_manifest,
            terminal_status,
            reason,
            None,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("task changed before managed GPU quarantine"))
    }

    pub async fn quarantine_managed_gpu_without_typed_result_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        expected_manifest: Option<&[u8]>,
        terminal_status: &str,
        reason: &str,
    ) -> Result<Option<Task>> {
        self.quarantine_managed_gpu_without_typed_result_inner(
            &expected.task_id,
            worker_id,
            expected_manifest,
            terminal_status,
            reason,
            Some(expected),
        )
        .await
    }

    async fn quarantine_managed_gpu_without_typed_result_inner(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: Option<&[u8]>,
        terminal_status: &str,
        reason: &str,
        expected_snapshot: Option<&Task>,
    ) -> Result<Option<Task>> {
        if !matches!(terminal_status, "FAILED" | "CANCELLED" | "TIMED_OUT") {
            anyhow::bail!("managed GPU quarantine status is invalid");
        }
        let status_message = if reason.trim().is_empty() {
            "managed GPU attempt quarantined because its immutable assignment binding is unavailable"
        } else {
            reason
        };
        let mut tx = self.pool.begin().await?;
        let current = if let Some(expected) = expected_snapshot {
            let Some(current) = lock_worker_attempt_snapshot(&mut tx, expected, worker_id).await?
            else {
                tx.commit().await?;
                return Ok(None);
            };
            current
        } else {
            sqlx::query_as::<_, Task>("SELECT * FROM tasks WHERE task_id = $1 FOR UPDATE")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?
        };
        if current.runtime.as_deref().map(str::trim) != Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!("task is not a hcode-gpu task");
        }
        if let Some(expected_manifest) = expected_manifest {
            if current.managed_gpu_manifest_json.as_deref() != Some(expected_manifest) {
                anyhow::bail!("managed GPU task manifest changed before quarantine");
            }
        }
        if current.worker_id.as_deref() != Some(worker_id) {
            anyhow::bail!("managed GPU quarantine does not match the current Worker assignment");
        }
        if !matches!(current.status.as_str(), "ASSIGNED" | "RUNNING") {
            if current.status.as_str() == terminal_status
                && !current.billing_settled
                && current.billed_amount == 0
            {
                tx.commit().await?;
                return Ok(Some(current));
            }
            anyhow::bail!("managed GPU task is no longer active for quarantine");
        }
        let terminal = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = $1,
                 status_message = $2,
                 output = NULL,
                 result_torrent = NULL,
                 billing_settled = false,
                 billed_amount = 0,
                 managed_output_bytes = 0,
                 wall_time_ms = 0,
                 managed_receipt_json = NULL,
                 last_update = NOW(),
                 completed_at = NOW()
             WHERE task_id = $3
               AND worker_id = $4
               AND status IN ('ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(terminal_status)
        .bind(status_message)
        .bind(task_id)
        .bind(worker_id)
        .fetch_one(&mut *tx)
        .await?;
        self.revoke_general_compute_transfer_lease(&mut tx, task_id)
            .await?;
        tx.commit().await?;
        Ok(Some(terminal))
    }

    /// Persist a validated hcode-gpu failure with Worker-owned
    /// evidence and the corresponding reputation/attestation updates.
    pub async fn fail_managed_gpu_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        reason: &str,
    ) -> Result<Task> {
        self.fail_managed_gpu_for_worker_with_attribution(
            task_id,
            worker_id,
            expected_manifest,
            result_json,
            reason,
            ManagedGpuFailureAttribution::Worker,
            None,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("task changed before managed GPU failure recording"))
    }

    /// Persist a validated hcode-gpu failure for the exact
    /// attempt snapshot observed by the dispatcher. A stale same-Worker
    /// response returns `Ok(None)` before any result, attestation, or lease
    /// mutation is made.
    pub async fn fail_managed_gpu_for_worker_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        reason: &str,
    ) -> Result<Option<Task>> {
        self.fail_managed_gpu_for_worker_with_attribution(
            &expected.task_id,
            worker_id,
            expected_manifest,
            result_json,
            reason,
            ManagedGpuFailureAttribution::Worker,
            Some(expected),
        )
        .await
    }

    /// Persist a validated hcode-gpu failure without charging
    /// either account. The typed result remains the only Worker result accepted
    /// for this route, including cancellation and backend-unavailable states.
    #[allow(clippy::too_many_arguments)]
    async fn fail_managed_gpu_for_worker_with_attribution(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_manifest: &[u8],
        result_json: &[u8],
        reason: &str,
        attribution: ManagedGpuFailureAttribution,
        expected_snapshot: Option<&Task>,
    ) -> Result<Option<Task>> {
        if expected_manifest.is_empty()
            || expected_manifest.len() > hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES
        {
            anyhow::bail!("managed GPU request manifest is outside the byte limit");
        }
        if result_json.is_empty()
            || result_json.len() > hivemind_proto::MANAGED_GPU_RESULT_MAX_BYTES
        {
            anyhow::bail!("managed GPU result is outside the byte limit");
        }
        let request = serde_json::from_slice::<ManagedGpuRequest>(expected_manifest)
            .map_err(|error| anyhow::anyhow!("managed GPU request is malformed: {error}"))?;
        request
            .validate()
            .map_err(|error| anyhow::anyhow!("managed GPU request is invalid: {error:?}"))?;
        let result = serde_json::from_slice::<ManagedGpuResult>(result_json)
            .map_err(|error| anyhow::anyhow!("managed GPU result is malformed: {error}"))?;
        if result.status == ManagedGpuStatus::Completed {
            anyhow::bail!("completed managed GPU result cannot use the failure path");
        }
        let terminal_task_status = managed_gpu_task_status(result.status);
        let reservation_cpt = i64::try_from(request.reservation_cpt)
            .map_err(|_| anyhow::anyhow!("managed GPU reservation exceeds database range"))?;

        let mut tx = self.pool.begin().await?;
        let current = if let Some(expected) = expected_snapshot {
            let Some(current) = lock_worker_attempt_snapshot(&mut tx, expected, worker_id).await?
            else {
                tx.commit().await?;
                return Ok(None);
            };
            current
        } else {
            sqlx::query_as::<_, Task>("SELECT * FROM tasks WHERE task_id = $1 FOR UPDATE")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?
        };
        if current.runtime.as_deref().map(str::trim) != Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!("task is not a hcode-gpu task");
        }
        if current.managed_gpu_manifest_json.as_deref() != Some(expected_manifest) {
            anyhow::bail!("managed GPU result does not match the persisted request manifest");
        }
        if current.max_cpt != reservation_cpt {
            anyhow::bail!("managed GPU task reservation does not match its request manifest");
        }
        let current_attempt_generation = i64::from(current.retry_count)
            .checked_add(1)
            .filter(|generation| *generation > 0)
            .ok_or_else(|| anyhow::anyhow!("managed GPU attempt generation is invalid"))?;
        let canonical_result_json = serde_json::to_vec(&result)?;
        let existing_result: Option<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT worker_id, attempt_id, result_json
             FROM managed_gpu_results
             WHERE task_id = $1 AND attempt_generation = $2
             FOR UPDATE",
        )
        .bind(task_id)
        .bind(current_attempt_generation)
        .fetch_optional(&mut *tx)
        .await?;
        let exact_result = existing_result.as_ref().is_some_and(
            |(persisted_worker, _persisted_attempt, persisted_result)| {
                persisted_worker == worker_id
                    && canonical_managed_gpu_result_bytes_equal(
                        persisted_result,
                        &canonical_result_json,
                    )
            },
        );
        if !matches!(current.status.as_str(), "ASSIGNED" | "RUNNING") {
            if current.status.as_str() == terminal_task_status
                && exact_result
                && !current.billing_settled
                && current.billed_amount == 0
            {
                let settled: bool = sqlx::query_scalar(
                    "SELECT EXISTS(
                         SELECT 1 FROM managed_gpu_settlements WHERE task_id = $1
                     )",
                )
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?;
                if !settled {
                    tx.commit().await?;
                    return Ok(Some(current));
                }
            }
            anyhow::bail!("managed GPU task is no longer active for failure recording");
        }
        if current.worker_id.as_deref() != Some(worker_id) {
            anyhow::bail!("managed GPU failure does not match the current Worker assignment");
        }
        if current.billing_settled || current.billed_amount != 0 {
            anyhow::bail!("managed GPU task has unexpected prior billing state");
        }
        if existing_result.is_some() {
            anyhow::bail!("managed GPU task already has a conflicting typed result");
        }

        let binding =
            managed_gpu_attempt_binding_tx(&mut tx, task_id, worker_id, current_attempt_generation)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("managed GPU assignment capability binding is missing")
                })?;
        let registration = serde_json::from_str::<TrustedWorkerCapabilityRegistration>(
            &binding.capability_snapshot_json,
        )
        .map_err(|error| anyhow::anyhow!("trusted capability snapshot is malformed: {error}"))?;
        result
            .validate_against(&request, &registration)
            .map_err(|error| anyhow::anyhow!("managed GPU result is not trusted: {error:?}"))?;
        if result.selected_gpu != binding.selected_gpu {
            anyhow::bail!("managed GPU result does not match the assignment device");
        }
        let output_bytes = i64::try_from(result.output.len())
            .map_err(|_| anyhow::anyhow!("managed GPU output exceeds database range"))?;
        let wall_time_ms = i64::try_from(result.usage.wall_time_ms)
            .map_err(|_| anyhow::anyhow!("managed GPU wall time exceeds database range"))?;
        let failure_reason = if reason.trim().is_empty() {
            result
                .error_code
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("managed GPU execution failed")
        } else {
            reason
        };

        sqlx::query(
            "INSERT INTO managed_gpu_results (
                task_id, attempt_id, attempt_generation, worker_id, result_json
             ) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(task_id)
        .bind(&request.attempt_id)
        .bind(current_attempt_generation)
        .bind(worker_id)
        .bind(result_json)
        .execute(&mut *tx)
        .await?;
        let failed = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = $1,
                 status_message = $2,
                 output = NULL,
                 result_torrent = NULL,
                 billing_settled = false,
                 billed_amount = 0,
                 managed_output_bytes = $3,
                 wall_time_ms = $4,
                 last_update = NOW(),
                 completed_at = NOW()
             WHERE task_id = $5
               AND worker_id = $6
               AND status IN ('ASSIGNED', 'RUNNING')
               AND managed_gpu_manifest_json = $7
               AND billing_settled = false
             RETURNING *",
        )
        .bind(terminal_task_status)
        .bind(failure_reason)
        .bind(output_bytes)
        .bind(wall_time_ms)
        .bind(task_id)
        .bind(worker_id)
        .bind(expected_manifest)
        .fetch_one(&mut *tx)
        .await?;
        if attribution == ManagedGpuFailureAttribution::Worker {
            increment_worker_failure_tx(&mut tx, worker_id).await?;
            insert_task_attestation(&mut tx, task_id, worker_id, "rejected", 100, failure_reason)
                .await?;
        }
        self.revoke_general_compute_transfer_lease(&mut tx, task_id)
            .await?;
        tx.commit().await?;
        Ok(Some(failed))
    }

    pub async fn complete_result_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        result_torrent: &str,
    ) -> Result<Task> {
        self.complete_for_worker(task_id, worker_id, Some(result_torrent), None)
            .await
    }

    /// Complete a legacy task only when the Worker echoes the retry generation
    /// that was returned with its lease. The initial generation is zero, so an
    /// old client remains compatible with first-attempt tasks while delayed
    /// reports from an earlier retry fail closed.
    pub async fn complete_result_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        result_torrent: &str,
    ) -> Result<Option<Task>> {
        let Some(expected) = self
            .find_worker_attempt_snapshot(task_id, worker_id, retry_count)
            .await?
        else {
            return Ok(None);
        };
        self.complete_for_worker_snapshot(&expected, worker_id, Some(result_torrent), None)
            .await
    }

    pub async fn record_output_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        output: &str,
    ) -> Result<Option<Task>> {
        let Some(expected) = self
            .find_output_worker_attempt_snapshot(task_id, worker_id, retry_count)
            .await?
        else {
            return Ok(None);
        };
        if expected.runtime.as_deref().map(str::trim) == Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!(
                "managed GPU tasks accept output only through the validated typed result path"
            );
        }
        let mut tx = self.pool.begin().await?;
        if lock_output_worker_attempt_snapshot(&mut tx, &expected, worker_id)
            .await?
            .is_none()
        {
            tx.commit().await?;
            return Ok(None);
        }
        let updated = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET output = $1, last_update = NOW()
             WHERE id = $2 AND task_id = $3 AND worker_id = $4
               AND retry_count = $5
               AND (
                   status IN ('ASSIGNED', 'RUNNING')
                   OR (status = 'COMPLETED' AND output IS NULL)
               )
             RETURNING *",
        )
        .bind(output)
        .bind(expected.id)
        .bind(&expected.task_id)
        .bind(worker_id)
        .bind(retry_count)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_resource_usage_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        cpu: f64,
        memory: f64,
        gpu: f64,
        gpu_mem: f64,
    ) -> Result<bool> {
        let Some(expected) = self
            .find_usage_worker_attempt_snapshot(task_id, worker_id, retry_count)
            .await?
        else {
            return Ok(false);
        };
        if expected.runtime.as_deref().map(str::trim) == Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!("managed GPU usage requires the validated typed result path");
        }
        let mut tx = self.pool.begin().await?;
        if lock_usage_worker_attempt_snapshot(&mut tx, &expected, worker_id)
            .await?
            .is_none()
        {
            tx.commit().await?;
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE tasks
             SET cpu_usage = $1, memory_usage = $2, gpu_usage = $3, gpu_memory_usage = $4,
                 last_update = NOW()
             WHERE id = $5 AND task_id = $6 AND worker_id = $7
               AND retry_count = $8
               AND (
                   status IN ('ASSIGNED', 'RUNNING')
                   OR (
                       status = 'COMPLETED'
                       AND cpu_usage = 0
                       AND memory_usage = 0
                       AND gpu_usage = 0
                       AND gpu_memory_usage = 0
                   )
               )",
        )
        .bind(cpu)
        .bind(memory)
        .bind(gpu)
        .bind(gpu_mem)
        .bind(expected.id)
        .bind(&expected.task_id)
        .bind(worker_id)
        .bind(retry_count)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated.rows_affected() > 0)
    }

    /// Persist the Nodepool-validated execution observation for the active
    /// attempt, alongside the usage-percent update the worker sent with it. The
    /// payload is already canonical (validated by the caller); `None` clears it
    /// back to "no measurement for this attempt". Uses the same in-flight
    /// snapshot/lock as the usage update so a stale attempt cannot clobber a
    /// newer one, and a completed-but-untouched attempt still accepts its
    /// terminal observation once.
    pub async fn record_execution_observation_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        observation_json: Option<&str>,
    ) -> Result<bool> {
        let Some(expected) = self
            .find_usage_worker_attempt_snapshot(task_id, worker_id, retry_count)
            .await?
        else {
            return Ok(false);
        };
        let mut tx = self.pool.begin().await?;
        if lock_usage_worker_attempt_snapshot(&mut tx, &expected, worker_id)
            .await?
            .is_none()
        {
            tx.commit().await?;
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE tasks
             SET execution_observation_json = $1, last_update = NOW()
             WHERE id = $2 AND task_id = $3 AND worker_id = $4
               AND retry_count = $5
               AND (
                   status IN ('ASSIGNED', 'RUNNING')
                   OR (
                       status = 'COMPLETED'
                       AND cpu_usage = 0
                       AND memory_usage = 0
                       AND gpu_usage = 0
                       AND gpu_memory_usage = 0
                   )
               )",
        )
        .bind(observation_json)
        .bind(expected.id)
        .bind(&expected.task_id)
        .bind(worker_id)
        .bind(retry_count)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated.rows_affected() > 0)
    }

    pub async fn record_batch_report_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        report: BatchTaskReport<'_>,
    ) -> Result<Option<Task>> {
        let Some(expected) = self
            .find_terminal_worker_attempt_snapshot(task_id, worker_id, retry_count)
            .await?
        else {
            return Ok(None);
        };
        if expected.runtime.as_deref().map(str::trim) == Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!(
                "managed GPU tasks accept output only through the validated typed result path"
            );
        }
        let mut tx = self.pool.begin().await?;
        if lock_terminal_worker_attempt_snapshot(&mut tx, &expected, worker_id)
            .await?
            .is_none()
        {
            tx.commit().await?;
            return Ok(None);
        }
        let updated = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET output = COALESCE($1, output),
                 cpu_time_ms = $2,
                 wall_time_ms = $3,
                 peak_memory_mb = $4,
                 download_bytes = $5,
                 cache_hits = $6,
                 last_update = NOW()
             WHERE id = $7 AND task_id = $8 AND worker_id = $9
               AND retry_count = $10
               AND status IN ('COMPLETED', 'FAILED')
             RETURNING *",
        )
        .bind(report.output)
        .bind(report.cpu_time_ms)
        .bind(report.wall_time_ms)
        .bind(report.peak_memory_mb)
        .bind(report.download_bytes)
        .bind(report.cache_hits)
        .bind(expected.id)
        .bind(&expected.task_id)
        .bind(worker_id)
        .bind(retry_count)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated)
    }

    pub async fn record_output_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        output: &str,
    ) -> Result<Task> {
        let runtime: Option<String> =
            sqlx::query_scalar("SELECT runtime FROM tasks WHERE task_id = $1")
                .bind(task_id)
                .fetch_one(&self.pool)
                .await?;
        if runtime.as_deref().map(str::trim) == Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!(
                "managed GPU tasks accept output only through the validated typed result path"
            );
        }
        sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET output = $1, last_update = NOW()
             WHERE task_id = $2 AND worker_id = $3
               AND (status IN ('ASSIGNED', 'RUNNING') OR (status = 'COMPLETED' AND output IS NULL))
             RETURNING *",
        )
        .bind(output)
        .bind(task_id)
        .bind(worker_id)
        .fetch_one(&self.pool)
        .await
        .map_err(Into::into)
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_guarded(
        &self,
        task_id: &str,
        worker_id: Option<&str>,
        result_torrent: Option<&str>,
        output: Option<&str>,
        expected_manifest: Option<&[u8]>,
        general_compute_result: Option<&[u8]>,
        expected_snapshot: Option<&Task>,
    ) -> Result<Option<Task>> {
        retry_on_deadlock(SETTLEMENT_DEADLOCK_ATTEMPTS, || {
            self.complete_guarded_once(
                task_id,
                worker_id,
                result_torrent,
                output,
                expected_manifest,
                general_compute_result,
                expected_snapshot,
            )
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_guarded_once(
        &self,
        task_id: &str,
        worker_id: Option<&str>,
        result_torrent: Option<&str>,
        output: Option<&str>,
        expected_manifest: Option<&[u8]>,
        general_compute_result: Option<&[u8]>,
        expected_snapshot: Option<&Task>,
    ) -> Result<Option<Task>> {
        let mut tx = self.pool.begin().await?;
        let runtime: Option<String> =
            sqlx::query_scalar("SELECT runtime FROM tasks WHERE task_id = $1")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?;
        let managed_runtime = matches!(
            runtime.as_deref().map(str::trim),
            Some("managed-function-v0" | "hcode" | "production_sandboxed_dsl" | "wasm-wasi-v1")
        );
        let consensus_required: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM managed_consensus_policies
                 WHERE task_id = $1 AND mode = 'enforce'
             ) OR EXISTS(
                 SELECT 1 FROM tasks
                 WHERE task_id = $1
                   AND (managed_consensus_version IS NOT NULL
                        OR status_message = 'awaiting managed consensus policy')
             )",
        )
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;
        if managed_runtime || consensus_required {
            anyhow::bail!("managed consensus task requires a quorum certificate");
        }
        let snapshot = if let Some(expected) = expected_snapshot {
            let Some(worker_id) = worker_id else {
                tx.commit().await?;
                return Ok(None);
            };
            lock_worker_attempt_snapshot(&mut tx, expected, worker_id).await?
        } else {
            None
        };
        if expected_snapshot.is_some() && snapshot.is_none() {
            tx.commit().await?;
            return Ok(None);
        }
        let runtime: Option<String> = if let Some(snapshot) = snapshot.as_ref() {
            snapshot.runtime.clone()
        } else {
            runtime
        };
        let general_compute_runtime =
            runtime.as_deref() == Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION);
        if runtime.as_deref().map(str::trim) == Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!("managed GPU tasks require the dedicated typed settlement path");
        }
        if general_compute_runtime && general_compute_result.is_none() {
            anyhow::bail!(
                "general-compute task completion requires a validated typed result envelope"
            );
        }
        let deterministic = if let Some(snapshot) = snapshot.as_ref() {
            snapshot.deterministic
        } else {
            sqlx::query_scalar("SELECT deterministic FROM tasks WHERE task_id = $1")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?
        };
        if deterministic
            && result_torrent
                .map(|value| value.trim().is_empty())
                .unwrap_or(true)
        {
            anyhow::bail!("deterministic task completion requires a result reference");
        }

        let completed = if let Some(worker_id) = worker_id {
            sqlx::query_as::<_, Task>(
                "UPDATE tasks
                 SET status = 'COMPLETED', result_torrent = $1, output = COALESCE($2, output), last_update = NOW(), completed_at = NOW()
                 WHERE task_id = $3 AND worker_id = $4 AND status IN ('ASSIGNED', 'RUNNING')
                   AND ($5::bytea IS NULL OR general_compute_manifest_json = $5)
                 RETURNING *",
            )
            .bind(result_torrent)
            .bind(output)
            .bind(task_id)
            .bind(worker_id)
            .bind(expected_manifest.map(|manifest| manifest.to_vec()))
            .fetch_one(&mut *tx)
            .await?
        } else {
            sqlx::query_as::<_, Task>(
                "UPDATE tasks
                 SET status = 'COMPLETED', result_torrent = $1, output = COALESCE($2, output), last_update = NOW(), completed_at = NOW()
                 WHERE task_id = $3 AND ($4::bytea IS NULL OR general_compute_manifest_json = $4)
                 RETURNING *",
            )
            .bind(result_torrent)
            .bind(output)
            .bind(task_id)
            .bind(expected_manifest.map(|manifest| manifest.to_vec()))
            .fetch_one(&mut *tx)
            .await?
        };

        let general_compute_settlement = if let Some(result_json) = general_compute_result {
            let manifest = expected_manifest.ok_or_else(|| {
                anyhow::anyhow!("general-compute settlement is missing its request manifest")
            })?;
            let request =
                serde_json::from_slice::<GeneralComputeRequest>(manifest).map_err(|error| {
                    anyhow::anyhow!("general-compute request is malformed: {error}")
                })?;
            let result = serde_json::from_slice::<GeneralComputeResult>(result_json)
                .map_err(|error| anyhow::anyhow!("general-compute result is malformed: {error}"))?;
            let worker_id = completed.worker_id.as_deref().ok_or_else(|| {
                anyhow::anyhow!("general-compute settlement requires an assigned worker")
            })?;
            Some(trusted_general_compute_settlement(
                &request,
                &result,
                worker_id,
                completed.max_cpt,
            )?)
        } else {
            None
        };

        if let Some(result_json) = general_compute_result {
            sqlx::query(
                "INSERT INTO general_compute_results (task_id, worker_id, result_json)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (task_id) DO UPDATE
                 SET worker_id = EXCLUDED.worker_id,
                     result_json = EXCLUDED.result_json,
                     created_at = NOW()",
            )
            .bind(task_id)
            .bind(worker_id)
            .bind(result_json)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(settlement) = general_compute_settlement {
            sqlx::query(
                "INSERT INTO general_compute_settlements (
                    task_id, worker_id, execution_id, attempt_id, idempotency_key,
                    request_digest, billing_version, cost_model_version,
                    usage_claim_json, evidence_level, settlement_basis, amount_cpt
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            )
            .bind(task_id)
            .bind(settlement.worker_id)
            .bind(settlement.execution_id)
            .bind(settlement.attempt_id)
            .bind(settlement.idempotency_key)
            .bind(settlement.request_digest)
            .bind(settlement.billing_version)
            .bind(settlement.cost_model_version)
            .bind(settlement.usage_claim_json)
            .bind(settlement.evidence_level)
            .bind(settlement.basis)
            .bind(settlement.amount_cpt)
            .execute(&mut *tx)
            .await?;
        }

        if let Some(worker_id) = completed.worker_id.as_deref() {
            increment_worker_success(&mut tx, worker_id).await?;
            insert_task_attestation(
                &mut tx,
                task_id,
                worker_id,
                "accepted",
                100,
                "primary execution",
            )
            .await?;
            if completed.deterministic {
                let attestation =
                    checksum_attestation_details(completed.result_torrent.as_deref().unwrap_or(""));
                insert_task_attestation(
                    &mut tx,
                    task_id,
                    worker_id,
                    "checksum_attestation",
                    80,
                    &attestation,
                )
                .await?;
            }
        }

        if completed.max_cpt <= 0 || completed.billing_settled {
            self.revoke_general_compute_transfer_lease(&mut tx, task_id)
                .await?;
            tx.commit().await?;
            return Ok(Some(completed));
        }

        let billable_cpt = billable_amount_cpt(&completed);

        // Payer and provider are both updated below, so the provider is resolved and
        // both accounts are locked in name order before the first balance change.
        let provider_user: Option<String> = match completed.worker_id.as_deref() {
            Some(worker_id) => {
                sqlx::query_scalar("SELECT username FROM worker_nodes WHERE worker_id = $1")
                    .bind(worker_id)
                    .fetch_optional(&mut *tx)
                    .await?
            }
            None => None,
        };
        let accounts: Vec<&str> = std::iter::once(completed.owner.as_str())
            .chain(provider_user.as_deref())
            .collect();
        hivemind_database::postgres::lock_user_accounts(&mut tx, &accounts).await?;
        let charged = sqlx::query(
            "UPDATE users SET balance = balance - $1, updated_at = NOW()
             WHERE username = $2 AND balance >= $1",
        )
        .bind(billable_cpt)
        .bind(&completed.owner)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;

        if charged {
            let platform_fee_cpt = (billable_cpt * PLATFORM_FEE_BPS) / 10_000;
            let provider_credit_cpt = (billable_cpt - platform_fee_cpt).max(0);
            insert_ledger_entry(
                &mut tx,
                task_id,
                &completed.owner,
                completed.worker_id.as_deref(),
                provider_user.as_deref(),
                "payer_debit",
                billable_cpt,
            )
            .await?;
            insert_ledger_entry(
                &mut tx,
                task_id,
                &completed.owner,
                completed.worker_id.as_deref(),
                provider_user.as_deref(),
                "provider_credit",
                provider_credit_cpt,
            )
            .await?;
            insert_ledger_entry(
                &mut tx,
                task_id,
                &completed.owner,
                completed.worker_id.as_deref(),
                provider_user.as_deref(),
                "platform_fee",
                platform_fee_cpt,
            )
            .await?;

            let settled = sqlx::query_as::<_, Task>(
                "UPDATE tasks SET billing_settled = true, billed_amount = $1, last_update = NOW()
                 WHERE task_id = $2 RETURNING *",
            )
            .bind(billable_cpt)
            .bind(task_id)
            .fetch_one(&mut *tx)
            .await?;
            self.revoke_general_compute_transfer_lease(&mut tx, task_id)
                .await?;
            tx.commit().await?;
            Ok(Some(settled))
        } else {
            tracing::warn!(
                "Task {} completed but billing is pending: owner {} has insufficient balance for {}",
                task_id,
                completed.owner,
                billable_cpt
            );
            self.revoke_general_compute_transfer_lease(&mut tx, task_id)
                .await?;
            tx.commit().await?;
            Ok(Some(completed))
        }
    }

    pub async fn fail(&self, task_id: &str, reason: &str) -> Result<Task> {
        let mut tx = self.pool.begin().await?;
        let runtime: Option<String> =
            sqlx::query_scalar("SELECT runtime FROM tasks WHERE task_id = $1 FOR UPDATE")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?;
        if runtime.as_deref().map(str::trim) == Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!("managed GPU tasks require a typed failure result or owner cancellation");
        }
        let consensus_attempt: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT managed_consensus_attempt_id, a.state
             FROM tasks t
             JOIN managed_consensus_attempts a ON a.id = t.managed_consensus_attempt_id
             WHERE t.task_id = $1",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((attempt_id, attempt_state)) = consensus_attempt {
            if matches!(attempt_state.as_str(), "dispatching" | "running") {
                sqlx::query(
                    "UPDATE managed_consensus_attempts
                     SET state = 'stop_pending', failure_reason = $2, updated_at = NOW()
                     WHERE id = $1",
                )
                .bind(attempt_id)
                .bind(reason)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE managed_consensus_replicas
                     SET state = 'stop_pending', rejection_reason = $2
                     WHERE attempt_id = $1
                       AND state IN ('assigned', 'running')",
                )
                .bind(attempt_id)
                .bind(reason)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE tasks SET managed_consensus_state = 'stop_pending',
                        managed_consensus_updated_at = NOW()
                     WHERE task_id = $1",
                )
                .bind(task_id)
                .execute(&mut *tx)
                .await?;
            }
        }
        let failed = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'FAILED', status_message = $1, last_update = NOW(), completed_at = NOW()
             WHERE task_id = $2 AND status IN ('PENDING', 'QUEUED', 'ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(reason)
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;

        self.revoke_general_compute_transfer_lease(&mut tx, task_id)
            .await?;

        if let Some(result_json) = nodepool_general_compute_terminal_result(
            &failed,
            ResultStatus::Failed,
            "nodepool_task_failed",
            reason,
            b"general-compute-nodepool-failure-input-v1",
        )? {
            sqlx::query(
                "INSERT INTO general_compute_results (task_id, worker_id, result_json)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (task_id) DO NOTHING",
            )
            .bind(&failed.task_id)
            .bind(failed.worker_id.as_deref().unwrap_or("nodepool"))
            .bind(result_json)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(failed)
    }

    pub async fn fail_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        reason: &str,
    ) -> Result<Task> {
        self.fail_for_worker_inner(task_id, worker_id, reason, true, None)
            .await?
            .ok_or_else(|| anyhow::anyhow!("task changed before failure recording"))
    }

    pub async fn fail_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        reason: &str,
    ) -> Result<Option<Task>> {
        let Some(expected) = self
            .find_worker_attempt_snapshot(task_id, worker_id, retry_count)
            .await?
        else {
            return Ok(None);
        };
        self.fail_for_worker_snapshot(&expected, worker_id, reason)
            .await
    }

    pub async fn fail_for_worker_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        reason: &str,
    ) -> Result<Option<Task>> {
        self.fail_for_worker_inner(&expected.task_id, worker_id, reason, true, Some(expected))
            .await
    }

    /// Mark an assigned task failed without attributing the failure to the
    /// worker. This is used for operator-side admission failures such as a
    /// CAS-only artifact that Nodepool cannot yet source.
    pub async fn fail_for_worker_without_penalty(
        &self,
        task_id: &str,
        worker_id: &str,
        reason: &str,
    ) -> Result<Task> {
        self.fail_for_worker_inner(task_id, worker_id, reason, false, None)
            .await?
            .ok_or_else(|| anyhow::anyhow!("task changed before failure recording"))
    }

    pub async fn fail_for_worker_without_penalty_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        reason: &str,
    ) -> Result<Option<Task>> {
        self.fail_for_worker_inner(&expected.task_id, worker_id, reason, false, Some(expected))
            .await
    }

    async fn fail_for_worker_inner(
        &self,
        task_id: &str,
        worker_id: &str,
        reason: &str,
        penalize_worker: bool,
        expected_snapshot: Option<&Task>,
    ) -> Result<Option<Task>> {
        let mut tx = self.pool.begin().await?;
        let snapshot = if let Some(expected) = expected_snapshot {
            lock_worker_attempt_snapshot(&mut tx, expected, worker_id).await?
        } else {
            None
        };
        if expected_snapshot.is_some() && snapshot.is_none() {
            tx.commit().await?;
            return Ok(None);
        }
        let runtime: Option<String> = if let Some(snapshot) = snapshot.as_ref() {
            snapshot.runtime.clone()
        } else {
            sqlx::query_scalar("SELECT runtime FROM tasks WHERE task_id = $1 FOR UPDATE")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?
        };
        if runtime.as_deref().map(str::trim) == Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!("managed GPU tasks require a typed failure result or owner cancellation");
        }
        let consensus_required: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM managed_consensus_policies
                 WHERE task_id = $1 AND mode = 'enforce'
             ) OR EXISTS(
                 SELECT 1 FROM tasks
                 WHERE task_id = $1
                   AND (managed_consensus_version IS NOT NULL
                        OR status_message = 'awaiting managed consensus policy')
             )",
        )
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;
        if consensus_required {
            anyhow::bail!("managed consensus tasks require coordinator-owned failure handling");
        }
        let failed = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'FAILED', status_message = $1, last_update = NOW(), completed_at = NOW()
             WHERE task_id = $2 AND worker_id = $3 AND status IN ('ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(reason)
        .bind(task_id)
        .bind(worker_id)
        .fetch_one(&mut *tx)
        .await?;

        self.revoke_general_compute_transfer_lease(&mut tx, task_id)
            .await?;

        if let Some(result_json) = nodepool_general_compute_terminal_result(
            &failed,
            ResultStatus::Failed,
            "nodepool_task_failed",
            reason,
            b"general-compute-nodepool-failure-input-v1",
        )? {
            sqlx::query(
                "INSERT INTO general_compute_results (task_id, worker_id, result_json)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (task_id) DO NOTHING",
            )
            .bind(&failed.task_id)
            .bind(worker_id)
            .bind(result_json)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        if penalize_worker {
            increment_worker_failure(&self.pool, worker_id).await?;
            insert_task_attestation_pool(&self.pool, task_id, worker_id, "rejected", 100, reason)
                .await?;
        }
        Ok(Some(failed))
    }

    /// Cancel every unfinished public V0 task during the V0 retirement cutover.
    /// Terminal rows are intentionally omitted so their fixed-reservation
    /// settlement and consensus evidence remain immutable history.
    pub(crate) async fn retire_nonterminal_managed_function_v0_tasks(&self) -> Result<Vec<Task>> {
        let task_ids: Vec<String> = sqlx::query_scalar(
            "SELECT task_id
             FROM tasks
             WHERE runtime = $1
               AND status IN ('PENDING', 'QUEUED', 'ASSIGNED', 'RUNNING')
             ORDER BY created_at ASC",
        )
        .bind("managed-function-v0")
        .fetch_all(&self.pool)
        .await?;
        let mut retired = Vec::with_capacity(task_ids.len());
        for task_id in task_ids {
            if let Some(task) = self
                .cancel_retired_managed_function_v0_task(&task_id)
                .await?
            {
                retired.push(task);
            }
        }
        Ok(retired)
    }

    /// Atomically cancel one unfinished public V0 task. This is deliberately
    /// separate from user-driven cancellation so the retirement reason is
    /// persisted and no V1 settlement path can be reached for a V0 row.
    pub(crate) async fn cancel_retired_managed_function_v0_task(
        &self,
        task_id: &str,
    ) -> Result<Option<Task>> {
        let mut tx = self.pool.begin().await?;
        let current: Option<(String, Option<Uuid>)> = sqlx::query_as(
            "SELECT status, managed_consensus_attempt_id
             FROM tasks
             WHERE task_id = $1 AND runtime = $2
             FOR UPDATE",
        )
        .bind(task_id)
        .bind("managed-function-v0")
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, attempt_id)) = current else {
            tx.commit().await?;
            return Ok(None);
        };
        if !matches!(
            status.as_str(),
            "PENDING" | "QUEUED" | "ASSIGNED" | "RUNNING"
        ) {
            tx.commit().await?;
            return Ok(None);
        }

        let Some(mut cancelled) = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'CANCELLED', status_message = $2,
                 last_update = NOW(), completed_at = NOW()
             WHERE task_id = $1 AND runtime = $3
               AND status IN ('PENDING', 'QUEUED', 'ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(task_id)
        .bind(MANAGED_FUNCTION_V0_RETIREMENT_REASON)
        .bind("managed-function-v0")
        .fetch_optional(&mut *tx)
        .await?
        else {
            tx.commit().await?;
            return Ok(None);
        };

        if let Some(attempt_id) = attempt_id {
            let transitioned_attempt = sqlx::query(
                "UPDATE managed_consensus_attempts
                 SET state = 'cancel_pending', failure_reason = $2, updated_at = NOW()
                 WHERE id = $1 AND task_id = $3
                   AND state IN (
                        'dispatching', 'running', 'stop_pending', 'cancel_pending',
                        'quorum_stop_pending', 'shadow_stop_pending'
                   )",
            )
            .bind(attempt_id)
            .bind(MANAGED_FUNCTION_V0_RETIREMENT_REASON)
            .bind(task_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if transitioned_attempt {
                sqlx::query(
                    "UPDATE managed_consensus_replicas
                     SET state = 'cancel_pending', rejection_reason = $2
                     WHERE task_id = $1 AND attempt_id = $3
                       AND state IN ('assigned', 'running', 'stop_pending', 'cancel_pending')",
                )
                .bind(task_id)
                .bind(MANAGED_FUNCTION_V0_RETIREMENT_REASON)
                .bind(attempt_id)
                .execute(&mut *tx)
                .await?;
                cancelled = sqlx::query_as::<_, Task>(
                    "UPDATE tasks
                     SET managed_consensus_state = 'cancel_pending',
                         managed_consensus_updated_at = NOW(), last_update = NOW()
                     WHERE task_id = $1 AND managed_consensus_attempt_id = $2
                     RETURNING *",
                )
                .bind(task_id)
                .bind(attempt_id)
                .fetch_one(&mut *tx)
                .await?;
            }
        }

        self.revoke_general_compute_transfer_lease(&mut tx, task_id)
            .await?;
        tx.commit().await?;
        Ok(Some(cancelled))
    }

    pub async fn cancel(&self, task_id: &str) -> Result<Task> {
        let mut tx = self.pool.begin().await?;
        let mut cancelled = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'CANCELLED', last_update = NOW(), completed_at = NOW()
             WHERE task_id = $1 AND status IN ('PENDING', 'QUEUED', 'ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;

        let consensus_attempt_id: Option<Uuid> =
            sqlx::query_scalar("SELECT managed_consensus_attempt_id FROM tasks WHERE task_id = $1")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?;
        if let Some(attempt_id) = consensus_attempt_id {
            sqlx::query(
                "UPDATE managed_consensus_replicas
                 SET state = 'cancel_pending', rejection_reason = 'task_cancelled'
                 WHERE task_id = $1 AND attempt_id = $2
                   AND state IN ('assigned', 'running')",
            )
            .bind(task_id)
            .bind(attempt_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE managed_consensus_attempts
                 SET state = 'cancel_pending', failure_reason = 'task_cancelled',
                     updated_at = NOW()
                 WHERE task_id = $1 AND id = $2
                   AND state IN ('dispatching', 'running')",
            )
            .bind(task_id)
            .bind(attempt_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE tasks
                 SET managed_consensus_state = 'cancel_pending', managed_consensus_updated_at = NOW()
                 WHERE task_id = $1",
            )
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        }

        let gpu_cancellation = cancelled.runtime.as_deref().map(str::trim)
            == Some(MANAGED_GPU_RUNTIME_VERSION)
            && cancelled.worker_id.is_some();
        if gpu_cancellation {
            let worker_id = cancelled
                .worker_id
                .as_deref()
                .expect("managed GPU cancellation worker was checked above");
            let mut typed_gpu_cancellation = false;
            if let Some(manifest) = cancelled.managed_gpu_manifest_json.as_deref() {
                let request = match serde_json::from_slice::<ManagedGpuRequest>(manifest) {
                    Ok(request) => Some(request),
                    Err(error) => {
                        tracing::error!(
                            task_id,
                            error = %error,
                            "managed GPU cancellation manifest is malformed; quarantining without a typed result"
                        );
                        None
                    }
                };
                if let Some(request) = request {
                    if let Err(error) = request.validate() {
                        tracing::error!(
                            task_id,
                            error = ?error,
                            "managed GPU cancellation manifest is invalid; quarantining without a typed result"
                        );
                    } else {
                        let attempt_generation = i64::from(cancelled.retry_count)
                            .checked_add(1)
                            .filter(|generation| *generation > 0);
                        if let Some(attempt_generation) = attempt_generation {
                            let binding = match managed_gpu_attempt_binding_tx(
                                &mut tx,
                                task_id,
                                worker_id,
                                attempt_generation,
                            )
                            .await
                            {
                                Ok(binding) => binding,
                                Err(error) if is_managed_gpu_binding_integrity_error(&error) => {
                                    tracing::error!(
                                        task_id,
                                        worker_id,
                                        error = %error,
                                        "managed GPU cancellation binding is corrupt; quarantining without a typed result"
                                    );
                                    None
                                }
                                Err(error) => return Err(error),
                            };
                            if let Some(binding) = binding {
                                match serde_json::from_str::<TrustedWorkerCapabilityRegistration>(
                                    &binding.capability_snapshot_json,
                                ) {
                                    Ok(registration) => {
                                        let result = nodepool_managed_gpu_terminal_result(
                                            &request,
                                            binding.selected_gpu,
                                            ManagedGpuStatus::Cancelled,
                                            "task_cancelled",
                                        );
                                        match result.validate_against(&request, &registration) {
                                            Ok(()) => {
                                                let result_json = serde_json::to_vec(&result)?;
                                                sqlx::query(
                                                    "INSERT INTO managed_gpu_results (
                                                        task_id, attempt_id, attempt_generation, worker_id, result_json
                                                     ) VALUES ($1, $2, $3, $4, $5)",
                                                )
                                                .bind(task_id)
                                                .bind(&request.attempt_id)
                                                .bind(attempt_generation)
                                                .bind(worker_id)
                                                .bind(result_json)
                                                .execute(&mut *tx)
                                                .await?;
                                                typed_gpu_cancellation = true;
                                            }
                                            Err(error) => tracing::error!(
                                                task_id,
                                                error = ?error,
                                                "managed GPU cancellation result failed trust validation; quarantining without a typed result"
                                            ),
                                        }
                                    }
                                    Err(error) => tracing::error!(
                                        task_id,
                                        error = %error,
                                        "managed GPU cancellation snapshot is malformed; quarantining without a typed result"
                                    ),
                                }
                            }
                        } else {
                            tracing::error!(
                                task_id,
                                "managed GPU cancellation attempt generation is invalid; quarantining without a typed result"
                            );
                        }
                    }
                }
            } else {
                tracing::error!(
                    task_id,
                    "managed GPU cancellation request manifest is missing; quarantining without a typed result"
                );
            }
            cancelled = sqlx::query_as::<_, Task>(
                "UPDATE tasks
                 SET status_message = $1,
                     output = NULL,
                     result_torrent = NULL,
                     billing_settled = false,
                     billed_amount = 0,
                     managed_output_bytes = 0,
                     wall_time_ms = 0,
                     managed_receipt_json = NULL
                 WHERE task_id = $2
                 RETURNING *",
            )
            .bind(if typed_gpu_cancellation {
                "task cancelled by owner"
            } else {
                "managed GPU task cancelled without a trusted typed result"
            })
            .bind(task_id)
            .fetch_one(&mut *tx)
            .await?;
        }

        self.revoke_general_compute_transfer_lease(&mut tx, task_id)
            .await?;

        if let Some(result_json) = nodepool_general_compute_terminal_result(
            &cancelled,
            ResultStatus::Cancelled,
            "task_cancelled",
            "task cancelled by owner",
            b"general-compute-cancellation-input-v1",
        )? {
            sqlx::query(
                "INSERT INTO general_compute_results (task_id, worker_id, result_json)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (task_id) DO NOTHING",
            )
            .bind(&cancelled.task_id)
            .bind(cancelled.worker_id.as_deref().unwrap_or("nodepool"))
            .bind(result_json)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(cancelled)
    }

    pub async fn mark_stale_managed_gpu_running(&self) -> Result<u64> {
        let stale = sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
             WHERE status = 'RUNNING'
               AND runtime = $1
               AND worker_id IS NOT NULL
               AND last_update < NOW() - INTERVAL '120 seconds'
             ORDER BY priority DESC, created_at ASC",
        )
        .bind(MANAGED_GPU_RUNTIME_VERSION)
        .fetch_all(&self.pool)
        .await?;
        let mut timed_out = 0u64;
        for task in stale {
            let Some(worker_id) = task.worker_id.as_deref() else {
                continue;
            };
            let Some(manifest) = task.managed_gpu_manifest_json.as_deref() else {
                match self
                    .quarantine_managed_gpu_without_typed_result(
                        &task.task_id,
                        worker_id,
                        None,
                        "TIMED_OUT",
                        "Worker heartbeat lost; managed GPU request manifest is unavailable",
                    )
                    .await
                {
                    Ok(_) => timed_out += 1,
                    Err(error) => tracing::warn!(
                        task_id = %task.task_id,
                        worker_id,
                        error = %error,
                        "could not quarantine stale managed GPU task without its request manifest"
                    ),
                }
                continue;
            };
            match self
                .fail_managed_gpu_without_worker_result(
                    &task.task_id,
                    worker_id,
                    manifest,
                    ManagedGpuStatus::TimedOut,
                    "worker_heartbeat_lost",
                    "Worker heartbeat lost",
                )
                .await
            {
                Ok(_) => timed_out += 1,
                Err(error) => tracing::warn!(
                    task_id = %task.task_id,
                    worker_id,
                    error = %error,
                    "could not persist a typed managed GPU timeout; leaving task running"
                ),
            }
        }
        Ok(timed_out)
    }

    pub async fn mark_stale_running(&self) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let timed_out = sqlx::query_as::<_, Task>(
            "UPDATE tasks SET status = 'TIMED_OUT', status_message = 'Worker heartbeat lost', completed_at = NOW()
             WHERE status = 'RUNNING'
               AND runtime IS DISTINCT FROM $1
               AND managed_consensus_attempt_id IS NULL
               AND last_update < NOW() - INTERVAL '120 seconds'
             RETURNING *",
        )
        .bind(MANAGED_GPU_RUNTIME_VERSION)
        .fetch_all(&mut *tx)
        .await?;
        for task in &timed_out {
            self.revoke_general_compute_transfer_lease(&mut tx, &task.task_id)
                .await?;
            if let Some(result_json) = nodepool_general_compute_terminal_result(
                task,
                ResultStatus::TimedOut,
                "worker_heartbeat_lost",
                "worker heartbeat lost",
                b"general-compute-timeout-input-v1",
            )? {
                sqlx::query(
                    "INSERT INTO general_compute_results (task_id, worker_id, result_json)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (task_id) DO NOTHING",
                )
                .bind(&task.task_id)
                .bind(task.worker_id.as_deref().unwrap_or("nodepool"))
                .bind(result_json)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(u64::try_from(timed_out.len())?)
    }

    /// Terminalize pending rows that are already beyond their persisted retry
    /// budget. This prevents a malformed or legacy row from remaining pending
    /// forever after assignment queries correctly refuse it.
    pub async fn terminalize_exhausted_pending(&self) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let exhausted = sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
             WHERE status IN ('PENDING', 'QUEUED')
               AND (retry_count < 0 OR max_retries < 0 OR retry_count > max_retries)
             FOR UPDATE SKIP LOCKED",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut terminalized = 0u64;
        for task in &exhausted {
            self.terminalize_retry_exhausted_locked(
                &mut tx,
                task,
                "Retry limit exceeded before assignment",
            )
            .await?;
            terminalized += 1;
        }
        tx.commit().await?;
        Ok(terminalized)
    }

    /// An ASSIGNED task without a Worker identity cannot be safely retried or
    /// attributed. Terminalize it without Worker penalty and revoke all task
    /// transfer/evidence state in the same transaction.
    pub async fn terminalize_stale_assignment_without_worker(
        &self,
        expected: &Task,
        reason: &str,
    ) -> Result<Option<Task>> {
        let mut tx = self.pool.begin().await?;
        let current = sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
             WHERE id = $1
               AND task_id = $2
               AND worker_id IS NULL
               AND status = 'ASSIGNED'
             FOR UPDATE",
        )
        .bind(expected.id)
        .bind(&expected.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            tx.commit().await?;
            return Ok(None);
        };
        let terminal = self
            .terminalize_retry_exhausted_locked(&mut tx, &current, reason)
            .await?;
        tx.commit().await?;
        Ok(Some(terminal))
    }

    pub async fn find_stale_dispatched(&self, timeout_secs: u64) -> Result<Vec<Task>> {
        sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks WHERE status = 'ASSIGNED' AND last_update < NOW() - make_interval(secs => $1::double precision) ORDER BY priority DESC, created_at ASC"
        ).bind(timeout_secs as f64).fetch_all(&self.pool).await.map_err(Into::into)
    }

    pub async fn reset_to_pending(&self, task_id: &str) -> Result<Task> {
        self.reset_to_pending_inner(task_id, None).await
    }

    pub async fn reset_to_pending_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
    ) -> Result<Task> {
        self.reset_to_pending_inner(task_id, Some(worker_id)).await
    }

    /// Terminalize an active attempt when another retry would exceed the
    /// effective limit. This helper runs inside the caller's transaction so
    /// the state change and lease/evidence cleanup are atomic.
    async fn terminalize_retry_exhausted_locked(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        current: &Task,
        reason: &str,
    ) -> Result<Task> {
        if !matches!(
            current.status,
            TaskStatus::Assigned | TaskStatus::Running | TaskStatus::Pending | TaskStatus::Queued
        ) {
            anyhow::bail!("task is no longer active for retry terminalization");
        }
        let failed = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'FAILED',
                 status_message = $1,
                 output = NULL,
                 result_torrent = NULL,
                 billing_settled = false,
                 billed_amount = 0,
                 managed_output_bytes = 0,
                 wall_time_ms = 0,
                 managed_receipt_json = NULL,
                 last_update = NOW(),
                 completed_at = NOW()
             WHERE id = $2
               AND task_id = $3
               AND status IN ('PENDING', 'QUEUED', 'ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(reason)
        .bind(current.id)
        .bind(&current.task_id)
        .fetch_one(&mut **tx)
        .await?;

        self.revoke_general_compute_transfer_lease(tx, &current.task_id)
            .await?;

        if failed.runtime.as_deref().map(str::trim) != Some(MANAGED_GPU_RUNTIME_VERSION) {
            if let Some(result_json) = nodepool_general_compute_terminal_result(
                &failed,
                ResultStatus::Failed,
                "nodepool_task_failed",
                reason,
                b"general-compute-retry-limit-input-v1",
            )? {
                sqlx::query(
                    "INSERT INTO general_compute_results (task_id, worker_id, result_json)
                     VALUES ($1, $2, $3)
                     ON CONFLICT (task_id) DO NOTHING",
                )
                .bind(&failed.task_id)
                .bind(failed.worker_id.as_deref().unwrap_or("nodepool"))
                .bind(result_json)
                .execute(&mut **tx)
                .await?;
            }
        }
        Ok(failed)
    }

    /// Atomically reset the exact attempt or terminalize it when the caller's
    /// effective retry limit has been reached. A returned task is either the
    /// new pending attempt or the terminal failure.
    pub async fn retry_to_pending_for_worker_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
        retry_limit: i32,
        reason: &str,
    ) -> Result<Option<Task>> {
        let mut tx = self.pool.begin().await?;
        let current = lock_worker_attempt_snapshot(&mut tx, expected, worker_id).await?;
        let Some(current) = current else {
            tx.commit().await?;
            return Ok(None);
        };
        let updated = self
            .reset_to_pending_locked(
                &mut tx,
                &expected.task_id,
                &current,
                Some(retry_limit),
                reason,
            )
            .await?;
        tx.commit().await?;
        Ok(Some(updated))
    }

    /// Atomically reset the exact attempt observed by the dispatcher, using
    /// the attempt generation encoded in the expected manifest.
    pub async fn retry_to_pending_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_retry_count: i32,
        expected_manifest: &[u8],
        retry_limit: i32,
        reason: &str,
    ) -> Result<Option<Task>> {
        let mut tx = self.pool.begin().await?;
        let current = sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
             WHERE task_id = $1
               AND worker_id = $2
               AND status IN ('ASSIGNED', 'RUNNING')
               AND retry_count = $3
               AND managed_gpu_manifest_json = $4
             FOR UPDATE",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(expected_retry_count)
        .bind(expected_manifest)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            tx.commit().await?;
            return Ok(None);
        };
        let updated = self
            .reset_to_pending_locked(&mut tx, task_id, &current, Some(retry_limit), reason)
            .await?;
        tx.commit().await?;
        Ok(Some(updated))
    }

    /// the snapshot observed by the dispatcher. A late response from an older
    /// attempt must never redispatch a newer attempt assigned to the same
    /// Worker, even when both attempts use the same Worker.
    pub async fn reset_to_pending_for_worker_snapshot(
        &self,
        expected: &Task,
        worker_id: &str,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let current = sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
             WHERE id = $1
               AND task_id = $2
               AND worker_id = $3
               AND status IN ('ASSIGNED', 'RUNNING')
               AND retry_count = $4
               AND runtime IS NOT DISTINCT FROM $5
               AND general_compute_manifest_json IS NOT DISTINCT FROM $6
               AND managed_gpu_manifest_json IS NOT DISTINCT FROM $7
             FOR UPDATE",
        )
        .bind(expected.id)
        .bind(&expected.task_id)
        .bind(worker_id)
        .bind(expected.retry_count)
        .bind(expected.runtime.as_deref())
        .bind(expected.general_compute_manifest_json.as_deref())
        .bind(expected.managed_gpu_manifest_json.as_deref())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            tx.commit().await?;
            return Ok(false);
        };
        self.reset_to_pending_locked(
            &mut tx,
            &expected.task_id,
            &current,
            None,
            "Retry limit exceeded",
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Reset a GPU attempt only if the task still contains the exact attempt
    /// manifest observed by the dispatcher. A late response from an older
    /// attempt must never redispatch a newer attempt assigned to the same
    /// Worker.
    pub async fn reset_to_pending_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        expected_retry_count: i32,
        expected_manifest: &[u8],
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let current = sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
             WHERE task_id = $1
               AND worker_id = $2
               AND status IN ('ASSIGNED', 'RUNNING')
               AND retry_count = $3
               AND managed_gpu_manifest_json = $4
             FOR UPDATE",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(expected_retry_count)
        .bind(expected_manifest)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            tx.commit().await?;
            return Ok(false);
        };
        self.reset_to_pending_locked(&mut tx, task_id, &current, None, "Retry limit exceeded")
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn reset_to_pending_inner(&self, task_id: &str, worker_id: Option<&str>) -> Result<Task> {
        let mut tx = self.pool.begin().await?;
        let current = if let Some(worker_id) = worker_id {
            sqlx::query_as::<_, Task>(
                "SELECT * FROM tasks
                 WHERE task_id = $1 AND worker_id = $2 AND status IN ('ASSIGNED', 'RUNNING')
                 FOR UPDATE",
            )
            .bind(task_id)
            .bind(worker_id)
            .fetch_one(&mut *tx)
            .await?
        } else {
            sqlx::query_as::<_, Task>("SELECT * FROM tasks WHERE task_id = $1 FOR UPDATE")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?
        };

        let updated = self
            .reset_to_pending_locked(&mut tx, task_id, &current, None, "Retry limit exceeded")
            .await?;
        tx.commit().await?;
        Ok(updated)
    }

    async fn reset_to_pending_locked(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        task_id: &str,
        current: &Task,
        retry_limit: Option<i32>,
        reason: &str,
    ) -> Result<Task> {
        if !matches!(current.status, TaskStatus::Assigned | TaskStatus::Running) {
            anyhow::bail!("task is not active and cannot be reset");
        }
        let effective_limit = retry_limit
            .unwrap_or(i32::MAX)
            .max(0)
            .min(current.max_retries.max(0));
        if current.retry_count < 0 || current.retry_count >= effective_limit {
            return self
                .terminalize_retry_exhausted_locked(tx, current, reason)
                .await;
        }
        let next_retry_count = current
            .retry_count
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("task retry count exhausted"))?;
        let rotated_general_compute_manifest = rotate_general_compute_attempt(current)?;
        let rotated_managed_gpu_manifest = rotate_managed_gpu_attempt(current)?;
        self.revoke_general_compute_transfer_lease(tx, task_id)
            .await?;
        let updated = sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET status = 'PENDING', status_message = 'Redispatched', worker_id = NULL, worker_ip = NULL,
                 general_compute_manifest_json = $1,
                 managed_gpu_manifest_json = $2,
                 execution_observation_json = NULL,
                 retry_count = $3, last_update = NOW()
             WHERE id = $4
               AND task_id = $5
               AND status IN ('ASSIGNED', 'RUNNING')
             RETURNING *",
        )
        .bind(rotated_general_compute_manifest)
        .bind(rotated_managed_gpu_manifest)
        .bind(next_retry_count)
        .bind(current.id)
        .bind(task_id)
        .fetch_one(&mut **tx)
        .await?;
        Ok(updated)
    }

    pub async fn update_resource_usage(
        &self,
        task_id: &str,
        cpu: f64,
        memory: f64,
        gpu: f64,
        gpu_mem: f64,
    ) -> Result<()> {
        sqlx::query("UPDATE tasks SET cpu_usage = $1, memory_usage = $2, gpu_usage = $3, gpu_memory_usage = $4, last_update = NOW() WHERE task_id = $5")
            .bind(cpu).bind(memory).bind(gpu).bind(gpu_mem).bind(task_id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn update_resource_usage_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        cpu: f64,
        memory: f64,
        gpu: f64,
        gpu_mem: f64,
    ) -> Result<()> {
        let result = sqlx::query(
            "UPDATE tasks
             SET cpu_usage = $1, memory_usage = $2, gpu_usage = $3, gpu_memory_usage = $4, last_update = NOW()
             WHERE task_id = $5 AND worker_id = $6
               AND (
                   status IN ('ASSIGNED', 'RUNNING')
                   OR (
                       status = 'COMPLETED'
                       AND cpu_usage = 0
                       AND memory_usage = 0
                       AND gpu_usage = 0
                       AND gpu_memory_usage = 0
                   )
               )",
        )
        .bind(cpu)
        .bind(memory)
        .bind(gpu)
        .bind(gpu_mem)
        .bind(task_id)
        .bind(worker_id)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            anyhow::bail!("task is not assigned to this worker or is no longer active");
        }
        Ok(())
    }

    pub async fn record_batch_report_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        report: BatchTaskReport<'_>,
    ) -> Result<Task> {
        let runtime: Option<String> =
            sqlx::query_scalar("SELECT runtime FROM tasks WHERE task_id = $1")
                .bind(task_id)
                .fetch_one(&self.pool)
                .await?;
        if runtime.as_deref().map(str::trim) == Some(MANAGED_GPU_RUNTIME_VERSION) {
            anyhow::bail!(
                "managed GPU tasks accept output only through the validated typed result path"
            );
        }
        sqlx::query_as::<_, Task>(
            "UPDATE tasks
             SET output = COALESCE($1, output),
                 cpu_time_ms = $2,
                 wall_time_ms = $3,
                 peak_memory_mb = $4,
                 download_bytes = $5,
                 cache_hits = $6,
                 last_update = NOW()
             WHERE task_id = $7 AND worker_id = $8 AND status IN ('COMPLETED', 'FAILED')
             RETURNING *",
        )
        .bind(report.output)
        .bind(report.cpu_time_ms)
        .bind(report.wall_time_ms)
        .bind(report.peak_memory_mb)
        .bind(report.download_bytes)
        .bind(report.cache_hits)
        .bind(task_id)
        .bind(worker_id)
        .fetch_one(&self.pool)
        .await
        .map_err(Into::into)
    }
}

impl TaskRepository {
    pub(crate) async fn find_worker_attempt_snapshot(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
    ) -> Result<Option<Task>> {
        if retry_count < 0 {
            return Ok(None);
        }
        sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
         WHERE task_id = $1 AND worker_id = $2 AND retry_count = $3
           AND status IN ('ASSIGNED', 'RUNNING')",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(retry_count)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    async fn find_output_worker_attempt_snapshot(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
    ) -> Result<Option<Task>> {
        if retry_count < 0 {
            return Ok(None);
        }
        sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
             WHERE task_id = $1 AND worker_id = $2 AND retry_count = $3
               AND (
                   status IN ('ASSIGNED', 'RUNNING')
                   OR (status = 'COMPLETED' AND output IS NULL)
               )",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(retry_count)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    async fn find_usage_worker_attempt_snapshot(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
    ) -> Result<Option<Task>> {
        if retry_count < 0 {
            return Ok(None);
        }
        sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
             WHERE task_id = $1 AND worker_id = $2 AND retry_count = $3
               AND (
                   status IN ('ASSIGNED', 'RUNNING')
                   OR (
                       status = 'COMPLETED'
                       AND cpu_usage = 0
                       AND memory_usage = 0
                       AND gpu_usage = 0
                       AND gpu_memory_usage = 0
                   )
               )",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(retry_count)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }

    async fn find_terminal_worker_attempt_snapshot(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
    ) -> Result<Option<Task>> {
        if retry_count < 0 {
            return Ok(None);
        }
        sqlx::query_as::<_, Task>(
            "SELECT * FROM tasks
         WHERE task_id = $1 AND worker_id = $2 AND retry_count = $3
           AND status IN ('COMPLETED', 'FAILED')",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(retry_count)
        .fetch_optional(&self.pool)
        .await
        .map_err(Into::into)
    }
}

async fn lock_terminal_worker_attempt_snapshot(
    tx: &mut Transaction<'_, Postgres>,
    expected: &Task,
    worker_id: &str,
) -> Result<Option<Task>> {
    if expected.worker_id.as_deref() != Some(worker_id)
        || !matches!(expected.status, TaskStatus::Completed | TaskStatus::Failed)
    {
        return Ok(None);
    }
    sqlx::query_as::<_, Task>(
        "SELECT * FROM tasks
         WHERE id = $1
           AND task_id = $2
           AND worker_id = $3
           AND status IN ('COMPLETED', 'FAILED')
           AND retry_count = $4
           AND runtime IS NOT DISTINCT FROM $5
           AND general_compute_manifest_json IS NOT DISTINCT FROM $6
           AND managed_gpu_manifest_json IS NOT DISTINCT FROM $7
         FOR UPDATE",
    )
    .bind(expected.id)
    .bind(&expected.task_id)
    .bind(worker_id)
    .bind(expected.retry_count)
    .bind(expected.runtime.as_deref())
    .bind(expected.general_compute_manifest_json.as_deref())
    .bind(expected.managed_gpu_manifest_json.as_deref())
    .fetch_optional(&mut **tx)
    .await
    .map_err(Into::into)
}

async fn lock_worker_attempt_snapshot(
    tx: &mut Transaction<'_, Postgres>,
    expected: &Task,
    worker_id: &str,
) -> Result<Option<Task>> {
    if expected.worker_id.as_deref() != Some(worker_id)
        || !matches!(expected.status, TaskStatus::Assigned | TaskStatus::Running)
    {
        return Ok(None);
    }
    sqlx::query_as::<_, Task>(
        "SELECT * FROM tasks
         WHERE id = $1
           AND task_id = $2
           AND worker_id = $3
           AND status IN ('ASSIGNED', 'RUNNING')
           AND retry_count = $4
           AND runtime IS NOT DISTINCT FROM $5
           AND general_compute_manifest_json IS NOT DISTINCT FROM $6
           AND managed_gpu_manifest_json IS NOT DISTINCT FROM $7
         FOR UPDATE",
    )
    .bind(expected.id)
    .bind(&expected.task_id)
    .bind(worker_id)
    .bind(expected.retry_count)
    .bind(expected.runtime.as_deref())
    .bind(expected.general_compute_manifest_json.as_deref())
    .bind(expected.managed_gpu_manifest_json.as_deref())
    .fetch_optional(&mut **tx)
    .await
    .map_err(Into::into)
}

async fn lock_output_worker_attempt_snapshot(
    tx: &mut Transaction<'_, Postgres>,
    expected: &Task,
    worker_id: &str,
) -> Result<Option<Task>> {
    if expected.worker_id.as_deref() != Some(worker_id)
        || !(matches!(expected.status, TaskStatus::Assigned | TaskStatus::Running)
            || (expected.status == TaskStatus::Completed && expected.output.is_none()))
    {
        return Ok(None);
    }
    sqlx::query_as::<_, Task>(
        "SELECT * FROM tasks
         WHERE id = $1
           AND task_id = $2
           AND worker_id = $3
           AND retry_count = $4
           AND runtime IS NOT DISTINCT FROM $5
           AND general_compute_manifest_json IS NOT DISTINCT FROM $6
           AND managed_gpu_manifest_json IS NOT DISTINCT FROM $7
           AND (
               status IN ('ASSIGNED', 'RUNNING')
               OR (status = 'COMPLETED' AND output IS NULL)
           )
         FOR UPDATE",
    )
    .bind(expected.id)
    .bind(&expected.task_id)
    .bind(worker_id)
    .bind(expected.retry_count)
    .bind(expected.runtime.as_deref())
    .bind(expected.general_compute_manifest_json.as_deref())
    .bind(expected.managed_gpu_manifest_json.as_deref())
    .fetch_optional(&mut **tx)
    .await
    .map_err(Into::into)
}

async fn lock_usage_worker_attempt_snapshot(
    tx: &mut Transaction<'_, Postgres>,
    expected: &Task,
    worker_id: &str,
) -> Result<Option<Task>> {
    if expected.worker_id.as_deref() != Some(worker_id)
        || !(matches!(expected.status, TaskStatus::Assigned | TaskStatus::Running)
            || (expected.status == TaskStatus::Completed
                && expected.cpu_usage == 0.0
                && expected.memory_usage == 0.0
                && expected.gpu_usage == 0.0
                && expected.gpu_memory_usage == 0.0))
    {
        return Ok(None);
    }
    sqlx::query_as::<_, Task>(
        "SELECT * FROM tasks
         WHERE id = $1
           AND task_id = $2
           AND worker_id = $3
           AND retry_count = $4
           AND runtime IS NOT DISTINCT FROM $5
           AND general_compute_manifest_json IS NOT DISTINCT FROM $6
           AND managed_gpu_manifest_json IS NOT DISTINCT FROM $7
           AND (
               status IN ('ASSIGNED', 'RUNNING')
               OR (
                   status = 'COMPLETED'
                   AND cpu_usage = 0
                   AND memory_usage = 0
                   AND gpu_usage = 0
                   AND gpu_memory_usage = 0
               )
           )
         FOR UPDATE",
    )
    .bind(expected.id)
    .bind(&expected.task_id)
    .bind(worker_id)
    .bind(expected.retry_count)
    .bind(expected.runtime.as_deref())
    .bind(expected.general_compute_manifest_json.as_deref())
    .bind(expected.managed_gpu_manifest_json.as_deref())
    .fetch_optional(&mut **tx)
    .await
    .map_err(Into::into)
}

async fn insert_ledger_entry(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task_id: &str,
    payer_user: &str,
    provider_worker_id: Option<&str>,
    provider_user: Option<&str>,
    kind: &str,
    amount_cpt: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO ledger_entries (
            task_id, payer_user, provider_worker_id, provider_user,
            kind, amount_cpt, currency, status, idempotency_key
         )
         VALUES ($1, $2, $3, $4, $5, $6, 'CPT', 'settled', $7)",
    )
    .bind(task_id)
    .bind(payer_user)
    .bind(provider_worker_id)
    .bind(provider_user)
    .bind(kind)
    .bind(amount_cpt)
    .bind(format!("{task_id}:{kind}"))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_managed_v1_ledger_entry(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    entry: &ManagedV1LedgerEntry<'_>,
) -> Result<()> {
    if entry.amount_cpt < 0 || entry.idempotency_key.trim().is_empty() {
        anyhow::bail!("managed v1 ledger entry is invalid");
    }
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO ledger_entries (
            task_id, payer_user, provider_worker_id, provider_user,
            kind, amount_cpt, currency, status, idempotency_key
         ) VALUES ($1, $2, $3, $4, $5, $6, 'CPT', 'settled', $7)
         ON CONFLICT (idempotency_key) DO NOTHING
         RETURNING id",
    )
    .bind(entry.task_id)
    .bind(entry.payer_user)
    .bind(entry.provider_worker_id)
    .bind(entry.provider_user)
    .bind(entry.kind)
    .bind(entry.amount_cpt)
    .bind(&entry.idempotency_key)
    .fetch_optional(&mut **tx)
    .await?;
    if inserted.is_some() {
        return Ok(());
    }
    let existing = sqlx::query_as::<_, ManagedV1LedgerReplayRow>(
        "SELECT task_id, payer_user, provider_worker_id, provider_user,
                    kind, amount_cpt, currency, status
             FROM ledger_entries WHERE idempotency_key = $1 FOR UPDATE",
    )
    .bind(&entry.idempotency_key)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(existing) = existing else {
        anyhow::bail!("managed v1 ledger entry disappeared during idempotent replay");
    };
    if existing.task_id != entry.task_id
        || existing.payer_user != entry.payer_user
        || existing.provider_worker_id.as_deref() != entry.provider_worker_id
        || existing.provider_user.as_deref() != entry.provider_user
        || existing.kind != entry.kind
        || existing.amount_cpt != entry.amount_cpt
        || existing.currency != "CPT"
        || existing.status != "settled"
    {
        anyhow::bail!("managed v1 ledger idempotency key has conflicting payload");
    }
    Ok(())
}

async fn insert_managed_v1_replica_payout(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    hold_id: Uuid,
    task_id: &str,
    attempt_id: Uuid,
    payout: &ManagedV1ReplicaPayout,
    idempotency_key: &str,
) -> Result<()> {
    if payout.usage_units < 0
        || payout.payout_amount_cpt < 0
        || payout.payout_amount_cpt > payout.usage_units
    {
        anyhow::bail!("managed v1 replica payout is invalid");
    }
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO managed_consensus_replica_payouts (
            hold_id, task_id, attempt_id, replica_id, worker_id, provider_user,
            usage_units, payout_amount_cpt, eligible, result_digest, result_status,
            rejection_reason, idempotency_key
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (hold_id, replica_id) DO NOTHING
         RETURNING id",
    )
    .bind(hold_id)
    .bind(task_id)
    .bind(attempt_id)
    .bind(&payout.replica_id)
    .bind(&payout.worker_id)
    .bind(&payout.provider_user)
    .bind(payout.usage_units)
    .bind(payout.payout_amount_cpt)
    .bind(payout.eligible)
    .bind(&payout.result_digest)
    .bind(&payout.result_status)
    .bind(&payout.rejection_reason)
    .bind(idempotency_key)
    .fetch_optional(&mut **tx)
    .await?;
    if inserted.is_some() {
        return Ok(());
    }
    let existing = sqlx::query_as::<_, ManagedV1ReplicaPayoutReplayRow>(
        "SELECT hold_id, task_id, attempt_id, replica_id, worker_id, provider_user,
                usage_units, payout_amount_cpt, eligible, result_digest, result_status,
                rejection_reason, idempotency_key
         FROM managed_consensus_replica_payouts
         WHERE hold_id = $1 AND replica_id = $2
         FOR UPDATE",
    )
    .bind(hold_id)
    .bind(&payout.replica_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(existing) = existing else {
        anyhow::bail!("managed v1 payout disappeared during idempotent replay");
    };
    if existing.hold_id != hold_id
        || existing.task_id != task_id
        || existing.attempt_id != attempt_id
        || existing.replica_id != payout.replica_id
        || existing.worker_id != payout.worker_id
        || existing.provider_user != payout.provider_user
        || existing.usage_units != payout.usage_units
        || existing.payout_amount_cpt != payout.payout_amount_cpt
        || existing.eligible != payout.eligible
        || existing.result_digest != payout.result_digest
        || existing.result_status != payout.result_status
        || existing.rejection_reason != payout.rejection_reason
        || existing.idempotency_key != idempotency_key
    {
        anyhow::bail!("managed v1 payout idempotency key has conflicting payload");
    }
    Ok(())
}

fn trusted_general_compute_settlement(
    request: &GeneralComputeRequest,
    result: &GeneralComputeResult,
    worker_id: &str,
    reservation_cpt: i64,
) -> Result<GeneralComputeSettlement> {
    if worker_id.trim().is_empty() {
        anyhow::bail!("general-compute settlement requires a worker identity");
    }
    if reservation_cpt <= 0 {
        anyhow::bail!("general-compute settlement reservation must be positive");
    }
    request.validate().map_err(|error| {
        anyhow::anyhow!("general-compute request failed settlement validation: {error:?}")
    })?;
    if request.billing_version != GENERAL_COMPUTE_BILLING_VERSION
        || request.cost_model_version != GENERAL_COMPUTE_COST_MODEL_VERSION
    {
        anyhow::bail!(
            "general-compute billing/cost model is not Nodepool-approved: {}/{}",
            request.billing_version,
            request.cost_model_version
        );
    }
    if result.status != ResultStatus::Completed
        || result.exit_code != Some(0)
        || result.error_code.is_some()
    {
        anyhow::bail!("only a successfully completed general-compute result can settle");
    }
    if result.execution_id != request.execution_id
        || result.attempt_id != request.attempt_id
        || result.idempotency_key != request.idempotency_key
        || result.request_digest != request.request_digest
        || result.runtime_version != request.runtime_version
        || result.backend_id != request.backend_id
        || result.guest_image_digest != request.guest_image_digest
        || result.determinism != request.determinism
    {
        anyhow::bail!("general-compute result identity does not match the request");
    }
    if result.evidence.level != general_compute_runtime::EvidenceLevel::Unverified {
        anyhow::bail!("worker general-compute evidence cannot establish trusted settlement");
    }
    if result.output_manifest_root
        != general_compute_runtime::canonical_artifact_root(&result.output_artifacts)
    {
        anyhow::bail!("general-compute output manifest root is not canonical");
    }
    let output_artifact_bytes = result
        .output_artifacts
        .iter()
        .try_fold(0u64, |total, artifact| {
            if artifact.role != general_compute_runtime::ArtifactRole::Output {
                return None;
            }
            artifact.validate().ok()?;
            total.checked_add(artifact.size_bytes)
        })
        .ok_or_else(|| anyhow::anyhow!("general-compute output artifacts are invalid"))?;
    let input_bytes = request
        .input_artifacts
        .iter()
        .try_fold(0u64, |total, artifact| {
            total.checked_add(artifact.size_bytes)
        })
        .ok_or_else(|| anyhow::anyhow!("general-compute input sizes overflow"))?;
    if output_artifact_bytes > request.execution_policy.output_bytes
        || result.usage.cpu_time_ms > request.execution_policy.cpu_millis
        || result.usage.wall_time_ms > request.execution_policy.wall_time_ms
        || result.usage.peak_memory_bytes > request.execution_policy.memory_bytes
        || result.usage.output_bytes > request.execution_policy.output_bytes
        || result.usage.input_bytes > input_bytes
        || (!request.execution_policy.gpu_required
            && (result.usage.gpu_time_ms != 0 || result.usage.gpu_memory_bytes != 0))
    {
        anyhow::bail!("general-compute usage claim exceeds the request policy");
    }

    Ok(GeneralComputeSettlement {
        worker_id: worker_id.to_owned(),
        execution_id: request.execution_id.clone(),
        attempt_id: request.attempt_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        request_digest: request.request_digest.clone(),
        billing_version: request.billing_version.clone(),
        cost_model_version: request.cost_model_version.clone(),
        usage_claim_json: serde_json::to_vec(&result.usage)?,
        evidence_level: "unverified".into(),
        basis: "fixed_reservation".into(),
        amount_cpt: reservation_cpt,
    })
}

async fn trusted_managed_gpu_registration_with_snapshot(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker_id: &str,
) -> Result<(String, TrustedWorkerCapabilityRegistration)> {
    if worker_id.trim().is_empty() {
        anyhow::bail!("managed GPU settlement requires a worker identity");
    }
    let row: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT general_compute_capabilities_json
         FROM worker_nodes
         WHERE worker_id = $1 AND admission_mode = $2
         FOR SHARE",
    )
    .bind(worker_id)
    .bind(PRIVATE_STATIC_ADMISSION_MODE)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((Some(snapshot),)) = row else {
        anyhow::bail!("managed GPU requires a private trusted capability snapshot");
    };
    if snapshot.trim().is_empty() {
        anyhow::bail!("managed GPU capability snapshot is empty");
    }
    let registration = serde_json::from_str(&snapshot).map_err(|error| {
        anyhow::anyhow!("managed GPU capability snapshot is malformed: {error}")
    })?;
    Ok((snapshot, registration))
}

async fn managed_gpu_attempt_binding_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task_id: &str,
    worker_id: &str,
    attempt_generation: i64,
) -> Result<Option<ManagedGpuAttemptBinding>> {
    let row: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT capability_snapshot_json, selected_gpu_json
         FROM managed_gpu_attempt_bindings
         WHERE task_id = $1 AND attempt_generation = $2 AND worker_id = $3
         FOR SHARE",
    )
    .bind(task_id)
    .bind(attempt_generation)
    .bind(worker_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((snapshot_json, selected_gpu_json)) = row else {
        return Ok(None);
    };
    decode_managed_gpu_attempt_binding(snapshot_json, selected_gpu_json)
        .map(Some)
        .map_err(Into::into)
}

fn decode_managed_gpu_attempt_binding(
    snapshot_json: Vec<u8>,
    selected_gpu_json: Vec<u8>,
) -> std::result::Result<ManagedGpuAttemptBinding, ManagedGpuAttemptBindingError> {
    let capability_snapshot_json = String::from_utf8(snapshot_json)
        .map_err(|error| ManagedGpuAttemptBindingError::InvalidUtf8(error.to_string()))?;
    serde_json::from_str::<TrustedWorkerCapabilityRegistration>(&capability_snapshot_json)
        .map_err(|error| ManagedGpuAttemptBindingError::MalformedSnapshot(error.to_string()))?;
    let selected_gpu = serde_json::from_slice::<ManagedGpuCapability>(&selected_gpu_json)
        .map_err(|error| ManagedGpuAttemptBindingError::MalformedSelectedGpu(error.to_string()))?;
    selected_gpu
        .validate()
        .map_err(|error| ManagedGpuAttemptBindingError::InvalidSelectedGpu(error.to_string()))?;
    Ok(ManagedGpuAttemptBinding {
        capability_snapshot_json,
        selected_gpu,
    })
}

pub(crate) fn is_managed_gpu_binding_integrity_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ManagedGpuAttemptBindingError>()
        .is_some()
}

fn nodepool_managed_gpu_terminal_result(
    request: &ManagedGpuRequest,
    selected_gpu: ManagedGpuCapability,
    status: ManagedGpuStatus,
    error_code: &str,
) -> ManagedGpuResult {
    ManagedGpuResult {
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
        exit_code: (status == ManagedGpuStatus::Failed).then_some(1),
        error_code: Some(error_code.to_owned()),
        output: String::new(),
        output_sha256: general_compute_runtime::sha256_digest(b""),
        selected_gpu,
        usage: ManagedGpuUsage {
            source_bytes: request.source.len() as u64,
            input_bytes: request.input_json.len() as u64,
            ..ManagedGpuUsage::default()
        },
        evidence: ManagedGpuEvidence::default(),
    }
}

fn managed_gpu_settlement(
    request: &ManagedGpuRequest,
    result: &ManagedGpuResult,
    worker_id: &str,
    attempt_generation: i64,
) -> Result<ManagedGpuSettlement> {
    if worker_id.trim().is_empty() {
        anyhow::bail!("managed GPU settlement requires a worker identity");
    }
    if attempt_generation <= 0 {
        anyhow::bail!("managed GPU settlement attempt generation must be positive");
    }
    if result.status != ManagedGpuStatus::Completed {
        anyhow::bail!("only completed managed GPU results can settle");
    }
    if request.billing_version != MANAGED_GPU_BILLING_VERSION
        || request.cost_model_version != MANAGED_GPU_COST_MODEL_VERSION
        || request.settlement_basis != MANAGED_GPU_SETTLEMENT_BASIS
    {
        anyhow::bail!("managed GPU billing or settlement identity is not Nodepool-approved");
    }
    let amount_cpt = i64::try_from(request.reservation_cpt)
        .map_err(|_| anyhow::anyhow!("managed GPU reservation exceeds database range"))?;
    if amount_cpt <= 0 {
        anyhow::bail!("managed GPU settlement reservation must be positive");
    }
    Ok(ManagedGpuSettlement {
        worker_id: worker_id.to_owned(),
        execution_id: request.execution_id.clone(),
        attempt_id: request.attempt_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        request_digest: request.request_digest.clone(),
        attempt_generation,
        billing_version: request.billing_version.clone(),
        cost_model_version: request.cost_model_version.clone(),
        usage_claim_json: serde_json::to_vec(&result.usage)?,
        evidence_level: "unverified".into(),
        basis: MANAGED_GPU_SETTLEMENT_BASIS.into(),
        amount_cpt,
    })
}

fn nodepool_general_compute_terminal_result(
    task: &Task,
    status: ResultStatus,
    error_code: &str,
    stderr: &str,
    input_domain: &[u8],
) -> Result<Option<Vec<u8>>> {
    if task.runtime.as_deref() != Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION) {
        return Ok(None);
    }
    let manifest = task
        .general_compute_manifest_json
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("general-compute task is missing its request manifest"))?;
    let request: GeneralComputeRequest = serde_json::from_slice(manifest)
        .map_err(|error| anyhow::anyhow!("general-compute request is malformed: {error}"))?;
    request
        .validate()
        .map_err(|error| anyhow::anyhow!("general-compute request is invalid: {error:?}"))?;

    let all_inline = request
        .input_artifacts
        .iter()
        .all(|artifact| artifact.inline_bytes.is_some())
        && request.source_artifact.inline_bytes.is_some();
    let input_sha256 = if all_inline {
        let source = request
            .source_artifact
            .inline_bytes
            .as_deref()
            .expect("all_inline guarantees source bytes");
        let inputs = request
            .input_artifacts
            .iter()
            .map(|artifact| {
                artifact
                    .inline_bytes
                    .as_deref()
                    .expect("all_inline guarantees input bytes")
            })
            .collect::<Vec<_>>();
        general_compute_runtime::canonical_input_digest(source, &inputs)
    } else {
        // A Nodepool terminal transition can happen before a Worker
        // materializes CAS bytes.
        // Bind the envelope to the immutable manifest coordinates instead of
        // claiming that unobserved execution inputs were read.
        let mut coordinates = Vec::new();
        coordinates.extend_from_slice(input_domain);
        for artifact in
            std::iter::once(&request.source_artifact).chain(request.input_artifacts.iter())
        {
            coordinates.extend_from_slice(artifact.artifact_id.as_bytes());
            coordinates.push(0);
            coordinates.extend_from_slice(artifact.sha256.as_bytes());
            coordinates.push(0);
            coordinates.extend_from_slice(&artifact.size_bytes.to_be_bytes());
        }
        general_compute_runtime::sha256_digest(&coordinates)
    };

    let result = GeneralComputeResult {
        execution_id: request.execution_id.clone(),
        attempt_id: request.attempt_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        request_digest: request.request_digest.clone(),
        status,
        exit_code: None,
        error_code: Some(error_code.into()),
        stdout: String::new(),
        stderr: stderr.into(),
        output_artifacts: vec![],
        usage: general_compute_runtime::UsageClaim::default(),
        runtime_version: request.runtime_version.clone(),
        backend_id: request.backend_id.clone(),
        guest_image_digest: request.guest_image_digest.clone(),
        input_sha256,
        determinism: request.determinism.clone(),
        capability_summary: vec![],
        gpu_selection: None,
        output_manifest_root: general_compute_runtime::canonical_artifact_root(&[]),
        evidence: general_compute_runtime::EvidenceEnvelope::default(),
    };
    Ok(Some(serde_json::to_vec(&result)?))
}

fn billable_amount_cpt(task: &Task) -> i64 {
    task.max_cpt.max(0)
}

async fn increment_worker_success(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker_id: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO worker_reputation (worker_id, successful_tasks, score, last_attested_at, updated_at)
         VALUES ($1, 1, 101, NOW(), NOW())
         ON CONFLICT (worker_id) DO UPDATE SET
            successful_tasks = worker_reputation.successful_tasks + 1,
            score = LEAST(1000, worker_reputation.score + 1),
            last_attested_at = NOW(),
            updated_at = NOW()",
    )
    .bind(worker_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn increment_worker_failure_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker_id: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO worker_reputation (worker_id, failed_tasks, score, updated_at)
         VALUES ($1, 1, 95, NOW())
         ON CONFLICT (worker_id) DO UPDATE SET
            failed_tasks = worker_reputation.failed_tasks + 1,
            score = GREATEST(0, worker_reputation.score - 5),
            updated_at = NOW()",
    )
    .bind(worker_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn increment_worker_failure(pool: &PgPool, worker_id: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO worker_reputation (worker_id, failed_tasks, score, updated_at)
         VALUES ($1, 1, 95, NOW())
         ON CONFLICT (worker_id) DO UPDATE SET
            failed_tasks = worker_reputation.failed_tasks + 1,
            score = GREATEST(0, worker_reputation.score - 5),
            updated_at = NOW()",
    )
    .bind(worker_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn insert_task_attestation(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task_id: &str,
    worker_id: &str,
    verdict: &str,
    confidence: i32,
    details: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO task_attestations (task_id, worker_id, verdict, confidence, details)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(task_id)
    .bind(worker_id)
    .bind(verdict)
    .bind(confidence)
    .bind(details)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn checksum_attestation_details(result_ref: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(result_ref.as_bytes());
    format!(
        "result_ref_sha1={:x};result_ref={}",
        hasher.finalize(),
        result_ref
    )
}

fn rotate_general_compute_attempt(task: &Task) -> Result<Option<Vec<u8>>> {
    if task.runtime.as_deref() != Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION) {
        return Ok(task.general_compute_manifest_json.clone());
    }
    let Some(manifest) = task.general_compute_manifest_json.as_deref() else {
        anyhow::bail!("general-compute task is missing its request manifest");
    };
    let mut request: GeneralComputeRequest = serde_json::from_slice(manifest)
        .map_err(|_| anyhow::anyhow!("general-compute request manifest is malformed"))?;
    request.attempt_id = uuid::Uuid::new_v4().to_string();
    request.request_digest = request.canonical_request_digest();
    Ok(Some(serde_json::to_vec(&request)?))
}

fn rotate_managed_gpu_attempt(task: &Task) -> Result<Option<Vec<u8>>> {
    if task.runtime.as_deref().map(str::trim) != Some(MANAGED_GPU_RUNTIME_VERSION) {
        return Ok(task.managed_gpu_manifest_json.clone());
    }
    let Some(manifest) = task.managed_gpu_manifest_json.as_deref() else {
        anyhow::bail!("managed GPU task is missing its request manifest");
    };
    let mut request: ManagedGpuRequest = serde_json::from_slice(manifest)
        .map_err(|_| anyhow::anyhow!("managed GPU request manifest is malformed"))?;
    request.attempt_id = uuid::Uuid::new_v4().to_string();
    request.request_digest = request.canonical_request_digest();
    request
        .validate()
        .map_err(|error| anyhow::anyhow!("rotated managed GPU request is invalid: {error:?}"))?;
    Ok(Some(serde_json::to_vec(&request)?))
}

fn canonical_managed_gpu_result_bytes_equal(persisted: &[u8], expected_canonical: &[u8]) -> bool {
    let Ok(parsed) = serde_json::from_slice::<ManagedGpuResult>(persisted) else {
        return false;
    };
    match serde_json::to_vec(&parsed) {
        Ok(canonical) => canonical == expected_canonical,
        Err(_) => false,
    }
}

async fn insert_task_attestation_pool(
    pool: &PgPool,
    task_id: &str,
    worker_id: &str,
    verdict: &str,
    confidence: i32,
    details: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO task_attestations (task_id, worker_id, verdict, confidence, details)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(task_id)
    .bind(worker_id)
    .bind(verdict)
    .bind(confidence)
    .bind(details)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::type_complexity)]
mod tests {
    use super::*;
    use crate::dispatcher::{managed_consensus_binding, managed_consensus_binding_for_assignment};
    use general_compute_runtime::{
        canonical_artifact_root,
        managed_gpu::{
            ManagedGpuBackendRegistration, ManagedGpuCapability, ManagedGpuEvidence,
            ManagedGpuEvidenceLevel, ManagedGpuLimits, ManagedGpuRequest, ManagedGpuRequirement,
            ManagedGpuResult, ManagedGpuStatus, ManagedGpuUsage, MANAGED_GPU_BILLING_VERSION,
            MANAGED_GPU_COST_MODEL_VERSION, MANAGED_GPU_OPERATION_REGISTRY_VERSION,
            MANAGED_GPU_REQUEST_PROTOCOL_VERSION, MANAGED_GPU_RESULT_PROTOCOL_VERSION,
            MANAGED_GPU_RUNTIME_VERSION, MANAGED_GPU_SEMANTICS_MANIFEST_SHA256,
            MANAGED_GPU_SETTLEMENT_BASIS,
        },
        ArtifactManifest, ArtifactRole, DeterminismPolicy, EvidenceEnvelope, ExecutionPolicy,
        GeneralComputeRequest, GeneralComputeResult, ResultStatus,
        TrustedWorkerCapabilityRegistration, UsageClaim, WorkerCapabilities,
        GENERAL_COMPUTE_RUNTIME_VERSION,
    };
    use hivemind_database::postgres::IsolatedTestPool;
    use hivemind_managed_consensus::ConsensusObservation;

    include!("hcode_artifact_tests.rs");

    // Ledger row shape: (kind, payer_user, provider_worker_id, provider_user, amount_cpt, status)
    type LedgerRow = (String, String, Option<String>, Option<String>, i64, String);

    #[test]
    fn hcode_tutorial_budget_and_fee_match_the_settlement_policy() {
        assert_eq!(
            managed_v1_total_budget_hold(1_000, 3).unwrap(),
            (303, 909, 90, 999)
        );
        let usage = 25 * 3;
        let fee = managed_v1_fee(usage).unwrap();
        assert_eq!((usage, fee, usage + fee), (75, 7, 82));
    }

    #[test]
    fn escalated_attempt_deadline_extends_once_and_stops_at_twice_the_timeout() {
        let created = DateTime::parse_from_rfc3339("2026-10-21T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let timeout = chrono::Duration::seconds(120);

        // The first escalation adds one timeout, which reaches twice the timeout.
        assert_eq!(
            escalated_attempt_deadline(created, created + timeout, timeout),
            Some(created + timeout + timeout)
        );
        // The cap also applies when the deadline is only partly through its window.
        assert_eq!(
            escalated_attempt_deadline(
                created,
                created + timeout + chrono::Duration::seconds(60),
                timeout
            ),
            Some(created + timeout + timeout)
        );
        // Once the cap is reached, a further escalation has no window to extend into.
        assert_eq!(
            escalated_attempt_deadline(created, created + timeout + timeout, timeout),
            None
        );
    }

    #[test]
    fn managed_v1_settlement_plan_accepts_only_dispatched_replicas() {
        let evidence = |replica_id: &str| ManagedV1ReplicaEvidence {
            replica_id: replica_id.into(),
            worker_id: format!("worker-{replica_id}"),
            provider_user: Some(format!("owner-{replica_id}")),
            usage_units: 0,
            result_digest: None,
            result_status: None,
            valid: true,
            rejection_reason: None,
        };

        // Two replicas were dispatched out of a worst-case three. The plan keeps the
        // full hold and refunds all of it, since neither replica used usage.
        let plan = plan_managed_v1_settlement(
            30,
            3,
            "quorum_reached",
            None,
            &[evidence("replica-1"), evidence("replica-2")],
            MANAGED_CONSENSUS_V1_COST_MODEL_VERSION,
        )
        .unwrap();
        assert_eq!(plan.payouts.len(), 2);
        assert_eq!(plan.charged_amount_cpt, 0);
        assert_eq!(plan.refund_cpt, plan.held_total_cpt);

        assert!(plan_managed_v1_settlement(
            30,
            3,
            "no_quorum",
            None,
            &[],
            MANAGED_CONSENSUS_V1_COST_MODEL_VERSION,
        )
        .is_err());
        assert!(plan_managed_v1_settlement(
            30,
            3,
            "no_quorum",
            None,
            &[
                evidence("replica-1"),
                evidence("replica-2"),
                evidence("replica-3"),
                evidence("replica-4"),
            ],
            MANAGED_CONSENSUS_V1_COST_MODEL_VERSION,
        )
        .is_err());
    }

    #[test]
    fn managed_v1_total_budget_uses_equal_replica_allowances_and_fee() {
        assert_eq!(
            managed_v1_total_budget_hold(100, 3).unwrap(),
            (30, 90, 9, 99)
        );
        assert_eq!(managed_v1_worst_case_hold(100, 3).unwrap(), (300, 30, 330));
        assert!(managed_v1_total_budget_hold(2, 3).is_err());
        assert!(managed_v1_total_budget_hold(i64::MAX, 3).is_ok());
        assert!(managed_v1_fee(i64::MAX).is_ok());
        assert!(validate_managed_v1_hold_budget_values(
            100,
            0,
            30,
            99,
            MANAGED_CONSENSUS_V1_BILLING_VERSION,
        )
        .is_ok());
        assert!(validate_managed_v1_hold_budget_values(
            100,
            0,
            100,
            330,
            MANAGED_CONSENSUS_V1_BILLING_VERSION,
        )
        .is_err());
        assert!(validate_managed_v1_hold_budget_values(
            100,
            0,
            100,
            330,
            MANAGED_CONSENSUS_V1_LEGACY_BILLING_VERSION,
        )
        .is_ok());
        assert!(validate_managed_v1_hold_budget_values(
            50,
            0,
            100,
            330,
            MANAGED_CONSENSUS_V1_LEGACY_BILLING_VERSION,
        )
        .is_err());
    }

    async fn pool(test_name: &str) -> Option<(PgPool, IsolatedTestPool)> {
        let fixture = hivemind_database::postgres::create_isolated_test_pool(test_name)
            .await
            .ok()?;
        if hivemind_database::postgres::run_migrations(&fixture.pool)
            .await
            .is_err()
        {
            fixture.cleanup().await.ok();
            return None;
        }
        Some((fixture.pool.clone(), fixture))
    }

    #[tokio::test]
    async fn task_repository_pool_uses_isolated_schema() {
        let (p, fixture) = match pool("task_repository_pool_uses_isolated_schema").await {
            Some(parts) => parts,
            None => return,
        };

        let schema: String = sqlx::query_scalar("SELECT current_schema()")
            .fetch_one(&p)
            .await
            .unwrap();

        assert!(
            schema.starts_with("hm_test_"),
            "task repository DB tests must use an isolated schema, got {schema}"
        );
        fixture.cleanup().await.ok();
    }

    async fn plain_task(repo: &TaskRepository, status: &str) -> String {
        let owner = format!("plain-owner-{}", Uuid::new_v4());
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)")
            .bind(&owner)
            .execute(&repo.pool)
            .await
            .unwrap();
        let task_id = format!("plain-task-{}", Uuid::new_v4());
        sqlx::query("INSERT INTO tasks (task_id, owner, status) VALUES ($1, $2, $3)")
            .bind(&task_id)
            .bind(&owner)
            .bind(status)
            .execute(&repo.pool)
            .await
            .unwrap();
        task_id
    }

    /// Cancelling and failing move only live tasks. A task that already ended keeps its
    /// final state, and a repeated request is refused instead of rewriting history.
    #[tokio::test]
    async fn cancel_and_fail_move_only_live_tasks_to_a_final_state() {
        let (pool, fixture) = match pool("cancel_and_fail_move_only_live_tasks").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(pool);

        for live in ["PENDING", "QUEUED", "ASSIGNED", "RUNNING"] {
            let cancelled_id = plain_task(&repo, live).await;
            let cancelled = repo.cancel(&cancelled_id).await.unwrap();
            assert_eq!(cancelled.status, TaskStatus::Cancelled, "{live}");
            assert!(cancelled.completed_at.is_some(), "{live}");
            assert!(
                repo.cancel(&cancelled_id).await.is_err(),
                "cancelling twice, {live}"
            );
            assert!(
                repo.fail(&cancelled_id, "late").await.is_err(),
                "failing a cancelled task"
            );

            let failed_id = plain_task(&repo, live).await;
            let failed = repo.fail(&failed_id, "worker lost").await.unwrap();
            assert_eq!(failed.status, TaskStatus::Failed, "{live}");
            assert_eq!(failed.status_message.as_deref(), Some("worker lost"));
            assert!(failed.completed_at.is_some(), "{live}");
            assert!(
                repo.cancel(&failed_id).await.is_err(),
                "cancelling a failed task"
            );
        }

        for done in ["COMPLETED", "FAILED", "CANCELLED"] {
            let id = plain_task(&repo, done).await;
            assert!(repo.cancel(&id).await.is_err(), "cancel {done}");
            assert!(repo.fail(&id, "again").await.is_err(), "fail {done}");
            let status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1")
                .bind(&id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
            assert_eq!(status, done, "a finished task keeps its state");
        }

        assert!(repo.cancel("no-such-task").await.is_err());
        assert!(repo.fail("no-such-task", "x").await.is_err());
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn retiring_v0_cancels_only_nonterminal_tasks_without_creating_v1_holds() {
        let (pool, fixture) = match pool("retiring_v0_cancels_only_nonterminal_tasks").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(pool);
        let suffix = Uuid::new_v4();
        let owner = format!("retired-v0-owner-{suffix}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();

        let cases = [
            ("pending", TaskStatus::Pending),
            ("queued", TaskStatus::Queued),
            ("assigned", TaskStatus::Assigned),
            ("running", TaskStatus::Running),
            ("completed", TaskStatus::Completed),
            ("cancelled", TaskStatus::Cancelled),
        ];
        let mut task_ids = Vec::with_capacity(cases.len());
        for (name, status) in cases {
            let task_id = format!("retired-v0-{name}-{suffix}");
            let mut task = make_task(&task_id, &owner);
            task.runtime = Some("managed-function-v0".into());
            task.status = status;
            task.status_message = Some(format!("historic-{name}"));
            repo.create(&task).await.unwrap();
            task_ids.push(task_id);
        }

        let retired = repo
            .retire_nonterminal_managed_function_v0_tasks()
            .await
            .unwrap();
        let mut retired_ids: Vec<_> = retired.into_iter().map(|task| task.task_id).collect();
        retired_ids.sort();
        let mut expected_ids: Vec<_> = task_ids[..4].to_vec();
        expected_ids.sort();
        assert_eq!(retired_ids, expected_ids);

        for task_id in &task_ids[..4] {
            let task = repo.find_by_task_id(task_id).await.unwrap().unwrap();
            assert_eq!(task.status, TaskStatus::Cancelled);
            assert_eq!(
                task.status_message.as_deref(),
                Some(MANAGED_FUNCTION_V0_RETIREMENT_REASON)
            );
        }
        for (task_id, expected_status, expected_message) in [
            (&task_ids[4], TaskStatus::Completed, "historic-completed"),
            (&task_ids[5], TaskStatus::Cancelled, "historic-cancelled"),
        ] {
            let task = repo.find_by_task_id(task_id).await.unwrap().unwrap();
            assert_eq!(task.status, expected_status);
            assert_eq!(task.status_message.as_deref(), Some(expected_message));
        }
        let v1_holds: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_usage_holds WHERE task_id = ANY($1)",
        )
        .bind(&task_ids)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(v1_holds, 0);
        assert!(repo
            .retire_nonterminal_managed_function_v0_tasks()
            .await
            .unwrap()
            .is_empty());

        fixture.cleanup().await.unwrap();
    }

    #[test]
    fn legacy_v0_billable_amount_uses_the_fixed_task_reservation() {
        let mut task = make_task("fixed-reservation-billing-contract", "owner");
        task.runtime = Some("managed-function-v0".into());
        task.max_cpt = 100;

        assert_eq!(billable_amount_cpt(&task), 100);

        task.max_cpt = -1;
        assert_eq!(billable_amount_cpt(&task), 0);
    }

    #[test]
    fn general_compute_settlement_uses_fixed_reservation_and_keeps_usage_unverified() {
        let mut request = GeneralComputeRequest {
            execution_id: "settlement-execution".into(),
            attempt_id: "settlement-attempt".into(),
            idempotency_key: "settlement-idempotency".into(),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "settlement-backend".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let usage = UsageClaim {
            cpu_time_ms: 17,
            wall_time_ms: 23,
            output_bytes: 5,
            ..UsageClaim::default()
        };
        let result = GeneralComputeResult {
            execution_id: request.execution_id.clone(),
            attempt_id: request.attempt_id.clone(),
            idempotency_key: request.idempotency_key.clone(),
            request_digest: request.request_digest.clone(),
            status: ResultStatus::Completed,
            exit_code: Some(0),
            error_code: None,
            stdout: "ok".into(),
            stderr: String::new(),
            output_artifacts: vec![],
            usage: usage.clone(),
            runtime_version: request.runtime_version.clone(),
            backend_id: request.backend_id.clone(),
            guest_image_digest: request.guest_image_digest.clone(),
            input_sha256: general_compute_runtime::canonical_input_digest(b"source", &[]),
            determinism: request.determinism.clone(),
            capability_summary: vec![],
            gpu_selection: None,
            output_manifest_root: canonical_artifact_root(&[]),
            evidence: EvidenceEnvelope::default(),
        };

        let settlement =
            trusted_general_compute_settlement(&request, &result, "settlement-worker", 42)
                .expect("a validated general-compute result should produce a settlement record");

        assert_eq!(settlement.amount_cpt, 42);
        assert_eq!(settlement.basis, "fixed_reservation");
        assert_eq!(settlement.evidence_level, "unverified");
        assert_eq!(settlement.worker_id, "settlement-worker");
        assert_eq!(
            serde_json::from_slice::<UsageClaim>(&settlement.usage_claim_json).unwrap(),
            usage
        );

        let mut forged_request = request.clone();
        forged_request.cost_model_version = "worker-selected-cost".into();
        forged_request.request_digest = forged_request.canonical_request_digest();
        assert!(trusted_general_compute_settlement(
            &forged_request,
            &result,
            "settlement-worker",
            42,
        )
        .is_err());
    }

    #[tokio::test]
    async fn general_compute_completion_persists_nodepool_settlement_provenance() {
        let (p, fixture) = match pool("task_repository_general_compute_settlement").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("settlement-owner-{unique}");
        let worker_id = format!("settlement-worker-{unique}");
        let task_id = format!("settlement-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, &format!("provider-{unique}")).await;

        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "settlement-backend".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let result = GeneralComputeResult {
            execution_id: request.execution_id.clone(),
            attempt_id: request.attempt_id.clone(),
            idempotency_key: request.idempotency_key.clone(),
            request_digest: request.request_digest.clone(),
            status: ResultStatus::Completed,
            exit_code: Some(0),
            error_code: None,
            stdout: "settled".into(),
            stderr: String::new(),
            output_artifacts: vec![],
            usage: UsageClaim {
                cpu_time_ms: 7,
                wall_time_ms: 9,
                ..UsageClaim::default()
            },
            runtime_version: request.runtime_version.clone(),
            backend_id: request.backend_id.clone(),
            guest_image_digest: request.guest_image_digest.clone(),
            input_sha256: general_compute_runtime::canonical_input_digest(b"source", &[]),
            determinism: request.determinism.clone(),
            capability_summary: vec![],
            gpu_selection: None,
            output_manifest_root: canonical_artifact_root(&[]),
            evidence: EvidenceEnvelope::default(),
        };
        let manifest = serde_json::to_vec(&request).unwrap();
        let result_json = serde_json::to_vec(&result).unwrap();

        let mut task = make_task(&task_id, &username);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.max_cpt = 42;
        task.general_compute_manifest_json = Some(manifest.clone());
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.77")
            .await
            .unwrap();

        let completed = repo
            .complete_general_compute_for_worker(
                &task_id,
                &worker_id,
                &manifest,
                &result_json,
                Some("settled"),
            )
            .await
            .unwrap();
        assert!(completed.billing_settled);
        assert_eq!(completed.billed_amount, 42);

        let row: (
            String,
            String,
            String,
            String,
            String,
            String,
            i64,
            String,
            String,
            String,
            Vec<u8>,
        ) = sqlx::query_as(
            "SELECT worker_id, execution_id, attempt_id, idempotency_key,
                        request_digest, billing_version, amount_cpt,
                        cost_model_version, settlement_basis, evidence_level,
                        usage_claim_json
                 FROM general_compute_settlements WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(row.0, worker_id);
        assert_eq!(row.1, request.execution_id);
        assert_eq!(row.2, request.attempt_id);
        assert_eq!(row.3, request.idempotency_key);
        assert_eq!(row.4, request.request_digest);
        assert_eq!(row.5, "billing-v1");
        assert_eq!(row.6, 42);
        assert_eq!(row.7, "cost-v1");
        assert_eq!(row.8, "fixed_reservation");
        assert_eq!(row.9, "unverified");
        assert_eq!(
            serde_json::from_slice::<UsageClaim>(&row.10).unwrap(),
            result.usage
        );

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&row.0)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_failure_persists_typed_result_without_settlement() {
        let (p, fixture) = match pool("task_repository_general_compute_failure").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("failure-owner-{unique}");
        let worker_id = format!("failure-worker-{unique}");
        let task_id = format!("failure-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, &format!("provider-{unique}")).await;

        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "failure-backend".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let result = GeneralComputeResult {
            execution_id: request.execution_id.clone(),
            attempt_id: request.attempt_id.clone(),
            idempotency_key: request.idempotency_key.clone(),
            request_digest: request.request_digest.clone(),
            status: ResultStatus::BackendUnavailable,
            exit_code: None,
            error_code: Some("backend_unavailable".into()),
            stdout: String::new(),
            stderr: "network denied".into(),
            output_artifacts: vec![],
            usage: UsageClaim::default(),
            runtime_version: request.runtime_version.clone(),
            backend_id: request.backend_id.clone(),
            guest_image_digest: request.guest_image_digest.clone(),
            input_sha256: general_compute_runtime::canonical_input_digest(b"source", &[]),
            determinism: request.determinism.clone(),
            capability_summary: vec![],
            gpu_selection: None,
            output_manifest_root: canonical_artifact_root(&[]),
            evidence: EvidenceEnvelope::default(),
        };
        let manifest = serde_json::to_vec(&request).unwrap();
        let result_json = serde_json::to_vec(&result).unwrap();

        let mut task = make_task(&task_id, &username);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.max_cpt = 42;
        task.general_compute_manifest_json = Some(manifest.clone());
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.78")
            .await
            .unwrap();

        let failed = repo
            .fail_general_compute_for_worker(
                &task_id,
                &worker_id,
                &manifest,
                &result_json,
                "backend_unavailable",
            )
            .await
            .unwrap();
        assert_eq!(failed.status, TaskStatus::Failed);
        assert!(!failed.billing_settled);
        let lease_state: String = sqlx::query_scalar(
            "SELECT state FROM general_compute_transfer_leases WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(lease_state, "revoked");

        let persisted: Vec<u8> = sqlx::query_scalar(
            "SELECT result_json FROM general_compute_results WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let persisted_result: GeneralComputeResult = serde_json::from_slice(&persisted).unwrap();
        assert_eq!(persisted_result, result);

        let settlement_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM general_compute_settlements WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(settlement_count, 0);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_cancel_persists_nodepool_typed_result_without_settlement() {
        let (p, fixture) = match pool("task_repository_general_compute_cancel").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("cancel-owner-{unique}");
        let worker_id = format!("cancel-worker-{unique}");
        let task_id = format!("cancel-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, &format!("provider-{unique}")).await;

        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "cancel-backend".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let manifest = serde_json::to_vec(&request).unwrap();

        let mut task = make_task(&task_id, &username);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(manifest);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.79")
            .await
            .unwrap();

        let cancelled = repo.cancel(&task_id).await.unwrap();
        assert_eq!(cancelled.status, TaskStatus::Cancelled);

        let persisted: Vec<u8> = sqlx::query_scalar(
            "SELECT result_json FROM general_compute_results WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let result: GeneralComputeResult = serde_json::from_slice(&persisted).unwrap();
        assert_eq!(result.status, ResultStatus::Cancelled);
        assert_eq!(result.error_code.as_deref(), Some("task_cancelled"));
        assert_eq!(result.execution_id, request.execution_id);
        assert_eq!(result.attempt_id, request.attempt_id);
        assert_eq!(result.request_digest, request.request_digest);
        assert_eq!(
            result.input_sha256,
            general_compute_runtime::canonical_input_digest(b"source", &[])
        );
        assert_eq!(result.output_manifest_root, canonical_artifact_root(&[]));

        let settlement_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM general_compute_settlements WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(settlement_count, 0);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_stale_running_persists_nodepool_typed_timeout_without_settlement() {
        let (p, fixture) = match pool("task_repository_general_compute_stale_timeout").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("timeout-owner-{unique}");
        let worker_id = format!("timeout-worker-{unique}");
        let task_id = format!("timeout-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, &format!("provider-{unique}")).await;

        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "timeout-backend".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let manifest = serde_json::to_vec(&request).unwrap();

        let mut task = make_task(&task_id, &username);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(manifest);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.80")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE tasks
             SET status = 'RUNNING', last_update = NOW() - INTERVAL '121 seconds'
             WHERE task_id = $1",
        )
        .bind(&task_id)
        .execute(&repo.pool)
        .await
        .unwrap();

        assert_eq!(repo.mark_stale_running().await.unwrap(), 1);
        let timed_out = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(timed_out.status, TaskStatus::TimedOut);
        assert_eq!(
            timed_out.status_message.as_deref(),
            Some("Worker heartbeat lost")
        );

        let persisted: Vec<u8> = sqlx::query_scalar(
            "SELECT result_json FROM general_compute_results WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let result: GeneralComputeResult = serde_json::from_slice(&persisted).unwrap();
        assert_eq!(result.status, ResultStatus::TimedOut);
        assert_eq!(result.error_code.as_deref(), Some("worker_heartbeat_lost"));
        assert_eq!(result.execution_id, request.execution_id);
        assert_eq!(result.attempt_id, request.attempt_id);
        assert_eq!(result.request_digest, request.request_digest);
        assert_eq!(
            result.input_sha256,
            general_compute_runtime::canonical_input_digest(b"source", &[])
        );
        assert_eq!(result.output_manifest_root, canonical_artifact_root(&[]));

        let settlement_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM general_compute_settlements WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(settlement_count, 0);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn managed_gpu_stale_running_persists_typed_timeout_without_settlement() {
        let (p, fixture) = match pool("task_repository_managed_gpu_stale_timeout").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let reputation_before = seed_managed_gpu_reputation(&repo.pool, &case.worker_id).await;
        sqlx::query(
            "UPDATE tasks
             SET status = 'RUNNING', last_update = NOW() - INTERVAL '121 seconds'
             WHERE task_id = $1",
        )
        .bind(&case.task_id)
        .execute(&repo.pool)
        .await
        .unwrap();

        assert_eq!(repo.mark_stale_managed_gpu_running().await.unwrap(), 1);
        let timed_out = repo.find_by_task_id(&case.task_id).await.unwrap().unwrap();
        assert_eq!(timed_out.status, TaskStatus::TimedOut);
        assert_eq!(
            timed_out.status_message.as_deref(),
            Some("Worker heartbeat lost")
        );
        let persisted: Vec<u8> =
            sqlx::query_scalar("SELECT result_json FROM managed_gpu_results WHERE task_id = $1")
                .bind(&case.task_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        let result: ManagedGpuResult = serde_json::from_slice(&persisted).unwrap();
        assert_eq!(result.status, ManagedGpuStatus::TimedOut);
        assert_eq!(result.error_code.as_deref(), Some("worker_heartbeat_lost"));
        assert_eq!(result.execution_id, case.request.execution_id);
        assert_eq!(result.attempt_id, case.request.attempt_id);
        assert_eq!(result.idempotency_key, case.request.idempotency_key);
        assert_eq!(result.request_digest, case.request.request_digest);
        assert!(result.output.is_empty());
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_reputation(&repo.pool, &case.worker_id).await,
            reputation_before,
            "Nodepool-owned timeout must not mutate Worker reputation"
        );
        assert_eq!(repo.mark_stale_managed_gpu_running().await.unwrap(), 0);

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn refresh_worker_endpoint_updates_managed_gpu_liveness_timestamp() {
        let (p, fixture) = match pool("task_repository_managed_gpu_heartbeat_refresh").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        sqlx::query(
            "UPDATE tasks
             SET status = 'RUNNING', last_update = NOW() - INTERVAL '121 seconds'
             WHERE task_id = $1",
        )
        .bind(&case.task_id)
        .execute(&repo.pool)
        .await
        .unwrap();

        repo.refresh_worker_endpoint(&case.task_id, &case.worker_id, "10.0.0.99")
            .await
            .unwrap();
        let refreshed = repo.find_by_task_id(&case.task_id).await.unwrap().unwrap();
        assert_eq!(refreshed.worker_ip.as_deref(), Some("10.0.0.99"));
        assert!(
            refreshed.last_update > Utc::now() - chrono::Duration::seconds(5),
            "worker heartbeat must refresh the stale-running timestamp"
        );
        assert_eq!(repo.mark_stale_managed_gpu_running().await.unwrap(), 0);

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn general_compute_fail_for_worker_persists_nodepool_typed_failure_without_settlement() {
        let (p, fixture) = match pool("task_repository_general_compute_nodepool_failure").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("nodepool-fail-owner-{unique}");
        let worker_id = format!("nodepool-fail-worker-{unique}");
        let task_id = format!("nodepool-fail-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, &format!("provider-{unique}")).await;

        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "nodepool-fail-backend".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let manifest = serde_json::to_vec(&request).unwrap();

        let mut task = make_task(&task_id, &username);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(manifest);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.82")
            .await
            .unwrap();

        let reason = "Max redispatch attempts exceeded";
        let failed = repo
            .fail_for_worker(&task_id, &worker_id, reason)
            .await
            .unwrap();
        assert_eq!(failed.status, TaskStatus::Failed);
        assert_eq!(failed.status_message.as_deref(), Some(reason));
        let lease_state: String = sqlx::query_scalar(
            "SELECT state FROM general_compute_transfer_leases WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(lease_state, "revoked");

        let persisted: Vec<u8> = sqlx::query_scalar(
            "SELECT result_json FROM general_compute_results WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let result: GeneralComputeResult = serde_json::from_slice(&persisted).unwrap();
        assert_eq!(result.status, ResultStatus::Failed);
        assert_eq!(result.error_code.as_deref(), Some("nodepool_task_failed"));
        assert_eq!(result.stderr, reason);
        assert_eq!(result.execution_id, request.execution_id);
        assert_eq!(result.attempt_id, request.attempt_id);
        assert_eq!(result.request_digest, request.request_digest);
        assert_eq!(
            result.input_sha256,
            general_compute_runtime::canonical_input_digest(b"source", &[])
        );
        assert_eq!(result.output_manifest_root, canonical_artifact_root(&[]));

        let settlement_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM general_compute_settlements WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(settlement_count, 0);

        let reputation: (i64, i32) = sqlx::query_as(
            "SELECT failed_tasks, score FROM worker_reputation WHERE worker_id = $1",
        )
        .bind(&worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(reputation, (1, 95));
        let attestation_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_attestations
             WHERE task_id = $1 AND worker_id = $2 AND verdict = 'rejected'",
        )
        .bind(&task_id)
        .bind(&worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(attestation_count, 1);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_fail_persists_nodepool_typed_failure_without_settlement() {
        let (p, fixture) = match pool("task_repository_general_compute_fail").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("generic-fail-owner-{unique}");
        let task_id = format!("generic-fail-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();

        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "generic-fail-backend".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let manifest = serde_json::to_vec(&request).unwrap();

        let mut task = make_task(&task_id, &username);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(manifest);
        repo.create(&task).await.unwrap();

        let reason = "Nodepool rejected the task";
        let failed = repo.fail(&task_id, reason).await.unwrap();
        assert_eq!(failed.status, TaskStatus::Failed);
        assert_eq!(failed.status_message.as_deref(), Some(reason));

        let persisted: (String, Vec<u8>) = sqlx::query_as(
            "SELECT worker_id, result_json FROM general_compute_results WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(persisted.0, "nodepool");
        let result: GeneralComputeResult = serde_json::from_slice(&persisted.1).unwrap();
        assert_eq!(result.status, ResultStatus::Failed);
        assert_eq!(result.error_code.as_deref(), Some("nodepool_task_failed"));
        assert_eq!(result.stderr, reason);
        assert_eq!(result.execution_id, request.execution_id);
        assert_eq!(result.attempt_id, request.attempt_id);
        assert_eq!(result.request_digest, request.request_digest);
        assert_eq!(
            result.input_sha256,
            general_compute_runtime::canonical_input_digest(b"source", &[])
        );
        assert_eq!(result.output_manifest_root, canonical_artifact_root(&[]));

        let settlement_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM general_compute_settlements WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(settlement_count, 0);

        cleanup_task_case(&repo.pool, &task_id, &username, None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_fail_does_not_overwrite_completed_task() {
        let (p, fixture) = match pool("task_repository_fail_completed_guard").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("fail-guard-owner-{unique}");
        let task_id = format!("fail-guard-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();

        let mut task = make_task(&task_id, &username);
        task.max_cpt = 0;
        repo.create(&task).await.unwrap();
        let completed = repo.complete(&task_id, None, Some("done")).await.unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);

        let late_fail = repo.fail(&task_id, "late failure").await;
        assert!(late_fail.is_err());
        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Completed);
        assert_eq!(stored.output.as_deref(), Some("done"));

        cleanup_task_case(&repo.pool, &task_id, &username, None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn create_rejects_retired_v1_names_before_persistence() {
        let (p, fixture) = match pool("task_repository_retired_v1_names").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        for (runtime, replacement) in [
            ("managed-function-v1", "hcode"),
            ("managed-function-gpu-v1", "hcode-gpu"),
        ] {
            let mut task = make_task("retired-runtime", "unused-owner");
            task.runtime = Some(format!(" {runtime} "));
            let error = repo.create(&task).await.unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{runtime} has been retired; use {replacement}")
            );
            assert!(repo.find_by_task_id(&task.task_id).await.unwrap().is_none());
        }
        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn test_create_and_find_task() {
        let (p, fixture) = match pool("task_repository_create_and_find_task").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);

        let task = Task {
            id: uuid::Uuid::new_v4(),
            task_id: "example-task-create-1".into(),
            owner: "example-user".into(),
            worker_id: None,
            worker_ip: None,
            status: TaskStatus::Pending,
            status_message: Some("test task".into()),
            output: None,
            result_torrent: None,
            torrent_source: Some("example-btih".into()),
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
            req_cpu_score: 100,
            req_gpu_score: 0,
            req_memory_gb: 8,
            req_gpu_memory_gb: 0,
            req_storage_gb: 10,
            host_count: 1,
            max_cpt: 1000,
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
            created_at: Utc::now(),
            last_update: Utc::now(),
            completed_at: None,
        };

        let created = repo.create(&task).await.unwrap();
        assert_eq!(created.task_id, "example-task-create-1");
        assert_eq!(created.status, TaskStatus::Pending);
        assert_eq!(created.req_storage_gb, 10);

        let found = repo.find_by_task_id("example-task-create-1").await.unwrap();
        assert!(found.is_some());

        sqlx::query("DELETE FROM tasks WHERE task_id = 'example-task-create-1'")
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_inline_artifacts_are_persisted_as_a_verified_source() {
        let (p, fixture) = match pool("task_repository_general_compute_artifact_source").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("general-compute-artifact-source-{unique}");
        let bytes = b"trusted source bytes".to_vec();
        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json("source", ArtifactRole::Source, &bytes),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();

        let mut task = make_task(&task_id, "artifact-source-owner");
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.torrent_source = None;
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();

        let stored = repo
            .general_compute_artifact_bytes(
                &task_id,
                "source",
                &request.source_artifact.sha256,
                request.source_artifact.size_bytes,
            )
            .await
            .unwrap();
        assert_eq!(stored, Some(bytes.clone()));

        let tampered = vec![b'x'; request.source_artifact.size_bytes as usize];
        sqlx::query(
            "UPDATE general_compute_artifact_sources
             SET content = $1
             WHERE task_id = $2 AND artifact_id = $3",
        )
        .bind(&tampered)
        .bind(&task_id)
        .bind("source")
        .execute(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            repo.general_compute_artifact_bytes(
                &task_id,
                "source",
                &request.source_artifact.sha256,
                request.source_artifact.size_bytes,
            )
            .await
            .unwrap(),
            None,
            "content must be rehashed before it becomes a trusted source"
        );

        sqlx::query(
            "UPDATE general_compute_artifact_sources
             SET sha256 = $1, content = $2
             WHERE task_id = $3 AND artifact_id = 'source'",
        )
        .bind(general_compute_runtime::sha256_digest(b"different bytes"))
        .bind(&bytes)
        .bind(&task_id)
        .execute(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            repo.general_compute_artifact_bytes(
                &task_id,
                "source",
                &request.source_artifact.sha256,
                request.source_artifact.size_bytes,
            )
            .await
            .unwrap(),
            None,
            "a drifted source row must not be mistaken for a missing row"
        );

        sqlx::query("DELETE FROM general_compute_artifact_sources WHERE task_id = $1")
            .bind(&task_id)
            .execute(&repo.pool)
            .await
            .unwrap();
        let restored = repo
            .general_compute_artifact_bytes(
                &task_id,
                "source",
                &request.source_artifact.sha256,
                request.source_artifact.size_bytes,
            )
            .await
            .unwrap();
        assert_eq!(restored, Some(bytes));

        cleanup_task_case(&repo.pool, &task_id, "artifact-source-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_assignment_creates_and_rotates_transfer_lease() {
        let (p, fixture) = match pool("task_repository_general_compute_transfer_lease").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("general-compute-transfer-lease-{unique}");
        let bytes = b"trusted transfer source";
        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json("source", ArtifactRole::Source, bytes),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();

        let mut task = make_task(&task_id, "transfer-lease-owner");
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.torrent_source = None;
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();

        repo.assign_to_worker(&task_id, "worker-a", "10.0.0.41")
            .await
            .unwrap();
        let first = repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .expect("assignment must create an active transfer lease");
        assert_eq!(first.worker_id, "worker-a");
        assert_eq!(first.execution_id, request.execution_id);
        assert_eq!(first.attempt_id, request.attempt_id);
        assert_eq!(first.generation, 1);
        assert_eq!(first.state, "active");

        repo.reset_to_pending_for_worker(&task_id, "worker-a")
            .await
            .unwrap();
        assert!(repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .is_none());

        repo.assign_to_worker(&task_id, "worker-b", "10.0.0.42")
            .await
            .unwrap();
        let second = repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .expect("reassignment must create a replacement lease");
        assert_eq!(second.worker_id, "worker-b");
        assert_eq!(second.generation, 2);
        assert_ne!(second.attempt_id, first.attempt_id);

        let revoked_state: String = sqlx::query_scalar(
            "SELECT state FROM general_compute_transfer_leases
             WHERE task_id = $1 AND generation = $2",
        )
        .bind(&task_id)
        .bind(first.generation)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(revoked_state, "revoked");

        cleanup_task_case(&repo.pool, &task_id, "transfer-lease-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_chunk_sources_are_idempotent_and_conflict_safe() {
        let (p, fixture) = match pool("task_repository_general_compute_chunk_source").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("general-compute-chunk-source-{unique}");
        let mut task = make_task(&task_id, "chunk-source-owner");
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.torrent_source = None;
        let bytes = b"abcd";
        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json("source", ArtifactRole::Source, bytes),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.source_artifact.chunks = vec![general_compute_runtime::ArtifactChunk {
            offset: 0,
            size_bytes: bytes.len() as u64,
            sha256: general_compute_runtime::sha256_digest(bytes),
        }];
        request.source_artifact.inline_bytes = None;
        request.request_digest = request.canonical_request_digest();
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();

        let digest = general_compute_runtime::sha256_digest(bytes);
        repo.put_general_compute_artifact_chunk(
            &task_id,
            "source",
            0,
            bytes.len() as u64,
            &digest,
            bytes,
        )
        .await
        .unwrap();
        repo.put_general_compute_artifact_chunk(
            &task_id,
            "source",
            0,
            bytes.len() as u64,
            &digest,
            bytes,
        )
        .await
        .unwrap();
        assert_eq!(
            repo.general_compute_artifact_chunks(&task_id, "source")
                .await
                .unwrap()
                .len(),
            1
        );

        let conflict = repo
            .put_general_compute_artifact_chunk(
                &task_id,
                "source",
                0,
                bytes.len() as u64,
                &general_compute_runtime::sha256_digest(b"wxyz"),
                b"wxyz",
            )
            .await;
        assert!(conflict.is_err());

        cleanup_task_case(&repo.pool, &task_id, "chunk-source-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_chunk_and_completion_state_are_atomic() {
        let (p, fixture) = match pool("task_repository_general_compute_chunk_atomicity").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("general-compute-chunk-atomicity-{unique}");
        let bytes = b"atomic chunk";
        let request = chunked_general_compute_request(&unique, bytes);
        let task = task_for_general_compute_request(&task_id, "chunk-atomicity-owner", &request);
        repo.create(&task).await.unwrap();

        sqlx::query(
            "ALTER TABLE general_compute_artifacts
             ADD CONSTRAINT reject_complete_for_atomicity_test CHECK (complete = false)",
        )
        .execute(&repo.pool)
        .await
        .unwrap();

        let chunk = &request.source_artifact.chunks[0];
        repo.put_general_compute_artifact_chunk(
            &task_id,
            "source",
            chunk.offset,
            chunk.size_bytes,
            &chunk.sha256,
            bytes,
        )
        .await
        .expect_err("completion-state failure must abort the chunk write");

        let stored_chunks: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM general_compute_artifact_chunks
             WHERE task_id = $1 AND artifact_id = 'source'",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            stored_chunks, 0,
            "chunk and completion state must commit atomically"
        );

        cleanup_task_case(&repo.pool, &task_id, "chunk-atomicity-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_chunk_source_rejects_an_unbound_manifest_coordinate() {
        let (p, fixture) = match pool("task_repository_general_compute_chunk_binding").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("general-compute-chunk-binding-{unique}");
        let mut task = make_task(&task_id, "chunk-binding-owner");
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.torrent_source = None;
        let bytes = b"abcd";
        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest {
                artifact_id: "source".into(),
                role: ArtifactRole::Source,
                size_bytes: bytes.len() as u64,
                mime_type: "text/plain".into(),
                sha256: general_compute_runtime::sha256_digest(bytes),
                chunks: vec![general_compute_runtime::ArtifactChunk {
                    offset: 0,
                    size_bytes: bytes.len() as u64,
                    sha256: general_compute_runtime::sha256_digest(bytes),
                }],
                inline_bytes: None,
            },
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();

        let error = repo
            .put_general_compute_artifact_chunk(
                &task_id,
                "not-in-manifest",
                0,
                bytes.len() as u64,
                &general_compute_runtime::sha256_digest(bytes),
                bytes,
            )
            .await
            .expect_err("chunk coordinates must be bound to the persisted manifest");
        assert!(error.to_string().contains("manifest"));

        cleanup_task_case(&repo.pool, &task_id, "chunk-binding-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_chunk_source_survives_attempt_rotation() {
        let (p, fixture) = match pool("task_repository_general_compute_chunk_retry").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("general-compute-chunk-retry-{unique}");
        let bytes = b"retryable source";
        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest {
                artifact_id: "source".into(),
                role: ArtifactRole::Source,
                size_bytes: bytes.len() as u64,
                mime_type: "text/plain".into(),
                sha256: general_compute_runtime::sha256_digest(bytes),
                chunks: vec![general_compute_runtime::ArtifactChunk {
                    offset: 0,
                    size_bytes: bytes.len() as u64,
                    sha256: general_compute_runtime::sha256_digest(bytes),
                }],
                inline_bytes: None,
            },
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let mut task = make_task(&task_id, "chunk-retry-owner");
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.torrent_source = None;
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();
        let digest = general_compute_runtime::sha256_digest(bytes);
        repo.put_general_compute_artifact_chunk(
            &task_id,
            "source",
            0,
            bytes.len() as u64,
            &digest,
            bytes,
        )
        .await
        .unwrap();
        let worker_id = "chunk-retry-worker";
        insert_worker(&repo.pool, worker_id, "chunk-retry-provider").await;
        repo.assign_to_worker(&task_id, worker_id, "10.0.0.70")
            .await
            .unwrap();
        let reset = repo
            .reset_to_pending_for_worker(&task_id, worker_id)
            .await
            .unwrap();
        let rotated: GeneralComputeRequest =
            serde_json::from_slice(reset.general_compute_manifest_json.as_deref().unwrap())
                .unwrap();
        assert_ne!(rotated.attempt_id, request.attempt_id);
        assert_eq!(
            rotated.source_artifact.sha256,
            request.source_artifact.sha256
        );
        assert_eq!(
            repo.general_compute_artifact_bytes(
                &task_id,
                "source",
                &rotated.source_artifact.sha256,
                rotated.source_artifact.size_bytes,
            )
            .await
            .unwrap(),
            Some(bytes.to_vec())
        );

        cleanup_task_case(&repo.pool, &task_id, "chunk-retry-owner", Some(worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_artifact_lifecycle_persists_identity_completeness_and_expiry() {
        let (p, fixture) = match pool("task_repository_general_compute_artifact_lifecycle").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("general-compute-artifact-lifecycle-{unique}");
        let bytes = b"durable lifecycle";
        let digest = general_compute_runtime::sha256_digest(bytes);
        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest {
                artifact_id: "source".into(),
                role: ArtifactRole::Source,
                size_bytes: bytes.len() as u64,
                mime_type: "text/plain".into(),
                sha256: digest.clone(),
                chunks: vec![general_compute_runtime::ArtifactChunk {
                    offset: 0,
                    size_bytes: bytes.len() as u64,
                    sha256: digest.clone(),
                }],
                inline_bytes: None,
            },
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let mut task = make_task(&task_id, "artifact-lifecycle-owner");
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.torrent_source = None;
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();

        let pending = repo
            .general_compute_artifact_state(&task_id, "source")
            .await
            .unwrap()
            .expect("task creation must persist immutable artifact identity");
        assert_eq!(pending.sha256, digest);
        assert_eq!(pending.size_bytes, bytes.len() as u64);
        assert_eq!(pending.availability_status, "pending");
        assert!(!pending.complete);

        repo.put_general_compute_artifact_chunk(
            &task_id,
            "source",
            0,
            bytes.len() as u64,
            &general_compute_runtime::sha256_digest(bytes),
            bytes,
        )
        .await
        .unwrap();

        let ready = repo
            .general_compute_artifact_state(&task_id, "source")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready.availability_status, "available");
        assert!(ready.complete);
        assert_eq!(
            repo.general_compute_artifact_bytes(
                &task_id,
                "source",
                &ready.sha256,
                ready.size_bytes
            )
            .await
            .unwrap(),
            Some(bytes.to_vec())
        );

        sqlx::query(
            "UPDATE general_compute_artifacts
             SET expires_at = NOW() - INTERVAL '1 second'
             WHERE task_id = $1 AND artifact_id = 'source'",
        )
        .bind(&task_id)
        .execute(&repo.pool)
        .await
        .unwrap();
        let expired = repo
            .general_compute_artifact_state(&task_id, "source")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(expired.availability_status, "expired");
        assert!(!expired.complete);
        assert_eq!(
            repo.general_compute_artifact_bytes(
                &task_id,
                "source",
                &expired.sha256,
                expired.size_bytes,
            )
            .await
            .unwrap(),
            None,
            "expired bytes must not be a trusted scheduler source"
        );
        let rejected = repo
            .put_general_compute_artifact_chunk(
                &task_id,
                "source",
                0,
                bytes.len() as u64,
                &general_compute_runtime::sha256_digest(bytes),
                bytes,
            )
            .await
            .expect_err("expired artifacts must reject new source uploads");
        assert!(rejected.to_string().contains("expired"));

        cleanup_task_case(&repo.pool, &task_id, "artifact-lifecycle-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_artifact_coordinates_are_checked_against_immutable_identity() {
        let (p, fixture) = match pool("task_repository_general_compute_artifact_coordinates").await
        {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("general-compute-artifact-coordinates-{unique}");
        let bytes = b"coordinate binding";
        let digest = general_compute_runtime::sha256_digest(bytes);
        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest {
                artifact_id: "source".into(),
                role: ArtifactRole::Source,
                size_bytes: bytes.len() as u64,
                mime_type: "text/plain".into(),
                sha256: digest.clone(),
                chunks: vec![general_compute_runtime::ArtifactChunk {
                    offset: 0,
                    size_bytes: bytes.len() as u64,
                    sha256: digest.clone(),
                }],
                inline_bytes: None,
            },
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let mut task = make_task(&task_id, "artifact-coordinate-owner");
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.torrent_source = None;
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();

        assert!(repo
            .general_compute_artifact_coordinates_match(
                &task_id,
                "source",
                request.source_artifact.size_bytes,
                &request.source_artifact.sha256,
                &request.source_artifact.chunks,
            )
            .await
            .unwrap());
        let mut changed = request.source_artifact.chunks.clone();
        changed[0].sha256 = general_compute_runtime::sha256_digest(b"different");
        assert!(!repo
            .general_compute_artifact_coordinates_match(
                &task_id,
                "source",
                request.source_artifact.size_bytes,
                &request.source_artifact.sha256,
                &changed,
            )
            .await
            .unwrap());

        cleanup_task_case(&repo.pool, &task_id, "artifact-coordinate-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn legacy_general_compute_source_backfill_preserves_verified_existing_bytes() {
        let (p, fixture) = match pool("task_repository_general_compute_artifact_backfill").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("general-compute-artifact-backfill-{unique}");
        let bytes = b"legacy trusted source".to_vec();
        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json("source", ArtifactRole::Source, &bytes),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let mut task = make_task(&task_id, "artifact-backfill-owner");
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.torrent_source = None;
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();
        sqlx::query("DELETE FROM general_compute_artifact_manifest_chunks WHERE task_id = $1")
            .bind(&task_id)
            .execute(&repo.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM general_compute_artifacts WHERE task_id = $1")
            .bind(&task_id)
            .execute(&repo.pool)
            .await
            .unwrap();

        assert!(repo
            .general_compute_artifact_coordinates_match(
                &task_id,
                "source",
                request.source_artifact.size_bytes,
                &request.source_artifact.sha256,
                &request.source_artifact.chunks,
            )
            .await
            .unwrap());
        assert_eq!(
            repo.general_compute_artifact_bytes(
                &task_id,
                "source",
                &request.source_artifact.sha256,
                request.source_artifact.size_bytes,
            )
            .await
            .unwrap(),
            Some(bytes)
        );

        cleanup_task_case(&repo.pool, &task_id, "artifact-backfill-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn managed_gpu_assignment_binds_exact_device_across_registration_changes() {
        let (p, fixture) = match pool("task_repository_managed_gpu_binding").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let original_registration = managed_gpu_registration(&case.request, &case.capability);
        let binding = repo
            .managed_gpu_attempt_binding(&case.task_id, &case.worker_id, 1)
            .await
            .unwrap()
            .expect("assignment must persist an immutable GPU binding");
        assert_eq!(binding.selected_gpu, case.capability);
        assert_eq!(
            binding.capability_snapshot_json,
            serde_json::to_string(&original_registration).unwrap()
        );

        let changed_capability = ManagedGpuCapability::new(
            "cuda-test-mutated-0",
            case.request.gpu_requirement.compute_capability.clone(),
            case.request.gpu_requirement.runtime_version.clone(),
            case.request.gpu_requirement.driver_abi.clone(),
            16 * 1024 * 1024 * 1024,
            32,
            case.request.guest_image_digest.clone(),
            1,
            "GPU-fedcba9876543210",
        )
        .unwrap();
        let changed_registration = managed_gpu_registration(&case.request, &changed_capability);
        sqlx::query(
            "UPDATE worker_nodes
             SET general_compute_capabilities_json = $1
             WHERE worker_id = $2",
        )
        .bind(serde_json::to_string(&changed_registration).unwrap())
        .bind(&case.worker_id)
        .execute(&repo.pool)
        .await
        .unwrap();

        let unchanged = repo
            .managed_gpu_attempt_binding(&case.task_id, &case.worker_id, 1)
            .await
            .unwrap()
            .expect("the immutable GPU binding must survive registration updates");
        assert_eq!(unchanged, binding);

        let result = managed_gpu_result(
            &case.request,
            &case.capability,
            ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        let completed = repo
            .complete_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &serde_json::to_vec(&result).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);
        assert!(completed.billing_settled);

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_success_settles_once_and_replays_exactly() {
        let (p, fixture) = match pool("task_repository_managed_gpu_success").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let result = managed_gpu_result(
            &case.request,
            &case.capability,
            ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        let result_json = serde_json::to_vec(&result).unwrap();

        let completed = repo
            .complete_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &result_json,
            )
            .await
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);
        assert!(completed.billing_settled);
        assert_eq!(completed.billed_amount, case.request.reservation_cpt as i64);
        assert_eq!(completed.output.as_deref(), Some("[[4,6]]"));
        assert!(completed.result_torrent.is_none());
        assert_eq!(completed.managed_output_bytes, result.output.len() as i64);
        assert_eq!(completed.wall_time_ms, 1);

        assert_eq!(user_balance(&repo.pool, &case.owner).await, 75);
        assert_eq!(user_balance(&repo.pool, &case.provider).await, 23);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            1
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 3);

        let settlement: (
            String,
            String,
            String,
            String,
            i64,
            String,
            String,
            String,
            String,
            i64,
        ) = sqlx::query_as(
            "SELECT worker_id, execution_id, attempt_id, idempotency_key,
                        attempt_generation, billing_version, cost_model_version,
                        settlement_basis, evidence_level, amount_cpt
                 FROM managed_gpu_settlements WHERE task_id = $1",
        )
        .bind(&case.task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(settlement.0, case.worker_id);
        assert_eq!(settlement.1, case.request.execution_id);
        assert_eq!(settlement.2, case.request.attempt_id);
        assert_eq!(settlement.3, case.request.idempotency_key);
        assert_eq!(settlement.4, 1);
        assert_eq!(settlement.5, MANAGED_GPU_BILLING_VERSION);
        assert_eq!(settlement.6, MANAGED_GPU_COST_MODEL_VERSION);
        assert_eq!(settlement.7, MANAGED_GPU_SETTLEMENT_BASIS);
        assert_eq!(settlement.8, "unverified");
        assert_eq!(settlement.9, 25);

        let usage_json: Vec<u8> = sqlx::query_scalar(
            "SELECT usage_claim_json FROM managed_gpu_settlements WHERE task_id = $1",
        )
        .bind(&case.task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let usage: ManagedGpuUsage = serde_json::from_slice(&usage_json).unwrap();
        assert_eq!(usage.executed_operations, 1);
        assert_eq!(usage.operation_cost_units, 10);
        assert_eq!(usage.gpu_time_ms, 1);

        let reputation: (i64, i64, i32) = sqlx::query_as(
            "SELECT successful_tasks, failed_tasks, score
             FROM worker_reputation WHERE worker_id = $1",
        )
        .bind(&case.worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(reputation, (1, 0, 101));
        let accepted_attestations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_attestations
             WHERE task_id = $1 AND worker_id = $2 AND verdict = 'accepted'",
        )
        .bind(&case.task_id)
        .bind(&case.worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(accepted_attestations, 1);

        let replay = repo
            .complete_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &result_json,
            )
            .await
            .unwrap();
        assert_eq!(replay.status, TaskStatus::Completed);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            1
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 3);
        assert_eq!(user_balance(&repo.pool, &case.owner).await, 75);
        assert_eq!(user_balance(&repo.pool, &case.provider).await, 23);

        let mut conflicting = result.clone();
        conflicting.output = "[[9,9]]".into();
        conflicting.output_sha256 =
            general_compute_runtime::sha256_digest(conflicting.output.as_bytes());
        conflicting.usage.output_bytes = conflicting.output.len() as u64;
        let conflicting_json = serde_json::to_vec(&conflicting).unwrap();
        let conflict = repo
            .complete_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &conflicting_json,
            )
            .await;
        assert!(
            conflict.is_err(),
            "conflicting terminal replay must be rejected"
        );
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            1
        );

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_result_getter_returns_canonical_result_without_mutating_settlement() {
        let (p, fixture) = match pool("task_repository_managed_gpu_result_getter").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let result = managed_gpu_result(
            &case.request,
            &case.capability,
            ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        let result_json = serde_json::to_vec(&result).unwrap();

        repo.complete_managed_gpu_for_worker(
            &case.task_id,
            &case.worker_id,
            &case.manifest,
            &result_json,
        )
        .await
        .unwrap();
        let before = (
            user_balance(&repo.pool, &case.owner).await,
            user_balance(&repo.pool, &case.provider).await,
            managed_gpu_result_count(&repo.pool, &case.task_id).await,
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            task_ledger_count(&repo.pool, &case.task_id).await,
        );

        let exposed = repo
            .managed_gpu_result_for_task(&case.task_id)
            .await
            .unwrap()
            .expect("a settled current GPU attempt must be readable");
        let decoded: ManagedGpuResult = serde_json::from_slice(&exposed).unwrap();
        assert_eq!(decoded, result);
        assert_eq!(decoded.status, ManagedGpuStatus::Completed);

        let after = (
            user_balance(&repo.pool, &case.owner).await,
            user_balance(&repo.pool, &case.provider).await,
            managed_gpu_result_count(&repo.pool, &case.task_id).await,
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            task_ledger_count(&repo.pool, &case.task_id).await,
        );
        assert_eq!(after, before, "GET result must not settle or mutate state");
        let task = repo.find_by_task_id(&case.task_id).await.unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Completed);
        assert!(task.billing_settled);
        assert_eq!(task.billed_amount, case.request.reservation_cpt as i64);

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_result_getter_is_current_attempt_and_assignment_bound() {
        let (p, fixture) = match pool("task_repository_managed_gpu_result_attempt").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let stale_result = managed_gpu_result(
            &case.request,
            &case.capability,
            ManagedGpuStatus::Completed,
            "[[stale]]",
        );
        let stale_result_json = serde_json::to_vec(&stale_result).unwrap();

        let pending = repo
            .reset_to_pending_for_worker(&case.task_id, &case.worker_id)
            .await
            .unwrap();
        let rotated_manifest = pending.managed_gpu_manifest_json.clone().unwrap();
        let rotated_request: ManagedGpuRequest = serde_json::from_slice(&rotated_manifest).unwrap();
        repo.assign_to_worker(&case.task_id, &case.worker_id, "10.0.0.81")
            .await
            .unwrap();

        // An old result may remain for audit, but it must not satisfy a newer
        // attempt while the current generation has no result yet.
        sqlx::query(
            "INSERT INTO managed_gpu_results
                (task_id, attempt_id, attempt_generation, worker_id, result_json)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&case.task_id)
        .bind(&case.request.attempt_id)
        .bind(1_i64)
        .bind(&case.worker_id)
        .bind(&stale_result_json)
        .execute(&repo.pool)
        .await
        .unwrap();
        assert!(repo
            .managed_gpu_result_for_task(&case.task_id)
            .await
            .unwrap()
            .is_none());

        let current_result = managed_gpu_result(
            &rotated_request,
            &case.capability,
            ManagedGpuStatus::Completed,
            "[[current]]",
        );
        let current_result_json = serde_json::to_vec(&current_result).unwrap();
        repo.complete_managed_gpu_for_worker(
            &case.task_id,
            &case.worker_id,
            &rotated_manifest,
            &current_result_json,
        )
        .await
        .unwrap();
        let exposed = repo
            .managed_gpu_result_for_task(&case.task_id)
            .await
            .unwrap()
            .expect("the current attempt result must be exposed");
        let decoded: ManagedGpuResult = serde_json::from_slice(&exposed).unwrap();
        assert_eq!(decoded.attempt_id, rotated_request.attempt_id);
        assert_eq!(decoded.output, "[[current]]");

        // Changing the task's assigned Worker invalidates the public read even
        // though the stored result itself was valid for the original Worker.
        sqlx::query("UPDATE tasks SET worker_id = $1 WHERE task_id = $2")
            .bind(format!("wrong-worker-{unique}"))
            .bind(&case.task_id)
            .execute(&repo.pool)
            .await
            .unwrap();
        let error = repo
            .managed_gpu_result_for_task(&case.task_id)
            .await
            .expect_err("a result for another Worker must fail closed");
        assert!(error
            .to_string()
            .contains("does not match the current task assignment"));

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_result_getter_rejects_malformed_persisted_result() {
        let (p, fixture) = match pool("task_repository_managed_gpu_result_malformed").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let result = managed_gpu_result(
            &case.request,
            &case.capability,
            ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        repo.complete_managed_gpu_for_worker(
            &case.task_id,
            &case.worker_id,
            &case.manifest,
            &serde_json::to_vec(&result).unwrap(),
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE managed_gpu_results
             SET result_json = $1
             WHERE task_id = $2 AND attempt_generation = 1",
        )
        .bind(b"not-json".as_slice())
        .bind(&case.task_id)
        .execute(&repo.pool)
        .await
        .unwrap();

        let error = repo
            .managed_gpu_result_for_task(&case.task_id)
            .await
            .expect_err("malformed persisted bytes must not reach clients");
        assert!(error
            .to_string()
            .contains("persisted managed GPU result is malformed"));

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_failure_is_unbilled_and_replays_exactly() {
        let (p, fixture) = match pool("task_repository_managed_gpu_failure").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let result = managed_gpu_result(
            &case.request,
            &case.capability,
            ManagedGpuStatus::Failed,
            "",
        );
        let result_json = serde_json::to_vec(&result).unwrap();

        let failed = repo
            .fail_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &result_json,
                "GPU backend failed",
            )
            .await
            .unwrap();
        assert_eq!(failed.status, TaskStatus::Failed);
        assert!(!failed.billing_settled);
        assert_eq!(failed.billed_amount, 0);
        assert!(failed.output.is_none());
        assert!(failed.result_torrent.is_none());
        assert_eq!(failed.status_message.as_deref(), Some("GPU backend failed"));
        assert_eq!(user_balance(&repo.pool, &case.owner).await, 100);
        assert_eq!(user_balance(&repo.pool, &case.provider).await, 0);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);

        let reputation: (i64, i64, i32) = sqlx::query_as(
            "SELECT successful_tasks, failed_tasks, score
             FROM worker_reputation WHERE worker_id = $1",
        )
        .bind(&case.worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(reputation, (0, 1, 95));
        let rejected_attestations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_attestations
             WHERE task_id = $1 AND worker_id = $2 AND verdict = 'rejected'",
        )
        .bind(&case.task_id)
        .bind(&case.worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(rejected_attestations, 1);

        let replay = repo
            .fail_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &result_json,
                "different replay reason",
            )
            .await
            .unwrap();
        assert_eq!(replay.status, TaskStatus::Failed);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(user_balance(&repo.pool, &case.owner).await, 100);

        let mut conflicting = result.clone();
        conflicting.error_code = Some("different_gpu_error".into());
        let conflicting_json = serde_json::to_vec(&conflicting).unwrap();
        let conflict = repo
            .fail_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &conflicting_json,
                "conflict",
            )
            .await;
        assert!(
            conflict.is_err(),
            "conflicting failure replay must be rejected"
        );
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(rejected_attestations, 1);

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_nodepool_failure_is_typed_without_worker_penalty() {
        let (p, fixture) = match pool("task_repository_managed_gpu_nodepool_failure").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let reputation_before = seed_managed_gpu_reputation(&repo.pool, &case.worker_id).await;

        let failed = repo
            .fail_managed_gpu_without_worker_result(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                ManagedGpuStatus::BackendUnavailable,
                "backend_unavailable",
                "GPU backend is unavailable",
            )
            .await
            .unwrap();
        assert_eq!(failed.status, TaskStatus::Failed);
        assert_eq!(
            failed.status_message.as_deref(),
            Some("GPU backend is unavailable")
        );
        assert!(!failed.billing_settled);
        assert_eq!(failed.billed_amount, 0);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);

        let persisted: Vec<u8> =
            sqlx::query_scalar("SELECT result_json FROM managed_gpu_results WHERE task_id = $1")
                .bind(&case.task_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        let result: ManagedGpuResult = serde_json::from_slice(&persisted).unwrap();
        assert_eq!(result.status, ManagedGpuStatus::BackendUnavailable);
        assert_eq!(result.error_code.as_deref(), Some("backend_unavailable"));
        assert_eq!(result.selected_gpu, case.capability);

        assert_eq!(
            managed_gpu_reputation(&repo.pool, &case.worker_id).await,
            reputation_before,
            "Nodepool-owned GPU failure must not mutate Worker reputation"
        );
        let rejected_attestations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_attestations
             WHERE task_id = $1 AND worker_id = $2 AND verdict = 'rejected'",
        )
        .bind(&case.task_id)
        .bind(&case.worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(rejected_attestations, 0);

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_malformed_manifest_is_quarantined_without_stranding_task() {
        let (p, fixture) = match pool("task_repository_managed_gpu_malformed_manifest").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let reputation_before = seed_managed_gpu_reputation(&repo.pool, &case.worker_id).await;
        let malformed_manifest = b"not-json".to_vec();
        sqlx::query("UPDATE tasks SET managed_gpu_manifest_json = $1 WHERE task_id = $2")
            .bind(&malformed_manifest)
            .bind(&case.task_id)
            .execute(&repo.pool)
            .await
            .unwrap();

        let timed_out = repo
            .fail_managed_gpu_without_worker_result(
                &case.task_id,
                &case.worker_id,
                &malformed_manifest,
                ManagedGpuStatus::TimedOut,
                "worker_heartbeat_lost",
                "Worker heartbeat lost",
            )
            .await
            .unwrap();
        assert_eq!(timed_out.status, TaskStatus::TimedOut);
        assert_eq!(
            timed_out.status_message.as_deref(),
            Some("managed GPU request manifest is malformed")
        );
        assert!(!timed_out.billing_settled);
        assert_eq!(timed_out.billed_amount, 0);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_reputation(&repo.pool, &case.worker_id).await,
            reputation_before,
            "manifest quarantine must not mutate Worker reputation"
        );

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_missing_binding_is_quarantined_without_stranding_task() {
        let (p, fixture) = match pool("task_repository_managed_gpu_missing_binding").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let reputation_before = seed_managed_gpu_reputation(&repo.pool, &case.worker_id).await;
        sqlx::query("DELETE FROM managed_gpu_attempt_bindings WHERE task_id = $1")
            .bind(&case.task_id)
            .execute(&repo.pool)
            .await
            .unwrap();

        let timed_out = repo
            .fail_managed_gpu_without_worker_result(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                ManagedGpuStatus::TimedOut,
                "worker_heartbeat_lost",
                "Worker heartbeat lost",
            )
            .await
            .unwrap();
        assert_eq!(timed_out.status, TaskStatus::TimedOut);
        assert_eq!(
            timed_out.status_message.as_deref(),
            Some("Worker heartbeat lost")
        );
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_reputation(&repo.pool, &case.worker_id).await,
            reputation_before,
            "missing-binding quarantine must not mutate Worker reputation"
        );

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_cancel_without_binding_is_durable() {
        let (p, fixture) = match pool("task_repository_managed_gpu_cancel_missing_binding").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let reputation_before = seed_managed_gpu_reputation(&repo.pool, &case.worker_id).await;
        sqlx::query("DELETE FROM managed_gpu_attempt_bindings WHERE task_id = $1")
            .bind(&case.task_id)
            .execute(&repo.pool)
            .await
            .unwrap();

        let cancelled = repo.cancel(&case.task_id).await.unwrap();
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert_eq!(
            cancelled.status_message.as_deref(),
            Some("managed GPU task cancelled without a trusted typed result")
        );
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_reputation(&repo.pool, &case.worker_id).await,
            reputation_before,
            "cancellation quarantine must not mutate Worker reputation"
        );

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_cancel_persists_typed_result_without_worker_penalty() {
        let (p, fixture) = match pool("task_repository_managed_gpu_cancel").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let reputation_before = seed_managed_gpu_reputation(&repo.pool, &case.worker_id).await;

        let cancelled = repo.cancel(&case.task_id).await.unwrap();
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert!(!cancelled.billing_settled);
        assert_eq!(cancelled.billed_amount, 0);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);

        let persisted: Vec<u8> =
            sqlx::query_scalar("SELECT result_json FROM managed_gpu_results WHERE task_id = $1")
                .bind(&case.task_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        let result: ManagedGpuResult = serde_json::from_slice(&persisted).unwrap();
        assert_eq!(result.status, ManagedGpuStatus::Cancelled);
        assert_eq!(result.error_code.as_deref(), Some("task_cancelled"));
        assert_eq!(result.selected_gpu, case.capability);

        assert_eq!(
            managed_gpu_reputation(&repo.pool, &case.worker_id).await,
            reputation_before,
            "owner cancellation must not mutate Worker reputation"
        );
        let attestation_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_attestations
             WHERE task_id = $1 AND worker_id = $2",
        )
        .bind(&case.task_id)
        .bind(&case.worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(attestation_count, 0);

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_retry_rotates_manifest_and_rejects_stale_result() {
        let (p, fixture) = match pool("task_repository_managed_gpu_retry").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, true, true).await;
        let stale_result = managed_gpu_result(
            &case.request,
            &case.capability,
            ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        let stale_result_json = serde_json::to_vec(&stale_result).unwrap();

        let pending = repo
            .reset_to_pending_for_worker(&case.task_id, &case.worker_id)
            .await
            .unwrap();
        assert_eq!(pending.status, TaskStatus::Pending);
        assert_eq!(pending.retry_count, 1);
        let rotated_manifest = pending.managed_gpu_manifest_json.clone().unwrap();
        let rotated_request: ManagedGpuRequest = serde_json::from_slice(&rotated_manifest).unwrap();
        assert_ne!(rotated_request.attempt_id, case.request.attempt_id);
        assert_ne!(rotated_request.request_digest, case.request.request_digest);
        assert_eq!(rotated_request.execution_id, case.request.execution_id);
        assert_eq!(
            rotated_request.idempotency_key,
            case.request.idempotency_key
        );

        let stale = repo
            .complete_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &stale_result_json,
            )
            .await;
        assert!(
            stale.is_err(),
            "the old attempt must not settle after rotation"
        );
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(user_balance(&repo.pool, &case.owner).await, 100);

        let changed_capability = ManagedGpuCapability::new(
            "cuda-test-retry-1",
            case.request.gpu_requirement.compute_capability.clone(),
            case.request.gpu_requirement.runtime_version.clone(),
            case.request.gpu_requirement.driver_abi.clone(),
            16 * 1024 * 1024 * 1024,
            32,
            case.request.guest_image_digest.clone(),
            1,
            "GPU-fedcba9876543210",
        )
        .unwrap();
        let changed_registration = managed_gpu_registration(&case.request, &changed_capability);
        sqlx::query(
            "UPDATE worker_nodes
             SET general_compute_capabilities_json = $1
             WHERE worker_id = $2",
        )
        .bind(serde_json::to_string(&changed_registration).unwrap())
        .bind(&case.worker_id)
        .execute(&repo.pool)
        .await
        .unwrap();
        repo.assign_to_worker(&case.task_id, &case.worker_id, "10.0.0.81")
            .await
            .unwrap();
        let rotated_binding = repo
            .managed_gpu_attempt_binding(&case.task_id, &case.worker_id, 2)
            .await
            .unwrap()
            .expect("retry assignment must persist a new immutable GPU binding");
        assert_eq!(rotated_binding.selected_gpu, changed_capability);
        assert_ne!(rotated_binding.selected_gpu, case.capability);
        let rotated_result = managed_gpu_result(
            &rotated_request,
            &changed_capability,
            ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        let rotated_result_json = serde_json::to_vec(&rotated_result).unwrap();
        let completed = repo
            .complete_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &rotated_manifest,
                &rotated_result_json,
            )
            .await
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);
        assert_eq!(completed.retry_count, 1);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 1);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            1
        );
        let generation: i64 = sqlx::query_scalar(
            "SELECT attempt_generation FROM managed_gpu_settlements WHERE task_id = $1",
        )
        .bind(&case.task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(generation, 2);

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_insufficient_balance_rolls_back_all_settlement_state() {
        let (p, fixture) = match pool("task_repository_managed_gpu_insufficient_balance").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 10, true, true).await;
        let reputation_before = seed_managed_gpu_reputation(&repo.pool, &case.worker_id).await;
        let result = managed_gpu_result(
            &case.request,
            &case.capability,
            ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        let result_json = serde_json::to_vec(&result).unwrap();

        let error = repo
            .complete_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &result_json,
            )
            .await
            .expect_err("insufficient balance must reject settlement");
        assert!(error.to_string().contains("insufficient balance"));
        let stored = repo.find_by_task_id(&case.task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert!(!stored.billing_settled);
        assert_eq!(stored.billed_amount, 0);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(user_balance(&repo.pool, &case.owner).await, 10);
        assert_eq!(user_balance(&repo.pool, &case.provider).await, 0);
        assert_eq!(
            managed_gpu_reputation(&repo.pool, &case.worker_id).await,
            reputation_before,
            "failed settlement rollback must not mutate Worker reputation"
        );

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_missing_provider_account_rolls_back_debit_and_result() {
        let (p, fixture) = match pool("task_repository_managed_gpu_missing_provider").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let case = setup_managed_gpu_case(&repo, &unique, 100, false, true).await;
        let result = managed_gpu_result(
            &case.request,
            &case.capability,
            ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        let result_json = serde_json::to_vec(&result).unwrap();

        let error = repo
            .complete_managed_gpu_for_worker(
                &case.task_id,
                &case.worker_id,
                &case.manifest,
                &result_json,
            )
            .await
            .expect_err("missing provider account must reject settlement");
        assert!(error.to_string().contains("provider account"));
        let stored = repo.find_by_task_id(&case.task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert!(!stored.billing_settled);
        assert_eq!(managed_gpu_result_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(
            managed_gpu_settlement_count(&repo.pool, &case.task_id).await,
            0
        );
        assert_eq!(task_ledger_count(&repo.pool, &case.task_id).await, 0);
        assert_eq!(user_balance(&repo.pool, &case.owner).await, 100);

        cleanup_managed_gpu_case(&repo, fixture, &case).await;
    }

    #[tokio::test]
    async fn managed_gpu_requires_private_operator_capability_snapshot() {
        let (p, fixture) = match pool("task_repository_managed_gpu_snapshot").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let owner = format!("gpu-snapshot-owner-{unique}");
        let provider = format!("gpu-snapshot-provider-{unique}");
        let worker_id = format!("gpu-snapshot-worker-{unique}");
        let task_id = format!("gpu-snapshot-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)")
            .bind(&provider)
            .execute(&repo.pool)
            .await
            .unwrap();
        insert_worker(&repo.pool, &worker_id, &provider).await;

        let request = managed_gpu_request(&unique);
        let manifest = serde_json::to_vec(&request).unwrap();
        let mut task = make_task(&task_id, &owner);
        task.runtime = Some(MANAGED_GPU_RUNTIME_VERSION.into());
        task.torrent_source = None;
        task.managed_gpu_manifest_json = Some(manifest);
        task.max_cpt = request.reservation_cpt as i64;
        repo.create(&task).await.unwrap();

        let missing = repo
            .assign_to_worker(&task_id, &worker_id, "10.0.0.80")
            .await
            .expect_err("GPU assignment must require a private trusted snapshot");
        assert!(missing
            .to_string()
            .contains("private trusted capability snapshot"));
        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Pending);
        assert!(stored.worker_id.is_none());
        let binding_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_gpu_attempt_bindings WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(binding_count, 0);

        cleanup_task_case(&repo.pool, &task_id, &owner, Some(&worker_id)).await;
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&provider)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_complete_settles_billing_when_balance_is_sufficient() {
        let (p, fixture) = match pool("task_repository_complete_settles_billing").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("billing-ok-user-{unique}");
        let provider = format!("billing-provider-{unique}");
        let worker_id = format!("billing-worker-{unique}");
        let task_id = format!("billing-ok-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, &provider).await;

        let mut task = make_task(&task_id, &username);
        task.max_cpt = 25;
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.10")
            .await
            .unwrap();

        let completed = repo
            .complete(&task_id, Some("result-btih"), Some("done"))
            .await
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);
        assert!(completed.billing_settled);
        assert_eq!(completed.billed_amount, 25);

        let balance: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(&username)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
        assert_eq!(balance, 75);

        let rows: Vec<LedgerRow> = sqlx::query_as(
            "SELECT kind, payer_user, provider_worker_id, provider_user, amount_cpt, status
             FROM ledger_entries WHERE task_id = $1 ORDER BY kind",
        )
        .bind(&task_id)
        .fetch_all(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "payer_debit".to_string(),
                    username.clone(),
                    Some(worker_id.clone()),
                    Some(provider.clone()),
                    25,
                    "settled".to_string(),
                ),
                (
                    "platform_fee".to_string(),
                    username.clone(),
                    Some(worker_id.clone()),
                    Some(provider.clone()),
                    2,
                    "settled".to_string(),
                ),
                (
                    "provider_credit".to_string(),
                    username.clone(),
                    Some(worker_id.clone()),
                    Some(provider.clone()),
                    23,
                    "settled".to_string(),
                ),
            ]
        );

        let reputation: (i64, i64, i32) = sqlx::query_as(
            "SELECT successful_tasks, failed_tasks, score FROM worker_reputation WHERE worker_id = $1",
        )
        .bind(&worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(reputation, (1, 0, 101));

        let attestation_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_attestations WHERE task_id = $1 AND worker_id = $2",
        )
        .bind(&task_id)
        .bind(&worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(attestation_count, 1);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_assign_to_worker_does_not_overwrite_existing_assignment() {
        let (p, fixture) = match pool("task_repository_assign_no_overwrite").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("assign-owner-{unique}");
        let first_worker = format!("assign-worker-a-{unique}");
        let second_worker = format!("assign-worker-b-{unique}");
        let task_id = format!("assign-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &first_worker, "assign-provider-a").await;
        insert_worker(&repo.pool, &second_worker, "assign-provider-b").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();

        let assigned = repo
            .assign_to_worker(&task_id, &first_worker, "10.0.0.21")
            .await
            .unwrap();
        assert_eq!(assigned.worker_id.as_deref(), Some(first_worker.as_str()));

        let second = repo
            .assign_to_worker(&task_id, &second_worker, "10.0.0.22")
            .await;
        assert!(second.is_err(), "second assignment should not overwrite");

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.worker_id.as_deref(), Some(first_worker.as_str()));
        assert_eq!(stored.worker_ip.as_deref(), Some("10.0.0.21"));

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&first_worker)).await;
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&second_worker)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_claim_pending_for_worker_does_not_overlap_between_repositories() {
        let fixture = match hivemind_database::postgres::create_isolated_test_pool(
            "task_repository_claim_overlap",
        )
        .await
        {
            Ok(fixture) => fixture,
            Err(_) => return,
        };
        let p = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&p).await.ok();
        sqlx::query("DELETE FROM tasks WHERE task_id LIKE 'claim-task-%'")
            .execute(&p)
            .await
            .ok();
        sqlx::query(
            "DELETE FROM worker_reputation
             WHERE worker_id LIKE 'claim-worker-a-%' OR worker_id LIKE 'claim-worker-b-%'",
        )
        .execute(&p)
        .await
        .ok();
        sqlx::query(
            "DELETE FROM worker_nodes
             WHERE worker_id LIKE 'claim-worker-a-%' OR worker_id LIKE 'claim-worker-b-%'",
        )
        .execute(&p)
        .await
        .ok();
        sqlx::query("DELETE FROM users WHERE username LIKE 'claim-owner-%'")
            .execute(&p)
            .await
            .ok();
        let repo_a = TaskRepository::new(p.clone());
        let repo_b = TaskRepository::new(p.clone());
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("claim-owner-{unique}");
        let worker_a = format!("claim-worker-a-{unique}");
        let worker_b = format!("claim-worker-b-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&p)
        .await
        .unwrap();
        insert_worker(&p, &worker_a, "claim-provider-a").await;
        insert_worker(&p, &worker_b, "claim-provider-b").await;
        sqlx::query(
            "INSERT INTO worker_reputation (worker_id, successful_tasks, failed_tasks, score, banned)
             VALUES ($1, 10, 0, 100, false), ($2, 10, 0, 100, false)",
        )
        .bind(&worker_a)
        .bind(&worker_b)
        .execute(&p)
        .await
        .unwrap();

        let mut task_ids = Vec::new();
        for index in 0..4 {
            let task_id = format!("claim-task-{index}-{unique}");
            task_ids.push(task_id.clone());
            let mut task = make_task(&task_id, &username);
            task.priority = 10_000 - index;
            repo_a.create(&task).await.unwrap();
        }
        let modern_task_id = format!("claim-modern-task-{unique}");
        let modern_request =
            inline_general_compute_request(&format!("modern-{unique}"), b"modern claim source");
        let mut modern_task =
            task_for_general_compute_request(&modern_task_id, &username, &modern_request);
        modern_task.priority = 20_000;
        repo_a.create(&modern_task).await.unwrap();

        let (claimed_a, claimed_b) = tokio::join!(
            repo_a.claim_pending_for_worker(&worker_a, "10.0.0.31", 2),
            repo_b.claim_pending_for_worker(&worker_b, "10.0.0.32", 2),
        );
        let claimed_a = claimed_a.unwrap();
        let claimed_b = claimed_b.unwrap();

        let claimed_a_ids: std::collections::HashSet<_> =
            claimed_a.iter().map(|task| task.task_id.as_str()).collect();
        let claimed_b_ids: std::collections::HashSet<_> =
            claimed_b.iter().map(|task| task.task_id.as_str()).collect();

        assert!(!claimed_a_ids.is_empty());
        assert!(!claimed_b_ids.is_empty());
        assert!(
            claimed_a_ids.is_disjoint(&claimed_b_ids),
            "claimed task sets must not overlap"
        );
        assert_eq!(claimed_a.len() + claimed_b.len(), 4);

        let assigned_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tasks WHERE task_id = ANY($1) AND status = 'ASSIGNED'",
        )
        .bind(&task_ids)
        .fetch_one(&p)
        .await
        .unwrap();
        assert_eq!(assigned_count, 4);

        let modern = repo_a
            .find_by_task_id(&modern_task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(modern.status, TaskStatus::Pending);
        assert!(modern.worker_id.is_none());

        for task_id in task_ids {
            sqlx::query("DELETE FROM tasks WHERE task_id = $1")
                .bind(task_id)
                .execute(&p)
                .await
                .ok();
        }
        sqlx::query("DELETE FROM tasks WHERE task_id = $1")
            .bind(&modern_task_id)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id IN ($1, $2)")
            .bind(&worker_a)
            .bind(&worker_b)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_reputation WHERE worker_id IN ($1, $2)")
            .bind(&worker_a)
            .bind(&worker_b)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&username)
            .execute(&p)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_claim_pending_for_worker_blocks_banned_worker() {
        let (p, fixture) = match pool("task_repository_claim_blocks_banned_worker").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p.clone());
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("claim-ban-owner-{unique}");
        let worker_id = format!("claim-ban-worker-{unique}");
        let task_id = format!("claim-ban-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&p)
        .await
        .unwrap();
        insert_worker(&p, &worker_id, "claim-ban-provider").await;

        sqlx::query(
            "INSERT INTO worker_reputation (worker_id, successful_tasks, failed_tasks, score, banned)
             VALUES ($1, 10, 0, 200, true)",
        )
        .bind(&worker_id)
        .execute(&p)
        .await
        .unwrap();

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();

        let claimed = repo
            .claim_pending_for_worker(&worker_id, "10.0.0.31", 5)
            .await
            .unwrap();
        assert!(claimed.is_empty());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Pending);
        assert!(stored.worker_id.is_none());

        sqlx::query("DELETE FROM tasks WHERE task_id = $1")
            .bind(&task_id)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&username)
            .execute(&p)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_claim_pending_for_worker_blocks_low_score_worker() {
        let (p, fixture) = match pool("task_repository_claim_blocks_low_score_worker").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p.clone());
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("claim-score-owner-{unique}");
        let worker_id = format!("claim-score-worker-{unique}");
        let task_id = format!("claim-score-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&p)
        .await
        .unwrap();
        insert_worker(&p, &worker_id, "claim-score-provider").await;

        sqlx::query(
            "INSERT INTO worker_reputation (worker_id, successful_tasks, failed_tasks, score, banned)
             VALUES ($1, 0, 5, 10, false)",
        )
        .bind(&worker_id)
        .execute(&p)
        .await
        .unwrap();

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();

        let claimed = repo
            .claim_pending_for_worker(&worker_id, "10.0.0.32", 5)
            .await
            .unwrap();
        assert!(claimed.is_empty());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Pending);
        assert!(stored.worker_id.is_none());

        sqlx::query("DELETE FROM tasks WHERE task_id = $1")
            .bind(&task_id)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&username)
            .execute(&p)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_trusted_workers_excludes_missing_reputation_rows() {
        let (p, fixture) = match pool("task_repository_trusted_workers_missing_reputation").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p.clone());
        let unique = uuid::Uuid::new_v4().to_string();
        let trusted_worker = format!("trust-present-worker-{unique}");
        let missing_worker = format!("trust-missing-worker-{unique}");

        insert_worker(&p, &trusted_worker, "trust-present-provider").await;
        insert_worker(&p, &missing_worker, "trust-missing-provider").await;
        sqlx::query(
            "INSERT INTO worker_reputation (worker_id, successful_tasks, failed_tasks, score, banned)
             VALUES ($1, 10, 0, 100, false)",
        )
        .bind(&trusted_worker)
        .execute(&p)
        .await
        .unwrap();

        let workers = vec![
            make_worker_node(&trusted_worker, "10.0.0.41"),
            make_worker_node(&missing_worker, "10.0.0.42"),
        ];
        let trusted = repo.trusted_workers(&workers).await.unwrap();

        assert_eq!(trusted.len(), 1);
        assert_eq!(trusted[0].worker_id, trusted_worker);

        sqlx::query("DELETE FROM worker_reputation WHERE worker_id IN ($1, $2)")
            .bind(&trusted_worker)
            .bind(&missing_worker)
            .execute(&p)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id IN ($1, $2)")
            .bind(&trusted_worker)
            .bind(&missing_worker)
            .execute(&p)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_claim_pending_for_worker_blocks_missing_reputation_row() {
        let (p, fixture) = match pool("task_repository_claim_blocks_missing_reputation").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p.clone());
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("claim-missing-rep-owner-{unique}");
        let worker_id = format!("claim-missing-rep-worker-{unique}");
        let task_id = format!("claim-missing-rep-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&p)
        .await
        .unwrap();
        insert_worker(&p, &worker_id, "claim-missing-rep-provider").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();

        let claimed = repo
            .claim_pending_for_worker(&worker_id, "10.0.0.43", 5)
            .await
            .unwrap();
        assert!(claimed.is_empty());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Pending);
        assert!(stored.worker_id.is_none());

        cleanup_task_case(&p, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_complete_for_worker_rejects_stale_worker_after_redispatch() {
        let (p, fixture) = match pool("task_repository_complete_rejects_stale_worker").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("stale-complete-owner-{unique}");
        let stale_worker = format!("stale-complete-old-{unique}");
        let current_worker = format!("stale-complete-current-{unique}");
        let task_id = format!("stale-complete-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &stale_worker, "stale-provider-old").await;
        insert_worker(&repo.pool, &current_worker, "stale-provider-current").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &stale_worker, "10.0.0.41")
            .await
            .unwrap();
        repo.reset_to_pending_for_worker(&task_id, &stale_worker)
            .await
            .unwrap();
        repo.assign_to_worker(&task_id, &current_worker, "10.0.0.42")
            .await
            .unwrap();

        let stale_complete = repo
            .complete_for_worker(
                &task_id,
                &stale_worker,
                Some("old-result"),
                Some("old output"),
            )
            .await;
        assert!(stale_complete.is_err());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.worker_id.as_deref(), Some(current_worker.as_str()));
        assert_eq!(stored.result_torrent, None);
        assert_eq!(stored.output, None);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&stale_worker)).await;
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&current_worker)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_complete_for_worker_does_not_overwrite_cancelled_task() {
        let (p, fixture) = match pool("task_repository_complete_does_not_overwrite_cancelled").await
        {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("cancel-complete-owner-{unique}");
        let worker_id = format!("cancel-complete-worker-{unique}");
        let task_id = format!("cancel-complete-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, "cancel-complete-provider").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.44")
            .await
            .unwrap();
        repo.cancel(&task_id).await.unwrap();

        let late_complete = repo
            .complete_for_worker(
                &task_id,
                &worker_id,
                Some("late-result"),
                Some("late output"),
            )
            .await;
        assert!(late_complete.is_err());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Cancelled);
        assert_eq!(stored.result_torrent, None);
        assert_eq!(stored.output, None);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_complete_general_compute_for_worker_rejects_old_manifest() {
        let (p, fixture) = match pool("task_repository_general_compute_manifest_guard").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("manifest-guard-owner-{unique}");
        let worker_id = format!("manifest-guard-worker-{unique}");
        let task_id = format!("manifest-guard-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, "manifest-guard-provider").await;

        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: "current-attempt".into(),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        let current_manifest = serde_json::to_vec(&request).unwrap();
        let typed_result_json = serde_json::to_vec(&GeneralComputeResult {
            execution_id: request.execution_id.clone(),
            attempt_id: request.attempt_id.clone(),
            idempotency_key: request.idempotency_key.clone(),
            request_digest: request.request_digest.clone(),
            status: ResultStatus::Completed,
            exit_code: Some(0),
            error_code: None,
            stdout: "current output".into(),
            stderr: String::new(),
            output_artifacts: vec![],
            usage: UsageClaim {
                wall_time_ms: 1,
                ..UsageClaim::default()
            },
            runtime_version: request.runtime_version.clone(),
            backend_id: request.backend_id.clone(),
            guest_image_digest: request.guest_image_digest.clone(),
            input_sha256: general_compute_runtime::canonical_input_digest(b"source", &[]),
            determinism: request.determinism.clone(),
            capability_summary: vec![],
            gpu_selection: None,
            output_manifest_root: canonical_artifact_root(&[]),
            evidence: EvidenceEnvelope::default(),
        })
        .unwrap();
        let stale_result_json = br#"{"status":"stale"}"#;

        let mut task = make_task(&task_id, &username);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(current_manifest.clone());
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.56")
            .await
            .unwrap();

        let mut stale_request = request.clone();
        stale_request.attempt_id = "old-attempt".into();
        stale_request.request_digest = stale_request.canonical_request_digest();
        let stale_manifest = serde_json::to_vec(&stale_request).unwrap();
        let stale_result = repo
            .complete_general_compute_for_worker(
                &task_id,
                &worker_id,
                &stale_manifest,
                stale_result_json,
                Some("stale output"),
            )
            .await;
        assert!(stale_result.is_err());

        let persisted_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM general_compute_results WHERE task_id = $1")
                .bind(&task_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(persisted_count, 0);

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert!(stored.output.is_none());
        assert!(!stored.billing_settled);

        let completed = repo
            .complete_general_compute_for_worker(
                &task_id,
                &worker_id,
                &current_manifest,
                &typed_result_json,
                Some("current output"),
            )
            .await
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);
        assert_eq!(completed.output.as_deref(), Some("current output"));

        let persisted: (String, Vec<u8>) = sqlx::query_as(
            "SELECT worker_id, result_json
             FROM general_compute_results
             WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(persisted.0, worker_id);
        assert_eq!(persisted.1, typed_result_json);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_report_output_for_worker_rejects_stale_worker_after_redispatch() {
        let (p, fixture) = match pool("task_repository_report_output_rejects_stale_worker").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("report-output-owner-{unique}");
        let stale_worker = format!("report-output-old-{unique}");
        let current_worker = format!("report-output-current-{unique}");
        let task_id = format!("report-output-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &stale_worker, "report-output-provider-old").await;
        insert_worker(
            &repo.pool,
            &current_worker,
            "report-output-provider-current",
        )
        .await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &stale_worker, "10.0.0.47")
            .await
            .unwrap();
        repo.reset_to_pending_for_worker(&task_id, &stale_worker)
            .await
            .unwrap();
        repo.assign_to_worker(&task_id, &current_worker, "10.0.0.48")
            .await
            .unwrap();

        let stale_output = repo
            .record_output_for_worker(&task_id, &stale_worker, "old worker output")
            .await;
        assert!(stale_output.is_err());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.worker_id.as_deref(), Some(current_worker.as_str()));
        assert_eq!(stored.output, None);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&stale_worker)).await;
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&current_worker)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_update_resource_usage_for_worker_rejects_stale_worker_after_redispatch() {
        let (p, fixture) = match pool("task_repository_usage_rejects_stale_worker").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("report-usage-owner-{unique}");
        let stale_worker = format!("report-usage-old-{unique}");
        let current_worker = format!("report-usage-current-{unique}");
        let task_id = format!("report-usage-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &stale_worker, "report-usage-provider-old").await;
        insert_worker(&repo.pool, &current_worker, "report-usage-provider-current").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &stale_worker, "10.0.0.49")
            .await
            .unwrap();
        repo.reset_to_pending_for_worker(&task_id, &stale_worker)
            .await
            .unwrap();
        repo.assign_to_worker(&task_id, &current_worker, "10.0.0.50")
            .await
            .unwrap();

        let stale_usage = repo
            .update_resource_usage_for_worker(&task_id, &stale_worker, 11.0, 22.0, 33.0, 44.0)
            .await;
        assert!(stale_usage.is_err());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.worker_id.as_deref(), Some(current_worker.as_str()));
        assert_eq!(stored.cpu_usage, 0.0);
        assert_eq!(stored.memory_usage, 0.0);
        assert_eq!(stored.gpu_usage, 0.0);
        assert_eq!(stored.gpu_memory_usage, 0.0);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&stale_worker)).await;
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&current_worker)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_legacy_result_completion_rejects_general_compute_tasks() {
        let (p, fixture) = match pool("task_repository_legacy_result_rejected").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("legacy-result-owner-{unique}");
        let worker_id = format!("legacy-result-worker-{unique}");
        let task_id = format!("legacy-result-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, "legacy-result-provider").await;

        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "legacy-result-backend".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();

        let mut task = make_task(&task_id, &username);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.78")
            .await
            .unwrap();

        let error = repo
            .complete_result_for_worker(&task_id, &worker_id, "btih:forged-result")
            .await
            .expect_err("legacy result upload must not complete general-compute tasks");
        assert!(error
            .to_string()
            .contains("validated typed result envelope"));

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.result_torrent, None);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_complete_result_for_worker_preserves_reported_output() {
        let (p, fixture) = match pool("task_repository_result_preserves_output").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("report-result-owner-{unique}");
        let worker_id = format!("report-result-worker-{unique}");
        let task_id = format!("report-result-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, "report-result-provider").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.51")
            .await
            .unwrap();
        repo.record_output_for_worker(&task_id, &worker_id, "stdout before result")
            .await
            .unwrap();

        let completed = repo
            .complete_result_for_worker(&task_id, &worker_id, "btih:reported-result")
            .await
            .unwrap();

        assert_eq!(completed.status, TaskStatus::Completed);
        assert_eq!(completed.output.as_deref(), Some("stdout before result"));
        assert_eq!(
            completed.result_torrent.as_deref(),
            Some("btih:reported-result")
        );

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_record_batch_report_for_worker_rejects_wrong_worker() {
        let (p, fixture) = match pool("task_repository_batch_report_rejects_wrong_worker").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("batch-report-owner-{unique}");
        let worker_id = format!("batch-report-worker-{unique}");
        let wrong_worker = format!("batch-report-wrong-worker-{unique}");
        let task_id = format!("batch-report-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, "batch-report-provider").await;
        insert_worker(&repo.pool, &wrong_worker, "batch-report-provider").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.52")
            .await
            .unwrap();
        repo.complete_for_worker(&task_id, &worker_id, Some("result"), None)
            .await
            .unwrap();

        let wrong_report = repo
            .record_batch_report_for_worker(
                &task_id,
                &wrong_worker,
                BatchTaskReport {
                    output: Some("wrong worker log"),
                    cpu_time_ms: 10,
                    wall_time_ms: 20,
                    peak_memory_mb: 30,
                    download_bytes: 40,
                    cache_hits: 50,
                },
            )
            .await;
        assert!(wrong_report.is_err());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.worker_id.as_deref(), Some(worker_id.as_str()));
        assert_eq!(stored.output, None);
        assert_eq!(stored.cpu_time_ms, 0);
        assert_eq!(stored.cache_hits, 0);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&wrong_worker)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_cancel_does_not_overwrite_completed_task() {
        let (p, fixture) = match pool("task_repository_cancel_does_not_overwrite_completed").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("cancel-completed-owner-{unique}");
        let worker_id = format!("cancel-completed-worker-{unique}");
        let task_id = format!("cancel-completed-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, "cancel-completed-provider").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.45")
            .await
            .unwrap();
        repo.complete_for_worker(&task_id, &worker_id, Some("result"), Some("output"))
            .await
            .unwrap();

        let late_cancel = repo.cancel(&task_id).await;
        assert!(late_cancel.is_err());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Completed);
        assert_eq!(stored.result_torrent.as_deref(), Some("result"));
        assert_eq!(stored.output.as_deref(), Some("output"));

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_fail_for_worker_rejects_stale_worker_after_redispatch() {
        let (p, fixture) = match pool("task_repository_fail_rejects_stale_worker").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("stale-fail-owner-{unique}");
        let stale_worker = format!("stale-fail-old-{unique}");
        let current_worker = format!("stale-fail-current-{unique}");
        let task_id = format!("stale-fail-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &stale_worker, "stale-fail-provider-old").await;
        insert_worker(&repo.pool, &current_worker, "stale-fail-provider-current").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &stale_worker, "10.0.0.43")
            .await
            .unwrap();
        repo.reset_to_pending_for_worker(&task_id, &stale_worker)
            .await
            .unwrap();
        repo.assign_to_worker(&task_id, &current_worker, "10.0.0.44")
            .await
            .unwrap();

        let stale_fail = repo
            .fail_for_worker(&task_id, &stale_worker, "old failure")
            .await;
        assert!(stale_fail.is_err());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.worker_id.as_deref(), Some(current_worker.as_str()));
        assert_ne!(stored.status_message.as_deref(), Some("old failure"));

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&stale_worker)).await;
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&current_worker)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_reset_to_pending_for_worker_rejects_stale_worker_after_redispatch() {
        let (p, fixture) = match pool("task_repository_reset_rejects_stale_worker").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("stale-reset-owner-{unique}");
        let stale_worker = format!("stale-reset-old-{unique}");
        let current_worker = format!("stale-reset-current-{unique}");
        let task_id = format!("stale-reset-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &stale_worker, "stale-reset-provider-old").await;
        insert_worker(&repo.pool, &current_worker, "stale-reset-provider-current").await;

        let task = make_task(&task_id, &username);
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &stale_worker, "10.0.0.45")
            .await
            .unwrap();
        repo.reset_to_pending_for_worker(&task_id, &stale_worker)
            .await
            .unwrap();
        repo.assign_to_worker(&task_id, &current_worker, "10.0.0.46")
            .await
            .unwrap();

        let stale_reset = repo
            .reset_to_pending_for_worker(&task_id, &stale_worker)
            .await;
        assert!(stale_reset.is_err());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.worker_id.as_deref(), Some(current_worker.as_str()));

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&stale_worker)).await;
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&current_worker)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_reset_to_pending_for_worker_rotates_general_compute_attempt_identity() {
        let (p, fixture) = match pool("task_repository_reset_rotates_general_compute_attempt").await
        {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("attempt-rotate-owner-{unique}");
        let worker_id = format!("attempt-rotate-worker-{unique}");
        let task_id = format!("attempt-rotate-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, "attempt-rotate-provider").await;

        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: "attempt-1".into(),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json(
                "source",
                ArtifactRole::Source,
                b"source",
            ),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();

        let mut task = make_task(&task_id, &username);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.55")
            .await
            .unwrap();

        let reset = repo
            .reset_to_pending_for_worker(&task_id, &worker_id)
            .await
            .unwrap();
        let updated: GeneralComputeRequest =
            serde_json::from_slice(reset.general_compute_manifest_json.as_deref().unwrap())
                .unwrap();

        assert_eq!(updated.execution_id, request.execution_id);
        assert_ne!(updated.attempt_id, request.attempt_id);
        assert_eq!(updated.idempotency_key, request.idempotency_key);
        assert_eq!(updated.request_digest, updated.canonical_request_digest());
        assert_eq!(reset.retry_count, 1);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_complete_is_idempotent_for_settled_billing_and_ledger() {
        let (p, fixture) = match pool("task_repository_complete_idempotent_billing").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("billing-repeat-user-{unique}");
        let provider = format!("billing-repeat-provider-{unique}");
        let worker_id = format!("billing-repeat-worker-{unique}");
        let task_id = format!("billing-repeat-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, &provider).await;

        let mut task = make_task(&task_id, &username);
        task.max_cpt = 25;
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.11")
            .await
            .unwrap();

        repo.complete(&task_id, Some("result-btih"), Some("done"))
            .await
            .unwrap();
        let completed_again = repo
            .complete(&task_id, Some("result-btih-2"), Some("done again"))
            .await
            .unwrap();

        assert_eq!(completed_again.status, TaskStatus::Completed);
        assert!(completed_again.billing_settled);
        assert_eq!(completed_again.billed_amount, 25);

        let balance: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(&username)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
        assert_eq!(balance, 75);

        let ledger_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ledger_entries WHERE task_id = $1")
                .bind(&task_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(ledger_count, 3);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_complete_does_not_fail_task_when_billing_balance_is_insufficient() {
        let (p, fixture) = match pool("task_repository_complete_insufficient_balance").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("billing-zero-user-{unique}");
        let provider = format!("billing-zero-provider-{unique}");
        let worker_id = format!("billing-zero-worker-{unique}");
        let task_id = format!("billing-zero-task-{unique}");

        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)")
            .bind(&username)
            .execute(&repo.pool)
            .await
            .unwrap();
        insert_worker(&repo.pool, &worker_id, &provider).await;

        let mut task = make_task(&task_id, &username);
        task.max_cpt = 25;
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.12")
            .await
            .unwrap();

        let completed = repo
            .complete(&task_id, Some("result-btih"), Some("done"))
            .await
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);
        assert!(!completed.billing_settled);
        assert_eq!(completed.billed_amount, 0);
        assert_ne!(
            completed.status_message.as_deref(),
            Some("insufficient balance")
        );

        let balance: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(&username)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
        assert_eq!(balance, 0);

        let ledger_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM ledger_entries WHERE task_id = $1")
                .bind(&task_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(ledger_count, 0);

        let failure_rep: (i64, i64, i32) = sqlx::query_as(
            "SELECT successful_tasks, failed_tasks, score FROM worker_reputation WHERE worker_id = $1",
        )
        .bind(&worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap_or((0, 0, 100));
        assert_eq!(failure_rep, (1, 0, 101));

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    // Retained for historical V0 rows that can exist until startup retirement
    // cancels them: direct single-Worker completion must remain impossible.
    #[tokio::test]
    async fn retired_v0_history_rejects_single_worker_completion_without_a_certificate() {
        let (p, fixture) = match pool("task_repository_managed_certificate_required").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("managed-certificate-user-{unique}");
        let provider = format!("managed-certificate-provider-{unique}");
        let worker_id = format!("managed-certificate-worker-{unique}");
        let task_id = format!("managed-certificate-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, &provider).await;

        let mut task = make_task(&task_id, &username);
        task.runtime = Some("managed-function-v0".into());
        task.max_cpt = 25;
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.15")
            .await
            .unwrap();

        let result = repo
            .complete_for_worker(&task_id, &worker_id, Some("result-reference"), Some("done"))
            .await;
        let error = result.expect_err("managed completion must require a quorum certificate");
        assert!(error
            .to_string()
            .contains("managed consensus task requires a quorum certificate"));

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert!(!stored.billing_settled);
        assert_eq!(stored.billed_amount, 0);
        let balance: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(&username)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
        assert_eq!(balance, 100);
        let settlement_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_settlements WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(settlement_count, 0);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_deterministic_complete_requires_result_reference() {
        let (p, fixture) = match pool("task_repository_deterministic_requires_result").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("verify-missing-owner-{unique}");
        let worker_id = format!("verify-missing-worker-{unique}");
        let task_id = format!("verify-missing-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, "verify-provider").await;

        let mut task = make_task(&task_id, &username);
        task.deterministic = true;
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.13")
            .await
            .unwrap();

        let result = repo
            .complete_for_worker(&task_id, &worker_id, None, Some("done"))
            .await;
        assert!(result.is_err());

        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert!(stored.result_torrent.is_none());

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn test_deterministic_complete_records_checksum_attestation() {
        let (p, fixture) = match pool("task_repository_deterministic_checksum_attestation").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let username = format!("verify-check-owner-{unique}");
        let worker_id = format!("verify-check-worker-{unique}");
        let task_id = format!("verify-check-task-{unique}");

        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 100)",
        )
        .bind(&username)
        .execute(&repo.pool)
        .await
        .unwrap();
        insert_worker(&repo.pool, &worker_id, "verify-provider").await;

        let mut task = make_task(&task_id, &username);
        task.deterministic = true;
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.14")
            .await
            .unwrap();

        let completed = repo
            .complete_for_worker(
                &task_id,
                &worker_id,
                Some("sha1:result-reference"),
                Some("done"),
            )
            .await
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);

        let attestation_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_attestations
             WHERE task_id = $1 AND worker_id = $2 AND verdict = 'checksum_attestation'",
        )
        .bind(&task_id)
        .bind(&worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(attestation_count, 1);

        cleanup_task_case(&repo.pool, &task_id, &username, Some(&worker_id)).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn managed_consensus_round_requires_persisted_matching_worker_evidence() {
        let (p, fixture) = match pool("task_repository_managed_consensus_round").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let owner = format!("consensus-owner-{unique}");
        let task_id = format!("consensus-task-{unique}");
        let worker_ids = [
            format!("consensus-worker-a-{unique}"),
            format!("consensus-worker-b-{unique}"),
            format!("consensus-worker-c-{unique}"),
        ];
        let provider_users = [
            format!("consensus-provider-a-{unique}"),
            format!("consensus-provider-b-{unique}"),
            format!("consensus-provider-c-{unique}"),
        ];
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();
        for (worker_id, provider_user) in worker_ids.iter().zip(provider_users.iter()) {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)",
            )
            .bind(provider_user)
            .execute(&repo.pool)
            .await
            .unwrap();
            insert_worker(&repo.pool, worker_id, provider_user).await;
        }

        let mut task = make_task(&task_id, &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task.max_cpt = 100;
        task = repo.create(&task).await.unwrap();
        let workers: Vec<_> = worker_ids
            .iter()
            .enumerate()
            .map(|(index, worker_id)| {
                let mut worker = make_worker_node(worker_id, &format!("10.0.0.{}", index + 10));
                worker.username = provider_users[index].clone();
                worker
            })
            .collect();
        let (attempt, assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .expect("pending task should create a consensus attempt");
        let allowance: i64 = repo
            .managed_v1_replica_allowance_for_attempt(attempt.id)
            .await
            .unwrap();
        assert_eq!(allowance, 30);
        let held_amounts: (i64, i32, i64, i64, i64) = sqlx::query_as(
            "SELECT max_cpt, replica_count, reserved_usage_cpt, reserved_fee_cpt, held_total_cpt
             FROM managed_consensus_usage_holds WHERE attempt_id = $1",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(held_amounts, (30, 3, 90, 9, 99));
        assert_eq!(assignments.len(), 3);
        let legacy_completion = repo
            .complete_for_worker(
                &task.task_id,
                &assignments[0].worker_id,
                Some("legacy-bypass"),
                Some("legacy-bypass"),
            )
            .await;
        assert!(legacy_completion.is_err());
        assert!(repo
            .fail_for_worker(&task.task_id, &assignments[0].worker_id, "legacy-bypass")
            .await
            .is_err());

        let output = b"consensus-output".to_vec();
        let result = hivemind_proto::ManagedConsensusResult {
            protocol_version: 1,
            status: "completed".into(),
            output: output.clone(),
            usage_units: 7,
            executed_ops: 7,
            output_bytes: output.len() as u64,
            runtime: "hcode".into(),
            backend_id: hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_BACKEND_ID.into(),
            semantics_manifest_sha256:
                hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_SEMANTICS_DIGEST.into(),
            source_sha256: hivemind_managed_consensus::digest_hex(
                task.task_source.as_deref().unwrap().as_bytes(),
            ),
            input_sha256: hivemind_managed_consensus::digest_hex(
                task.torrent_source.as_deref().unwrap().as_bytes(),
            ),
            result_digest: hivemind_managed_consensus::digest_hex(&output),
            ..hivemind_proto::ManagedConsensusResult::default()
        };
        let result_json = result.encode_to_vec();
        let result_digest = hivemind_proto::managed_consensus_result_digest(&result);
        let binding = managed_consensus_binding(&task, &attempt);
        let mut observations = Vec::new();
        for assignment in assignments.iter().take(2) {
            assert!(repo
                .mark_managed_consensus_replica_running(
                    attempt.id,
                    &assignment.replica_id,
                    &assignment.worker_id
                )
                .await
                .unwrap());
            assert!(repo
                .mark_managed_consensus_replica_running(
                    attempt.id,
                    &assignment.replica_id,
                    &assignment.worker_id
                )
                .await
                .unwrap());
            assert_eq!(
                repo.record_managed_consensus_observation(
                    &task.task_id,
                    attempt.id,
                    &attempt.round_id,
                    &assignment.replica_id,
                    &assignment.worker_id,
                    true,
                    &result_digest,
                    output.len() as i64,
                    &result_json,
                    7,
                    7,
                )
                .await
                .unwrap(),
                ManagedConsensusObservationOutcome::Recorded
            );
            if assignment.replica_id == assignments[0].replica_id {
                assert_eq!(
                    repo.record_managed_consensus_observation(
                        &task.task_id,
                        attempt.id,
                        &attempt.round_id,
                        &assignment.replica_id,
                        &assignment.worker_id,
                        true,
                        &result_digest,
                        output.len() as i64,
                        &result_json,
                        7,
                        7,
                    )
                    .await
                    .unwrap(),
                    ManagedConsensusObservationOutcome::Duplicate
                );
                assert!(repo
                    .record_managed_consensus_observation(
                        &task.task_id,
                        attempt.id,
                        &attempt.round_id,
                        &assignment.replica_id,
                        &assignment.worker_id,
                        true,
                        &result_digest,
                        output.len() as i64,
                        &result_json,
                        7,
                        11,
                    )
                    .await
                    .is_err());
            }
            observations.push(ConsensusObservation {
                worker_id: assignment.worker_id.clone(),
                replica_id: assignment.replica_id.clone(),
                attempt_id: assignment.worker_attempt_id.clone(),
                binding: managed_consensus_binding_for_assignment(&task, assignment),
                success: true,
                output_digest: hivemind_managed_consensus::output_digest(&output),
                result_digest: hivemind_managed_consensus::output_digest(
                    &hivemind_proto::canonical_managed_consensus_result(&result).encode_to_vec(),
                ),
                output_bytes: output.len() as u64,
                claimed_usage_units: 7,
                claimed_executed_ops: 7,
            });
        }
        let certificate = hivemind_managed_consensus::evaluate_quorum(
            &binding,
            QuorumPolicy::new(3, 2).unwrap(),
            &observations,
        )
        .unwrap();
        let mut forged_certificate = certificate.clone();
        forged_certificate.participants[0].worker_id = "not-assigned".into();
        forged_certificate.certificate_digest =
            hivemind_managed_consensus::certificate_digest(&forged_certificate);
        assert!(repo
            .complete_managed_consensus(&forged_certificate, "consensus-output", true)
            .await
            .is_err());
        assert!(repo
            .complete_managed_consensus(&certificate, "consensus-output", false)
            .await
            .is_err());
        let held_state: (String, i64) = sqlx::query_as(
            "SELECT state, charged_amount_cpt FROM managed_consensus_usage_holds WHERE attempt_id = $1",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(held_state, ("held".into(), 0));
        assert!(repo
            .complete_managed_consensus(&certificate, "consensus-output", true)
            .await
            .unwrap());

        let task_state: (String, bool, i64, Option<String>) = sqlx::query_as(
            "SELECT status, billing_settled, billed_amount, managed_consensus_state
             FROM tasks WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            task_state,
            ("COMPLETED".into(), true, 15, Some("quorum_reached".into()))
        );
        let legacy_settlement_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_settlements WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(legacy_settlement_count, 0);
        let v1_hold: (String, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT state, reserved_usage_cpt, reserved_fee_cpt, held_total_cpt,
                    actual_usage_cpt, charged_amount_cpt, refund_cpt
             FROM managed_consensus_usage_holds WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(v1_hold, ("settled".into(), 90, 9, 99, 14, 15, 84));
        let active_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(active_reservations, 0);
        let owner_balance: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&owner)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(owner_balance, 985);
        for provider_user in provider_users.iter().take(2) {
            let balance: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(provider_user)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
            assert_eq!(balance, 7);
        }
        let replica_states: Vec<String> = sqlx::query_scalar(
            "SELECT state FROM managed_consensus_replicas WHERE attempt_id = $1 ORDER BY replica_id",
        )
        .bind(attempt.id)
        .fetch_all(&repo.pool)
        .await
        .unwrap();
        assert_eq!(replica_states, vec!["reported", "reported", "cancelled"]);
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn managed_consensus_observe_records_shadow_evidence_without_settlement() {
        let (p, fixture) = match pool("task_repository_managed_consensus_observe").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let owner = format!("observe-owner-{unique}");
        let task_id = format!("observe-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();
        let worker_ids = [
            format!("observe-worker-a-{unique}"),
            format!("observe-worker-b-{unique}"),
            format!("observe-worker-c-{unique}"),
        ];
        let provider_users = [
            format!("observe-provider-a-{unique}"),
            format!("observe-provider-b-{unique}"),
            format!("observe-provider-c-{unique}"),
        ];
        for (worker_id, provider_user) in worker_ids.iter().zip(provider_users.iter()) {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)",
            )
            .bind(provider_user)
            .execute(&repo.pool)
            .await
            .unwrap();
            insert_worker(&repo.pool, worker_id, provider_user).await;
        }
        let mut task = make_task(&task_id, &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task = repo.create(&task).await.unwrap();
        let workers: Vec<_> = worker_ids
            .iter()
            .enumerate()
            .map(|(index, worker_id)| {
                let mut worker = make_worker_node(worker_id, &format!("10.0.3.{}", index + 10));
                worker.username = provider_users[index].clone();
                worker
            })
            .collect();
        let (attempt, assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "observe")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attempt.mode, "observe");
        let output = b"shadow-output".to_vec();
        let result = hivemind_proto::ManagedConsensusResult {
            protocol_version: 1,
            status: "completed".into(),
            output: output.clone(),
            usage_units: 1,
            executed_ops: 1,
            output_bytes: output.len() as u64,
            runtime: "hcode".into(),
            backend_id: hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_BACKEND_ID.into(),
            semantics_manifest_sha256:
                hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_SEMANTICS_DIGEST.into(),
            source_sha256: hivemind_managed_consensus::digest_hex(
                task.task_source.as_deref().unwrap().as_bytes(),
            ),
            input_sha256: hivemind_managed_consensus::digest_hex(
                task.torrent_source.as_deref().unwrap().as_bytes(),
            ),
            result_digest: hivemind_managed_consensus::digest_hex(&output),
            ..hivemind_proto::ManagedConsensusResult::default()
        };
        let result_json = result.encode_to_vec();
        let result_digest = hivemind_proto::managed_consensus_result_digest(&result);
        let binding = crate::dispatcher::managed_consensus_binding(&task, &attempt);
        let mut observations = Vec::new();
        for assignment in assignments.iter().take(2) {
            repo.mark_managed_consensus_replica_running(
                attempt.id,
                &assignment.replica_id,
                &assignment.worker_id,
            )
            .await
            .unwrap();
            repo.record_managed_consensus_observation(
                &task.task_id,
                attempt.id,
                &attempt.round_id,
                &assignment.replica_id,
                &assignment.worker_id,
                true,
                &result_digest,
                output.len() as i64,
                &result_json,
                1,
                1,
            )
            .await
            .unwrap();
            observations.push(ConsensusObservation {
                worker_id: assignment.worker_id.clone(),
                replica_id: assignment.replica_id.clone(),
                attempt_id: assignment.worker_attempt_id.clone(),
                binding: crate::dispatcher::managed_consensus_binding_for_assignment(
                    &task, assignment,
                ),
                success: true,
                output_digest: hivemind_managed_consensus::output_digest(&output),
                result_digest: hivemind_managed_consensus::output_digest(
                    &hivemind_proto::canonical_managed_consensus_result(&result).encode_to_vec(),
                ),
                output_bytes: output.len() as u64,
                claimed_usage_units: 1,
                claimed_executed_ops: 1,
            });
        }
        let certificate = hivemind_managed_consensus::evaluate_quorum(
            &binding,
            QuorumPolicy::new(3, 2).unwrap(),
            &observations,
        )
        .unwrap();
        assert!(repo
            .complete_managed_consensus_observe(&task.task_id, attempt.id, Some(&certificate), true)
            .await
            .unwrap());
        let observed = repo.find_by_task_id(&task.task_id).await.unwrap().unwrap();
        assert_eq!(observed.status, TaskStatus::Observed);
        assert!(observed.output.is_none());
        assert!(!observed.billing_settled);
        let state: (String, String, i64) = sqlx::query_as(
            "SELECT a.state, t.managed_consensus_state,\n                    (SELECT COUNT(*) FROM managed_consensus_settlements s WHERE s.task_id = t.task_id)\n             FROM managed_consensus_attempts a\n             JOIN tasks t ON t.managed_consensus_attempt_id = a.id\n             WHERE a.id = $1",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            state,
            (
                "shadow_quorum_reached".into(),
                "shadow_quorum_reached".into(),
                0
            )
        );

        for stops_confirmed in [true, false] {
            let pending_task_id = format!("observe-timeout-{stops_confirmed}-{unique}");
            let mut pending_task = make_task(&pending_task_id, &owner);
            pending_task.runtime = Some("hcode".into());
            pending_task.task_source = Some("return input".into());
            pending_task.torrent_source = Some("{}".into());
            pending_task.deterministic = true;
            let pending_task = repo.create(&pending_task).await.unwrap();
            let (pending_attempt, pending_assignments) = repo
                .create_managed_consensus_attempt(&pending_task, &workers, 3, 2, 120, "observe")
                .await
                .unwrap()
                .unwrap();
            assert!(repo
                .complete_managed_consensus_observe(
                    &pending_task.task_id,
                    pending_attempt.id,
                    None,
                    stops_confirmed,
                )
                .await
                .unwrap());

            let state: (String, i64, i64, i64) = sqlx::query_as(
                "SELECT a.state,
                        (SELECT COUNT(*) FROM managed_consensus_worker_reservations r
                         WHERE r.attempt_id = a.id AND r.state = 'active'),
                        (SELECT COUNT(*) FROM managed_consensus_usage_holds h
                         WHERE h.attempt_id = a.id),
                        (SELECT COUNT(*) FROM managed_consensus_settlements s
                         WHERE s.task_id = t.task_id)
                 FROM managed_consensus_attempts a
                 JOIN tasks t ON t.managed_consensus_attempt_id = a.id
                 WHERE a.id = $1",
            )
            .bind(pending_attempt.id)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
            if stops_confirmed {
                assert_eq!(state, ("shadow_no_quorum".into(), 0, 0, 0));
            } else {
                assert_eq!(state, ("shadow_stop_pending".into(), 3, 0, 0));
                assert!(repo
                    .finalize_managed_consensus_stop_pending(
                        &pending_task.task_id,
                        pending_attempt.id,
                    )
                    .await
                    .unwrap()
                    .is_none());
                let active_reservations: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM managed_consensus_worker_reservations
                     WHERE attempt_id = $1 AND state = 'active'",
                )
                .bind(pending_attempt.id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
                assert_eq!(active_reservations, 3);
                for assignment in &pending_assignments {
                    assert!(repo
                        .mark_managed_consensus_replica_stop_confirmed(
                            &pending_task.task_id,
                            pending_attempt.id,
                            &assignment.replica_id,
                        )
                        .await
                        .unwrap());
                }
                repo.finalize_managed_consensus_stop_pending(
                    &pending_task.task_id,
                    pending_attempt.id,
                )
                .await
                .unwrap()
                .expect("confirmed observe stop must finalize without settlement");
                let finalized: (String, i64, i64, i64, bool, i64) = sqlx::query_as(
                    "SELECT a.state,
                            (SELECT COUNT(*) FROM managed_consensus_worker_reservations r
                             WHERE r.attempt_id = a.id AND r.state = 'active'),
                            (SELECT COUNT(*) FROM managed_consensus_usage_holds h
                             WHERE h.attempt_id = a.id),
                            (SELECT COUNT(*) FROM managed_consensus_settlements s
                             WHERE s.task_id = t.task_id),
                            t.billing_settled, t.billed_amount
                     FROM managed_consensus_attempts a
                     JOIN tasks t ON t.managed_consensus_attempt_id = a.id
                     WHERE a.id = $1",
                )
                .bind(pending_attempt.id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
                assert_eq!(finalized, ("shadow_no_quorum".into(), 0, 0, 0, false, 0));
            }
            let observed = repo
                .find_by_task_id(&pending_task.task_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(observed.status, TaskStatus::Observed);
            assert!(observed.output.is_none());
            assert!(!observed.billing_settled);
            assert_eq!(observed.billed_amount, 0);
        }
        fixture.cleanup().await.ok();
    }

    /// A database error with SQLSTATE 40P01, as PostgreSQL reports a deadlock.
    #[derive(Debug)]
    struct DeadlockDatabaseError;

    impl std::fmt::Display for DeadlockDatabaseError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("deadlock detected")
        }
    }

    impl std::error::Error for DeadlockDatabaseError {}

    impl sqlx::error::DatabaseError for DeadlockDatabaseError {
        fn message(&self) -> &str {
            "deadlock detected"
        }

        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(std::borrow::Cow::Borrowed("40P01"))
        }

        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
    }

    fn deadlock_error() -> anyhow::Error {
        anyhow::Error::from(sqlx::Error::Database(Box::new(DeadlockDatabaseError)))
    }

    /// The retry helper reruns a settlement after a deadlock and returns the first success.
    /// These tests need no database.
    #[tokio::test]
    async fn retry_on_deadlock_returns_the_first_success() {
        let mut calls = 0u32;
        let result = retry_on_deadlock(3, || {
            calls += 1;
            let attempt = calls;
            async move {
                if attempt < 2 {
                    Err(deadlock_error())
                } else {
                    Ok(attempt)
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(result, 2);
        assert_eq!(calls, 2);
    }

    #[tokio::test]
    async fn retry_on_deadlock_stops_after_the_attempt_bound() {
        let mut calls = 0u32;
        let result: Result<()> = retry_on_deadlock(3, || {
            calls += 1;
            async { Err(deadlock_error()) }
        })
        .await;
        let error = result.unwrap_err();
        assert!(hivemind_database::postgres::is_deadlock_error(&error));
        assert_eq!(calls, 3);
    }

    #[tokio::test]
    async fn retry_on_deadlock_does_not_retry_other_errors() {
        let mut calls = 0u32;
        let result: Result<()> = retry_on_deadlock(3, || {
            calls += 1;
            async { Err(anyhow::anyhow!("not a deadlock")) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    /// Creates an owner, three providers with Workers, and a pending managed task.
    async fn persisted_count_fixture(
        repo: &TaskRepository,
        prefix: &str,
    ) -> (Task, Vec<WorkerNode>) {
        let unique = uuid::Uuid::new_v4().to_string();
        let owner = format!("{prefix}-owner-{unique}");
        let task_id = format!("{prefix}-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();
        let mut workers = Vec::new();
        for index in 0..3 {
            let worker_id = format!("{prefix}-worker-{index}-{unique}");
            let provider = format!("{prefix}-provider-{index}-{unique}");
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)",
            )
            .bind(&provider)
            .execute(&repo.pool)
            .await
            .unwrap();
            insert_worker(&repo.pool, &worker_id, &provider).await;
            let mut worker = make_worker_node(&worker_id, &format!("10.0.3.{}", index + 10));
            worker.username = provider;
            workers.push(worker);
        }
        let mut task = make_task(&task_id, &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task.max_cpt = 100;
        repo.create(&task).await.unwrap();
        (task, workers)
    }

    /// Settlement must find the replica rows the attempt persisted. A row that disappears
    /// from an attempt that was created with three replicas is corruption, so it refuses.
    #[tokio::test]
    async fn settlement_refuses_an_attempt_that_lost_a_replica_row() {
        let (p, fixture) = match pool("task_repository_replica_rows_lost").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let (task, workers) = persisted_count_fixture(&repo, "rows-lost").await;
        let (attempt, _assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        sqlx::query(
            "DELETE FROM managed_consensus_replicas
             WHERE attempt_id = $1 AND replica_id = 'replica-3'",
        )
        .bind(attempt.id)
        .execute(&repo.pool)
        .await
        .unwrap();
        let result = repo
            .mark_managed_consensus_no_quorum(
                &task.task_id,
                attempt.id,
                "test no quorum",
                task.max_retries,
            )
            .await;
        assert!(
            result.is_err(),
            "an attempt that lost a replica row must not settle"
        );
        fixture.cleanup().await.ok();
    }

    /// A lazily dispatched attempt persists two replicas, and settlement accepts exactly that.
    #[tokio::test]
    async fn lazy_settlement_accepts_the_persisted_initial_replica_set() {
        let (p, fixture) = match pool("task_repository_lazy_initial_settles").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let (task, workers) = persisted_count_fixture(&repo, "lazy-initial").await;
        let (attempt, _assignments) = repo
            .create_managed_consensus_attempt(&task, &workers[..2], 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        let updated = repo
            .mark_managed_consensus_no_quorum(
                &task.task_id,
                attempt.id,
                "test no quorum",
                task.max_retries,
            )
            .await
            .unwrap()
            .expect("a lazy attempt with its persisted replica set should settle");
        assert_eq!(updated.status, TaskStatus::Failed);
        fixture.cleanup().await.ok();
    }

    /// An escalation adds one replica row and records it, so the strict count includes it.
    #[tokio::test]
    async fn settlement_counts_a_replica_added_by_escalation() {
        let (p, fixture) = match pool("task_repository_lazy_escalated_settles").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let (task, workers) = persisted_count_fixture(&repo, "lazy-escalated").await;
        let (attempt, _assignments) = repo
            .create_managed_consensus_attempt(&task, &workers[..2], 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        let spare = repo
            .add_managed_consensus_replica(
                &task.task_id,
                attempt.id,
                &workers[2],
                120,
                crate::scheduler::OwnerRule::Distinct,
                true,
            )
            .await
            .unwrap()
            .expect("the spare Worker should join the attempt");
        assert_eq!(spare.0.replica_id, "replica-3");
        let added: i32 = sqlx::query_scalar(
            "SELECT added_replicas FROM managed_consensus_attempts WHERE id = $1",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(added, 1);
        let updated = repo
            .mark_managed_consensus_no_quorum(
                &task.task_id,
                attempt.id,
                "test no quorum",
                task.max_retries,
            )
            .await
            .unwrap()
            .expect("an escalated lazy attempt with its three rows should settle");
        assert_eq!(updated.status, TaskStatus::Failed);
        fixture.cleanup().await.ok();
    }

    async fn attempt_deadline(repo: &TaskRepository, attempt_id: Uuid) -> DateTime<Utc> {
        sqlx::query_scalar("SELECT deadline FROM managed_consensus_attempts WHERE id = $1")
            .bind(attempt_id)
            .fetch_one(&repo.pool)
            .await
            .unwrap()
    }

    /// A hedge spare keeps the attempt deadline, while an escalation extends it.
    #[tokio::test]
    async fn hedge_keeps_the_attempt_deadline_and_escalation_extends_it() {
        let (p, fixture) = match pool("task_repository_hedge_deadline").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);

        let (hedge_task, hedge_workers) = persisted_count_fixture(&repo, "hedge-keep").await;
        let (hedge_attempt, _assignments) = repo
            .create_managed_consensus_attempt(
                &hedge_task,
                &hedge_workers[..2],
                3,
                2,
                120,
                "enforce",
            )
            .await
            .unwrap()
            .unwrap();
        let before = attempt_deadline(&repo, hedge_attempt.id).await;
        let hedge = repo
            .add_managed_consensus_replica(
                &hedge_task.task_id,
                hedge_attempt.id,
                &hedge_workers[2],
                120,
                crate::scheduler::OwnerRule::Distinct,
                false,
            )
            .await
            .unwrap()
            .expect("a hedge spare should join while the window is open");
        assert_eq!(hedge.1, before, "a hedge returns the unchanged deadline");
        assert_eq!(attempt_deadline(&repo, hedge_attempt.id).await, before);

        let (escalation_task, escalation_workers) =
            persisted_count_fixture(&repo, "escalate-extend").await;
        let (escalation_attempt, _assignments) = repo
            .create_managed_consensus_attempt(
                &escalation_task,
                &escalation_workers[..2],
                3,
                2,
                120,
                "enforce",
            )
            .await
            .unwrap()
            .unwrap();
        let before = attempt_deadline(&repo, escalation_attempt.id).await;
        let escalation = repo
            .add_managed_consensus_replica(
                &escalation_task.task_id,
                escalation_attempt.id,
                &escalation_workers[2],
                120,
                crate::scheduler::OwnerRule::Distinct,
                true,
            )
            .await
            .unwrap()
            .expect("an escalation should join while its extension has room");
        assert!(escalation.1 > before, "an escalation extends the deadline");
        assert_eq!(
            attempt_deadline(&repo, escalation_attempt.id).await,
            escalation.1
        );
        fixture.cleanup().await.ok();
    }

    /// A task that ends without a certificate is FAILED and is not charged. The hold is refunded
    /// in full and no provider is paid, even though one replica returned valid usage.
    #[tokio::test]
    async fn failed_task_without_certificate_is_not_charged() {
        let (p, fixture) = match pool("task_repository_failed_no_charge").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let (task, workers) = persisted_count_fixture(&repo, "failed-no-charge").await;
        let (attempt, assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        assert!(repo
            .mark_managed_consensus_replica_running(
                attempt.id,
                &assignments[0].replica_id,
                &assignments[0].worker_id
            )
            .await
            .unwrap());
        let output = b"one-valid-vote".to_vec();
        let result = hivemind_proto::ManagedConsensusResult {
            protocol_version: 1,
            status: "completed".into(),
            output: output.clone(),
            usage_units: 30,
            executed_ops: 30,
            output_bytes: output.len() as u64,
            runtime: "hcode".into(),
            backend_id: hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_BACKEND_ID.into(),
            semantics_manifest_sha256:
                hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_SEMANTICS_DIGEST.into(),
            source_sha256: hivemind_managed_consensus::digest_hex(
                task.task_source.as_deref().unwrap().as_bytes(),
            ),
            input_sha256: hivemind_managed_consensus::digest_hex(
                task.torrent_source.as_deref().unwrap().as_bytes(),
            ),
            result_digest: hivemind_managed_consensus::digest_hex(&output),
            ..hivemind_proto::ManagedConsensusResult::default()
        };
        let result_json = result.encode_to_vec();
        let result_digest = hivemind_proto::managed_consensus_result_digest(&result);
        repo.record_managed_consensus_observation(
            &task.task_id,
            attempt.id,
            &attempt.round_id,
            &assignments[0].replica_id,
            &assignments[0].worker_id,
            true,
            &result_digest,
            output.len() as i64,
            &result_json,
            30,
            30,
        )
        .await
        .unwrap();
        let updated = repo
            .mark_managed_consensus_no_quorum(
                &task.task_id,
                attempt.id,
                "test no quorum",
                task.max_retries,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.status, TaskStatus::Failed);
        let billed: i64 = sqlx::query_scalar("SELECT billed_amount FROM tasks WHERE task_id = $1")
            .bind(&task.task_id)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
        assert_eq!(billed, 0, "a task without a certificate is not charged");
        let owner_balance: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&task.owner)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(owner_balance, 1000, "the hold is refunded in full");
        for worker in &workers {
            let provider_balance: i64 =
                sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                    .bind(&worker.username)
                    .fetch_one(&repo.pool)
                    .await
                    .unwrap();
            assert_eq!(
                provider_balance, 0,
                "no provider is paid for a task without a certificate"
            );
        }
        let (state, charged, refund, held_total, billing): (String, i64, i64, i64, String) =
            sqlx::query_as(
                "SELECT state, charged_amount_cpt, refund_cpt, held_total_cpt, billing_version
                 FROM managed_consensus_usage_holds WHERE attempt_id = $1",
            )
            .bind(attempt.id)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
        assert_eq!(
            (state.as_str(), charged, refund),
            ("settled", 0, held_total)
        );
        assert_eq!(billing, "hcode-billing-v3-failed-no-charge");
        fixture.cleanup().await.ok();
    }

    /// A completed v1 result carrying output claims, as a Worker would report it.
    fn result_with_claims(
        task: &Task,
        output: &[u8],
        claims: Vec<hivemind_proto::OutputArtifactClaim>,
    ) -> hivemind_proto::ManagedConsensusResult {
        hivemind_proto::ManagedConsensusResult {
            protocol_version: 1,
            status: "completed".into(),
            output: output.to_vec(),
            usage_units: 30,
            executed_ops: 30,
            output_bytes: output.len() as u64,
            runtime: "hcode".into(),
            backend_id: hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_BACKEND_ID.into(),
            semantics_manifest_sha256:
                hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_SEMANTICS_DIGEST.into(),
            source_sha256: hivemind_managed_consensus::digest_hex(
                task.task_source.as_deref().unwrap().as_bytes(),
            ),
            input_sha256: hivemind_managed_consensus::digest_hex(
                task.torrent_source.as_deref().unwrap().as_bytes(),
            ),
            result_digest: hivemind_managed_consensus::digest_hex(output),
            output_artifacts: claims,
            ..hivemind_proto::ManagedConsensusResult::default()
        }
    }

    /// Output artifacts come from the certified quorum only. Both certified replicas report
    /// the same claims, so both Workers are listed as holders. A task without a certificate
    /// has none, and replicas that disagree are an error rather than a guess.
    #[tokio::test]
    async fn output_artifacts_are_read_from_the_certified_quorum() {
        let (p, fixture) = match pool("task_repository_output_artifacts").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let (task, workers) = persisted_count_fixture(&repo, "output-artifacts").await;
        assert!(
            repo.task_output_artifacts(&task.task_id)
                .await
                .unwrap()
                .is_empty(),
            "no certificate, no output artifacts"
        );
        let (attempt, assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        let claim = |name: &str, hex: char| hivemind_proto::OutputArtifactClaim {
            shard_sha256: vec![format!("sha256:{}", "e".repeat(64)); 5],
            name: name.into(),
            sha256: format!("sha256:{}", hex.to_string().repeat(64)),
            size_bytes: 48,
        };
        let output = b"ok".to_vec();
        let agreed = vec![claim("a", 'a'), claim("b", 'b')];
        for (index, claims) in [(0, agreed.clone()), (1, agreed.clone())] {
            let assignment = &assignments[index];
            assert!(repo
                .mark_managed_consensus_replica_running(
                    attempt.id,
                    &assignment.replica_id,
                    &assignment.worker_id
                )
                .await
                .unwrap());
            let result = result_with_claims(&task, &output, claims);
            repo.record_managed_consensus_observation(
                &task.task_id,
                attempt.id,
                &attempt.round_id,
                &assignment.replica_id,
                &assignment.worker_id,
                true,
                &hivemind_proto::managed_consensus_result_digest(&result),
                output.len() as i64,
                &result.encode_to_vec(),
                30,
                30,
            )
            .await
            .unwrap();
        }
        let participants = [&assignments[0], &assignments[1]];
        sqlx::query(
            "INSERT INTO managed_consensus_certificates
                (task_id, attempt_id, execution_id, round_id, protocol_version,
                 request_digest, result_digest, output_bytes, quorum, matching_votes,
                 participant_worker_ids, participant_replica_ids, certificate_digest)
             VALUES ($1, $2, $3, $4, 1, $5, $6, 2, 2, 2, $7, $8, $9)",
        )
        .bind(&task.task_id)
        .bind(attempt.id)
        .bind(&attempt.execution_id)
        .bind(&attempt.round_id)
        .bind(&attempt.request_digest)
        .bind(format!("sha256:{}", "c".repeat(64)))
        .bind(serde_json::json!(participants
            .iter()
            .map(|a| &a.worker_id)
            .collect::<Vec<_>>()))
        .bind(serde_json::json!(participants
            .iter()
            .map(|a| &a.replica_id)
            .collect::<Vec<_>>()))
        .bind(format!("sha256:{}", "d".repeat(64)))
        .execute(&repo.pool)
        .await
        .unwrap();

        let artifacts = repo.task_output_artifacts(&task.task_id).await.unwrap();
        let mut expected_holders = vec![
            assignments[0].worker_id.clone(),
            assignments[1].worker_id.clone(),
        ];
        expected_holders.sort();
        assert_eq!(
            artifacts
                .iter()
                .map(|a| (a.name.as_str(), a.size_bytes))
                .collect::<Vec<_>>(),
            [("a", 48), ("b", 48)]
        );
        assert!(artifacts
            .iter()
            .all(|a| a.holder_worker_ids == expected_holders));

        // A task that asked for storage is placed once from its certificate.
        sqlx::query("UPDATE users SET balance = 1000 WHERE username = $1")
            .bind(&task.owner)
            .execute(&repo.pool)
            .await
            .unwrap();
        for n in 0..5 {
            sqlx::query(
                "INSERT INTO worker_nodes (worker_id, username, ip, storage_available_gb, registered_at)
                 VALUES ($1, 'provider', '127.0.0.1', 10, NOW() - INTERVAL '2 days')",
            )
            .bind(format!("keeper-{n}-{}", task.task_id))
            .execute(&repo.pool)
            .await
            .unwrap();
        }
        let storage = crate::output_storage::OutputStorage::new(repo.pool.clone(), 40);
        assert_eq!(
            storage.place_certified(&repo).await.unwrap(),
            0,
            "no key, nothing stored"
        );
        storage
            .set_task_key(&task.task_id, &task.owner, &[1; 32], &[2; 32], 0)
            .await
            .unwrap();
        assert_eq!(
            repo.task_output_key(&task.task_id).await.unwrap(),
            Some((vec![1; 32], vec![2; 32]))
        );
        // Without money the reason is kept for the owner, and a later pass succeeds.
        sqlx::query("UPDATE users SET balance = 0 WHERE username = $1")
            .bind(&task.owner)
            .execute(&repo.pool)
            .await
            .unwrap();
        assert_eq!(storage.place_certified(&repo).await.unwrap(), 0);
        let why = storage
            .why_missing(&task.owner, &task.task_id, "a")
            .await
            .unwrap()
            .unwrap();
        assert!(why.contains("insufficient balance"), "{why}");
        sqlx::query("UPDATE users SET balance = 1000 WHERE username = $1")
            .bind(&task.owner)
            .execute(&repo.pool)
            .await
            .unwrap();
        assert_eq!(storage.place_certified(&repo).await.unwrap(), 2);
        assert_eq!(storage.place_certified(&repo).await.unwrap(), 0);
        let stored = storage
            .locate(&task.owner, &task.task_id, "a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.shards.len(), 5);
        // Two outputs under 1 MiB for seven days at 40.
        let balance: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(&task.owner)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
        assert_eq!(balance, 1000 - 2 * 280);

        // Persisted evidence that disagrees must surface as an error.
        let other = result_with_claims(&task, &output, vec![claim("a", 'f')]);
        sqlx::query(
            "UPDATE managed_consensus_replicas SET result_json = $1
             WHERE attempt_id = $2 AND replica_id = $3",
        )
        .bind(other.encode_to_vec())
        .bind(attempt.id)
        .bind(&assignments[1].replica_id)
        .execute(&repo.pool)
        .await
        .unwrap();
        assert!(repo.task_output_artifacts(&task.task_id).await.is_err());
        fixture.cleanup().await.ok();
    }

    /// An expiry mark applies only to the deadline its claim read. An escalation that
    /// extends the deadline after the claim must leave the attempt running.
    #[tokio::test]
    async fn expired_no_quorum_mark_follows_the_claimed_deadline() {
        let (p, fixture) = match pool("task_repository_expired_mark_deadline_guard").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let owner = format!("expired-mark-owner-{unique}");
        let task_id = format!("expired-mark-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();
        let worker_ids = [
            format!("expired-mark-worker-a-{unique}"),
            format!("expired-mark-worker-b-{unique}"),
            format!("expired-mark-worker-c-{unique}"),
        ];
        let provider_users = [
            format!("expired-mark-provider-{unique}-0"),
            format!("expired-mark-provider-{unique}-1"),
            format!("expired-mark-provider-{unique}-2"),
        ];
        for (worker_id, provider_user) in worker_ids.iter().zip(provider_users.iter()) {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)",
            )
            .bind(provider_user)
            .execute(&repo.pool)
            .await
            .unwrap();
            insert_worker(&repo.pool, worker_id, provider_user).await;
        }
        let mut task = make_task(&task_id, &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task.max_cpt = 100;
        repo.create(&task).await.unwrap();
        let workers: Vec<_> = worker_ids
            .iter()
            .enumerate()
            .map(|(index, worker_id)| {
                let mut worker = make_worker_node(worker_id, &format!("10.0.2.{}", index + 10));
                worker.username = provider_users[index].clone();
                worker
            })
            .collect();
        let (attempt, _assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        sqlx::query(
            "UPDATE managed_consensus_attempts
             SET deadline = NOW() - INTERVAL '1 second'
             WHERE id = $1",
        )
        .bind(attempt.id)
        .execute(&repo.pool)
        .await
        .unwrap();
        let (_targets, claimed_deadline) = repo
            .claim_managed_consensus_expiry(&task_id, attempt.id)
            .await
            .unwrap()
            .expect("an attempt past its deadline should be claimed");
        // An escalation extends the deadline after the claim.
        sqlx::query(
            "UPDATE managed_consensus_attempts
             SET deadline = NOW() + INTERVAL '60 seconds'
             WHERE id = $1",
        )
        .bind(attempt.id)
        .execute(&repo.pool)
        .await
        .unwrap();
        let refused = repo
            .mark_managed_consensus_expired_no_quorum(
                &task_id,
                attempt.id,
                claimed_deadline,
                "test expiry",
                task.max_retries,
            )
            .await
            .unwrap();
        assert!(refused.is_none(), "an extended attempt must not be marked");
        let state: String =
            sqlx::query_scalar("SELECT state FROM managed_consensus_attempts WHERE id = $1")
                .bind(attempt.id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert!(
            matches!(state.as_str(), "dispatching" | "running"),
            "state was {state}"
        );
        // With the claimed deadline still in place, the same mark ends the attempt.
        sqlx::query("UPDATE managed_consensus_attempts SET deadline = $2 WHERE id = $1")
            .bind(attempt.id)
            .bind(claimed_deadline)
            .execute(&repo.pool)
            .await
            .unwrap();
        let updated = repo
            .mark_managed_consensus_expired_no_quorum(
                &task_id,
                attempt.id,
                claimed_deadline,
                "test expiry",
                task.max_retries,
            )
            .await
            .unwrap()
            .expect("an unmoved deadline should end the attempt");
        assert_eq!(updated.status, TaskStatus::Failed);
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn managed_consensus_no_quorum_fences_late_observations() {
        let (p, fixture) = match pool("task_repository_managed_consensus_no_quorum").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let owner = format!("no-quorum-owner-{unique}");
        let task_id = format!("no-quorum-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();
        let worker_ids = [
            format!("no-quorum-worker-a-{unique}"),
            format!("no-quorum-worker-b-{unique}"),
            format!("no-quorum-worker-c-{unique}"),
        ];
        let provider_users = [
            format!("no-quorum-provider-{unique}-0"),
            format!("no-quorum-provider-{unique}-1"),
            format!("no-quorum-provider-{unique}-2"),
        ];
        for (worker_id, provider_user) in worker_ids.iter().zip(provider_users.iter()) {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)",
            )
            .bind(provider_user)
            .execute(&repo.pool)
            .await
            .unwrap();
            insert_worker(&repo.pool, worker_id, provider_user).await;
        }
        let mut task = make_task(&task_id, &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task.max_cpt = 100;
        repo.create(&task).await.unwrap();
        let workers: Vec<_> = worker_ids
            .iter()
            .enumerate()
            .map(|(index, worker_id)| {
                let mut worker = make_worker_node(worker_id, &format!("10.0.1.{}", index + 10));
                worker.username = provider_users[index].clone();
                worker
            })
            .collect();
        let (attempt, assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        // Model a legacy in-progress hold: its escrow total can exceed the
        // task-total max_cpt while preserving the original per-replica cap.
        sqlx::query(
            "UPDATE managed_consensus_usage_holds
             SET max_cpt = 100, reserved_usage_cpt = 300, reserved_fee_cpt = 30,
                 held_total_cpt = 330, billing_version = $2
             WHERE attempt_id = $1",
        )
        .bind(attempt.id)
        .bind(MANAGED_CONSENSUS_V1_LEGACY_BILLING_VERSION)
        .execute(&repo.pool)
        .await
        .unwrap();
        let new_hold_total = managed_v1_total_budget_hold(100, 3).unwrap().3;
        sqlx::query("UPDATE users SET balance = balance - $1 WHERE username = $2")
            .bind(330 - new_hold_total)
            .bind(&owner)
            .execute(&repo.pool)
            .await
            .unwrap();
        assert_eq!(
            repo.managed_v1_replica_allowance_for_attempt(attempt.id)
                .await
                .unwrap(),
            100
        );
        assert!(repo
            .mark_managed_consensus_replica_running(
                attempt.id,
                &assignments[0].replica_id,
                &assignments[0].worker_id
            )
            .await
            .unwrap());
        let output = b"one-vote".to_vec();
        let result = hivemind_proto::ManagedConsensusResult {
            protocol_version: 1,
            status: "completed".into(),
            output: output.clone(),
            usage_units: 60,
            executed_ops: 60,
            output_bytes: output.len() as u64,
            runtime: "hcode".into(),
            backend_id: hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_BACKEND_ID.into(),
            semantics_manifest_sha256:
                hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_SEMANTICS_DIGEST.into(),
            source_sha256: hivemind_managed_consensus::digest_hex(
                task.task_source.as_deref().unwrap().as_bytes(),
            ),
            input_sha256: hivemind_managed_consensus::digest_hex(
                task.torrent_source.as_deref().unwrap().as_bytes(),
            ),
            result_digest: hivemind_managed_consensus::digest_hex(&output),
            ..hivemind_proto::ManagedConsensusResult::default()
        };
        let result_json = result.encode_to_vec();
        let result_digest = hivemind_proto::managed_consensus_result_digest(&result);
        repo.record_managed_consensus_observation(
            &task.task_id,
            attempt.id,
            &attempt.round_id,
            &assignments[0].replica_id,
            &assignments[0].worker_id,
            true,
            &result_digest,
            output.len() as i64,
            &result_json,
            60,
            60,
        )
        .await
        .unwrap();
        let updated = repo
            .mark_managed_consensus_no_quorum(
                &task.task_id,
                attempt.id,
                "test no quorum",
                task.max_retries,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.status, TaskStatus::Failed);
        assert_eq!(updated.retry_count, 0);
        let late = repo
            .record_managed_consensus_observation(
                &task.task_id,
                attempt.id,
                &attempt.round_id,
                &assignments[1].replica_id,
                &assignments[1].worker_id,
                true,
                &result_digest,
                output.len() as i64,
                &result_json,
                60,
                60,
            )
            .await;
        assert!(late.is_err());
        let attempt_state: String =
            sqlx::query_scalar("SELECT state FROM managed_consensus_attempts WHERE id = $1")
                .bind(attempt.id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(attempt_state, "no_quorum");
        let active_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(active_reservations, 0);
        let settled_hold: (String, i64, i64, i64) = sqlx::query_as(
            "SELECT state, actual_usage_cpt, charged_amount_cpt, refund_cpt
             FROM managed_consensus_usage_holds WHERE attempt_id = $1",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(settled_hold, ("settled".into(), 60, 66, 264));
        let provider_balance: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&provider_users[0])
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(provider_balance, 60);
        let payout: (i64, i64, bool) = sqlx::query_as(
            "SELECT usage_units, payout_amount_cpt, eligible
             FROM managed_consensus_replica_payouts
             WHERE attempt_id = $1 AND replica_id = 'replica-1'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(payout, (60, 60, true));
        let owner_balance_before_retry: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&owner)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(owner_balance_before_retry, 934);

        // Simulate a pre-fix persisted retry row. The prior owner-funded attempt
        // fences creation and terminally fails the row without another debit.
        sqlx::query("UPDATE tasks SET status = 'PENDING' WHERE task_id = $1")
            .bind(&task_id)
            .execute(&repo.pool)
            .await
            .unwrap();
        assert!(repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .is_none());
        let retry_state: (String, i64) =
            sqlx::query_as("SELECT status, billed_amount FROM tasks WHERE task_id = $1")
                .bind(&task_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(retry_state, ("FAILED".into(), 66));
        let owner_balance_after_retry: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&owner)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(owner_balance_after_retry, owner_balance_before_retry);
        let attempt_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_attempts WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(attempt_count, 1);
        let hold_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_usage_holds WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(hold_count, 1);
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn managed_v1_quorum_stop_pending_preserves_certificate_output_and_hold() {
        let (pool, fixture) = match pool("task_repository_managed_v1_quorum_stop_pending").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(pool);
        let suffix = Uuid::new_v4();
        let owner = format!("quorum-stop-pending-owner-{suffix}");
        let task_id = format!("quorum-stop-pending-task-{suffix}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();
        let worker_ids: Vec<_> = (0..3)
            .map(|index| format!("quorum-stop-pending-worker-{index}-{suffix}"))
            .collect();
        let provider_users: Vec<_> = (0..3)
            .map(|index| format!("quorum-stop-pending-provider-{index}-{suffix}"))
            .collect();
        for (worker_id, provider) in worker_ids.iter().zip(&provider_users) {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)",
            )
            .bind(provider)
            .execute(&repo.pool)
            .await
            .unwrap();
            insert_worker(&repo.pool, worker_id, provider).await;
        }
        let mut task = make_task(&task_id, &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task.max_cpt = 100;
        let task = repo.create(&task).await.unwrap();
        let workers: Vec<_> = worker_ids
            .iter()
            .enumerate()
            .map(|(index, worker_id)| {
                let mut worker = make_worker_node(worker_id, &format!("10.0.6.{}", index + 10));
                worker.username = provider_users[index].clone();
                worker
            })
            .collect();
        let (attempt, assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        let output = b"quorum-pending-output".to_vec();
        let result = hivemind_proto::ManagedConsensusResult {
            protocol_version: 1,
            status: "completed".into(),
            output: output.clone(),
            usage_units: 12,
            executed_ops: 12,
            output_bytes: output.len() as u64,
            runtime: "hcode".into(),
            backend_id: hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_BACKEND_ID.into(),
            semantics_manifest_sha256:
                hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_SEMANTICS_DIGEST.into(),
            source_sha256: hivemind_managed_consensus::digest_hex(
                task.task_source.as_deref().unwrap().as_bytes(),
            ),
            input_sha256: hivemind_managed_consensus::digest_hex(
                task.torrent_source.as_deref().unwrap().as_bytes(),
            ),
            result_digest: hivemind_managed_consensus::digest_hex(&output),
            ..hivemind_proto::ManagedConsensusResult::default()
        };
        let result_json = result.encode_to_vec();
        let persisted_result_digest = hivemind_proto::managed_consensus_result_digest(&result);
        let canonical_result_json =
            hivemind_proto::canonical_managed_consensus_result(&result).encode_to_vec();
        let binding = crate::dispatcher::managed_consensus_binding(&task, &attempt);
        let mut observations = Vec::new();
        for assignment in assignments.iter().take(2) {
            assert!(repo
                .mark_managed_consensus_replica_running(
                    attempt.id,
                    &assignment.replica_id,
                    &assignment.worker_id
                )
                .await
                .unwrap());
            repo.record_managed_consensus_observation(
                &task_id,
                attempt.id,
                &attempt.round_id,
                &assignment.replica_id,
                &assignment.worker_id,
                true,
                &persisted_result_digest,
                output.len() as i64,
                &result_json,
                12,
                12,
            )
            .await
            .unwrap();
            observations.push(ConsensusObservation {
                worker_id: assignment.worker_id.clone(),
                replica_id: assignment.replica_id.clone(),
                attempt_id: assignment.worker_attempt_id.clone(),
                binding: crate::dispatcher::managed_consensus_binding_for_assignment(
                    &task, assignment,
                ),
                success: true,
                output_digest: hivemind_managed_consensus::output_digest(&output),
                result_digest: hivemind_managed_consensus::output_digest(&canonical_result_json),
                output_bytes: output.len() as u64,
                claimed_usage_units: 12,
                claimed_executed_ops: 12,
            });
        }
        let nonparticipant = &assignments[2];
        let nonparticipant_output = b"divergent-nonparticipant-output".to_vec();
        let nonparticipant_result = hivemind_proto::ManagedConsensusResult {
            output: nonparticipant_output.clone(),
            usage_units: 18,
            executed_ops: 18,
            output_bytes: nonparticipant_output.len() as u64,
            result_digest: hivemind_managed_consensus::digest_hex(&nonparticipant_output),
            ..result.clone()
        };
        let nonparticipant_json = nonparticipant_result.encode_to_vec();
        let nonparticipant_digest =
            hivemind_proto::managed_consensus_result_digest(&nonparticipant_result);
        assert!(repo
            .mark_managed_consensus_replica_running(
                attempt.id,
                &nonparticipant.replica_id,
                &nonparticipant.worker_id
            )
            .await
            .unwrap());
        repo.record_managed_consensus_observation(
            &task_id,
            attempt.id,
            &attempt.round_id,
            &nonparticipant.replica_id,
            &nonparticipant.worker_id,
            true,
            &nonparticipant_digest,
            nonparticipant_output.len() as i64,
            &nonparticipant_json,
            18,
            18,
        )
        .await
        .unwrap();
        let certificate = hivemind_managed_consensus::evaluate_quorum(
            &binding,
            QuorumPolicy::new(3, 2).unwrap(),
            &observations,
        )
        .unwrap();
        let pending = repo
            .mark_managed_consensus_quorum_stop_pending(
                &task_id,
                attempt.id,
                &certificate,
                "quorum-pending-output",
            )
            .await
            .unwrap()
            .expect("valid quorum must persist while a Worker stop is pending");
        assert_eq!(pending.status, TaskStatus::Completed);
        assert_eq!(pending.output.as_deref(), Some("quorum-pending-output"));
        assert!(!pending.billing_settled);
        let pending_hold: (String, i64) = sqlx::query_as(
            "SELECT state, charged_amount_cpt FROM managed_consensus_usage_holds WHERE attempt_id = $1",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(pending_hold, ("held".into(), 0));
        sqlx::query(
            "UPDATE managed_consensus_replicas
             SET worker_attempt_id = 'mismatched-attempt'
             WHERE attempt_id = $1 AND replica_id = $2",
        )
        .bind(attempt.id)
        .bind(&nonparticipant.replica_id)
        .execute(&repo.pool)
        .await
        .unwrap();
        let owner_balance: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&owner)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(owner_balance, 901);
        let active_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(active_reservations, 3);

        assert!(!repo
            .mark_managed_consensus_replica_stop_confirmed(
                &task_id,
                Uuid::new_v4(),
                &assignments[2].replica_id,
            )
            .await
            .unwrap());
        assert!(repo
            .mark_managed_consensus_replica_stop_confirmed(
                &task_id,
                attempt.id,
                &assignments[2].replica_id,
            )
            .await
            .unwrap());
        let nonparticipant_state: (String, String) = sqlx::query_as(
            "SELECT state, worker_attempt_id FROM managed_consensus_replicas
             WHERE attempt_id = $1 AND replica_id = $2",
        )
        .bind(attempt.id)
        .bind(&assignments[2].replica_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            nonparticipant_state,
            ("superseded".into(), "mismatched-attempt".into())
        );
        let settled = repo
            .finalize_managed_consensus_stop_pending(&task_id, attempt.id)
            .await
            .unwrap()
            .expect("confirmed stop must recover and settle the persisted certificate");
        assert_eq!(settled.status, TaskStatus::Completed);
        assert_eq!(settled.output.as_deref(), Some("quorum-pending-output"));
        assert!(settled.billing_settled);
        let hold: (String, i64, i64, i64) = sqlx::query_as(
            "SELECT state, actual_usage_cpt, charged_amount_cpt, refund_cpt
             FROM managed_consensus_usage_holds WHERE attempt_id = $1",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(hold, ("settled".into(), 24, 26, 73));
        let invalid_nonparticipant_payout: (i64, i64, bool) = sqlx::query_as(
            "SELECT usage_units, payout_amount_cpt, eligible
             FROM managed_consensus_replica_payouts
             WHERE attempt_id = $1 AND replica_id = $2",
        )
        .bind(attempt.id)
        .bind(&nonparticipant.replica_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(invalid_nonparticipant_payout, (18, 0, false));
        let task_state: (String, bool, i64, Option<String>) = sqlx::query_as(
            "SELECT status, billing_settled, billed_amount, managed_consensus_state
             FROM tasks WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            task_state,
            ("COMPLETED".into(), true, 26, Some("quorum_reached".into()))
        );
        let owner_balance: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&owner)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(owner_balance, 974);
        for provider in provider_users.iter().take(2) {
            let provider_balance: i64 =
                sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                    .bind(provider)
                    .fetch_one(&repo.pool)
                    .await
                    .unwrap();
            assert_eq!(provider_balance, 12);
        }
        let active_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(active_reservations, 0);
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn managed_v1_stop_pending_keeps_hold_until_confirmed_then_refunds_without_certificate() {
        let (pool, fixture) = match pool("task_repository_managed_v1_stop_pending").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(pool);
        let suffix = Uuid::new_v4();
        let owner = format!("stop-pending-owner-{suffix}");
        let task_id = format!("stop-pending-task-{suffix}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();
        let worker_ids: Vec<_> = (0..3)
            .map(|index| format!("stop-pending-worker-{index}-{suffix}"))
            .collect();
        let provider_users: Vec<_> = (0..3)
            .map(|index| format!("stop-pending-provider-{index}-{suffix}"))
            .collect();
        for (worker_id, provider) in worker_ids.iter().zip(&provider_users) {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)",
            )
            .bind(provider)
            .execute(&repo.pool)
            .await
            .unwrap();
            insert_worker(&repo.pool, worker_id, provider).await;
        }
        let mut task = make_task(&task_id, &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task.max_cpt = 100;
        task = repo.create(&task).await.unwrap();
        let workers: Vec<_> = worker_ids
            .iter()
            .enumerate()
            .map(|(index, worker_id)| {
                let mut worker = make_worker_node(worker_id, &format!("10.0.5.{}", index + 10));
                worker.username = provider_users[index].clone();
                worker
            })
            .collect();
        let (attempt, assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        assert!(repo
            .mark_managed_consensus_replica_running(
                attempt.id,
                &assignments[0].replica_id,
                &assignments[0].worker_id
            )
            .await
            .unwrap());
        let output = b"one-valid-vote".to_vec();
        let result = hivemind_proto::ManagedConsensusResult {
            protocol_version: 1,
            status: "completed".into(),
            output: output.clone(),
            usage_units: 12,
            executed_ops: 12,
            output_bytes: output.len() as u64,
            runtime: "hcode".into(),
            backend_id: hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_BACKEND_ID.into(),
            semantics_manifest_sha256:
                hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_SEMANTICS_DIGEST.into(),
            source_sha256: hivemind_managed_consensus::digest_hex(
                task.task_source.as_deref().unwrap().as_bytes(),
            ),
            input_sha256: hivemind_managed_consensus::digest_hex(
                task.torrent_source.as_deref().unwrap().as_bytes(),
            ),
            result_digest: hivemind_managed_consensus::digest_hex(&output),
            ..hivemind_proto::ManagedConsensusResult::default()
        };
        repo.record_managed_consensus_observation(
            &task_id,
            attempt.id,
            &attempt.round_id,
            &assignments[0].replica_id,
            &assignments[0].worker_id,
            true,
            &hivemind_proto::managed_consensus_result_digest(&result),
            output.len() as i64,
            &result.encode_to_vec(),
            12,
            12,
        )
        .await
        .unwrap();
        repo.mark_managed_consensus_stop_pending(&task_id, attempt.id, "stop not confirmed")
            .await
            .unwrap()
            .expect("active task must enter stop-pending");
        let pending_hold: (String, i64) = sqlx::query_as(
            "SELECT state, charged_amount_cpt FROM managed_consensus_usage_holds WHERE attempt_id = $1",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(pending_hold, ("held".into(), 0));
        let owner_balance: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&owner)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(owner_balance, 901);
        let active_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(active_reservations, 3);

        let late_result_json = result.encode_to_vec();
        let late_result_digest = hivemind_proto::managed_consensus_result_digest(&result);
        assert!(repo
            .record_managed_consensus_observation(
                &task_id,
                attempt.id,
                &attempt.round_id,
                &assignments[1].replica_id,
                &assignments[1].worker_id,
                true,
                &late_result_digest,
                output.len() as i64,
                &late_result_json,
                12,
                12,
            )
            .await
            .is_err());
        assert!(repo
            .mark_managed_consensus_replica_stop_confirmed(
                &task_id,
                attempt.id,
                &assignments[1].replica_id,
            )
            .await
            .unwrap());
        assert_eq!(
            repo.record_managed_consensus_observation(
                &task_id,
                attempt.id,
                &attempt.round_id,
                &assignments[1].replica_id,
                &assignments[1].worker_id,
                true,
                &late_result_digest,
                output.len() as i64,
                &late_result_json,
                12,
                12,
            )
            .await
            .unwrap(),
            ManagedConsensusObservationOutcome::Recorded
        );
        assert!(repo
            .mark_managed_consensus_replica_stop_confirmed(
                &task_id,
                attempt.id,
                &assignments[2].replica_id,
            )
            .await
            .unwrap());

        repo.finalize_managed_consensus_stop_pending(&task_id, attempt.id)
            .await
            .unwrap()
            .expect("confirmed stop must finalize the hold");
        let settled_hold: (String, i64, i64, i64) = sqlx::query_as(
            "SELECT state, actual_usage_cpt, charged_amount_cpt, refund_cpt
             FROM managed_consensus_usage_holds WHERE attempt_id = $1",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        // v3: the task never gets a certificate, so the valid replies stay evidence only.
        // Nothing is charged, the whole hold is refunded, and no Worker is paid.
        assert_eq!(settled_hold, ("settled".into(), 0, 0, 99));
        let (status, billed, balance): (String, i64, i64) = sqlx::query_as(
            "SELECT t.status, t.billed_amount, u.balance FROM tasks t
             JOIN users u ON u.username = t.owner WHERE t.task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!((status.as_str(), billed, balance), ("FAILED", 0, 1000));
        let provider_balance: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&provider_users[0])
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(provider_balance, 0);
        let late_provider_index = worker_ids
            .iter()
            .position(|worker_id| worker_id == &assignments[1].worker_id)
            .expect("late-receipt Worker belongs to the assigned provider set");
        let late_provider_balance: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
                .bind(&provider_users[late_provider_index])
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(late_provider_balance, 0);
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn managed_v1_consensus_cancel_keeps_reservations_until_stop_confirmation() {
        let (p, fixture) = match pool("task_repository_managed_v1_consensus_cancel").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let owner = format!("cancel-consensus-owner-{unique}");
        let task_id = format!("cancel-consensus-task-{unique}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();
        let worker_ids = [
            format!("cancel-consensus-worker-a-{unique}"),
            format!("cancel-consensus-worker-b-{unique}"),
            format!("cancel-consensus-worker-c-{unique}"),
        ];
        for (index, worker_id) in worker_ids.iter().enumerate() {
            insert_worker(
                &repo.pool,
                worker_id,
                &format!("cancel-consensus-provider-{unique}-{index}"),
            )
            .await;
        }
        let mut task = make_task(&task_id, &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task.max_cpt = 100;
        task = repo.create(&task).await.unwrap();
        let workers: Vec<_> = worker_ids
            .iter()
            .enumerate()
            .map(|(index, worker_id)| {
                make_worker_node(worker_id, &format!("10.0.2.{}", index + 10))
            })
            .collect();
        let (attempt, assignments) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();

        let cancelled = repo.cancel(&task_id).await.unwrap();
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        let attempt_state: String =
            sqlx::query_scalar("SELECT state FROM managed_consensus_attempts WHERE id = $1")
                .bind(attempt.id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(attempt_state, "cancel_pending");
        let active_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(active_reservations, 3);
        let pending_replicas: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_replicas
             WHERE attempt_id = $1 AND state = 'cancel_pending'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(pending_replicas, 3);

        assert!(repo
            .finalize_managed_consensus_stop_pending(&task_id, attempt.id)
            .await
            .unwrap()
            .is_none());
        let active_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(active_reservations, 3);
        for assignment in &assignments {
            assert!(repo
                .mark_managed_consensus_replica_stop_confirmed(
                    &task_id,
                    attempt.id,
                    &assignment.replica_id,
                )
                .await
                .unwrap());
        }
        repo.finalize_managed_consensus_stop_pending(&task_id, attempt.id)
            .await
            .unwrap()
            .expect("stop confirmation should finalize cancellation");
        let final_state: String =
            sqlx::query_scalar("SELECT state FROM managed_consensus_attempts WHERE id = $1")
                .bind(attempt.id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(final_state, "cancelled");
        let active_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt.id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(active_reservations, 0);
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn retiring_active_v0_consensus_defers_reservation_release_until_stop_confirmation() {
        let (pool, fixture) = match pool("task_repository_retiring_active_v0_consensus").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(pool);
        let suffix = Uuid::new_v4();
        let owner = format!("retired-active-v0-owner-{suffix}");
        let task_id = format!("retired-active-v0-task-{suffix}");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&repo.pool)
        .await
        .unwrap();

        let worker_ids = [
            format!("retired-active-v0-worker-a-{suffix}"),
            format!("retired-active-v0-worker-b-{suffix}"),
            format!("retired-active-v0-worker-c-{suffix}"),
        ];
        for (index, worker_id) in worker_ids.iter().enumerate() {
            insert_worker(
                &repo.pool,
                worker_id,
                &format!("retired-active-v0-provider-{suffix}-{index}"),
            )
            .await;
        }

        let mut task = make_task(&task_id, &owner);
        task.runtime = Some("managed-function-v0".into());
        task.task_source = Some("return input".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task = repo.create(&task).await.unwrap();

        let attempt_id = Uuid::new_v4();
        let execution_id = format!("managed-execution-v0:{suffix}");
        let round_id = format!("managed-consensus-round-v0:{suffix}:0");
        let request_digest = format!("sha256:{}", "a".repeat(64));
        sqlx::query(
            "INSERT INTO managed_consensus_attempts
                (id, task_id, execution_id, round_id, request_digest, replica_count, quorum,
                 mode, state, deadline)
             VALUES ($1, $2, $3, $4, $5, 3, 2, 'enforce', 'running', NOW() + INTERVAL '5 minutes')",
        )
        .bind(attempt_id)
        .bind(&task_id)
        .bind(&execution_id)
        .bind(&round_id)
        .bind(&request_digest)
        .execute(&repo.pool)
        .await
        .unwrap();
        for (index, worker_id) in worker_ids.iter().enumerate() {
            let replica_id = format!("replica-{}", index + 1);
            let worker_attempt_id = format!("{round_id}:{replica_id}");
            let worker_ip = format!("10.0.4.{}", index + 10);
            sqlx::query(
                "INSERT INTO managed_consensus_worker_reservations (attempt_id, worker_id)
                 VALUES ($1, $2)",
            )
            .bind(attempt_id)
            .bind(worker_id)
            .execute(&repo.pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO managed_consensus_replicas
                    (task_id, attempt_id, replica_id, worker_id, worker_ip, provider_user,
                     execution_id, worker_attempt_id, request_digest, state)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'running')",
            )
            .bind(&task_id)
            .bind(attempt_id)
            .bind(&replica_id)
            .bind(worker_id)
            .bind(&worker_ip)
            .bind(format!("retired-active-v0-provider-{suffix}-{index}"))
            .bind(&execution_id)
            .bind(&worker_attempt_id)
            .bind(&request_digest)
            .execute(&repo.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "UPDATE tasks SET
                status = 'RUNNING', worker_id = $2, worker_ip = '10.0.4.10',
                managed_consensus_version = 1, managed_consensus_mode = 'enforce',
                managed_replica_count = 3, managed_quorum = 2,
                managed_consensus_state = 'running', managed_consensus_attempt_id = $3,
                managed_consensus_updated_at = NOW(), last_update = NOW()
             WHERE task_id = $1",
        )
        .bind(&task_id)
        .bind(&worker_ids[0])
        .bind(attempt_id)
        .execute(&repo.pool)
        .await
        .unwrap();

        let retired = repo
            .retire_nonterminal_managed_function_v0_tasks()
            .await
            .unwrap();
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].task_id, task_id);
        assert_eq!(retired[0].status, TaskStatus::Cancelled);
        assert_eq!(
            retired[0].status_message.as_deref(),
            Some(MANAGED_FUNCTION_V0_RETIREMENT_REASON)
        );
        let attempt_state: (String, Option<String>) = sqlx::query_as(
            "SELECT state, failure_reason FROM managed_consensus_attempts WHERE id = $1",
        )
        .bind(attempt_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            attempt_state,
            (
                "cancel_pending".into(),
                Some(MANAGED_FUNCTION_V0_RETIREMENT_REASON.into())
            )
        );
        let pending_replicas: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_replicas
             WHERE attempt_id = $1 AND state = 'cancel_pending'",
        )
        .bind(attempt_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(pending_replicas, 3);
        let active_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(active_reservations, 3);

        let stop_targets = repo
            .managed_consensus_stop_targets(&task_id, attempt_id)
            .await
            .unwrap();
        assert_eq!(stop_targets.len(), 3);
        let stale_targets = repo
            .managed_consensus_stop_targets(&task_id, Uuid::new_v4())
            .await
            .unwrap();
        assert!(stale_targets.is_empty());
        assert_eq!(stop_targets[0].worker_id, worker_ids[0]);
        assert_eq!(stop_targets[0].worker_ip, "10.0.4.10");
        assert_eq!(stop_targets[0].execution_id, execution_id);
        assert_eq!(stop_targets[0].round_id, round_id);
        assert_eq!(
            stop_targets[0].idempotency_key,
            format!("managed-consensus-v1:{}", task.id.simple())
        );
        let pending_stops = repo
            .managed_consensus_pending_stop_attempts()
            .await
            .unwrap();
        assert_eq!(pending_stops.len(), 1);
        assert_eq!(pending_stops[0].0.task_id, task_id);
        assert_eq!(pending_stops[0].1.id, attempt_id);

        let v1_holds: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_usage_holds WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let v1_payouts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_replica_payouts WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(v1_holds, 0);
        assert_eq!(v1_payouts, 0);

        for target in &stop_targets {
            assert!(repo
                .mark_managed_consensus_replica_stop_confirmed(
                    &task_id,
                    attempt_id,
                    &target.replica_id,
                )
                .await
                .unwrap());
        }
        let reservations_after_stop_confirmation: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'active'",
        )
        .bind(attempt_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(reservations_after_stop_confirmation, 3);

        let finalized = repo
            .finalize_managed_consensus_stop_pending(&task_id, attempt_id)
            .await
            .unwrap()
            .expect("confirmed stops must finalize the retired attempt");
        assert_eq!(finalized.status, TaskStatus::Cancelled);
        let final_attempt_state: String =
            sqlx::query_scalar("SELECT state FROM managed_consensus_attempts WHERE id = $1")
                .bind(attempt_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(final_attempt_state, "cancelled");
        let released_reservations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_worker_reservations
             WHERE attempt_id = $1 AND state = 'released'",
        )
        .bind(attempt_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(released_reservations, 3);
        let final_v1_holds: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_usage_holds WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let final_v1_payouts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM managed_consensus_replica_payouts WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(final_v1_holds, 0);
        assert_eq!(final_v1_payouts, 0);

        fixture.cleanup().await.unwrap();
    }

    /// Two settlements credit the same two provider accounts in opposite replica
    /// order. A holder transaction pins the first account, so settlement 0 queues on
    /// it and then settlement 1 queues behind it. Taking account locks in replica
    /// order closes a cycle here, and one settlement fails with a deadlock.
    #[tokio::test]
    async fn concurrent_settlements_with_reversed_provider_order_do_not_deadlock() {
        let (pool, fixture) = pool("task_repository_settlement_lock_order")
            .await
            .expect("hivemind_test database must be reachable");
        let repo = std::sync::Arc::new(TaskRepository::new(pool.clone()));
        let unique = Uuid::new_v4().simple().to_string();
        let owner = format!("lock-order-owner-{unique}");
        let providers: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|suffix| format!("lock-order-provider-{suffix}-{unique}"))
            .collect();
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
        for provider in &providers {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)",
            )
            .bind(provider)
            .execute(&pool)
            .await
            .unwrap();
        }

        // Task 0 maps replica-1 to provider a and replica-2 to provider b. Task 1 reverses them.
        let mut settlements = Vec::new();
        for (task_index, order) in [[0usize, 1, 2], [1, 0, 2]].into_iter().enumerate() {
            let task_id = format!("lock-order-task-{task_index}-{unique}");
            let output = format!("lock-order-output-{task_index}");
            let mut task = make_task(&task_id, &owner);
            task.runtime = Some("hcode".into());
            task.task_source = Some("return input".into());
            task.torrent_source = Some("{}".into());
            task.deterministic = true;
            task.max_cpt = 100;
            task = repo.create(&task).await.unwrap();
            let mut workers = Vec::new();
            for (position, provider_index) in order.into_iter().enumerate() {
                let worker_id = format!("lock-order-worker-{task_index}-{position}-{unique}");
                insert_worker(&pool, &worker_id, &providers[provider_index]).await;
                let mut worker = make_worker_node(
                    &worker_id,
                    &format!("10.0.{}.{}", 60 + task_index, position + 10),
                );
                worker.username = providers[provider_index].clone();
                workers.push(worker);
            }
            let (attempt, assignments) = repo
                .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
                .await
                .unwrap()
                .expect("pending task should create a consensus attempt");
            let output_bytes = output.as_bytes().to_vec();
            let result = hivemind_proto::ManagedConsensusResult {
                protocol_version: 1,
                status: "completed".into(),
                output: output_bytes.clone(),
                usage_units: 12,
                executed_ops: 12,
                output_bytes: output_bytes.len() as u64,
                runtime: "hcode".into(),
                backend_id: hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_BACKEND_ID.into(),
                semantics_manifest_sha256:
                    hivemind_managed_consensus::MANAGED_DSL_V1_DEFAULT_SEMANTICS_DIGEST.into(),
                source_sha256: hivemind_managed_consensus::digest_hex(
                    task.task_source.as_deref().unwrap().as_bytes(),
                ),
                input_sha256: hivemind_managed_consensus::digest_hex(
                    task.torrent_source.as_deref().unwrap().as_bytes(),
                ),
                result_digest: hivemind_managed_consensus::digest_hex(&output_bytes),
                ..hivemind_proto::ManagedConsensusResult::default()
            };
            let result_json = result.encode_to_vec();
            let result_digest = hivemind_proto::managed_consensus_result_digest(&result);
            let binding = managed_consensus_binding(&task, &attempt);
            let mut observations = Vec::new();
            for assignment in assignments.iter().take(2) {
                assert!(repo
                    .mark_managed_consensus_replica_running(
                        attempt.id,
                        &assignment.replica_id,
                        &assignment.worker_id
                    )
                    .await
                    .unwrap());
                repo.record_managed_consensus_observation(
                    &task_id,
                    attempt.id,
                    &attempt.round_id,
                    &assignment.replica_id,
                    &assignment.worker_id,
                    true,
                    &result_digest,
                    output_bytes.len() as i64,
                    &result_json,
                    12,
                    12,
                )
                .await
                .unwrap();
                observations.push(ConsensusObservation {
                    worker_id: assignment.worker_id.clone(),
                    replica_id: assignment.replica_id.clone(),
                    attempt_id: assignment.worker_attempt_id.clone(),
                    binding: managed_consensus_binding_for_assignment(&task, assignment),
                    success: true,
                    output_digest: hivemind_managed_consensus::output_digest(&output_bytes),
                    result_digest: hivemind_managed_consensus::output_digest(
                        &hivemind_proto::canonical_managed_consensus_result(&result)
                            .encode_to_vec(),
                    ),
                    output_bytes: output_bytes.len() as u64,
                    claimed_usage_units: 12,
                    claimed_executed_ops: 12,
                });
            }
            let certificate = hivemind_managed_consensus::evaluate_quorum(
                &binding,
                QuorumPolicy::new(3, 2).unwrap(),
                &observations,
            )
            .unwrap();
            settlements.push((task_id, certificate, output));
        }

        // Pin provider a. Each settlement is started only after the previous one is
        // queued, so settlement 0 is first in line for the pinned account.
        let mut holder = pool.begin().await.unwrap();
        sqlx::query("SELECT username FROM users WHERE username = $1 FOR UPDATE")
            .bind(&providers[0])
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        let mut handles = Vec::new();
        let mut task_ids = Vec::new();
        for (index, (task_id, certificate, output)) in settlements.into_iter().enumerate() {
            task_ids.push(task_id);
            let repo = repo.clone();
            handles.push(tokio::spawn(async move {
                repo.complete_managed_consensus(&certificate, &output, true)
                    .await
            }));
            wait_for_account_lock_waiters(&pool, index as i64 + 1).await;
        }
        holder.commit().await.unwrap();
        for handle in handles {
            let completed = handle
                .await
                .unwrap()
                .expect("settlement must not fail with a deadlock");
            assert!(completed);
        }
        for task_id in &task_ids {
            let status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1")
                .bind(task_id)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(status, "COMPLETED");
        }
        fixture.cleanup().await.unwrap();
    }

    async fn wait_for_account_lock_waiters(pool: &PgPool, expected: i64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND wait_event_type = 'Lock'
                   AND query ILIKE '%users%'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting >= expected {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "only {waiting} of {expected} settlements queued on account locks"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    async fn insert_worker(pool: &PgPool, worker_id: &str, username: &str) {
        sqlx::query(
            "INSERT INTO worker_nodes (worker_id, username, ip, cpu_cores, memory_gb)
             VALUES ($1, $2, '10.0.0.2', 4, 16)",
        )
        .bind(worker_id)
        .bind(username)
        .execute(pool)
        .await
        .unwrap();
    }

    fn make_worker_node(worker_id: &str, ip: &str) -> WorkerNode {
        WorkerNode {
            id: uuid::Uuid::new_v4(),
            worker_id: worker_id.into(),
            username: "test".into(),
            ip: ip.into(),
            virtual_ip: None,
            hostname: None,
            cpu_cores: 4,
            memory_gb: 16,
            cpu_score: 400,
            gpu_score: 0,
            gpu_memory_gb: 0,
            gpu_name: None,
            vram_mb: 0,
            storage_total_gb: 500,
            storage_available_gb: 200,
            provider_enabled: true,
            cpu_cores_limit: 0,
            memory_gb_limit: 0,
            gpu_memory_gb_limit: 0,
            storage_gb_limit: 0,
            min_cpt_per_hour: 0,
            location: "local".into(),
            status: hivemind_models::WorkerStatus::Idle,
            cpu_usage: 0.0,
            memory_usage: 0.0,
            gpu_usage: 0.0,
            gpu_memory_usage: 0.0,
            available_memory_gb: 16,
            queue_capacity: 4,
            general_compute_capabilities_json: None,
            managed_dsl_capabilities_json: None,
            admission_mode: hivemind_models::PRIVATE_STATIC_ADMISSION_MODE.into(),
            dynamic_capabilities_json: None,
            dynamic_capabilities_digest: None,
            dynamic_admission_ready: false,
            dynamic_readiness_reason: None,
            dynamic_observed_at: None,
            benchmark_report_json: None,
            resource_observation_json: None,
            last_heartbeat: Utc::now(),
            registered_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn general_compute_claim_creates_attempt_bound_transfer_lease() {
        let (p, fixture) = match pool("task_repository_general_compute_lease_claim").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let worker_id = format!("lease-claim-worker-{unique}");
        sqlx::query(
            "INSERT INTO worker_reputation
                (worker_id, successful_tasks, failed_tasks, score, banned)
             VALUES ($1, 1, 0, 100, false)",
        )
        .bind(&worker_id)
        .execute(&repo.pool)
        .await
        .unwrap();
        let request = inline_general_compute_request(&unique, b"claim lease source");
        let task_id = format!("lease-claim-{unique}");
        let mut task = task_for_general_compute_request(&task_id, "lease-claim-owner", &request);
        task.max_cpt = 0;
        repo.create(&task).await.unwrap();

        let assigned = repo
            .assign_to_worker(&task_id, &worker_id, "10.0.0.9")
            .await
            .unwrap();
        assert_eq!(assigned.status, TaskStatus::Assigned);
        let lease = repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .expect("claim and lease creation must commit together");
        assert!(lease.matches_assignment(
            &task_id,
            &request.execution_id,
            &request.attempt_id,
            &worker_id,
        ));

        cleanup_task_case(&repo.pool, &task_id, "lease-claim-owner", None).await;
        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_transfer_lease_is_bound_to_the_assignment() {
        let (p, fixture) = match pool("task_repository_general_compute_lease_binding").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let (task_id, request) =
            create_assigned_general_compute_task(&repo, "lease-binding", "worker-a").await;

        let lease = repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .expect("general-compute assignment must create a lease");
        assert_eq!(lease.generation, 1);
        assert!(lease.matches_assignment(
            &task_id,
            &request.execution_id,
            &request.attempt_id,
            "worker-a",
        ));
        assert!(!lease.matches_assignment(
            &task_id,
            &request.execution_id,
            &request.attempt_id,
            "worker-b",
        ));

        let legacy_task_id = format!("legacy-lease-{}", uuid::Uuid::new_v4());
        let legacy = make_task(&legacy_task_id, "legacy-lease-owner");
        repo.create(&legacy).await.unwrap();
        repo.assign_to_worker(&legacy_task_id, "worker-a", "10.0.0.1")
            .await
            .unwrap();
        assert!(repo
            .general_compute_transfer_lease(&legacy_task_id)
            .await
            .unwrap()
            .is_none());

        cleanup_task_case(&repo.pool, &task_id, "lease-binding-owner", None).await;
        cleanup_task_case(&repo.pool, &legacy_task_id, "legacy-lease-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_redispatch_revokes_and_rotates_transfer_lease() {
        let (p, fixture) = match pool("task_repository_general_compute_lease_rotation").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let (task_id, request) =
            create_assigned_general_compute_task(&repo, "lease-rotation", "worker-a").await;
        let first = repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .unwrap();

        let pending = repo
            .reset_to_pending_for_worker(&task_id, "worker-a")
            .await
            .unwrap();
        assert!(repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .is_none());
        let rotated: GeneralComputeRequest =
            serde_json::from_slice(pending.general_compute_manifest_json.as_deref().unwrap())
                .unwrap();
        assert_ne!(rotated.attempt_id, request.attempt_id);

        repo.assign_to_worker(&task_id, "worker-b", "10.0.0.2")
            .await
            .unwrap();
        let second = repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.generation, first.generation + 1);
        assert!(second.matches_assignment(
            &task_id,
            &rotated.execution_id,
            &rotated.attempt_id,
            "worker-b",
        ));

        let first_state: String = sqlx::query_scalar(
            "SELECT state FROM general_compute_transfer_leases
             WHERE task_id = $1 AND generation = $2",
        )
        .bind(&task_id)
        .bind(first.generation)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(first_state, "revoked");

        cleanup_task_case(&repo.pool, &task_id, "lease-rotation-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_transfer_lease_expiry_is_materialized_fail_closed() {
        let (p, fixture) = match pool("task_repository_general_compute_lease_expiry").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let (task_id, _) =
            create_assigned_general_compute_task(&repo, "lease-expiry", "worker-a").await;
        sqlx::query(
            "UPDATE general_compute_transfer_leases
             SET expires_at = NOW() - INTERVAL '1 second'
             WHERE task_id = $1 AND state = 'active'",
        )
        .bind(&task_id)
        .execute(&repo.pool)
        .await
        .unwrap();

        assert!(repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .is_none());
        let state: String = sqlx::query_scalar(
            "SELECT state FROM general_compute_transfer_leases WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(state, "expired");

        cleanup_task_case(&repo.pool, &task_id, "lease-expiry-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_fail_without_worker_penalty_is_typed_and_non_settling() {
        let (p, fixture) = match pool("task_repository_general_compute_no_penalty_failure").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let worker_id = format!("no-penalty-worker-{}", uuid::Uuid::new_v4());
        let (task_id, request) =
            create_assigned_general_compute_task(&repo, "no-penalty-failure", &worker_id).await;
        sqlx::query(
            "INSERT INTO worker_reputation
             (worker_id, successful_tasks, failed_tasks, score, banned)
             VALUES ($1, 0, 0, 100, false)",
        )
        .bind(&worker_id)
        .execute(&repo.pool)
        .await
        .unwrap();
        let reason = "Nodepool has no trusted artifact source";

        let failed = repo
            .fail_for_worker_without_penalty(&task_id, &worker_id, reason)
            .await
            .unwrap();

        assert_eq!(failed.status, TaskStatus::Failed);
        assert_eq!(failed.status_message.as_deref(), Some(reason));
        assert!(repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .is_none());
        let result_json: Vec<u8> = sqlx::query_scalar(
            "SELECT result_json FROM general_compute_results WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let result: GeneralComputeResult = serde_json::from_slice(&result_json).unwrap();
        assert_eq!(result.status, ResultStatus::Failed);
        assert_eq!(result.error_code.as_deref(), Some("nodepool_task_failed"));
        assert_eq!(result.stderr, reason);
        assert_eq!(result.execution_id, request.execution_id);
        assert_eq!(result.attempt_id, request.attempt_id);
        assert_eq!(result.request_digest, request.request_digest);
        let settlement_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM general_compute_settlements WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(settlement_count, 0);
        let reputation: (i64, i32) = sqlx::query_as(
            "SELECT failed_tasks, score FROM worker_reputation WHERE worker_id = $1",
        )
        .bind(&worker_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        assert_eq!(reputation, (0, 100));
        let attestation_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM task_attestations WHERE task_id = $1")
                .bind(&task_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(attestation_count, 0);

        cleanup_task_case(
            &repo.pool,
            &task_id,
            "no-penalty-failure-owner",
            Some(&worker_id),
        )
        .await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn general_compute_terminal_transitions_revoke_transfer_leases() {
        let (p, fixture) = match pool("task_repository_general_compute_lease_terminal").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);

        for transition in [
            "complete",
            "cancel",
            "fail",
            "fail_without_penalty",
            "timeout",
        ] {
            let worker_id = format!("worker-{transition}");
            let (task_id, request) = if transition == "complete" {
                create_assigned_general_compute_task_with_max_cpt(
                    &repo,
                    &format!("lease-{transition}"),
                    &worker_id,
                    25,
                )
                .await
            } else {
                create_assigned_general_compute_task(
                    &repo,
                    &format!("lease-{transition}"),
                    &worker_id,
                )
                .await
            };
            match transition {
                "complete" => {
                    let result_json = serde_json::to_vec(&GeneralComputeResult {
                        execution_id: request.execution_id.clone(),
                        attempt_id: request.attempt_id.clone(),
                        idempotency_key: request.idempotency_key.clone(),
                        request_digest: request.request_digest.clone(),
                        status: ResultStatus::Completed,
                        exit_code: Some(0),
                        error_code: None,
                        stdout: "lease completion output".into(),
                        stderr: String::new(),
                        output_artifacts: vec![],
                        usage: UsageClaim {
                            wall_time_ms: 1,
                            ..UsageClaim::default()
                        },
                        runtime_version: request.runtime_version.clone(),
                        backend_id: request.backend_id.clone(),
                        guest_image_digest: request.guest_image_digest.clone(),
                        input_sha256: general_compute_runtime::canonical_input_digest(
                            request
                                .source_artifact
                                .inline_bytes
                                .as_deref()
                                .unwrap_or_default(),
                            &[],
                        ),
                        determinism: request.determinism.clone(),
                        capability_summary: vec![],
                        gpu_selection: None,
                        output_manifest_root: canonical_artifact_root(&[]),
                        evidence: EvidenceEnvelope::default(),
                    })
                    .unwrap();
                    let manifest = serde_json::to_vec(&request).unwrap();
                    repo.complete_general_compute_for_worker(
                        &task_id,
                        &worker_id,
                        &manifest,
                        &result_json,
                        Some("lease completion output"),
                    )
                    .await
                    .unwrap();
                }
                "cancel" => {
                    repo.cancel(&task_id).await.unwrap();
                }
                "fail" => {
                    repo.fail(&task_id, "terminal lease test").await.unwrap();
                }
                "fail_without_penalty" => {
                    repo.fail_for_worker_without_penalty(
                        &task_id,
                        &worker_id,
                        "operator admission failed",
                    )
                    .await
                    .unwrap();
                }
                "timeout" => {
                    sqlx::query(
                        "UPDATE tasks
                         SET status = 'RUNNING', last_update = NOW() - INTERVAL '121 seconds'
                         WHERE task_id = $1",
                    )
                    .bind(&task_id)
                    .execute(&repo.pool)
                    .await
                    .unwrap();
                    assert_eq!(repo.mark_stale_running().await.unwrap(), 1);
                }
                _ => unreachable!(),
            }

            let state: String = sqlx::query_scalar(
                "SELECT state FROM general_compute_transfer_leases WHERE task_id = $1",
            )
            .bind(&task_id)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
            assert_eq!(
                state, "revoked",
                "{transition} must revoke transfer authority"
            );
            assert!(repo
                .general_compute_transfer_lease(&task_id)
                .await
                .unwrap()
                .is_none());

            cleanup_task_case(
                &repo.pool,
                &task_id,
                &format!("lease-{transition}-owner"),
                None,
            )
            .await;
        }

        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn retry_limit_terminalizes_general_compute_and_revokes_lease() {
        let (p, fixture) =
            match pool("task_repository_retry_limit_terminalizes_general_compute").await {
                Some(parts) => parts,
                None => return,
            };
        let repo = TaskRepository::new(p);
        let (task_id, _) =
            create_assigned_general_compute_task(&repo, "retry-limit-terminal", "worker-a").await;
        sqlx::query("UPDATE tasks SET max_retries = 0 WHERE task_id = $1")
            .bind(&task_id)
            .execute(&repo.pool)
            .await
            .unwrap();
        let assigned = repo.find_by_task_id(&task_id).await.unwrap().unwrap();

        let terminal = repo
            .retry_to_pending_for_worker_snapshot(
                &assigned,
                "worker-a",
                4,
                "retry budget exhausted",
            )
            .await
            .unwrap()
            .expect("the current attempt must be terminalized");

        assert_eq!(terminal.status, TaskStatus::Failed);
        assert!(terminal.completed_at.is_some());
        assert!(!terminal.billing_settled);
        assert_eq!(terminal.billed_amount, 0);
        assert!(repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .is_none());
        let result_json: Vec<u8> = sqlx::query_scalar(
            "SELECT result_json FROM general_compute_results WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&repo.pool)
        .await
        .unwrap();
        let result: GeneralComputeResult = serde_json::from_slice(&result_json).unwrap();
        assert_eq!(result.status, ResultStatus::Failed);

        cleanup_task_case(&repo.pool, &task_id, "retry-limit-terminal-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn retry_limit_uses_dispatcher_cap_and_rotates_only_once() {
        let (p, fixture) = match pool("task_repository_retry_limit_dispatcher_cap").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let (task_id, _) =
            create_assigned_general_compute_task(&repo, "retry-limit-cap", "worker-a").await;
        let first = repo.find_by_task_id(&task_id).await.unwrap().unwrap();

        let pending = repo
            .retry_to_pending_for_worker_snapshot(&first, "worker-a", 1, "dispatcher retry cap")
            .await
            .unwrap()
            .expect("the first retry must be pending");
        assert_eq!(pending.status, TaskStatus::Pending);
        assert_eq!(pending.retry_count, 1);
        assert!(repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .is_none());

        repo.assign_to_worker(&task_id, "worker-a", "10.0.0.1")
            .await
            .unwrap();
        let second = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        let terminal = repo
            .retry_to_pending_for_worker_snapshot(&second, "worker-a", 1, "dispatcher retry cap")
            .await
            .unwrap()
            .expect("the second failure must terminalize the task");
        assert_eq!(terminal.status, TaskStatus::Failed);
        assert!(repo
            .general_compute_transfer_lease(&task_id)
            .await
            .unwrap()
            .is_none());

        cleanup_task_case(&repo.pool, &task_id, "retry-limit-cap-owner", None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn assignment_terminalizes_pending_task_already_over_retry_ceiling() {
        let (p, fixture) = match pool("task_repository_assignment_retry_ceiling").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("assignment-retry-ceiling-{unique}");
        let owner = format!("assignment-retry-ceiling-owner-{unique}");
        let task = make_task(&task_id, &owner);
        repo.create(&task).await.unwrap();
        sqlx::query("UPDATE tasks SET retry_count = 1, max_retries = 0 WHERE task_id = $1")
            .bind(&task_id)
            .execute(&repo.pool)
            .await
            .unwrap();

        let assignment = repo
            .assign_to_worker_with_retry_limit(&task_id, "worker-ceiling", "10.0.0.1", 4)
            .await;
        assert!(assignment.is_err());
        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Failed);
        assert!(stored.completed_at.is_some());

        cleanup_task_case(&repo.pool, &task_id, &owner, None).await;
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn dispatcher_terminalizes_workerless_stale_assignment_even_before_retry_limit() {
        let (p, fixture) = match pool("dispatcher_workerless_stale_assignment").await {
            Some(parts) => parts,
            None => return,
        };
        let repo = TaskRepository::new(p.clone());
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("workerless-stale-{unique}");
        let owner = format!("workerless-stale-owner-{unique}");
        let task = make_task(&task_id, &owner);
        repo.create(&task).await.unwrap();
        sqlx::query(
            "UPDATE tasks
             SET status = 'ASSIGNED', worker_id = NULL, worker_ip = NULL,
                 last_update = NOW() - INTERVAL '1 hour'
             WHERE task_id = $1",
        )
        .bind(&task_id)
        .execute(&repo.pool)
        .await
        .unwrap();

        let dispatcher = crate::dispatcher::Dispatcher::new(
            hivemind_database::DatabaseManager { pool: p },
            1,
            3,
        );
        let (redispatched, failed) = dispatcher.process_timeouts().await.unwrap();
        assert_eq!(redispatched, 0);
        assert_eq!(failed, 1);
        let stored = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
        assert_eq!(stored.status, TaskStatus::Failed);
        assert!(stored.completed_at.is_some());

        cleanup_task_case(&repo.pool, &task_id, &owner, None).await;
        fixture.cleanup().await.ok();
    }

    async fn create_assigned_general_compute_task(
        repo: &TaskRepository,
        label: &str,
        worker_id: &str,
    ) -> (String, GeneralComputeRequest) {
        create_assigned_general_compute_task_with_max_cpt(repo, label, worker_id, 0).await
    }

    async fn create_assigned_general_compute_task_with_max_cpt(
        repo: &TaskRepository,
        label: &str,
        worker_id: &str,
        max_cpt: i64,
    ) -> (String, GeneralComputeRequest) {
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("{label}-{unique}");
        let request = inline_general_compute_request(&unique, b"lease source");
        let mut task =
            task_for_general_compute_request(&task_id, &format!("{label}-owner"), &request);
        task.max_cpt = max_cpt;
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, worker_id, "10.0.0.1")
            .await
            .unwrap();
        (task_id, request)
    }

    #[tokio::test]
    async fn an_ended_task_keeps_its_manifest_but_not_the_files_in_it() {
        let Some((p, fixture)) = pool("manifest_strip").await else {
            return;
        };
        let repo = TaskRepository { pool: p };
        let (task_id, request) =
            create_assigned_general_compute_task(&repo, "strip", "strip-worker").await;
        let stored = || async {
            let task = repo.find_by_task_id(&task_id).await.unwrap().unwrap();
            serde_json::from_slice::<GeneralComputeRequest>(
                task.general_compute_manifest_json.as_deref().unwrap(),
            )
            .unwrap()
        };
        let end = |age: &'static str| {
            let pool = repo.pool.clone();
            let task_id = task_id.clone();
            async move {
                sqlx::query(
                    "UPDATE tasks SET status = 'COMPLETED', completed_at = NOW() - $2::interval
                     WHERE task_id = $1",
                )
                .bind(task_id)
                .bind(age)
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        let digest = |request: &GeneralComputeRequest| {
            general_compute_runtime::sha256_digest(&serde_json::to_vec(request).unwrap())
                .trim_start_matches("sha256:")
                .to_string()
        };
        sqlx::query(
            "WITH j AS (INSERT INTO jobs (owner, name, source, state, item_count, per_item_max_cpt,
                                          replica_count, job_max_cpt)
                        VALUES ('o', 'n', '', 'completed', 1, 1, 3, 1) RETURNING id)
             INSERT INTO job_items (job_id, item_index, task_id, input_json, state, node_manifest_sha256)
             SELECT id, 0, $1, 'null', 'completed', $2 FROM j",
        )
        .bind(&task_id)
        .bind(digest(&stored().await))
        .execute(&repo.pool)
        .await
        .unwrap();

        // A running task and one that just ended keep their files.
        repo.purge_staged_inputs().await.unwrap();
        end("1 minute").await;
        repo.purge_staged_inputs().await.unwrap();
        assert!(stored().await.source_artifact.inline_bytes.is_some());

        end("11 minutes").await;
        assert_eq!(repo.purge_staged_inputs().await.unwrap(), 1);
        let kept = stored().await;
        assert!(kept.source_artifact.inline_bytes.is_none());
        assert_eq!(kept.source_artifact.sha256, request.source_artifact.sha256);
        assert_eq!(kept.request_digest, request.request_digest);
        assert!(kept.validate().is_err(), "it can never be run again");
        let node: String =
            sqlx::query_scalar("SELECT node_manifest_sha256 FROM job_items WHERE task_id = $1")
                .bind(&task_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(
            node,
            digest(&kept),
            "the pipeline still recognises its task"
        );
        let sources: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM general_compute_artifact_sources")
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(sources, 0);
        assert_eq!(repo.purge_staged_inputs().await.unwrap(), 0);
        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn a_wasm_attempt_gives_each_worker_its_share_of_the_held_budget() {
        let Some((p, fixture)) = pool("wasm_allowance").await else {
            return;
        };
        let repo = TaskRepository { pool: p };
        let mut workers = Vec::new();
        for index in 0..4 {
            let user = format!("wasm-user-{index}");
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
            )
            .bind(&user)
            .execute(&repo.pool)
            .await
            .unwrap();
            if index > 0 {
                let id = format!("wasm-worker-{index}");
                insert_worker(&repo.pool, &id, &user).await;
                let mut worker = make_worker_node(&id, &format!("10.0.7.{index}"));
                worker.username = user;
                workers.push(worker);
            }
        }
        let mut task = make_task("wasm-allowance", "wasm-user-0");
        task.runtime = Some(hivemind_wasm_runtime::RUNTIME.into());
        task.task_source = Some("AGFzbQEAAAA=".into());
        task.torrent_source = Some("{}".into());
        task.deterministic = true;
        task.max_cpt = 330;
        let task = repo.create(&task).await.unwrap();
        let (attempt, _) = repo
            .create_managed_consensus_attempt(&task, &workers, 3, 2, 120, "enforce")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            repo.managed_v1_replica_allowance_for_attempt(attempt.id)
                .await
                .unwrap(),
            100
        );
        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn an_ended_wasm_task_keeps_the_digest_of_its_program_only() {
        const PROGRAM: &str = "AGFzbQEAAAA=";
        let Some((p, fixture)) = pool("wasm_strip").await else {
            return;
        };
        let repo = TaskRepository { pool: p };
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ('wasm-owner', 'hash', 1000)")
            .execute(&repo.pool)
            .await
            .unwrap();
        let task = |id: &str, source: &str| {
            let mut task = make_task(id, "wasm-owner");
            task.runtime = Some(hivemind_wasm_runtime::RUNTIME.into());
            task.task_source = Some(source.into());
            task.torrent_source = Some("[1]".into());
            task.max_cpt = 100;
            task
        };
        assert!(repo.create(&task("text", "return 1;")).await.is_err());
        let mut bad_input = task("input", PROGRAM);
        bad_input.torrent_source = Some("not json".into());
        assert!(repo.create(&bad_input).await.is_err());
        for id in ["ended", "running", "sampled"] {
            repo.create(&task(id, PROGRAM)).await.unwrap();
        }
        // The step after it never ran, so it has a program and no task.
        sqlx::query(
            "WITH j AS (INSERT INTO jobs (owner, name, source, state, item_count, per_item_max_cpt,
                                          replica_count, job_max_cpt)
                        VALUES ('wasm-owner', 'n', '', 'failed', 2, 1, 3, 2) RETURNING id)
             INSERT INTO job_items (job_id, item_index, task_id, input_json, state, node_runtime, node_source)
             SELECT id, item, task, 'null', 'failed', 'wasm-wasi-v1', $1
             FROM j, (VALUES (0, 'ended'), (1, 'never-made')) AS items (item, task)",
        )
        .bind(PROGRAM)
        .execute(&repo.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO managed_spot_checks (task_id, sampled) VALUES ('sampled', TRUE)")
            .execute(&repo.pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE tasks SET status = 'COMPLETED', completed_at = NOW() - INTERVAL '11 minutes'
             WHERE task_id <> 'running'",
        )
        .execute(&repo.pool)
        .await
        .unwrap();
        let source = |id: &'static str| {
            let repo = &repo;
            async move {
                let task = repo.find_by_task_id(id).await.unwrap().unwrap();
                task.task_source.unwrap()
            }
        };

        let digest = format!(
            "sha256:{}",
            hivemind_managed_consensus::digest_hex(PROGRAM.as_bytes())
                .trim_start_matches("sha256:")
        );
        repo.purge_staged_inputs().await.unwrap();
        assert_eq!(source("ended").await, digest);
        assert_eq!(source("running").await, PROGRAM);
        assert_eq!(source("sampled").await, PROGRAM, "its check still needs it");
        let steps: Vec<String> =
            sqlx::query_scalar("SELECT node_source FROM job_items ORDER BY item_index")
                .fetch_all(&repo.pool)
                .await
                .unwrap();
        assert_eq!(steps, [digest.clone(), digest.clone()]);

        sqlx::query("UPDATE managed_spot_checks SET verdict = 'verified', checked_at = NOW()")
            .execute(&repo.pool)
            .await
            .unwrap();
        repo.purge_staged_inputs().await.unwrap();
        assert_eq!(source("sampled").await, digest);
        repo.purge_staged_inputs().await.unwrap();
        assert_eq!(
            source("ended").await,
            digest,
            "a digest is not hashed again"
        );
        fixture.cleanup().await.unwrap();
    }

    fn inline_general_compute_request(unique: &str, bytes: &[u8]) -> GeneralComputeRequest {
        let mut request = GeneralComputeRequest {
            execution_id: format!("execution-{unique}"),
            attempt_id: format!("attempt-{unique}"),
            idempotency_key: format!("idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: GENERAL_COMPUTE_RUNTIME_VERSION.into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            backend_id: "python-cpython-312".into(),
            entrypoint: "main".into(),
            source_artifact: ArtifactManifest::inline_json("source", ArtifactRole::Source, bytes),
            input_artifacts: vec![],
            execution_policy: ExecutionPolicy::default(),
            determinism: DeterminismPolicy::default(),
            billing_version: "billing-v1".into(),
            cost_model_version: "cost-v1".into(),
        };
        request.request_digest = request.canonical_request_digest();
        request
    }

    fn chunked_general_compute_request(unique: &str, bytes: &[u8]) -> GeneralComputeRequest {
        let mut request = inline_general_compute_request(unique, bytes);
        request.source_artifact.mime_type = "text/plain".into();
        request.source_artifact.chunks = vec![general_compute_runtime::ArtifactChunk {
            offset: 0,
            size_bytes: bytes.len() as u64,
            sha256: general_compute_runtime::sha256_digest(bytes),
        }];
        request.source_artifact.inline_bytes = None;
        request.request_digest = request.canonical_request_digest();
        request
    }

    fn task_for_general_compute_request(
        task_id: &str,
        owner: &str,
        request: &GeneralComputeRequest,
    ) -> Task {
        let mut task = make_task(task_id, owner);
        task.runtime = Some(GENERAL_COMPUTE_RUNTIME_VERSION.into());
        task.torrent_source = None;
        task.general_compute_manifest_json = Some(serde_json::to_vec(request).unwrap());
        task
    }

    struct ManagedGpuTestCase {
        task_id: String,
        owner: String,
        provider: String,
        worker_id: String,
        request: ManagedGpuRequest,
        capability: ManagedGpuCapability,
        manifest: Vec<u8>,
    }

    async fn seed_managed_gpu_reputation(pool: &PgPool, worker_id: &str) -> (i64, i64, i32, bool) {
        let baseline = (7, 3, 83, false);
        sqlx::query(
            "INSERT INTO worker_reputation
             (worker_id, successful_tasks, failed_tasks, score, banned)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(worker_id)
        .bind(baseline.0)
        .bind(baseline.1)
        .bind(baseline.2)
        .bind(baseline.3)
        .execute(pool)
        .await
        .unwrap();
        baseline
    }

    async fn managed_gpu_reputation(pool: &PgPool, worker_id: &str) -> (i64, i64, i32, bool) {
        sqlx::query_as(
            "SELECT successful_tasks, failed_tasks, score, banned
             FROM worker_reputation WHERE worker_id = $1",
        )
        .bind(worker_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn managed_gpu_request(unique: &str) -> ManagedGpuRequest {
        let image_digest = format!("sha256:{}", "a".repeat(64));
        let gpu_requirement = ManagedGpuRequirement::new(
            "8.9",
            "12.4",
            "550",
            8 * 1024 * 1024 * 1024,
            1,
            image_digest.clone(),
        )
        .unwrap();
        let mut request = ManagedGpuRequest {
            protocol_version: MANAGED_GPU_REQUEST_PROTOCOL_VERSION.into(),
            execution_id: format!("gpu-execution-{unique}"),
            attempt_id: format!("gpu-attempt-{unique}"),
            idempotency_key: format!("gpu-idempotency-{unique}"),
            request_digest: String::new(),
            runtime_version: MANAGED_GPU_RUNTIME_VERSION.into(),
            semantics_manifest_sha256: MANAGED_GPU_SEMANTICS_MANIFEST_SHA256.into(),
            operation_registry_version: MANAGED_GPU_OPERATION_REGISTRY_VERSION.into(),
            backend_id: "managed-cuda-test".into(),
            guest_image_digest: image_digest,
            source: "gpu_add_f32([[1, 2]], [[3, 4]])".into(),
            input_json: r#"{"lhs":[[1,2]],"rhs":[[3,4]]}"#.into(),
            gpu_requirement,
            limits: ManagedGpuLimits::default(),
            reservation_cpt: 25,
            billing_version: MANAGED_GPU_BILLING_VERSION.into(),
            cost_model_version: MANAGED_GPU_COST_MODEL_VERSION.into(),
            settlement_basis: MANAGED_GPU_SETTLEMENT_BASIS.into(),
        };
        request.request_digest = request.canonical_request_digest();
        request.validate().unwrap();
        request
    }

    fn managed_gpu_capability(request: &ManagedGpuRequest) -> ManagedGpuCapability {
        ManagedGpuCapability::new(
            "cuda-test-0",
            request.gpu_requirement.compute_capability.clone(),
            request.gpu_requirement.runtime_version.clone(),
            request.gpu_requirement.driver_abi.clone(),
            16 * 1024 * 1024 * 1024,
            32,
            request.guest_image_digest.clone(),
            0,
            "GPU-0123456789abcdef",
        )
        .unwrap()
    }

    fn managed_gpu_registration(
        request: &ManagedGpuRequest,
        capability: &ManagedGpuCapability,
    ) -> TrustedWorkerCapabilityRegistration {
        TrustedWorkerCapabilityRegistration {
            worker: WorkerCapabilities {
                guest_image_digests: vec![request.guest_image_digest.clone()],
                capabilities: vec!["cuda".into()],
                max_threads: 4,
                gpu_available: true,
            },
            gpu_capabilities: vec![],
            managed_gpu_backends: vec![ManagedGpuBackendRegistration {
                backend_id: request.backend_id.clone(),
                runtime_version: MANAGED_GPU_RUNTIME_VERSION.into(),
                semantics_manifest_sha256: MANAGED_GPU_SEMANTICS_MANIFEST_SHA256.into(),
                operation_registry_version: MANAGED_GPU_OPERATION_REGISTRY_VERSION.into(),
                guest_image_digest: request.guest_image_digest.clone(),
                billing_version: MANAGED_GPU_BILLING_VERSION.into(),
                cost_model_version: MANAGED_GPU_COST_MODEL_VERSION.into(),
                reservation_cpt: request.reservation_cpt,
                max_source_bytes: 256 * 1024,
                max_input_bytes: 16 * 1024 * 1024,
                max_output_bytes: 16 * 1024 * 1024,
                max_operations: 1_000_000,
                max_gpu_time_ms: 120_000,
                capabilities: vec![capability.clone()],
            }],
            backends: vec![],
        }
    }

    fn managed_gpu_result(
        request: &ManagedGpuRequest,
        capability: &ManagedGpuCapability,
        status: ManagedGpuStatus,
        output: &str,
    ) -> ManagedGpuResult {
        let completed = status == ManagedGpuStatus::Completed;
        let executed_operations = if completed { 1 } else { 0 };
        ManagedGpuResult {
            protocol_version: MANAGED_GPU_RESULT_PROTOCOL_VERSION.into(),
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
            exit_code: completed
                .then_some(0)
                .or_else(|| (status == ManagedGpuStatus::Failed).then_some(1)),
            error_code: (!completed).then(|| "gpu_execution_error".into()),
            output: output.into(),
            output_sha256: general_compute_runtime::sha256_digest(output.as_bytes()),
            selected_gpu: capability.clone(),
            usage: ManagedGpuUsage {
                source_bytes: request.source.len() as u64,
                input_bytes: request.input_json.len() as u64,
                output_bytes: output.len() as u64,
                executed_operations,
                operation_cost_units: executed_operations * 10,
                wall_time_ms: 1,
                gpu_time_ms: 1,
                gpu_memory_bytes: 1024,
            },
            evidence: ManagedGpuEvidence {
                level: ManagedGpuEvidenceLevel::Unverified,
                payload_sha256: None,
            },
        }
    }

    async fn setup_managed_gpu_case(
        repo: &TaskRepository,
        unique: &str,
        owner_balance: i64,
        create_provider_user: bool,
        install_snapshot: bool,
    ) -> ManagedGpuTestCase {
        let owner = format!("gpu-owner-{unique}");
        let provider = format!("gpu-provider-{unique}");
        let worker_id = format!("gpu-worker-{unique}");
        let task_id = format!("gpu-task-{unique}");
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', $2)")
            .bind(&owner)
            .bind(owner_balance)
            .execute(&repo.pool)
            .await
            .unwrap();
        if create_provider_user {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 0)",
            )
            .bind(&provider)
            .execute(&repo.pool)
            .await
            .unwrap();
        }
        insert_worker(&repo.pool, &worker_id, &provider).await;

        let request = managed_gpu_request(unique);
        let capability = managed_gpu_capability(&request);
        if install_snapshot {
            let registration = managed_gpu_registration(&request, &capability);
            let snapshot = serde_json::to_string(&registration).unwrap();
            sqlx::query(
                "UPDATE worker_nodes
                 SET general_compute_capabilities_json = $1,
                     admission_mode = $2
                 WHERE worker_id = $3",
            )
            .bind(snapshot)
            .bind(PRIVATE_STATIC_ADMISSION_MODE)
            .bind(&worker_id)
            .execute(&repo.pool)
            .await
            .unwrap();
        }

        let manifest = serde_json::to_vec(&request).unwrap();
        let mut task = make_task(&task_id, &owner);
        task.runtime = Some(MANAGED_GPU_RUNTIME_VERSION.into());
        task.torrent_source = None;
        task.managed_gpu_manifest_json = Some(manifest.clone());
        task.max_cpt = request.reservation_cpt as i64;
        repo.create(&task).await.unwrap();
        repo.assign_to_worker(&task_id, &worker_id, "10.0.0.80")
            .await
            .unwrap();

        ManagedGpuTestCase {
            task_id,
            owner,
            provider,
            worker_id,
            request,
            capability,
            manifest,
        }
    }

    async fn cleanup_managed_gpu_case(
        repo: &TaskRepository,
        fixture: IsolatedTestPool,
        case: &ManagedGpuTestCase,
    ) {
        cleanup_task_case(
            &repo.pool,
            &case.task_id,
            &case.owner,
            Some(&case.worker_id),
        )
        .await;
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&case.provider)
            .execute(&repo.pool)
            .await
            .ok();
        fixture.cleanup().await.ok();
    }

    async fn managed_gpu_result_count(pool: &PgPool, task_id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM managed_gpu_results WHERE task_id = $1")
            .bind(task_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn managed_gpu_settlement_count(pool: &PgPool, task_id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM managed_gpu_settlements WHERE task_id = $1")
            .bind(task_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn task_ledger_count(pool: &PgPool, task_id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM ledger_entries WHERE task_id = $1")
            .bind(task_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn user_balance(pool: &PgPool, username: &str) -> i64 {
        sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(username)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn cleanup_task_case(
        pool: &PgPool,
        task_id: &str,
        username: &str,
        worker_id: Option<&str>,
    ) {
        sqlx::query("DELETE FROM ledger_entries WHERE task_id = $1")
            .bind(task_id)
            .execute(pool)
            .await
            .ok();
        sqlx::query("DELETE FROM task_attestations WHERE task_id = $1")
            .bind(task_id)
            .execute(pool)
            .await
            .ok();
        sqlx::query("DELETE FROM tasks WHERE task_id = $1")
            .bind(task_id)
            .execute(pool)
            .await
            .ok();
        if let Some(worker_id) = worker_id {
            sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
                .bind(worker_id)
                .execute(pool)
                .await
                .ok();
            sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
                .bind(worker_id)
                .execute(pool)
                .await
                .ok();
        }
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(username)
            .execute(pool)
            .await
            .ok();
    }

    fn make_task(task_id: &str, owner: &str) -> Task {
        Task {
            id: uuid::Uuid::new_v4(),
            task_id: task_id.into(),
            owner: owner.into(),
            worker_id: None,
            worker_ip: None,
            status: TaskStatus::Pending,
            status_message: Some("test task".into()),
            output: None,
            result_torrent: None,
            torrent_source: Some("example-btih".into()),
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
            req_cpu_score: 100,
            req_gpu_score: 0,
            req_memory_gb: 8,
            req_gpu_memory_gb: 0,
            req_storage_gb: 10,
            host_count: 1,
            max_cpt: 1000,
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
            created_at: Utc::now(),
            last_update: Utc::now(),
            completed_at: None,
        }
    }
}
