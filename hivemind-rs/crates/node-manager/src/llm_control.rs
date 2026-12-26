//! Nodepool LLM control plane:
//! - Single-transaction atomic `BlockQuota` admission, reservation & settlement
//! - Trust Tiers (Tier 0 Private / Tier 1 Public / Tier 2 Confidential TEE trait)
//! - Hybrid Overflow (`PreferPrivateThenPublic` vs `StrictPrivate`) & LAN-direct preference
//! - Auto & Manual Inference Router with pre-first-token automatic failover
//! - Authenticated Nodepool-hosted `ModelSwarmTrackerService`
//! - Multi-device group metadata management & public network status summary

#![allow(clippy::result_large_err)]

pub(crate) mod answer_checks;
mod uploads;

use crate::grpc::NodepoolState;
use crate::llm_layers::{self, LayerReport, ReadyLayers};
pub use answer_checks::AnswerCheckSettings;
use answer_checks::{AnswerChecks, AnswerSample};
use hivemind_auth::worker_execution::{
    llm_infer_task_id, llm_layer_task_id, WorkerExecutionSigner, WORKER_EXECUTION_ROLE,
};
use hivemind_llm_verifier::answer_check::Sampling;
use hivemind_llm_verifier::reputation::{NodeReputationTracker, ReputationPolicy};
use hivemind_model_catalog::{
    parse_public_key_hex, BlockQuota, Catalog, ModelEntry, QuotaError, TOKENS_PER_BLOCK,
};
use hivemind_model_swarm::Registry as SwarmRegistry;
use hivemind_models::{Claims, WorkerNode};
use hivemind_proto::llm_inference_service_server::LlmInferenceService;
use hivemind_proto::model_swarm_tracker_service_server::ModelSwarmTrackerService;
use hivemind_proto::worker_llm_service_client::WorkerLlmServiceClient;
use hivemind_proto::{
    AccountDeviceView, AnnounceModelPeerRequest, AnnounceModelPeerResponse, GetModelCatalogRequest,
    GetModelCatalogResponse, GetModelPeersRequest, GetModelPeersResponse,
    GetPublicNetworkStatusRequest, GetPublicNetworkStatusResponse, ListAccountDevicesRequest,
    ListAccountDevicesResponse, ListOnlineModelsRequest, ListOnlineModelsResponse, LlmInferChunk,
    LlmInferRequest, LlmInferResponse, LlmLayerHop, LlmRoutingOptions, OnlineModelInfo,
    PublicModelStatus, PublishModelCatalogRequest, PublishModelCatalogResponse,
    ReportModelDownloadRequest, ReportModelDownloadResponse, ReportWorkerModelStatusRequest,
    ReportWorkerModelStatusResponse, SwarmPeerInfo, SyncLlmLayersRequest, SyncLlmLayersResponse,
    UpdateDeviceMetadataRequest, UpdateDeviceMetadataResponse, WorkerLlmInferChunk,
    WorkerLlmInferRequest, WorkerLlmInferResponse,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_stream::{wrappers::ReceiverStream, Stream};
use tonic::transport::Endpoint;
use tonic::{Code, Request, Response, Status};

/// Longest a worker may take to answer one inference call. Workers cap generation
/// at their own request timeout, which is shorter than this.
const WORKER_INFER_TIMEOUT: Duration = Duration::from_secs(330);
const WORKER_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WORKER_KEEP_ALIVE: Duration = Duration::from_secs(10);
/// Lifetime of the token that authorizes one inference call.
const WORKER_TOKEN_TTL_SECONDS: u64 = 120;
/// How long a Worker may join a request whose layers are shared. A replacement can be needed late in a long answer.
const LAYER_TOKEN_TTL_SECONDS: u64 = 3600;
/// Workers named for one request, backups included.
const MAX_LAYER_HOPS: usize = 64;
/// A worker whose model status is older than this is not routed to. Workers
/// re-report every 30 seconds.
const MODEL_STATUS_FRESHNESS_SECONDS: i32 = 90;
/// Most workers one request is tried on before Nodepool gives up.
const MAX_DISPATCH_ATTEMPTS: usize = 3;
/// How long a request waits for a free worker before it is told every worker is busy.
const BUSY_WAIT: Duration = Duration::from_secs(20);
/// How often a waiting request checks again for a free worker.
const BUSY_POLL: Duration = Duration::from_millis(250);
/// Peers one download report may name. No Worker is given more.
const MAX_DOWNLOAD_SOURCES: usize = 64;
/// How long a seed announce stays live without a new announce. Workers announce every minute.
const SWARM_ANNOUNCE_TTL: Duration = Duration::from_secs(180);
/// Round-trip time assumed for a Worker until one has been measured, in milliseconds.
const DEFAULT_RTT_MS: f64 = 50.0;
/// Token rate assumed for a Worker until one has been measured, in tokens per second.
const DEFAULT_TOKENS_PER_SEC: f64 = 15.0;
/// Weight of the newest sample in the running averages of round-trip time and token rate.
const SAMPLE_WEIGHT: f64 = 0.3;

// =============================================================================
// Trust Tiers, Hybrid Overflow & Tier 2 Confidential TEE Interface
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustTier {
    /// Strict owner/team-only private compute mesh: prompts and tasks never leave
    /// devices owned by the requesting account.
    Tier0Private = 0,
    /// Public mutual-aid compute pool: prompts are visible to contributing nodes
    /// (explicitly disclosed via UI and `X-Hivemind-Data-Privacy` headers).
    Tier1Public = 1,
    /// Future hardware Confidential Computing pool (NVIDIA CC / AMD SEV / Intel TDX).
    Tier2ConfidentialTee = 2,
}

impl TrustTier {
    #[must_use]
    pub fn parse_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "tier0" | "tier0_private" | "private" => Self::Tier0Private,
            "tier2" | "tier2_tee" | "tier2_confidential_tee" | "tee" => Self::Tier2ConfidentialTee,
            _ => Self::Tier1Public,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tier0Private => "tier0_private",
            Self::Tier1Public => "tier1_public",
            Self::Tier2ConfidentialTee => "tier2_tee",
        }
    }

    #[must_use]
    pub const fn privacy_disclosure_header(self) -> &'static str {
        match self {
            Self::Tier0Private => "private-tier0",
            Self::Tier1Public => "public-unencrypted-to-worker",
            Self::Tier2ConfidentialTee => "confidential-tee",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowPolicy {
    /// Prefer same-account private devices (LAN-direct first); automatically
    /// overflow to the public mutual-aid pool when private devices are busy or offline.
    #[default]
    PreferPrivateThenPublic,
    /// Never send prompts or tasks outside same-account devices; reject if none available.
    StrictPrivate,
}

impl OverflowPolicy {
    #[must_use]
    pub fn parse_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "strict_private" | "strict" | "private_only" => Self::StrictPrivate,
            _ => Self::PreferPrivateThenPublic,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreferPrivateThenPublic => "prefer_private_then_public",
            Self::StrictPrivate => "strict_private",
        }
    }
}

/// Hardware TEE vendor reserved for Tier 2 Confidential Computing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeeVendor {
    NvidiaConfidentialComputing,
    AmdSevSnp,
    IntelTdx,
}

/// Remote attestation evidence presented by a Tier 2 TEE worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeeAttestationReport {
    pub vendor: TeeVendor,
    pub measurement_hex: String,
    pub quote_bytes: Vec<u8>,
    pub worker_ephemeral_pubkey_hex: String,
    pub nonce_hex: String,
}

/// Session key wrapped to a verified TEE enclave's public key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeeKeyDeliveryEnvelope {
    pub worker_id: String,
    pub vendor: TeeVendor,
    pub wrapped_session_key: Vec<u8>,
    pub key_id: String,
}

/// Reserved remote attestation & encrypted key delivery interface for Tier 2 TEE.
pub trait TeeAttestationVerifier: Send + Sync {
    fn verify_attestation(&self, report: &TeeAttestationReport) -> Result<(), String>;
    fn wrap_session_key(
        &self,
        worker_id: &str,
        report: &TeeAttestationReport,
        session_key: &[u8; 32],
    ) -> Result<TeeKeyDeliveryEnvelope, String>;
}

// =============================================================================
// Atomic Single-Transaction BlockQuota Admission & Settlement
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedLlmRequest {
    pub request_id: String,
    pub owner: String,
    pub model_id: String,
    pub reserved_input_tokens: u64,
    pub reserved_output_tokens: u64,
    pub input_blocks_charged: u64,
    pub output_blocks_charged: u64,
    pub charged_cpt: i64,
    pub remaining_balance_cpt: i64,
    pub input_available_after: u64,
    pub output_available_after: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledLlmRequest {
    pub request_id: String,
    pub actual_input_tokens: u64,
    pub actual_output_tokens: u64,
    pub refunded_input_tokens: u64,
    pub refunded_output_tokens: u64,
    pub input_available_after: u64,
    pub output_available_after: u64,
    pub worker_credited_cpt: i64,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlmBillingError {
    #[error("account `{0}` not found")]
    UserNotFound(String),
    #[error("insufficient CPT balance: required {required}, available {available}")]
    InsufficientBalance { required: i64, available: i64 },
    #[error("quota error: {0}")]
    Quota(#[from] QuotaError),
    #[error("inference request `{0}` not found")]
    RequestNotFound(String),
    #[error("inference request `{0}` is already settled with status `{1}`")]
    AlreadySettled(String, String),
    #[error("database error: {0}")]
    Database(String),
}

/// Atomically admits an LLM inference request inside a single PostgreSQL transaction:
/// 1. Locks the caller's `users` row (`FOR UPDATE`).
/// 2. Locks/initializes the caller's `(owner, model_id)` row in `llm_block_quotas` (`FOR UPDATE`).
/// 3. Computes block shortfall and reservation using `hivemind_model_catalog::BlockQuota::admit`.
/// 4. Debits `users.balance` and updates `llm_block_quotas`.
/// 5. Records the admitted request in `llm_inference_requests`.
#[allow(clippy::too_many_arguments)]
pub async fn admit_llm_request_tx(
    pool: &PgPool,
    request_id: &str,
    owner: &str,
    model: &ModelEntry,
    max_new_tokens: u32,
    worker_id: &str,
    worker_owner: &str,
    route_mode: &str,
    trust_tier: TrustTier,
    execution_mode: &str,
) -> Result<AdmittedLlmRequest, LlmBillingError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    let balance_row = sqlx::query("SELECT balance FROM users WHERE username = $1 FOR UPDATE")
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| LlmBillingError::Database(e.to_string()))?
        .ok_or_else(|| LlmBillingError::UserNotFound(owner.to_owned()))?;
    let current_balance: i64 = balance_row.get("balance");

    // Ensure quota row exists, then lock it FOR UPDATE.
    sqlx::query(
        "INSERT INTO llm_block_quotas (owner, model_id, input_available_tokens, output_available_tokens)
         VALUES ($1, $2, 0, 0)
         ON CONFLICT (owner, model_id) DO NOTHING",
    )
    .bind(owner)
    .bind(&model.model_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    let quota_row = sqlx::query(
        "SELECT input_available_tokens, output_available_tokens
         FROM llm_block_quotas
         WHERE owner = $1 AND model_id = $2
         FOR UPDATE",
    )
    .bind(owner)
    .bind(&model.model_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    let existing_in = u64::try_from(quota_row.get::<i64, _>("input_available_tokens")).unwrap_or(0);
    let existing_out =
        u64::try_from(quota_row.get::<i64, _>("output_available_tokens")).unwrap_or(0);

    let mut quota = reconstruct_block_quota(existing_in, existing_out);
    let mut required_charge = 0i64;
    let admission = quota
        .admit(model, max_new_tokens, |charge| {
            required_charge = charge;
            current_balance >= charge
        })
        .map_err(|err| match err {
            QuotaError::DebitRefused => LlmBillingError::InsufficientBalance {
                required: required_charge,
                available: current_balance,
            },
            other => LlmBillingError::Quota(other),
        })?;

    let remaining_balance = current_balance.saturating_sub(admission.charge_cpt());
    if admission.charge_cpt() > 0 {
        sqlx::query("UPDATE users SET balance = $1 WHERE username = $2")
            .bind(remaining_balance)
            .bind(owner)
            .execute(&mut *tx)
            .await
            .map_err(|e| LlmBillingError::Database(e.to_string()))?;
    }

    let in_after = i64::try_from(quota.input_available())
        .map_err(|_| LlmBillingError::Quota(QuotaError::Overflow))?;
    let out_after = i64::try_from(quota.output_available())
        .map_err(|_| LlmBillingError::Quota(QuotaError::Overflow))?;

    sqlx::query(
        "UPDATE llm_block_quotas
         SET input_available_tokens = $1, output_available_tokens = $2, updated_at = NOW()
         WHERE owner = $3 AND model_id = $4",
    )
    .bind(in_after)
    .bind(out_after)
    .bind(owner)
    .bind(&model.model_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    sqlx::query(
        "INSERT INTO llm_inference_requests (
            request_id, owner, model_id, worker_id, worker_owner, route_mode, trust_tier,
            execution_mode, reserved_input_tokens, reserved_output_tokens,
            input_blocks_charged, output_blocks_charged, charged_cpt, status,
            input_cpt_per_million, output_cpt_per_million
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 'admitted', $14, $15)",
    )
    .bind(request_id)
    .bind(owner)
    .bind(&model.model_id)
    .bind(worker_id)
    .bind(worker_owner)
    .bind(route_mode)
    .bind(trust_tier.as_str())
    .bind(execution_mode)
    .bind(admission.reserved_input_tokens() as i64)
    .bind(admission.reserved_output_tokens() as i64)
    .bind(admission.input_blocks() as i64)
    .bind(admission.output_blocks() as i64)
    .bind(admission.charge_cpt())
    .bind(model.prices.input_cpt_per_million_tokens)
    .bind(model.prices.output_cpt_per_million_tokens)
    .execute(&mut *tx)
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    Ok(AdmittedLlmRequest {
        request_id: request_id.to_owned(),
        owner: owner.to_owned(),
        model_id: model.model_id.clone(),
        reserved_input_tokens: admission.reserved_input_tokens(),
        reserved_output_tokens: admission.reserved_output_tokens(),
        input_blocks_charged: admission.input_blocks(),
        output_blocks_charged: admission.output_blocks(),
        charged_cpt: admission.charge_cpt(),
        remaining_balance_cpt: remaining_balance,
        input_available_after: quota.input_available(),
        output_available_after: quota.output_available(),
    })
}

/// The platform keeps this share of the value of the tokens a Worker served.
const LLM_PLATFORM_FEE_BPS: i128 = 1_000;
/// A price is CPT per million tokens, so tokens times price is in millionths of a CPT.
const MICRO_PER_CPT: i64 = 1_000_000;

/// What a provider is owed for the usage of one request, in millionths of a CPT.
fn provider_micro_cpt(
    input_tokens: u64,
    output_tokens: u64,
    input_price: i64,
    output_price: i64,
) -> i64 {
    let value = i128::from(input_tokens) * i128::from(input_price.max(0))
        + i128::from(output_tokens) * i128::from(output_price.max(0));
    i64::try_from(value * (10_000 - LLM_PLATFORM_FEE_BPS) / 10_000).unwrap_or(i64::MAX)
}

/// Adds usage to what a provider is owed and pays every whole CPT of it into their balance.
/// The remainder stays for later requests, so small requests are not rounded away.
async fn pay_provider(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    request_id: &str,
    payer: &str,
    worker_id: &str,
    provider: &str,
    micro: i64,
) -> Result<i64, sqlx::Error> {
    // A provider with no account is owed nothing and must not fail the caller's refund.
    let exists = sqlx::query("SELECT 1 FROM users WHERE username = $1")
        .bind(provider)
        .fetch_optional(&mut **tx)
        .await?
        .is_some();
    if !exists || micro <= 0 {
        return Ok(0);
    }
    let owed: i64 = sqlx::query_scalar(
        "INSERT INTO llm_provider_accruals (provider_user, micro_cpt) VALUES ($1, $2)
         ON CONFLICT (provider_user) DO UPDATE
         SET micro_cpt = llm_provider_accruals.micro_cpt + EXCLUDED.micro_cpt
         RETURNING micro_cpt",
    )
    .bind(provider)
    .bind(micro)
    .fetch_one(&mut **tx)
    .await?;
    let whole = owed / MICRO_PER_CPT;
    if whole == 0 {
        return Ok(0);
    }
    sqlx::query("UPDATE llm_provider_accruals SET micro_cpt = $2 WHERE provider_user = $1")
        .bind(provider)
        .bind(owed % MICRO_PER_CPT)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE users SET balance = balance + $1 WHERE username = $2")
        .bind(whole)
        .bind(provider)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT INTO ledger_entries (task_id, payer_user, provider_worker_id, provider_user,
             kind, amount_cpt, currency, status, idempotency_key)
         VALUES ($1, $2, $3, $4, 'llm_provider_credit', $5, 'CPT', 'settled', $6)",
    )
    .bind(request_id)
    .bind(payer)
    .bind(worker_id)
    .bind(provider)
    .bind(whole)
    .bind(format!("llm-credit:{request_id}"))
    .execute(&mut **tx)
    .await?;
    Ok(whole)
}

/// Atomically settles an admitted LLM request inside a single PostgreSQL transaction:
/// - Idempotent/fenced via `FOR UPDATE` + status check (`admitted` -> `settled`/`failed_refunded`/`overrun_fault`).
/// - Returns unused input & output token reservations back to `llm_block_quotas`.
/// - When `failed_zero_tokens` is true (or `actual_input == 0 && actual_output == 0`),
///   refunds 100% of the reserved tokens!
/// - When reported usage exceeds reservation, marks `overrun_fault` and withholds refund.
pub async fn settle_llm_request_tx(
    pool: &PgPool,
    request_id: &str,
    actual_input_tokens: u64,
    actual_output_tokens: u64,
    failure_reason: Option<&str>,
) -> Result<SettledLlmRequest, LlmBillingError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    let req_row = sqlx::query(
        "SELECT owner, model_id, worker_id, worker_owner, reserved_input_tokens,
                reserved_output_tokens, status, input_cpt_per_million, output_cpt_per_million
         FROM llm_inference_requests
         WHERE request_id = $1
         FOR UPDATE",
    )
    .bind(request_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?
    .ok_or_else(|| LlmBillingError::RequestNotFound(request_id.to_owned()))?;

    let status: String = req_row.get("status");
    if status != "admitted" {
        return Err(LlmBillingError::AlreadySettled(
            request_id.to_owned(),
            status,
        ));
    }

    let owner: String = req_row.get("owner");
    let model_id: String = req_row.get("model_id");
    let worker_owner: String = req_row.get("worker_owner");
    let reserved_in = u64::try_from(req_row.get::<i64, _>("reserved_input_tokens")).unwrap_or(0);
    let reserved_out = u64::try_from(req_row.get::<i64, _>("reserved_output_tokens")).unwrap_or(0);

    let quota_row = sqlx::query(
        "SELECT input_available_tokens, output_available_tokens
         FROM llm_block_quotas
         WHERE owner = $1 AND model_id = $2
         FOR UPDATE",
    )
    .bind(&owner)
    .bind(&model_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    let current_in = u64::try_from(quota_row.get::<i64, _>("input_available_tokens")).unwrap_or(0);
    let current_out =
        u64::try_from(quota_row.get::<i64, _>("output_available_tokens")).unwrap_or(0);

    let overrun = actual_input_tokens > reserved_in || actual_output_tokens > reserved_out;
    let (refund_in, refund_out, final_status) = if overrun {
        (0u64, 0u64, "overrun_fault".to_owned())
    } else if failure_reason.is_some() && actual_output_tokens == 0 {
        (reserved_in, reserved_out, "failed_refunded".to_owned())
    } else {
        (
            reserved_in - actual_input_tokens,
            reserved_out - actual_output_tokens,
            "settled".to_owned(),
        )
    };
    // A Worker serving its own owner earns nothing: nothing changed hands.
    let provider_micro =
        if final_status == "settled" && !worker_owner.is_empty() && worker_owner != owner {
            provider_micro_cpt(
                actual_input_tokens,
                actual_output_tokens,
                req_row.get("input_cpt_per_million"),
                req_row.get("output_cpt_per_million"),
            )
        } else {
            0
        };

    let next_in = current_in
        .checked_add(refund_in)
        .ok_or(LlmBillingError::Quota(QuotaError::Overflow))?;
    let next_out = current_out
        .checked_add(refund_out)
        .ok_or(LlmBillingError::Quota(QuotaError::Overflow))?;

    sqlx::query(
        "UPDATE llm_block_quotas
         SET input_available_tokens = $1, output_available_tokens = $2, updated_at = NOW()
         WHERE owner = $3 AND model_id = $4",
    )
    .bind(next_in as i64)
    .bind(next_out as i64)
    .bind(&owner)
    .bind(&model_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    let worker_id: String = req_row.get("worker_id");
    let credited = pay_provider(
        &mut tx,
        request_id,
        &owner,
        &worker_id,
        &worker_owner,
        provider_micro,
    )
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    sqlx::query(
        "UPDATE llm_inference_requests
         SET actual_input_tokens = $1, actual_output_tokens = $2,
             status = $3, status_message = $4, settled_at = NOW(), provider_micro_cpt = $6
         WHERE request_id = $5",
    )
    .bind(actual_input_tokens as i64)
    .bind(actual_output_tokens as i64)
    .bind(&final_status)
    .bind(failure_reason.unwrap_or(""))
    .bind(request_id)
    .bind(provider_micro)
    .execute(&mut *tx)
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    if overrun {
        return Err(LlmBillingError::Quota(QuotaError::Overrun));
    }

    Ok(SettledLlmRequest {
        request_id: request_id.to_owned(),
        actual_input_tokens,
        actual_output_tokens,
        refunded_input_tokens: refund_in,
        refunded_output_tokens: refund_out,
        input_available_after: next_in,
        output_available_after: next_out,
        worker_credited_cpt: credited,
        status: final_status,
    })
}

/// Rehydrates a `BlockQuota` from persisted `(input_available, output_available)`
/// counts by topping up full blocks and settling exact remainder.
fn reconstruct_block_quota(input_available: u64, output_available: u64) -> BlockQuota {
    let mut quota = BlockQuota::default();
    if input_available == 0 && output_available == 0 {
        return quota;
    }
    let synthetic = ModelEntry {
        artifact_format: hivemind_model_catalog::ArtifactFormat::Gguf,
        model_id: "rehydrate".into(),
        family: "rehydrate".into(),
        display_name: "Rehydrate".into(),
        quantization: "Q4_K_M".into(),
        context_length: 2,
        ram_bytes: 1,
        gguf: hivemind_model_catalog::GgufPin {
            file_name: "r.gguf".into(),
            size_bytes: 1,
            sha256: "0".repeat(64),
        },
        swarm: hivemind_model_catalog::SwarmPin {
            metainfo_sha256: "0".repeat(64),
            infohash: "0".repeat(40),
            piece_length: 16 << 10,
        },
        license: hivemind_model_catalog::LicensePin {
            spdx: "MIT".into(),
            text_sha256: "0".repeat(64),
            text_source: "https://example.org/license".into(),
            model_card: "https://example.org/card".into(),
        },
        prices: hivemind_model_catalog::PricePin {
            input_cpt_per_million_tokens: 0,
            output_cpt_per_million_tokens: 0,
        },
    };
    // Buy enough blocks to reach >= desired values, then settle exact difference.
    while quota.input_available() < input_available || quota.output_available() < output_available {
        let mut step_model = synthetic.clone();
        let need_in = input_available.saturating_sub(quota.input_available());
        let need_out = output_available.saturating_sub(quota.output_available());
        let reserve_in = need_in.clamp(2, TOKENS_PER_BLOCK - 1) as u32;
        let reserve_out = (need_out.min(u64::from(reserve_in - 1)).max(1)) as u32;
        step_model.context_length = reserve_in;
        if let Ok(adm) = quota.admit(&step_model, reserve_out, |_| true) {
            let consume_in = quota
                .input_available()
                .saturating_add(adm.reserved_input_tokens())
                .saturating_sub(input_available)
                .min(adm.reserved_input_tokens());
            let consume_out = quota
                .output_available()
                .saturating_add(adm.reserved_output_tokens())
                .saturating_sub(output_available)
                .min(adm.reserved_output_tokens());
            let _ = quota.settle(adm, consume_in, consume_out);
        } else {
            break;
        }
    }
    quota
}

// =============================================================================
// Inference Router: Auto / Manual, Trust Tiers, Hybrid Overflow, LAN-Direct,
// Heterogeneous Hardware Matching & Pre-First-Token Failover
// =============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct WorkerModelCandidate {
    pub worker_id: String,
    pub owner: String,
    pub model_id: String,
    pub state: String,
    pub seeding_eligible: bool,
    pub hardware_type: String,
    pub trust_tier: TrustTier,
    pub tags: Vec<String>,
    pub lan_endpoint: String,
    pub rtt_ms: f64,
    pub active_load: f64,
    /// Requests the Worker runs at once for this model.
    pub max_concurrent: u32,
    pub tokens_per_sec: f64,
    pub cost_cpt_per_million: i64,
    pub reputation_weight: f64,
    /// How much of the preference for uploading model files to other accounts it has, from 0 to 1.
    pub upload_share: f64,
    pub paused: bool,
    /// The backend module the Worker runs the model with, and the GGUF quantization of the model file.
    pub backend_id: String,
    pub quantization: String,
    /// The most output a request may ask for on this Worker. Zero when the Worker did not report one.
    pub max_output_tokens: u32,
    /// The context window this Worker gives one request. Zero when the Worker did not report one.
    pub context_size: u32,
    /// The Worker user lets other accounts use this Worker.
    pub accepts_public: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RoutingCriteria {
    pub requester_owner: String,
    pub requester_lan_subnet: Option<String>,
    pub route_mode: String, // "auto", "manual", "single", "distributed"
    pub target_worker_id: Option<String>,
    pub target_worker_ids: Vec<String>,
    pub device_tag: Option<String>,
    pub hardware_type: Option<String>, // "cpu", "gpu", "npu"
    pub own_devices_only: bool,
    pub requested_trust_tier: Option<TrustTier>,
    pub overflow_policy: OverflowPolicy,
}

/// Checks if two IPv4 `host:port` endpoints share the same private `/24` LAN subnet.
#[must_use]
pub fn same_private_lan_subnet(a: &str, b: &str) -> bool {
    let parse_ipv4 = |s: &str| -> Option<[u8; 4]> {
        let host = s.split(':').next().unwrap_or(s).trim();
        let ip: std::net::Ipv4Addr = host.parse().ok()?;
        if ip.is_private() || ip.is_loopback() {
            Some(ip.octets())
        } else {
            None
        }
    };
    match (parse_ipv4(a), parse_ipv4(b)) {
        (Some(x), Some(y)) => x[0] == y[0] && x[1] == y[1] && x[2] == y[2],
        _ => false,
    }
}

/// Ranks eligible single-node candidates according to Trust Tiers, Hybrid Overflow,
/// Manual overrides, LAN-direct preference, live latency, load, throughput, cost,
/// and reputation weight.
#[must_use]
pub fn rank_inference_candidates(
    candidates: &[WorkerModelCandidate],
    criteria: &RoutingCriteria,
) -> Vec<(WorkerModelCandidate, bool)> {
    let strict_private = criteria.own_devices_only
        || criteria.overflow_policy == OverflowPolicy::StrictPrivate
        || criteria.requested_trust_tier == Some(TrustTier::Tier0Private);

    let allowed_workers: HashSet<&str> = criteria
        .target_worker_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .into_iter()
        .chain(
            criteria
                .target_worker_ids
                .iter()
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        )
        .collect();

    let filter_base = |c: &&WorkerModelCandidate| -> bool {
        if c.paused || c.state != "loaded" || c.reputation_weight <= 0.0 {
            return false;
        }
        // A Worker serves a model only while it seeds the model's file on the swarm, so its copy can be checked
        // and fetched by peers. This holds for the owner's own devices too.
        if !c.seeding_eligible {
            return false;
        }
        let is_own = c.owner.eq_ignore_ascii_case(&criteria.requester_owner);
        if !is_own && (strict_private || !c.accepts_public) {
            return false;
        }
        // No confidential-computing attestation exists yet, so no Worker can be shown to meet tier 2. Refuse the
        // request rather than trust a Worker's own label.
        if criteria.requested_trust_tier == Some(TrustTier::Tier2ConfidentialTee) {
            return false;
        }
        if !allowed_workers.is_empty() && !allowed_workers.contains(c.worker_id.as_str()) {
            return false;
        }
        if let Some(tag) = criteria
            .device_tag
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let tag_lc = tag.trim().to_ascii_lowercase();
            if !c.tags.iter().any(|t| t.to_ascii_lowercase() == tag_lc) {
                return false;
            }
        }
        if let Some(hw) = criteria
            .hardware_type
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            if !c.hardware_type.eq_ignore_ascii_case(hw.trim()) {
                return false;
            }
        }
        true
    };

    let mut ranked: Vec<(WorkerModelCandidate, bool, f64)> = candidates
        .iter()
        .filter(filter_base)
        .map(|c| {
            let is_own = c.owner.eq_ignore_ascii_case(&criteria.requester_owner);
            let lan_direct = is_own
                && criteria
                    .requester_lan_subnet
                    .as_deref()
                    .is_some_and(|sub| same_private_lan_subnet(sub, &c.lan_endpoint));

            // Lower score = higher priority.
            // Hybrid Overflow: strongly prioritize own devices (LAN direct first),
            // then overflow seamlessly to public pool if own devices are absent/failing.
            let tier_base = if lan_direct {
                0.0
            } else if is_own {
                50.0
            } else {
                500.0
            };
            let hw_bonus = match c.hardware_type.to_ascii_lowercase().as_str() {
                "gpu" => 0.0,
                "npu" => 15.0,
                _ => 40.0,
            };
            let speed_term = if c.tokens_per_sec > 0.0 {
                300.0 / c.tokens_per_sec
            } else {
                300.0
            };
            let load_term = c.active_load.clamp(0.0, 1.0) * 120.0;
            let cost_term = (c.cost_cpt_per_million.max(0) as f64) * 0.05;
            let rep_penalty = (1.0 - c.reputation_weight.clamp(0.0, 1.0)) * 200.0;
            let score = tier_base
                + c.rtt_ms.max(0.5)
                + hw_bonus
                + speed_term
                + load_term
                + cost_term
                + rep_penalty
                - c.upload_share.clamp(0.0, 1.0) * uploads::UPLOAD_BONUS;
            (c.clone(), lan_direct, score)
        })
        .collect();

    ranked.sort_by(|a, b| a.2.total_cmp(&b.2));
    ranked.into_iter().map(|(c, lan, _)| (c, lan)).collect()
}

/// Pre-first-token automatic failover driver: attempts ranked candidates in order.
/// If a candidate fails before producing its first token, transparently moves to
/// the next candidate without billing the caller.
pub async fn execute_with_pre_first_token_failover<T, F, Fut>(
    candidates: &[(WorkerModelCandidate, bool)],
    mut attempt_fn: F,
) -> Result<(WorkerModelCandidate, bool, T, usize), String>
where
    F: FnMut(WorkerModelCandidate, bool) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    if candidates.is_empty() {
        return Err("no eligible online worker available for requested model and policy".into());
    }
    let mut last_err = String::new();
    for (idx, (cand, lan_direct)) in candidates.iter().enumerate() {
        match attempt_fn(cand.clone(), *lan_direct).await {
            Ok(out) => return Ok((cand.clone(), *lan_direct, out, idx)),
            Err(err) => {
                last_err = format!(
                    "worker `{}` failed before first token: {err}",
                    cand.worker_id
                );
                tracing::warn!("{last_err}");
            }
        }
    }
    Err(last_err)
}

// =============================================================================
// Nodepool Authenticated ModelSwarmTrackerService
// =============================================================================

/// What one announce says about the peer that sent it.
pub(crate) struct AnnounceReport {
    pub(crate) meta: PeerMeta,
    pub(crate) addr: SocketAddr,
    pub(crate) bytes_left: u64,
    pub(crate) stopped: bool,
}

/// Who announced one peer. Answers name the owner and Worker, and same-owner LAN peers are preferred.
#[derive(Debug, Clone)]
pub(crate) struct PeerMeta {
    worker_id: String,
    owner: String,
    lan_addr: String,
    /// When the peer last announced. The registry drops the peer's address after the TTL.
    seen: Instant,
}

fn worker_peer_id(worker_id: &str) -> [u8; 20] {
    let digest = Sha256::digest(worker_id.as_bytes());
    let mut id = [0u8; 20];
    id.copy_from_slice(&digest[..20]);
    id
}

/// The swarm tracker, shared by the tracker service and the inference router. It holds the live peers and what each
/// one announced, and the infohashes it accepts announces for: the ones the signed catalog names. Until a catalog is
/// known it accepts nothing.
#[derive(Clone)]
pub struct SwarmTracker {
    inner: Arc<Mutex<TrackerState>>,
}

struct TrackerState {
    registry: SwarmRegistry,
    /// Who announced each (infohash, peer id).
    peers: HashMap<([u8; 20], [u8; 20]), PeerMeta>,
    allowed: HashSet<[u8; 20]>,
}

impl Default for SwarmTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SwarmTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(TrackerState {
                registry: SwarmRegistry::new(SWARM_ANNOUNCE_TTL),
                peers: HashMap::new(),
                allowed: HashSet::new(),
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerState> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Replaces the accepted infohashes with the ones `hex_list` names. An empty list accepts nothing.
    pub fn allow(&self, hex_list: &[String]) {
        let allowed: HashSet<[u8; 20]> = hex_list
            .iter()
            .filter_map(|value| parse_infohash_hex(value).ok())
            .collect();
        self.lock().allowed = allowed;
    }

    /// Whether a catalog has been loaded, so that announces are accepted at all.
    #[must_use]
    pub fn has_catalog(&self) -> bool {
        !self.lock().allowed.is_empty()
    }

    /// Records one announce, or removes the peer when it stopped. Returns whether the peer is now a live seed.
    pub(crate) fn announce(
        &self,
        infohash: [u8; 20],
        peer_id: [u8; 20],
        report: AnnounceReport,
        now: Instant,
    ) -> Result<bool, Status> {
        let mut state = self.lock();
        if !state.allowed.contains(&infohash) {
            return Err(Status::permission_denied(
                "infohash is not part of the signed model catalog",
            ));
        }
        state.registry.expire(now);
        if report.stopped {
            state.registry.remove(&infohash, &peer_id);
            state.peers.remove(&(infohash, peer_id));
            return Ok(false);
        }
        state
            .registry
            .announce(infohash, peer_id, report.addr, report.bytes_left, now)
            .map_err(|error| Status::resource_exhausted(error.to_string()))?;
        state.peers.insert((infohash, peer_id), report.meta);
        Ok(state.registry.is_live_seed(&infohash, &peer_id, now))
    }

    /// Whether `worker_id` is a live seed of the file with `infohash`.
    #[must_use]
    pub fn is_live_seed(&self, infohash: &[u8; 20], worker_id: &str, now: Instant) -> bool {
        self.lock()
            .registry
            .is_live_seed(infohash, &worker_peer_id(worker_id), now)
    }

    /// The live peers for `infohash`, leaving out `requester`. Same-owner LAN peers come first, then seeds.
    pub fn peers(
        &self,
        infohash: &[u8; 20],
        requester: Option<&[u8; 20]>,
        requester_owner: &str,
        requester_lan: &str,
        limit: usize,
        now: Instant,
    ) -> Vec<SwarmPeerInfo> {
        let state = self.lock();
        let mut list: Vec<SwarmPeerInfo> = state
            .registry
            .live_peers(infohash, requester, now, limit, false)
            .into_iter()
            .filter_map(|entry| {
                let meta = state.peers.get(&(*infohash, entry.peer_id))?;
                let same_owner_lan = meta.owner.eq_ignore_ascii_case(requester_owner)
                    && !meta.lan_addr.is_empty()
                    && (requester_lan.is_empty()
                        || same_private_lan_subnet(requester_lan, &meta.lan_addr));
                Some(SwarmPeerInfo {
                    worker_id: meta.worker_id.clone(),
                    peer_addr: entry.addr.to_string(),
                    lan_addr: meta.lan_addr.clone(),
                    is_seed: entry.seed,
                    same_owner_lan,
                })
            })
            .collect();
        list.sort_by_key(|peer| (!peer.same_owner_lan, !peer.is_seed));
        list
    }

    /// Drops the metadata of peers whose announces expired.
    pub fn expire(&self, now: Instant) {
        let mut state = self.lock();
        state.registry.expire(now);
        state
            .peers
            .retain(|_, meta| now.saturating_duration_since(meta.seen) <= SWARM_ANNOUNCE_TTL);
    }
}

pub struct GrpcModelSwarmTrackerService {
    state: Arc<NodepoolState>,
    db_pool: PgPool,
    tracker: SwarmTracker,
}

impl GrpcModelSwarmTrackerService {
    #[must_use]
    pub fn new(state: Arc<NodepoolState>, db_pool: PgPool, tracker: SwarmTracker) -> Self {
        Self {
            state,
            db_pool,
            tracker,
        }
    }

    /// Makes sure the tracker knows the signed catalog's infohashes. After a restart Nodepool has none until the
    /// latest published catalog is read back from the database.
    async fn ensure_catalog(&self) -> Result<(), Status> {
        if self.tracker.has_catalog() {
            return Ok(());
        }
        if let Some((_, _, _, catalog)) = load_latest_catalog_from(&self.db_pool).await? {
            self.tracker.allow(&catalog.swarm_infohashes());
        }
        Ok(())
    }

    async fn authenticate_worker(
        &self,
        token: &str,
        worker_id: &str,
    ) -> Result<(String, WorkerNode), Status> {
        let claims = self
            .state
            .auth
            .validate_session(token)
            .await
            .map_err(crate::public_errors::session_status)?;
        let worker = self
            .state
            .node_manager
            .get_worker(worker_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::permission_denied("worker is not enrolled on Nodepool"))?;
        if !worker.username.eq_ignore_ascii_case(&claims.sub) {
            return Err(Status::permission_denied(
                "worker_id does not belong to authenticated account",
            ));
        }
        Ok((claims.sub, worker))
    }
}

fn parse_infohash_hex(hex_str: &str) -> Result<[u8; 20], Status> {
    let bytes = hex::decode(hex_str.trim())
        .map_err(|_| Status::invalid_argument("infohash must be 40 hex chars"))?;
    let arr: [u8; 20] = bytes
        .try_into()
        .map_err(|_| Status::invalid_argument("infohash must be 20 bytes"))?;
    Ok(arr)
}

#[tonic::async_trait]
impl ModelSwarmTrackerService for GrpcModelSwarmTrackerService {
    async fn announce_model_peer(
        &self,
        request: Request<AnnounceModelPeerRequest>,
    ) -> Result<Response<AnnounceModelPeerResponse>, Status> {
        let req = request.into_inner();
        let (owner, worker) = self.authenticate_worker(&req.token, &req.worker_id).await?;
        let infohash = parse_infohash_hex(&req.infohash)?;
        // Other Workers will connect to this address, so it must be the machine Nodepool knows as this Worker.
        if !same_host(&req.peer_addr, &worker.ip) {
            return Err(Status::invalid_argument(
                "peer_addr is not at this Worker's registered address",
            ));
        }
        self.state
            .node_manager
            .worker_address_policy()
            .check(&req.peer_addr)
            .map_err(Status::invalid_argument)?;
        let peer_addr: SocketAddr = req
            .peer_addr
            .parse()
            .map_err(|_| Status::invalid_argument("peer_addr must be host:port"))?;
        // Nothing is accepted before a catalog is known, and only the catalog's infohashes are accepted after.
        self.ensure_catalog().await?;

        let now = Instant::now();
        let peer_id = worker_peer_id(&req.worker_id);
        let meta = PeerMeta {
            worker_id: req.worker_id.clone(),
            owner: owner.clone(),
            lan_addr: req.lan_addr.clone(),
            seen: now,
        };
        let seeding_eligible = self.tracker.announce(
            infohash,
            peer_id,
            AnnounceReport {
                meta,
                addr: peer_addr,
                bytes_left: req.bytes_left,
                stopped: req.stopped,
            },
            now,
        )?;
        let peers = self
            .tracker
            .peers(&infohash, Some(&peer_id), &owner, &req.lan_addr, 32, now);
        Ok(Response::new(AnnounceModelPeerResponse {
            success: true,
            status_message: "announced".into(),
            seeding_eligible,
            peers,
        }))
    }

    async fn get_model_peers(
        &self,
        request: Request<GetModelPeersRequest>,
    ) -> Result<Response<GetModelPeersResponse>, Status> {
        let req = request.into_inner();
        let (owner, _) = self.authenticate_worker(&req.token, &req.worker_id).await?;
        let infohash = parse_infohash_hex(&req.infohash)?;
        self.ensure_catalog().await?;
        let limit = (req.limit as usize).clamp(1, 64);
        let requester = worker_peer_id(&req.worker_id);
        let peers = self.tracker.peers(
            &infohash,
            Some(&requester),
            &owner,
            "",
            limit,
            Instant::now(),
        );
        Ok(Response::new(GetModelPeersResponse {
            success: true,
            status_message: "ok".into(),
            peers,
        }))
    }

    async fn report_model_download(
        &self,
        request: Request<ReportModelDownloadRequest>,
    ) -> Result<Response<ReportModelDownloadResponse>, Status> {
        let req = request.into_inner();
        let (owner, _) = self.authenticate_worker(&req.token, &req.worker_id).await?;
        let infohash = parse_infohash_hex(&req.infohash)?;
        if req.sources.len() > MAX_DOWNLOAD_SOURCES {
            return Err(Status::invalid_argument("too many sources"));
        }
        let (_, _, _, catalog) = load_latest_catalog_from(&self.db_pool)
            .await?
            .ok_or_else(|| Status::failed_precondition("no model catalog published"))?;
        let name = hex::encode(infohash);
        let size = uploads::file_size(&catalog, &name)
            .ok_or_else(|| Status::not_found("the catalog does not name this file"))?;
        let uploaders = self
            .tracker
            .uploaders(&infohash, &req.sources, Instant::now());
        let credited_bytes = uploads::record(&self.db_pool, &name, size, &owner, &uploaders)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(ReportModelDownloadResponse {
            credited_bytes,
        }))
    }
}

// =============================================================================
// Nodepool GrpcLlmInferenceService
// =============================================================================

/// Requests Nodepool is running, per (worker, model). The concurrency limit is per model on a Worker, so a
/// busy model does not hold back another model on the same Worker. Clones of the service share one table.
#[derive(Clone, Default)]
struct InFlight(Arc<Mutex<HashMap<(String, String), u32>>>);

impl InFlight {
    fn count(&self, worker_id: &str, model_id: &str) -> u32 {
        let key = (worker_id.to_owned(), model_id.to_owned());
        self.0
            .lock()
            .map(|table| table.get(&key).copied().unwrap_or(0))
            .unwrap_or(0)
    }

    /// Takes one slot on the worker's model when fewer than `max_concurrent` requests run there. The check and the
    /// count share one lock, so two dispatches cannot both take the last slot. The slot is released when the
    /// returned guard drops.
    fn try_begin(
        &self,
        worker_id: &str,
        model_id: &str,
        max_concurrent: u32,
    ) -> Option<InFlightGuard> {
        let key = (worker_id.to_owned(), model_id.to_owned());
        let mut table = self.0.lock().ok()?;
        let running = table.get(&key).copied().unwrap_or(0);
        if !has_free_slot(running, max_concurrent) {
            return None;
        }
        *table.entry(key.clone()).or_insert(0) += 1;
        Some(InFlightGuard {
            table: self.clone(),
            key,
        })
    }
}

/// Releases one request's count on its worker and model when the dispatch ends, however it ends.
struct InFlightGuard {
    table: InFlight,
    key: (String, String),
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut table) = self.table.0.lock() {
            let remaining = match table.get_mut(&self.key) {
                Some(count) => {
                    *count = count.saturating_sub(1);
                    *count
                }
                None => 0,
            };
            if remaining == 0 {
                table.remove(&self.key);
            }
        }
    }
}

#[derive(Clone)]
pub struct GrpcLlmInferenceService {
    in_flight: InFlight,
    state: Arc<NodepoolState>,
    db_pool: PgPool,
    /// Hex Ed25519 key that every published catalog must verify against.
    catalog_public_key_hex: Option<String>,
    /// The swarm tracker, shared with the tracker service. A Worker serves a model only while it seeds the model.
    tracker: SwarmTracker,
    /// Reputation of each Worker, from its completed and dropped requests. Shared by the clones.
    reputation: Arc<Mutex<NodeReputationTracker>>,
    /// Round-trip times and token rates measured on dispatch. Shared by the clones.
    perf: Arc<Mutex<PerfTable>>,
    /// The check of a share of the public answers, when the operator turned it on.
    checks: Option<AnswerChecks>,
}

/// What Nodepool measured about each Worker, in place of what a Worker reports about itself.
#[derive(Default)]
struct PerfTable {
    rtt_ms: HashMap<String, f64>,
    tokens_per_sec: HashMap<(String, String), f64>,
}

/// The output limit one Worker imposes on a request: the caller's limit, held to the Worker's own when it reported
/// one. A Worker that reported no limit (zero) leaves the caller's limit as it is.
fn target_output_limit(requested: u32, worker_limit: u32) -> u32 {
    if worker_limit == 0 {
        requested
    } else {
        requested.min(worker_limit)
    }
}

/// Blends a new sample into a running average. The first sample is taken as it is.
fn blend(current: Option<f64>, sample: f64) -> f64 {
    match current {
        Some(previous) => previous * (1.0 - SAMPLE_WEIGHT) + sample * SAMPLE_WEIGHT,
        None => sample,
    }
}

impl GrpcLlmInferenceService {
    #[must_use]
    pub fn new(state: Arc<NodepoolState>, db_pool: PgPool) -> Self {
        Self {
            state,
            db_pool,
            catalog_public_key_hex: None,
            in_flight: InFlight::default(),
            tracker: SwarmTracker::new(),
            reputation: Arc::new(Mutex::new(NodeReputationTracker::new(
                ReputationPolicy::default(),
            ))),
            perf: Arc::new(Mutex::new(PerfTable::default())),
            checks: None,
        }
    }

    /// Uses `tracker` for seed status, so the tracker service and the router see the same announces.
    #[must_use]
    pub fn with_swarm_tracker(mut self, tracker: SwarmTracker) -> Self {
        self.tracker = tracker;
        self
    }

    /// Sets the key that catalogs must verify against before they are stored.
    /// Without it, publishing is refused.
    #[must_use]
    pub fn with_catalog_public_key_hex(mut self, public_key_hex: Option<String>) -> Self {
        self.catalog_public_key_hex = public_key_hex
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty());
        self
    }

    /// Records a completed request: the token rate the Worker reached for the model, and the completion for the
    /// Worker's reputation.
    fn record_completion(
        &self,
        candidate: &WorkerModelCandidate,
        completion_tokens: u32,
        elapsed: Duration,
    ) {
        let seconds = elapsed.as_secs_f64().max(1e-3);
        let tokens_per_sec = f64::from(completion_tokens) / seconds;
        if let Ok(mut perf) = self.perf.lock() {
            let key = (candidate.worker_id.clone(), candidate.model_id.clone());
            let blended = blend(perf.tokens_per_sec.get(&key).copied(), tokens_per_sec);
            perf.tokens_per_sec.insert(key, blended);
        }
        if let Ok(mut reputation) = self.reputation.lock() {
            reputation.record_completion(&candidate.worker_id, seconds * 1000.0, tokens_per_sec);
        }
    }

    /// Whether the answer `target` is about to give will be checked. Only answers of other accounts' Workers are.
    fn checks_answer(&self, tier: TrustTier) -> bool {
        tier == TrustTier::Tier1Public && self.checks.as_ref().is_some_and(AnswerChecks::draws)
    }

    /// Hands a finished answer over to be checked.
    fn check_later(
        &self,
        request_id: &str,
        target: &WorkerModelCandidate,
        req: &LlmInferRequest,
        answer: String,
        claimed_tokens: u32,
    ) {
        if let Some(checks) = &self.checks {
            checks.submit(AnswerSample {
                request_id: request_id.to_owned(),
                model_id: target.model_id.clone(),
                worker_id: target.worker_id.clone(),
                worker_owner: target.owner.clone(),
                quantization: target.quantization.clone(),
                messages: req.messages.clone(),
                prompt: req.prompt.clone(),
                answer,
                sampling: Sampling {
                    temperature: req.temperature,
                    top_p: req.top_p,
                },
                claimed_tokens,
            });
        }
    }

    /// Records the time a Worker took to accept a connection from Nodepool.
    fn record_rtt(&self, worker_id: &str, rtt: Duration) {
        if let Ok(mut perf) = self.perf.lock() {
            let blended = blend(
                perf.rtt_ms.get(worker_id).copied(),
                rtt.as_secs_f64() * 1000.0,
            );
            perf.rtt_ms.insert(worker_id.to_owned(), blended);
        }
    }

    /// Records a request a Worker could not serve, for its reputation.
    fn record_drop(&self, worker_id: &str) {
        if let Ok(mut reputation) = self.reputation.lock() {
            reputation.record_drop(worker_id);
        }
    }

    /// The caller must own the worker, and the worker must be enrolled on Nodepool.
    async fn authenticate_enrolled_worker(
        &self,
        token: &str,
        worker_id: &str,
    ) -> Result<(String, WorkerNode), Status> {
        let owner = self.authenticate_user(token).await?;
        let worker = self
            .state
            .node_manager
            .get_worker(worker_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::permission_denied("worker is not enrolled on Nodepool"))?;
        if !worker.username.eq_ignore_ascii_case(&owner) {
            return Err(Status::permission_denied(
                "worker_id does not belong to authenticated account",
            ));
        }
        Ok((owner, worker))
    }

    /// Picks the best worker that is not in `skip` and takes one of its slots in the same
    /// step, so two dispatches cannot both take the last slot. Waits up to BUSY_WAIT while
    /// every eligible worker is busy.
    async fn acquire_target(
        &self,
        model: &ModelEntry,
        criteria: &RoutingCriteria,
        skip: &[String],
    ) -> Result<(DispatchTarget, InFlightGuard), Status> {
        let deadline = Instant::now() + BUSY_WAIT;
        loop {
            let candidates = if criteria.route_mode == "distributed" {
                Vec::new()
            } else {
                self.load_candidates_for_model(model).await?
            };
            let policy = self.state.node_manager.worker_address_policy();
            let mut busy = 0usize;
            for (candidate, lan_direct) in rank_inference_candidates(&candidates, criteria) {
                if skip.contains(&candidate.worker_id) {
                    continue;
                }
                let Some(worker) = self
                    .state
                    .node_manager
                    .get_worker(&candidate.worker_id)
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?
                else {
                    tracing::warn!(
                        worker_id = %candidate.worker_id,
                        "skipping a Worker that is no longer enrolled"
                    );
                    continue;
                };
                if let Err(reason) = policy.check(&worker.ip) {
                    tracing::warn!(
                        worker_id = %worker.worker_id,
                        %reason,
                        "skipping a Worker whose address Nodepool may not dial"
                    );
                    continue;
                }
                match self.in_flight.try_begin(
                    &candidate.worker_id,
                    &candidate.model_id,
                    candidate.max_concurrent,
                ) {
                    Some(slot) => {
                        let target = DispatchTarget {
                            candidate,
                            lan_direct,
                            worker,
                            hops: Vec::new(),
                        };
                        return Ok((target, slot));
                    }
                    None => busy += 1,
                }
            }
            // No Worker holds the whole model, so the caller's own Workers may hold it together.
            if busy == 0 && criteria.route_mode != "single" {
                match self.acquire_shared(model, criteria, skip).await? {
                    Some(Ok(taken)) => return Ok(taken),
                    Some(Err(())) => busy += 1,
                    None => {}
                }
            }
            if busy == 0 {
                return Err(Status::unavailable("no eligible worker online for model"));
            }
            if Instant::now() >= deadline {
                return Err(Status::unavailable(
                    "all eligible workers are busy; try again shortly",
                ));
            }
            tokio::time::sleep(BUSY_POLL).await;
        }
    }

    /// The caller's own Workers that share `model`, when together they hold all of it. The first element serves the
    /// request and the hops hold the later layers. `Err` means they are there but busy.
    async fn acquire_shared(
        &self,
        model: &ModelEntry,
        criteria: &RoutingCriteria,
        skip: &[String],
    ) -> Result<Option<Result<(DispatchTarget, InFlightGuard), ()>>, Status> {
        let mut workers =
            llm_layers::ready(&self.db_pool, &criteria.requester_owner, &model.model_id)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        workers
            .retain(|worker| shares_allowed(worker, criteria) && !skip.contains(&worker.worker_id));
        if !llm_layers::coverage(&workers).0 {
            return Ok(None);
        }
        // Backups of the same layers share the load.
        rand::seq::SliceRandom::shuffle(workers.as_mut_slice(), &mut rand::thread_rng());
        let policy = self.state.node_manager.worker_address_policy();
        let mut busy = false;
        for head in workers.iter().filter(|worker| worker.layers.start == 0) {
            let Some(worker) = self
                .state
                .node_manager
                .get_worker(&head.worker_id)
                .await
                .map_err(|e| Status::internal(e.to_string()))?
            else {
                continue;
            };
            if policy.check(&worker.ip).is_err() {
                continue;
            }
            let Some(slot) =
                self.in_flight
                    .try_begin(&head.worker_id, &model.model_id, head.sequences)
            else {
                busy = true;
                continue;
            };
            let target = DispatchTarget {
                candidate: shared_candidate(model, criteria, head),
                lan_direct: false,
                worker,
                hops: workers
                    .iter()
                    .filter(|worker| worker.layers.start > 0)
                    .take(MAX_LAYER_HOPS)
                    .cloned()
                    .collect(),
            };
            return Ok(Some(Ok((target, slot))));
        }
        Ok(busy.then_some(Err(())))
    }

    /// Names and signs the Workers of a shared request, one token each.
    fn sign_hops(
        &self,
        owner: &str,
        request_id: &str,
        model_id: &str,
        hops: &[ReadyLayers],
    ) -> Result<Vec<LlmLayerHop>, Status> {
        hops.iter()
            .map(|hop| {
                let (start_layer, end_layer) = (hop.layers.start, hop.layers.end);
                let task_id =
                    llm_layer_task_id(request_id, model_id, start_layer, end_layer, &hop.endpoint);
                Ok(LlmLayerHop {
                    token: self.sign_for_worker(
                        owner,
                        &hop.worker_id,
                        task_id,
                        LAYER_TOKEN_TTL_SECONDS,
                    )?,
                    worker_id: hop.worker_id.clone(),
                    endpoint: hop.endpoint.clone(),
                    start_layer,
                    end_layer,
                })
            })
            .collect()
    }

    /// The caller's routing criteria, the model, the request id, and the clamped token limit.
    async fn plan_request(
        &self,
        owner: &str,
        req: &LlmInferRequest,
    ) -> Result<(ModelEntry, RoutingCriteria, String, u32), Status> {
        let (_, _, _, catalog) = self
            .load_latest_catalog()
            .await?
            .ok_or_else(|| Status::failed_precondition("no model catalog published"))?;
        let model = catalog
            .model(&req.model_id)
            .map_err(|e| Status::not_found(e.to_string()))?
            .clone();
        let criteria = routing_criteria(owner, req.routing.clone().unwrap_or_default());
        let request_id = if req.request_id.trim().is_empty() {
            format!("llm-{}", uuid::Uuid::new_v4())
        } else {
            req.request_id.clone()
        };
        let max_tokens = req
            .max_tokens
            .clamp(1, model.context_length.saturating_sub(1).max(1));
        Ok((model, criteria, request_id, max_tokens))
    }

    /// Signs the token that authorizes one call for `request_id` on the worker `worker_id`.
    fn sign_worker_token(
        &self,
        owner: &str,
        worker_id: &str,
        request_id: &str,
    ) -> Result<String, Status> {
        self.sign_for_worker(
            owner,
            worker_id,
            llm_infer_task_id(request_id),
            WORKER_TOKEN_TTL_SECONDS,
        )
    }

    fn sign_for_worker(
        &self,
        owner: &str,
        worker_id: &str,
        task_id: String,
        ttl_seconds: u64,
    ) -> Result<String, Status> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| Status::internal(format!("system clock is before 1970: {e}")))?
            .as_secs();
        let exp = usize::try_from(now + ttl_seconds)
            .map_err(|_| Status::internal("token expiry does not fit"))?;
        let iat = usize::try_from(now).map_err(|_| Status::internal("token time does not fit"))?;
        WorkerExecutionSigner::from_pem(&self.state.worker_execution_private_key_pem)
            .map_err(|e| Status::internal(format!("worker execution signer is unavailable: {e}")))?
            .encode_claims(&Claims {
                sub: owner.to_owned(),
                user_id: owner.to_owned(),
                role: Some(WORKER_EXECUTION_ROLE.to_owned()),
                task_id: Some(task_id),
                worker_id: Some(worker_id.to_owned()),
                exp,
                iat,
            })
            .map_err(|e| Status::internal(format!("could not sign the worker token: {e}")))
    }

    /// Opens the streaming inference call on the worker. Returns once the worker accepts it.
    async fn open_worker_stream(
        &self,
        owner: &str,
        target: &DispatchTarget,
        request_id: &str,
        model_id: &str,
        req: &LlmInferRequest,
        sent: &Delivered,
    ) -> Result<tonic::Streaming<WorkerLlmInferChunk>, Status> {
        let worker = &target.worker;
        let max_tokens = u32::try_from(sent.token_limit).unwrap_or(u32::MAX);
        let hops = self.sign_hops(owner, request_id, model_id, &target.hops)?;
        let token = self.sign_worker_token(owner, &worker.worker_id, request_id)?;
        let connecting = Instant::now();
        let channel = connect_worker(&worker.ip).await?;
        self.record_rtt(&worker.worker_id, connecting.elapsed());
        let mut call = worker_call(token, request_id, model_id, req, max_tokens, hops);
        call.resume_tokens = sent.tokens.clone();
        match tokio::time::timeout(
            WORKER_CONNECT_TIMEOUT,
            WorkerLlmServiceClient::new(channel).infer_stream(call),
        )
        .await
        {
            Ok(Ok(response)) => Ok(response.into_inner()),
            Ok(Err(status)) => Err(status),
            Err(_) => Err(Status::deadline_exceeded(
                "worker did not start the stream in time",
            )),
        }
    }

    /// Runs a streamed request. It tries workers in turn and moves on only while no text has
    /// reached the user. Each attempt settles its own admission exactly once.
    #[allow(clippy::too_many_arguments)]
    async fn stream_attempts(
        &self,
        owner: String,
        criteria: RoutingCriteria,
        model: ModelEntry,
        req: LlmInferRequest,
        request_id: String,
        max_tokens: u32,
        first: (DispatchTarget, InFlightGuard),
        tx: mpsc::Sender<Result<LlmInferChunk, Status>>,
    ) {
        let mut tried: Vec<String> = Vec::new();
        let mut last_error: Option<Status> = None;
        let mut first = Some(first);
        for attempt in 0..MAX_DISPATCH_ATTEMPTS {
            let (mut target, mut _slot) = match first.take() {
                Some(taken) => taken,
                None => match self.acquire_target(&model, &criteria, &tried).await {
                    Ok(taken) => taken,
                    Err(status) => {
                        let _ = tx.send(Err(last_error.unwrap_or(status))).await;
                        return;
                    }
                },
            };
            tried.push(target.candidate.worker_id.clone());
            let attempt_id = attempt_request_id(&request_id, attempt);
            let tier = effective_tier(&owner, &target);
            let attempt_max = target_output_limit(max_tokens, target.candidate.max_output_tokens);
            let admitted = match admit_llm_request_tx(
                &self.db_pool,
                &attempt_id,
                &owner,
                &model,
                attempt_max,
                &target.candidate.worker_id,
                &target.candidate.owner,
                &criteria.route_mode,
                tier,
                target.execution_mode(),
            )
            .await
            {
                Ok(admitted) => admitted,
                Err(error) => {
                    let _ = tx.send(Err(admission_status(&error))).await;
                    return;
                }
            };
            let mut template = LlmInferChunk {
                request_id: request_id.clone(),
                model_id: model.model_id.clone(),
                worker_id: target.candidate.worker_id.clone(),
                worker_chain: vec![target.candidate.worker_id.clone()],
                execution_mode: target.execution_mode().to_owned(),
                trust_tier: tier.as_str().to_owned(),
                data_privacy: tier.privacy_disclosure_header().to_owned(),
                lan_direct: target.lan_direct,
                ..Default::default()
            };
            let mut started = Instant::now();
            let mut resumed = 0;
            let mut sent = Delivered {
                token_limit: attempt_max as usize,
                kept: self.checks_answer(tier).then(String::new),
                ..Default::default()
            };
            let end = loop {
                let end = match self
                    .open_worker_stream(&owner, &target, &request_id, &model.model_id, &req, &sent)
                    .await
                {
                    Ok(stream) => relay_worker_stream(stream, &template, &tx, &mut sent).await,
                    Err(status) => sent.failed(status),
                };
                let StreamEnd::Broken { status, .. } = &end else {
                    break end;
                };
                if target.hops.is_empty() || !sent.resumable() || tx.is_closed() {
                    break end;
                }
                // The Worker with the first layers is gone. Another one goes on after the last token it sent, as the
                // same request with the same reservation: all of these Workers belong to the caller.
                let Some((next, slot)) = self.take_over(&model, &criteria, &tried).await else {
                    break end;
                };
                tracing::warn!(
                    %request_id,
                    lost = %target.candidate.worker_id,
                    next = %next.candidate.worker_id,
                    reason = %status.message(),
                    tokens = sent.tokens.len(),
                    "a shared model request goes on from another Worker"
                );
                self.record_drop(&target.candidate.worker_id);
                tried.push(next.candidate.worker_id.clone());
                template.worker_id = next.candidate.worker_id.clone();
                template.worker_chain = vec![next.candidate.worker_id.clone()];
                started = Instant::now();
                resumed = u32::try_from(sent.tokens.len()).unwrap_or(u32::MAX);
                (target, _slot) = (next, slot);
            };
            match end {
                StreamEnd::Finished {
                    prompt_tokens,
                    completion_tokens,
                    finish_reason,
                    delivered_bytes,
                    worker_chain,
                } => {
                    self.record_completion(
                        &target.candidate,
                        completion_tokens.saturating_sub(resumed),
                        started.elapsed(),
                    );
                    if let Some(answer) = sent.kept.take() {
                        self.check_later(
                            &attempt_id,
                            &target.candidate,
                            &req,
                            answer,
                            completion_tokens,
                        );
                    }
                    if let Err(status) = settle_delivered_request(
                        &self.db_pool,
                        &attempt_id,
                        capped_count(
                            u64::from(prompt_tokens),
                            prompt_token_bound(&req),
                            admitted.reserved_input_tokens,
                        ),
                        capped_count(
                            u64::from(completion_tokens),
                            delivered_bytes + SPECIAL_TOKENS,
                            admitted.reserved_output_tokens,
                        ),
                    )
                    .await
                    {
                        let _ = tx.send(Err(status)).await;
                        return;
                    }
                    let _ = tx
                        .send(Ok(LlmInferChunk {
                            delta_content: String::new(),
                            done: true,
                            finish_reason: if finish_reason.is_empty() {
                                "stop".to_owned()
                            } else {
                                finish_reason
                            },
                            prompt_tokens,
                            completion_tokens,
                            charged_cpt: admitted.charged_cpt,
                            worker_chain: target.chain(worker_chain),
                            ..template
                        }))
                        .await;
                    return;
                }
                StreamEnd::FailedBeforeOutput(status) => {
                    refund_failed_request(&self.db_pool, &attempt_id, "worker_failed").await;
                    if refused_by_smaller_window(
                        &status,
                        target.candidate.context_size,
                        model.context_length,
                    ) {
                        last_error = Some(status);
                        continue;
                    }
                    if !worker_unable_to_serve(&status) {
                        let _ = tx.send(Err(status)).await;
                        return;
                    }
                    self.record_drop(&target.candidate.worker_id);
                    last_error = Some(status);
                }
                StreamEnd::Broken { status, pieces } => {
                    settle_interrupted(
                        &self.db_pool,
                        &attempt_id,
                        &admitted,
                        prompt_bytes(&req),
                        pieces,
                    )
                    .await;
                    let _ = tx.send(Err(status)).await;
                    return;
                }
            }
        }
        let status = last_error
            .unwrap_or_else(|| Status::unavailable("no eligible worker online for model"));
        let _ = tx.send(Err(status)).await;
    }

    /// Another Worker with the first layers of a shared model, for an answer that lost its first one. Waits a moment
    /// for a busy one. `None` when there is none.
    async fn take_over(
        &self,
        model: &ModelEntry,
        criteria: &RoutingCriteria,
        tried: &[String],
    ) -> Option<(DispatchTarget, InFlightGuard)> {
        let deadline = Instant::now() + BUSY_WAIT;
        loop {
            match self.acquire_shared(model, criteria, tried).await {
                Ok(Some(Ok(taken))) => return Some(taken),
                Ok(Some(Err(()))) if Instant::now() < deadline => {
                    tokio::time::sleep(BUSY_POLL).await;
                }
                _ => return None,
            }
        }
    }

    /// Sends one inference call to the worker that hosts the model. The token is
    /// bound to this request and this worker, and expires quickly.
    async fn dispatch_to_worker(
        &self,
        owner: &str,
        target: &DispatchTarget,
        request_id: &str,
        model_id: &str,
        req: &LlmInferRequest,
        max_tokens: u32,
    ) -> Result<WorkerLlmInferResponse, Status> {
        let worker = &target.worker;
        let hops = self.sign_hops(owner, request_id, model_id, &target.hops)?;
        let token = self.sign_worker_token(owner, &worker.worker_id, request_id)?;
        let connecting = Instant::now();
        let channel = connect_worker(&worker.ip).await?;
        self.record_rtt(&worker.worker_id, connecting.elapsed());
        let call = worker_call(token, request_id, model_id, req, max_tokens, hops);
        match tokio::time::timeout(
            WORKER_INFER_TIMEOUT,
            WorkerLlmServiceClient::new(channel).infer(call),
        )
        .await
        {
            Ok(Ok(response)) => Ok(response.into_inner()),
            Ok(Err(status)) => Err(status),
            Err(_) => Err(Status::deadline_exceeded(
                "worker did not finish the request in time",
            )),
        }
    }

    async fn authenticate_user(&self, token: &str) -> Result<String, Status> {
        let claims = self
            .state
            .auth
            .validate_session(token)
            .await
            .map_err(crate::public_errors::session_status)?;
        Ok(claims.sub)
    }

    async fn load_latest_catalog(&self) -> Result<Option<(u64, Vec<u8>, String, Catalog)>, Status> {
        let loaded = load_latest_catalog_from(&self.db_pool).await?;
        // The swarm tracker accepts announces only for the infohashes of the catalog in force.
        if let Some((_, _, _, catalog)) = &loaded {
            self.tracker.allow(&catalog.swarm_infohashes());
        }
        Ok(loaded)
    }

    /// The Workers that can serve `model` now: fresh reports of the model as loaded. Each candidate's seed status
    /// comes from the swarm tracker, its round-trip time and token rate from what Nodepool measured, and its
    /// reputation from the reputation tracker. What a Worker reports about itself is not used for any of those.
    async fn load_candidates_for_model(
        &self,
        model: &ModelEntry,
    ) -> Result<Vec<WorkerModelCandidate>, Status> {
        let rows = sqlx::query(
            "SELECT wm.worker_id, wm.owner, wm.model_id, wm.state,
                    wm.hardware_type, wm.trust_tier, wm.lan_endpoint, wm.max_concurrent,
                    wm.backend_id, wm.quantization, wm.max_output_tokens, wm.context_size,
                    wm.accepts_public,
                    COALESCE(dm.tags_json, '[]') AS tags_json,
                    COALESCE(dm.paused, FALSE) AS paused
             FROM llm_worker_models wm
             LEFT JOIN worker_device_metadata dm ON dm.worker_id = wm.worker_id
             WHERE wm.model_id = $1 AND wm.state = 'loaded'
               AND NOT EXISTS (SELECT 1 FROM worker_nodes n
                               WHERE n.worker_id = wm.worker_id AND n.status = 'OFFLINE')
               AND wm.updated_at > NOW() - ($2::int * INTERVAL '1 second')",
        )
        .bind(&model.model_id)
        .bind(MODEL_STATUS_FRESHNESS_SECONDS)
        .fetch_all(&self.db_pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;

        let workers: Vec<String> = rows.iter().map(|row| row.get("worker_id")).collect();
        let upload_shares = uploads::shares(&self.db_pool, &workers)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let infohash = parse_infohash_hex(&model.swarm.infohash).ok();
        let now = Instant::now();
        let perf = self
            .perf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reputation = self
            .reputation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(rows
            .into_iter()
            .map(|r| {
                let tags_json: String = r.get("tags_json");
                let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                let tier_str: String = r.get("trust_tier");
                let worker_id: String = r.get("worker_id");
                let in_flight = self.in_flight.count(&worker_id, &model.model_id);
                let max_concurrent = u32::try_from(r.get::<i32, _>("max_concurrent"))
                    .unwrap_or(1)
                    .max(1);
                let seeding_eligible =
                    infohash.is_some_and(|hash| self.tracker.is_live_seed(&hash, &worker_id, now));
                let rtt_ms = perf
                    .rtt_ms
                    .get(&worker_id)
                    .copied()
                    .unwrap_or(DEFAULT_RTT_MS);
                let tokens_per_sec = perf
                    .tokens_per_sec
                    .get(&(worker_id.clone(), model.model_id.clone()))
                    .copied()
                    .unwrap_or(DEFAULT_TOKENS_PER_SEC);
                let max_output_tokens =
                    u32::try_from(r.get::<i32, _>("max_output_tokens")).unwrap_or(0);
                WorkerModelCandidate {
                    worker_id: worker_id.clone(),
                    owner: r.get("owner"),
                    model_id: r.get("model_id"),
                    state: r.get("state"),
                    seeding_eligible,
                    hardware_type: r.get("hardware_type"),
                    trust_tier: TrustTier::parse_str(&tier_str),
                    tags,
                    lan_endpoint: r.get("lan_endpoint"),
                    rtt_ms,
                    active_load: f64::from(in_flight) / f64::from(max_concurrent),
                    max_concurrent,
                    tokens_per_sec,
                    cost_cpt_per_million: model.prices.output_cpt_per_million_tokens,
                    reputation_weight: reputation.routing_weight(&worker_id),
                    upload_share: upload_shares.get(&worker_id).copied().unwrap_or(0.0),
                    paused: r.get("paused"),
                    backend_id: r.get("backend_id"),
                    quantization: r.get("quantization"),
                    max_output_tokens,
                    context_size: u32::try_from(r.get::<i32, _>("context_size")).unwrap_or(0),
                    accepts_public: r.get("accepts_public"),
                }
            })
            .collect())
    }
}

/// The latest published catalog, as it was stored after verification, or `None` when none was published yet.
pub(crate) async fn load_latest_catalog_from(
    pool: &PgPool,
) -> Result<Option<(u64, Vec<u8>, String, Catalog)>, Status> {
    let row = sqlx::query(
        "SELECT generation, catalog_json, signature_hex
         FROM llm_model_catalogs
         ORDER BY generation DESC
         LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|e| Status::internal(e.to_string()))?;

    let Some(row) = row else {
        return Ok(None);
    };
    let generation = row.get::<i64, _>("generation") as u64;
    let bytes: Vec<u8> = row.get("catalog_json");
    let sig: String = row.get("signature_hex");
    let parsed: Catalog = serde_json::from_slice(&bytes)
        .map_err(|e| Status::internal(format!("corrupt stored catalog: {e}")))?;
    Ok(Some((generation, bytes, sig, parsed)))
}

/// Verifies a catalog against the Nodepool catalog key before it is stored. The
/// catalog sets the models, prices, and limits that billing and dispatch trust, so
/// without a configured key nothing is published.
fn verify_published_catalog(
    public_key_hex: Option<&str>,
    catalog_json: &[u8],
    signature_hex: &str,
) -> Result<Catalog, Status> {
    let Some(public_key_hex) = public_key_hex else {
        return Err(Status::failed_precondition(
            "Nodepool has no LLM catalog signing key configured",
        ));
    };
    let key = parse_public_key_hex(public_key_hex)
        .map_err(|e| Status::internal(format!("configured LLM catalog key is invalid: {e}")))?;
    Catalog::verify_and_parse(catalog_json, signature_hex, &key)
        .map_err(|e| Status::invalid_argument(format!("catalog rejected: {e}")))
}

fn require_catalog_admin(owner: &str) -> Result<(), Status> {
    require_catalog_admin_in(
        &std::env::var("HIVEMIND_ADMIN_USERS").unwrap_or_default(),
        owner,
    )
}

/// The publishing rule over an explicit administrator list (the same list `is_admin` reads).
fn require_catalog_admin_in(admins: &str, owner: &str) -> Result<(), Status> {
    if crate::grpc::admin_list_contains(admins, owner) {
        Ok(())
    } else {
        Err(Status::permission_denied(
            "LLM model catalog publishing requires an administrator",
        ))
    }
}

/// A worker Nodepool may dispatch to, with the registration it was checked against.
struct DispatchTarget {
    candidate: WorkerModelCandidate,
    lan_direct: bool,
    worker: WorkerNode,
    /// The Workers that hold the layers after this one's. Empty when it holds the whole model.
    hops: Vec<ReadyLayers>,
}

impl DispatchTarget {
    fn execution_mode(&self) -> &'static str {
        if self.hops.is_empty() {
            "single"
        } else {
            "distributed"
        }
    }

    /// The Workers that computed the answer. The serving Worker's claim counts only for Workers it was given.
    fn chain(&self, claimed: Vec<String>) -> Vec<String> {
        std::iter::once(self.candidate.worker_id.clone())
            .chain(
                claimed
                    .into_iter()
                    .filter(|name| self.hops.iter().any(|hop| hop.worker_id == *name)),
            )
            .collect()
    }
}

/// Whether `endpoint` is `IPv4:port` on the machine registered as `registered`.
fn same_host(endpoint: &str, registered: &str) -> bool {
    let registered = registered
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    match (
        endpoint.parse::<std::net::SocketAddrV4>(),
        registered.parse::<std::net::SocketAddrV4>(),
    ) {
        (Ok(endpoint), Ok(registered)) => endpoint.port() != 0 && endpoint.ip() == registered.ip(),
        _ => false,
    }
}

/// Whether the caller's choice of Workers allows this one to hold layers. The hardware of a layer Worker is not
/// known, so a request that names one is not shared.
fn shares_allowed(worker: &ReadyLayers, criteria: &RoutingCriteria) -> bool {
    let named = |id: &String| *id == worker.worker_id;
    criteria.hardware_type.is_none()
        && criteria.requested_trust_tier != Some(TrustTier::Tier2ConfidentialTee)
        && criteria.target_worker_id.as_ref().is_none_or(named)
        && (criteria.target_worker_ids.is_empty() || criteria.target_worker_ids.iter().any(named))
        && criteria
            .device_tag
            .as_ref()
            .is_none_or(|tag| worker.tags.iter().any(|own| own.eq_ignore_ascii_case(tag)))
}

/// The first Worker of a shared model, described like one that holds the whole model.
fn shared_candidate(
    model: &ModelEntry,
    criteria: &RoutingCriteria,
    head: &ReadyLayers,
) -> WorkerModelCandidate {
    WorkerModelCandidate {
        worker_id: head.worker_id.clone(),
        owner: criteria.requester_owner.clone(),
        model_id: model.model_id.clone(),
        state: "loaded".to_owned(),
        seeding_eligible: false,
        hardware_type: String::new(),
        trust_tier: TrustTier::Tier0Private,
        tags: head.tags.clone(),
        lan_endpoint: String::new(),
        rtt_ms: DEFAULT_RTT_MS,
        active_load: 0.0,
        max_concurrent: head.sequences,
        tokens_per_sec: DEFAULT_TOKENS_PER_SEC,
        cost_cpt_per_million: model.prices.output_cpt_per_million_tokens,
        reputation_weight: 1.0,
        upload_share: 0.0,
        paused: false,
        backend_id: "layer-engine".to_owned(),
        quantization: model.quantization.clone(),
        max_output_tokens: head.context_size.saturating_sub(1).max(1),
        context_size: head.context_size,
        accepts_public: false,
    }
}

/// How one worker stream ended.
enum StreamEnd {
    /// The worker finished. The counts are final.
    Finished {
        prompt_tokens: u32,
        completion_tokens: u32,
        finish_reason: String,
        /// Bytes of text that reached the user.
        delivered_bytes: u64,
        worker_chain: Vec<String>,
    },
    /// The worker failed before any text reached the user.
    FailedBeforeOutput(Status),
    /// The stream broke after text reached the user, or the user went away. `pieces` is how
    /// many pieces of text reached the user.
    Broken { status: Status, pieces: u64 },
}

/// What the user has of an answer, over every Worker that worked on it.
#[derive(Default)]
struct Delivered {
    pieces: u64,
    bytes: u64,
    /// The generated tokens, when the Worker names them.
    tokens: Vec<i32>,
    /// The most tokens the answer can have. A Worker that names more is not believed.
    token_limit: usize,
    /// Text came without its tokens, so no other Worker can go on after it.
    unnamed: bool,
    /// The text shown so far, when the answer will be checked.
    kept: Option<String>,
}

impl Delivered {
    /// The end of a stream that failed.
    fn failed(&self, status: Status) -> StreamEnd {
        if self.pieces > 0 {
            StreamEnd::Broken {
                status,
                pieces: self.pieces,
            }
        } else {
            StreamEnd::FailedBeforeOutput(status)
        }
    }

    fn resumable(&self) -> bool {
        !self.unnamed && !self.tokens.is_empty() && self.tokens.len() < self.token_limit
    }

    /// Notes the tokens of a chunk that is about to be shown.
    fn note(&mut self, chunk: &WorkerLlmInferChunk) {
        if chunk.tokens.is_empty() && !chunk.delta_content.is_empty()
            || self.tokens.len() + chunk.tokens.len() > self.token_limit
        {
            self.unnamed = true;
        } else {
            self.tokens.extend_from_slice(&chunk.tokens);
        }
    }
}

/// Forwards one worker stream to the user and reports how it ended.
async fn relay_worker_stream(
    mut stream: tonic::Streaming<WorkerLlmInferChunk>,
    template: &LlmInferChunk,
    tx: &mpsc::Sender<Result<LlmInferChunk, Status>>,
    sent: &mut Delivered,
) -> StreamEnd {
    loop {
        let next = tokio::select! {
            next = tokio::time::timeout(WORKER_INFER_TIMEOUT, stream.message()) => match next {
                Ok(result) => result,
                Err(_) => Err(Status::deadline_exceeded(
                    "worker went silent during the stream",
                )),
            },
            // Ending the stream stops the Worker, also while it still reads the prompt.
            () = tx.closed() => {
                return StreamEnd::Broken {
                    status: Status::cancelled("the client went away during the stream"),
                    pieces: sent.pieces,
                }
            }
        };
        match next {
            Ok(Some(chunk)) => {
                sent.note(&chunk);
                if !chunk.delta_content.is_empty() {
                    let length = chunk.delta_content.len() as u64;
                    if let Some(kept) = &mut sent.kept {
                        kept.push_str(&chunk.delta_content);
                    }
                    let piece = LlmInferChunk {
                        delta_content: chunk.delta_content,
                        ..template.clone()
                    };
                    if tx.send(Ok(piece)).await.is_err() {
                        return StreamEnd::Broken {
                            status: Status::cancelled("the client went away during the stream"),
                            pieces: sent.pieces,
                        };
                    }
                    sent.pieces += 1;
                    sent.bytes += length;
                }
                if chunk.done {
                    return StreamEnd::Finished {
                        prompt_tokens: chunk.prompt_tokens,
                        completion_tokens: chunk.completion_tokens,
                        finish_reason: chunk.finish_reason,
                        delivered_bytes: sent.bytes,
                        worker_chain: chunk.worker_chain,
                    };
                }
            }
            Ok(None) => {
                return sent.failed(Status::unavailable(
                    "worker ended the stream without a final chunk",
                ))
            }
            Err(status) => return sent.failed(status),
        }
    }
}

/// A slot is free when fewer requests run on the worker than it accepts at once.
fn has_free_slot(in_flight: u32, max_concurrent: u32) -> bool {
    in_flight < max_concurrent.max(1)
}

/// Statuses that mean this worker could not serve the request. Another worker may still
/// serve it, and nothing reached the user.
fn worker_unable_to_serve(status: &Status) -> bool {
    matches!(
        status.code(),
        Code::Unavailable | Code::ResourceExhausted | Code::DeadlineExceeded | Code::NotFound
    )
}

/// A refusal that may come only from this Worker's smaller window: the prompt can fit a
/// Worker with a larger one. It is not the Worker's fault, so it does not count as a drop.
fn refused_by_smaller_window(status: &Status, worker_window: u32, model_window: u32) -> bool {
    status.code() == Code::InvalidArgument && worker_window > 0 && worker_window < model_window
}

/// The admission row of one attempt. The first attempt keeps the request id itself.
fn attempt_request_id(request_id: &str, attempt: usize) -> String {
    if attempt == 0 {
        request_id.to_owned()
    } else {
        format!("{request_id}#{attempt}")
    }
}

fn admission_status(error: &LlmBillingError) -> Status {
    match error {
        LlmBillingError::InsufficientBalance { .. } => {
            Status::failed_precondition(error.to_string())
        }
        _ => Status::invalid_argument(error.to_string()),
    }
}

/// The trust tier a reply is labelled with. A caller's own workers count as private. Any other Worker's reply is
/// public, whatever tier that Worker declares: the prompt reaches a machine the caller does not own, and nothing
/// verifies the declaration.
fn effective_tier(owner: &str, target: &DispatchTarget) -> TrustTier {
    if target.candidate.owner.eq_ignore_ascii_case(owner) {
        TrustTier::Tier0Private
    } else {
        TrustTier::Tier1Public
    }
}

fn routing_criteria(owner: &str, routing: LlmRoutingOptions) -> RoutingCriteria {
    let target_worker_id = (!routing.target_worker_id.trim().is_empty())
        .then(|| routing.target_worker_id.trim().to_owned());
    let target_worker_ids = routing
        .target_worker_ids
        .into_iter()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .collect();
    RoutingCriteria {
        requester_owner: owner.to_owned(),
        requester_lan_subnet: None,
        route_mode: if routing.route_mode.is_empty() {
            "auto".into()
        } else {
            routing.route_mode.clone()
        },
        target_worker_id,
        target_worker_ids,
        device_tag: (!routing.device_tag.is_empty()).then_some(routing.device_tag.clone()),
        hardware_type: (!routing.hardware_type.is_empty()).then_some(routing.hardware_type.clone()),
        own_devices_only: routing.own_devices_only,
        requested_trust_tier: (!routing.trust_tier.is_empty())
            .then(|| TrustTier::parse_str(&routing.trust_tier)),
        overflow_policy: OverflowPolicy::parse_str(&routing.overflow_policy),
    }
}

/// Opens a gRPC channel to a worker's registered address.
async fn connect_worker(registered: &str) -> Result<tonic::transport::Channel, Status> {
    let endpoint = worker_grpc_endpoint(registered)?;
    Endpoint::from_shared(endpoint)
        .map_err(|e| Status::internal(format!("worker address is invalid: {e}")))?
        .connect_timeout(WORKER_CONNECT_TIMEOUT)
        // A Worker that lost power or its network closes nothing; only a missed ping shows it is gone.
        .http2_keep_alive_interval(WORKER_KEEP_ALIVE)
        .keep_alive_timeout(WORKER_KEEP_ALIVE)
        // The connection counts as idle once its channel is dropped, even while an answer still streams over it.
        .keep_alive_while_idle(true)
        .connect()
        .await
        .map_err(|e| Status::unavailable(format!("worker is unreachable: {e}")))
}

fn worker_call(
    token: String,
    request_id: &str,
    model_id: &str,
    req: &LlmInferRequest,
    max_tokens: u32,
    layer_hops: Vec<LlmLayerHop>,
) -> WorkerLlmInferRequest {
    WorkerLlmInferRequest {
        token,
        request_id: request_id.to_owned(),
        model_id: model_id.to_owned(),
        messages: req.messages.clone(),
        prompt: req.prompt.clone(),
        max_tokens,
        temperature: req.temperature,
        top_p: req.top_p,
        stop: req.stop.clone(),
        layer_hops,
        resume_tokens: Vec::new(),
    }
}

/// Bytes of the text a request sends to the model.
fn prompt_bytes(req: &LlmInferRequest) -> u64 {
    let messages: usize = req.messages.iter().map(|m| m.content.len()).sum();
    (messages + req.prompt.len()) as u64
}

/// Tokens a chat template may add around one message, and tokens that carry no text.
const TEMPLATE_TOKENS: u64 = 64;
const SPECIAL_TOKENS: u64 = 8;

/// The most prompt tokens this request can be. A token is at least one byte of text.
fn prompt_token_bound(req: &LlmInferRequest) -> u64 {
    prompt_bytes(req) + TEMPLATE_TOKENS * (req.messages.len() as u64 + 2)
}

/// A Worker's token count is a claim. It is cut to what the text itself allows. A count above
/// the reservation is left as it is, so that settlement faults it.
fn capped_count(claimed: u64, bound: u64, reserved: u64) -> u64 {
    if claimed > reserved {
        claimed
    } else {
        claimed.min(bound)
    }
}

/// What an interrupted stream is billed: the pieces the user received (each is at least one
/// token) and an estimate of the prompt at four bytes a token. Nothing delivered costs nothing.
fn interrupted_usage(
    prompt_bytes: u64,
    pieces: u64,
    reserved_input: u64,
    reserved_output: u64,
) -> (u64, u64) {
    if pieces == 0 {
        return (0, 0);
    }
    (
        prompt_bytes.div_ceil(4).min(reserved_input),
        pieces.min(reserved_output),
    )
}

async fn settle_interrupted(
    pool: &PgPool,
    attempt_id: &str,
    admitted: &AdmittedLlmRequest,
    prompt_bytes: u64,
    pieces: u64,
) {
    let (input, output) = interrupted_usage(
        prompt_bytes,
        pieces,
        admitted.reserved_input_tokens,
        admitted.reserved_output_tokens,
    );
    if let Err(error) =
        settle_llm_request_tx(pool, attempt_id, input, output, Some("stream_interrupted")).await
    {
        tracing::error!(attempt_id, %error, "could not settle an interrupted LLM stream");
    }
}

/// Turns a Worker's registered address into a gRPC URL. The address must name a
/// host the Nodepool can reach, not the wildcard address.
fn worker_grpc_endpoint(registered: &str) -> Result<String, Status> {
    let addr = registered.trim();
    if addr.is_empty() {
        return Err(Status::unavailable("worker has no registered address"));
    }
    if addr.starts_with("0.0.0.0:") || addr.starts_with("[::]:") {
        return Err(Status::unavailable(
            "worker registered a wildcard address that Nodepool cannot reach",
        ));
    }
    if addr.starts_with("http://") || addr.starts_with("https://") {
        Ok(addr.to_owned())
    } else {
        Ok(format!("http://{addr}"))
    }
}

/// Returns the whole reservation of a request that produced no output.
async fn refund_failed_request(pool: &PgPool, request_id: &str, reason: &str) {
    if let Err(error) = settle_llm_request_tx(pool, request_id, 0, 0, Some(reason)).await {
        tracing::error!(request_id, %error, "could not refund a failed LLM request");
    }
}

/// How many times a delivered request's settlement is tried in all.
const SETTLE_ATTEMPTS: u32 = 3;
/// How often the reconciler looks for admissions that were never settled.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
/// An admission this old has no live handler left: a dispatch takes at most
/// WORKER_INFER_TIMEOUT, so its reservation can be returned safely.
pub const STALE_ADMISSION_SECONDS: f64 = 900.0;

/// Settles a request whose Worker answered. A database error is retried briefly.
/// Settlement is fenced on the `admitted` status, so a retry cannot settle twice.
async fn settle_delivered_request(
    pool: &PgPool,
    request_id: &str,
    prompt_tokens: u64,
    completion_tokens: u64,
) -> Result<(), Status> {
    let mut attempt: u32 = 1;
    loop {
        match settle_llm_request_tx(pool, request_id, prompt_tokens, completion_tokens, None).await
        {
            Ok(_) => return Ok(()),
            Err(LlmBillingError::Database(error)) if attempt < SETTLE_ATTEMPTS => {
                tracing::warn!(request_id, attempt, %error, "retrying an LLM settlement");
                tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                attempt += 1;
            }
            Err(error) => return Err(Status::internal(error.to_string())),
        }
    }
}

/// Returns the whole reservation of every admission still `admitted` after
/// `older_than_seconds`. Such a request never delivered output, so the reservation goes
/// back to the quota. Returns how many were refunded.
pub async fn reconcile_stale_admissions(
    pool: &PgPool,
    older_than_seconds: f64,
) -> Result<u64, LlmBillingError> {
    let rows = sqlx::query(
        "SELECT request_id FROM llm_inference_requests
         WHERE status = 'admitted'
           AND created_at < NOW() - ($1::float8 * INTERVAL '1 second')
         ORDER BY created_at
         LIMIT 500",
    )
    .bind(older_than_seconds)
    .fetch_all(pool)
    .await
    .map_err(|e| LlmBillingError::Database(e.to_string()))?;

    let mut refunded = 0;
    for row in rows {
        let request_id: String = row.get("request_id");
        match settle_llm_request_tx(pool, &request_id, 0, 0, Some("expired_unsettled")).await {
            Ok(_) => refunded += 1,
            // A live handler settled it between the query and this call.
            Err(LlmBillingError::AlreadySettled(..)) => {}
            Err(error) => {
                tracing::error!(%request_id, %error, "could not refund a stale LLM admission")
            }
        }
    }
    Ok(refunded)
}

/// Runs the reconciler for as long as this Nodepool runs.
pub fn spawn_admission_reconciler(pool: PgPool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(RECONCILE_INTERVAL);
        loop {
            ticker.tick().await;
            match reconcile_stale_admissions(&pool, STALE_ADMISSION_SECONDS).await {
                Ok(0) => {}
                Ok(count) => tracing::warn!(count, "refunded stale LLM admissions"),
                Err(error) => tracing::error!(%error, "LLM admission reconciliation failed"),
            }
        }
    })
}

#[cfg(test)]
mod reconcile_tests {
    use super::*;
    use hivemind_database::postgres::create_isolated_test_pool;

    pub(super) fn sample_model() -> ModelEntry {
        ModelEntry {
            artifact_format: hivemind_model_catalog::ArtifactFormat::Gguf,
            model_id: "reconcile-model".to_owned(),
            family: "reconcile-model".to_owned(),
            display_name: "Reconcile Test Model".to_owned(),
            quantization: "Q4_K_M".to_owned(),
            context_length: 8192,
            ram_bytes: 6 * 1024 * 1024 * 1024,
            gguf: hivemind_model_catalog::GgufPin {
                file_name: "reconcile.gguf".to_owned(),
                size_bytes: 4_000_000_000,
                sha256: "a".repeat(64),
            },
            swarm: hivemind_model_catalog::SwarmPin {
                metainfo_sha256: "b".repeat(64),
                infohash: "c".repeat(40),
                piece_length: 262_144,
            },
            license: hivemind_model_catalog::LicensePin {
                spdx: "Apache-2.0".to_owned(),
                text_sha256: "d".repeat(64),
                text_source: "https://example.invalid/license".to_owned(),
                model_card: "https://example.invalid/card".to_owned(),
            },
            prices: hivemind_model_catalog::PricePin {
                input_cpt_per_million_tokens: 40,
                output_cpt_per_million_tokens: 60,
            },
        }
    }

    async fn quota(pool: &PgPool) -> (i64, i64) {
        let row = sqlx::query(
            "SELECT input_available_tokens, output_available_tokens
             FROM llm_block_quotas WHERE owner = 'rec_alice' AND model_id = 'reconcile-model'",
        )
        .fetch_one(pool)
        .await
        .expect("quota row exists");
        (
            row.get("input_available_tokens"),
            row.get("output_available_tokens"),
        )
    }

    async fn status(pool: &PgPool, request_id: &str) -> String {
        let row = sqlx::query("SELECT status FROM llm_inference_requests WHERE request_id = $1")
            .bind(request_id)
            .fetch_one(pool)
            .await
            .expect("request row exists");
        row.get("status")
    }

    #[tokio::test]
    async fn stale_admissions_are_refunded_and_fresh_ones_are_kept() {
        let Ok(fixture) = create_isolated_test_pool("llm_reconcile").await else {
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .expect("run migrations in the isolated schema");
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ('rec_alice', 'h', 500)",
        )
        .execute(&pool)
        .await
        .expect("seed alice");
        let model = sample_model();
        let stale = admit_llm_request_tx(
            &pool,
            "rec-stale",
            "rec_alice",
            &model,
            64,
            "w-1",
            "rec_bob",
            "auto",
            TrustTier::Tier0Private,
            "single",
        )
        .await
        .expect("stale admission");
        admit_llm_request_tx(
            &pool,
            "rec-fresh",
            "rec_alice",
            &model,
            64,
            "w-1",
            "rec_bob",
            "auto",
            TrustTier::Tier0Private,
            "single",
        )
        .await
        .expect("fresh admission");
        sqlx::query(
            "UPDATE llm_inference_requests SET created_at = NOW() - INTERVAL '2 hours'
             WHERE request_id = 'rec-stale'",
        )
        .execute(&pool)
        .await
        .expect("age the stale request");
        let before = quota(&pool).await;

        let refunded = reconcile_stale_admissions(&pool, STALE_ADMISSION_SECONDS)
            .await
            .expect("reconcile");

        assert_eq!(refunded, 1, "only the stale admission is refunded");
        assert_eq!(status(&pool, "rec-stale").await, "failed_refunded");
        assert_eq!(status(&pool, "rec-fresh").await, "admitted");
        let after = quota(&pool).await;
        assert_eq!(after.0, before.0 + stale.reserved_input_tokens as i64);
        assert_eq!(after.1, before.1 + stale.reserved_output_tokens as i64);
        assert_eq!(
            reconcile_stale_admissions(&pool, STALE_ADMISSION_SECONDS)
                .await
                .expect("second pass"),
            0,
            "a second pass has nothing left to refund"
        );
    }
}

#[cfg(test)]
mod dispatch_helper_tests {
    use super::*;

    #[test]
    fn a_worker_has_a_free_slot_only_below_its_limit() {
        assert!(has_free_slot(0, 1));
        assert!(!has_free_slot(1, 1));
        assert!(has_free_slot(3, 4));
        assert!(has_free_slot(0, 0), "a zero limit is treated as one slot");
        assert!(
            !has_free_slot(1, 0),
            "a zero limit admits one request at a time"
        );
    }

    #[test]
    fn only_capacity_and_routing_failures_move_a_request_to_another_worker() {
        assert!(worker_unable_to_serve(&Status::unavailable("down")));
        assert!(worker_unable_to_serve(&Status::resource_exhausted("busy")));
        assert!(worker_unable_to_serve(&Status::deadline_exceeded("slow")));
        assert!(worker_unable_to_serve(&Status::not_found("not hosted")));
        assert!(!worker_unable_to_serve(&Status::invalid_argument(
            "prompt too long"
        )));
        assert!(!worker_unable_to_serve(&Status::internal("bug")));
        assert!(!worker_unable_to_serve(&Status::unauthenticated("token")));
    }

    #[test]
    fn the_first_attempt_keeps_the_request_id_and_retries_get_their_own() {
        assert_eq!(attempt_request_id("req-1", 0), "req-1");
        assert_eq!(attempt_request_id("req-1", 1), "req-1#1");
        assert_eq!(attempt_request_id("req-1", 2), "req-1#2");
    }

    #[test]
    fn in_flight_counts_rise_per_worker_and_model_and_fall_when_the_guard_drops() {
        let table = InFlight::default();
        assert_eq!(table.count("w-1", "m"), 0);
        let first = table.try_begin("w-1", "m", 10).expect("a free slot");
        let second = table.try_begin("w-1", "m", 10).expect("a free slot");
        let other = table.try_begin("w-2", "m", 10).expect("a free slot");
        assert_eq!(table.count("w-1", "m"), 2);
        assert_eq!(table.count("w-2", "m"), 1);
        drop(first);
        assert_eq!(table.count("w-1", "m"), 1);
        drop(second);
        drop(other);
        assert_eq!(table.count("w-1", "m"), 0);
        assert_eq!(table.count("w-2", "m"), 0);
    }

    #[test]
    fn a_busy_model_does_not_take_the_slots_of_another_model_on_the_same_worker() {
        let table = InFlight::default();
        let _busy = table.try_begin("w-1", "a", 1).expect("a free slot");
        assert!(table.try_begin("w-1", "a", 1).is_none());
        assert!(table.try_begin("w-1", "b", 1).is_some());
    }

    #[test]
    fn a_slot_is_never_taken_past_the_limit() {
        let table = InFlight::default();
        let handles: Vec<_> = (0..32)
            .map(|_| {
                let table = table.clone();
                std::thread::spawn(move || table.try_begin("w-1", "m", 3))
            })
            .collect();
        let guards: Vec<InFlightGuard> = handles
            .into_iter()
            .filter_map(|handle| handle.join().ok().flatten())
            .collect();
        assert_eq!(guards.len(), 3);
        assert_eq!(table.count("w-1", "m"), 3);
        drop(guards);
        assert_eq!(table.count("w-1", "m"), 0);
    }

    #[test]
    fn worker_endpoints_are_urls_and_reject_wildcards() {
        assert_eq!(
            worker_grpc_endpoint("172.16.100.148:50053").unwrap(),
            "http://172.16.100.148:50053"
        );
        assert_eq!(
            worker_grpc_endpoint(" http://10.0.0.5:50053 ").unwrap(),
            "http://10.0.0.5:50053"
        );
        assert!(worker_grpc_endpoint("").is_err());
        assert!(worker_grpc_endpoint("0.0.0.0:50053").is_err());
        assert!(worker_grpc_endpoint("[::]:50053").is_err());
    }

    #[test]
    fn publishing_is_refused_without_a_catalog_key() {
        let status = verify_published_catalog(None, b"{}", &"00".repeat(64)).unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    }

    #[test]
    fn catalog_publishing_requires_an_admin() {
        // Checked against an explicit list: the process environment is shared by parallel tests.
        assert_eq!(
            require_catalog_admin_in("alice,bob", "mallory")
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        assert!(require_catalog_admin_in("alice,bob", "alice").is_ok());
        assert!(require_catalog_admin_in("alice,bob", "bob").is_ok());
        // With no administrators configured, nobody may publish.
        assert!(require_catalog_admin_in("", "alice").is_err());
    }

    fn service_on(pool: &PgPool, auth: &hivemind_auth::AuthManager) -> GrpcLlmInferenceService {
        let db = hivemind_database::DatabaseManager { pool: pool.clone() };
        let config = hivemind_config::HivemindConfig::for_test();
        let state = Arc::new(NodepoolState {
            auth: auth.clone(),
            worker_execution_private_key_pem: config.auth.worker_execution_private_key_pem.clone(),
            worker_execution_public_key_pem: config.auth.worker_execution_public_key_pem.clone(),
            managed_consensus_rollout_mode: config.managed_consensus.rollout_mode,
            managed_consensus_replica_count: config.managed_consensus.replica_count,
            managed_consensus_quorum: config.managed_consensus.quorum,
            managed_consensus_max_replicas: config.managed_consensus.max_replicas,
            managed_consensus_timeout_secs: config.managed_consensus.timeout_secs,
            node_manager: Arc::new(crate::NodeManager::new(&config, db.clone())),
            session_registry: hivemind_client_core::SessionRegistry::shared(Default::default()),
            dispatcher: None,
            scheduler: hivemind_task_scheduler::TaskScheduler::new(db.clone(), auth.clone()),
            artifact_root: std::env::temp_dir().join("hivemind-b3-artifacts"),
        });
        GrpcLlmInferenceService::new(state, pool.clone())
    }

    /// A Worker that said it is leaving gets no request, although its last model report is fresh.
    #[tokio::test]
    async fn a_worker_that_left_is_no_candidate() {
        let Ok(fixture) =
            hivemind_database::postgres::create_isolated_test_pool("llm_worker_left").await
        else {
            assert!(std::env::var("HIVEMIND_REQUIRE_TEST_DATABASE").is_err());
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .expect("run migrations");
        let db = hivemind_database::DatabaseManager { pool: pool.clone() };
        let auth = hivemind_auth::AuthManager::new(&db, "llm-worker-left-secret", 24);
        let service = service_on(&pool, &auth);
        let model = super::reconcile_tests::sample_model();
        for worker in ["stays", "leaves", "unregistered"] {
            sqlx::query(
                "INSERT INTO llm_worker_models (worker_id, owner, model_id, state) VALUES ($1, 'o', $2, 'loaded')",
            )
            .bind(worker)
            .bind(&model.model_id)
            .execute(&pool)
            .await
            .expect("report the model");
        }
        sqlx::query(
            "INSERT INTO worker_nodes (worker_id, username, ip, status)
             VALUES ('stays', 'o', '10.0.0.1', 'IDLE'), ('leaves', 'o', '10.0.0.2', 'OFFLINE')",
        )
        .execute(&pool)
        .await
        .expect("register the Workers");
        let mut left: Vec<String> = service
            .load_candidates_for_model(&model)
            .await
            .expect("candidates")
            .into_iter()
            .map(|candidate| candidate.worker_id)
            .collect();
        left.sort();
        assert_eq!(left, ["stays", "unregistered"]);
        pool.close().await;
        fixture.cleanup().await.ok();
    }

    /// B3 acceptance against a real database: a non-administrator's publish is refused and no
    /// catalog row is stored. Runs on the isolated test database; with
    /// `HIVEMIND_REQUIRE_TEST_DATABASE=1` a missing database fails the test instead of skipping it.
    #[tokio::test]
    async fn a_non_administrator_cannot_publish_a_catalog_and_nothing_is_stored() {
        let Ok(fixture) =
            hivemind_database::postgres::create_isolated_test_pool("b3_publish_gate").await
        else {
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .expect("run migrations");

        let username = format!("b3-publisher-{}", uuid::Uuid::new_v4().simple());
        let password = "b3-test-password";
        let password_hash = bcrypt::hash(password, 4).expect("hash the test password");
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, 0)")
            .bind(&username)
            .bind(&password_hash)
            .execute(&pool)
            .await
            .expect("seed the publisher");

        let db = hivemind_database::DatabaseManager { pool: pool.clone() };
        let auth = hivemind_auth::AuthManager::new(&db, "b3-catalog-test-secret", 24);
        let token = auth
            .authenticate(&username, password)
            .await
            .expect("sign in")
            .expect("the seeded account signs in");
        let service = service_on(&pool, &auth);

        let refused = service
            .publish_model_catalog(Request::new(PublishModelCatalogRequest {
                token,
                catalog_json: b"{}".to_vec(),
                signature_hex: "00".repeat(64),
            }))
            .await
            .expect_err("a non-administrator must not publish");
        assert_eq!(refused.code(), Code::PermissionDenied);

        let stored: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM llm_model_catalogs WHERE published_by = $1")
                .bind(&username)
                .fetch_one(&pool)
                .await
                .expect("count published catalogs");
        assert_eq!(stored, 0, "a refused publish must not store a catalog row");

        fixture.cleanup().await.expect("drop the isolated schema");
    }

    /// A catalog Nodepool accepts once it is signed with the test key: one model, generation 1.
    const B3_CATALOG_JSON: &str = r#"{
  "schema": "hivemind-model-catalog/v2",
  "generation": 1,
  "issued_at": "2026-12-01T00:00:00Z",
  "backends": [{
    "backend_id": "llamacpp-cpu",
    "display_name": "llama.cpp CPU",
    "platform": "win-x64",
    "accelerators": ["cpu"],
    "priority": 10,
    "requires": { "min_ram_bytes": 1073741824, "min_accelerator_bytes": 0 },
    "module": {
      "abi_version": 1,
      "engine": "llama.cpp",
      "engine_version": "b12110",
      "library_file": "hivemind_llm_backend_llamacpp.dll",
      "engine_file": "llama-server.exe"
    },
    "package": {
      "file_name": "llamacpp-cpu-win-x64-b12110.zip",
      "size_bytes": 50000000,
      "sha256": "98901e327c252875accaf2d1bf364e10e868843b0b63468baad1aa945cdc5da2",
      "manifest_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
      "swarm": {
        "metainfo_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
        "infohash": "3333333333333333333333333333333333333333",
        "piece_length": 1048576
      }
    }
  }],
  "models": [{
    "model_id": "smollm2-360m-instruct-q8_0",
    "family": "smollm2-360m-instruct",
    "display_name": "SmolLM2 360M Instruct",
    "artifact_format": "gguf",
    "quantization": "Q8_0",
    "context_length": 8192,
    "ram_bytes": 1073741824,
    "gguf": {
      "file_name": "smollm2-360m-instruct-q8_0.gguf",
      "size_bytes": 386404992,
      "sha256": "48ab3034d0dd401fbc721eb1df3217902fee7dab9078992d66431f09b7750201"
    },
    "swarm": {
      "metainfo_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
      "infohash": "2222222222222222222222222222222222222222",
      "piece_length": 1048576
    },
    "license": {
      "spdx": "Apache-2.0",
      "text_sha256": "c274f80372d90c012937370f0e1f15087d22e308ef98b27cea5dc0d2d088366c",
      "text_source": "https://spdx.org/licenses/Apache-2.0.txt",
      "model_card": "https://huggingface.co/HuggingFaceTB/SmolLM2-360M-Instruct-GGUF"
    },
    "prices": {
      "input_cpt_per_million_tokens": 50,
      "output_cpt_per_million_tokens": 200
    }
  }]
}"#;

    /// The success path of the same gate: an administrator's signed catalog is stored.
    #[tokio::test]
    async fn an_administrator_publishes_a_signed_catalog_and_it_is_stored() {
        let Ok(fixture) =
            hivemind_database::postgres::create_isolated_test_pool("b3_publish_ok").await
        else {
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .expect("run migrations");

        let admin = format!("b3-admin-{}", uuid::Uuid::new_v4().simple());
        let password = "b3-test-password";
        let password_hash = bcrypt::hash(password, 4).expect("hash the test password");
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, 0)")
            .bind(&admin)
            .bind(&password_hash)
            .execute(&pool)
            .await
            .expect("seed the administrator");

        let db = hivemind_database::DatabaseManager { pool: pool.clone() };
        let config = hivemind_config::HivemindConfig::for_test();
        let auth = hivemind_auth::AuthManager::new(&db, "b3-catalog-test-secret", 24);
        let token = auth
            .authenticate(&admin, password)
            .await
            .expect("sign in")
            .expect("the seeded account signs in");
        let state = Arc::new(NodepoolState {
            auth: auth.clone(),
            worker_execution_private_key_pem: config.auth.worker_execution_private_key_pem.clone(),
            worker_execution_public_key_pem: config.auth.worker_execution_public_key_pem.clone(),
            managed_consensus_rollout_mode: config.managed_consensus.rollout_mode,
            managed_consensus_replica_count: config.managed_consensus.replica_count,
            managed_consensus_quorum: config.managed_consensus.quorum,
            managed_consensus_max_replicas: config.managed_consensus.max_replicas,
            managed_consensus_timeout_secs: config.managed_consensus.timeout_secs,
            node_manager: Arc::new(crate::NodeManager::new(&config, db.clone())),
            session_registry: hivemind_client_core::SessionRegistry::shared(Default::default()),
            dispatcher: None,
            scheduler: hivemind_task_scheduler::TaskScheduler::new(db.clone(), auth.clone()),
            artifact_root: std::env::temp_dir().join("hivemind-b3-artifacts"),
        });

        // The catalog key Nodepool trusts, and the catalog signed with it.
        let signing =
            hivemind_model_catalog::parse_secret_key_hex(&"07".repeat(32)).expect("test key");
        let public_key_hex: String = signing
            .verifying_key()
            .to_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let signature_hex =
            hivemind_model_catalog::sign_catalog(B3_CATALOG_JSON.as_bytes(), &signing);
        let service = GrpcLlmInferenceService::new(state, pool.clone())
            .with_catalog_public_key_hex(Some(public_key_hex));

        // The administrator list is process-wide, so the test takes the lock the gRPC tests take.
        let lock = crate::grpc::tests::grpc_db_lock();
        let _serialized = lock.lock().await;
        let _admins = crate::grpc::tests::AdminUsersEnvGuard::set(&admin);

        let response = service
            .publish_model_catalog(Request::new(PublishModelCatalogRequest {
                token,
                catalog_json: B3_CATALOG_JSON.as_bytes().to_vec(),
                signature_hex,
            }))
            .await
            .expect("an administrator's signed catalog is published")
            .into_inner();
        assert!(response.success);
        assert_eq!(response.generation, 1);
        assert_eq!(response.model_count, 1);

        let stored: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM llm_model_catalogs WHERE published_by = $1")
                .bind(&admin)
                .fetch_one(&pool)
                .await
                .expect("count published catalogs");
        assert_eq!(stored, 1, "the published catalog is stored once");

        fixture.cleanup().await.expect("drop the isolated schema");
    }

    #[test]
    fn a_catalog_with_a_bad_signature_is_rejected() {
        let secret = hivemind_model_catalog::parse_secret_key_hex(&"07".repeat(32)).unwrap();
        let public_hex: String = secret
            .verifying_key()
            .to_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let status =
            verify_published_catalog(Some(&public_hex), b"{}", &"00".repeat(64)).unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }
}

#[tonic::async_trait]
impl LlmInferenceService for GrpcLlmInferenceService {
    type LlmInferStreamStream = Pin<Box<dyn Stream<Item = Result<LlmInferChunk, Status>> + Send>>;

    async fn publish_model_catalog(
        &self,
        request: Request<PublishModelCatalogRequest>,
    ) -> Result<Response<PublishModelCatalogResponse>, Status> {
        let req = request.into_inner();
        let owner = self.authenticate_user(&req.token).await?;
        require_catalog_admin(&owner)?;
        let catalog = verify_published_catalog(
            self.catalog_public_key_hex.as_deref(),
            &req.catalog_json,
            &req.signature_hex,
        )?;

        sqlx::query(
            "INSERT INTO llm_model_catalogs (generation, catalog_json, signature_hex, published_by)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (generation) DO UPDATE
             SET catalog_json = EXCLUDED.catalog_json,
                 signature_hex = EXCLUDED.signature_hex,
                 published_by = EXCLUDED.published_by,
                 published_at = NOW()",
        )
        .bind(catalog.generation as i64)
        .bind(&req.catalog_json)
        .bind(&req.signature_hex)
        .bind(&owner)
        .execute(&self.db_pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        // The tracker follows the latest generation, which is not always the one just posted.
        self.load_latest_catalog().await?;

        Ok(Response::new(PublishModelCatalogResponse {
            success: true,
            status_message: "catalog published".into(),
            generation: catalog.generation,
            model_count: catalog.models.len() as u32,
        }))
    }

    async fn get_model_catalog(
        &self,
        request: Request<GetModelCatalogRequest>,
    ) -> Result<Response<GetModelCatalogResponse>, Status> {
        let req = request.into_inner();
        let _owner = self.authenticate_user(&req.token).await?;
        match self.load_latest_catalog().await? {
            Some((generation, bytes, sig, _)) => Ok(Response::new(GetModelCatalogResponse {
                success: true,
                status_message: "ok".into(),
                generation,
                catalog_json: bytes,
                signature_hex: sig,
            })),
            None => Ok(Response::new(GetModelCatalogResponse {
                success: false,
                status_message: "no catalog published".into(),
                generation: 0,
                catalog_json: Vec::new(),
                signature_hex: String::new(),
            })),
        }
    }

    async fn list_online_models(
        &self,
        request: Request<ListOnlineModelsRequest>,
    ) -> Result<Response<ListOnlineModelsResponse>, Status> {
        let req = request.into_inner();
        let owner = self.authenticate_user(&req.token).await?;
        let Some((_, _, _, catalog)) = self.load_latest_catalog().await? else {
            return Ok(Response::new(ListOnlineModelsResponse {
                success: true,
                status_message: "no models published".into(),
                models: Vec::new(),
            }));
        };

        let mut models = Vec::with_capacity(catalog.models.len());
        for entry in &catalog.models {
            // A Worker counts only when routing would use it: a fresh report of the model, not paused, with a
            // reputation above zero, and seeding the file on the swarm.
            let candidates = self.load_candidates_for_model(entry).await?;
            let mut eligible: Vec<&WorkerModelCandidate> = candidates
                .iter()
                .filter(|candidate| {
                    candidate.seeding_eligible
                        && !candidate.paused
                        && candidate.reputation_weight > 0.0
                })
                .collect();
            if req.own_devices_only {
                eligible.retain(|candidate| candidate.owner.eq_ignore_ascii_case(&owner));
            }
            let single_count = u32::try_from(eligible.len()).unwrap_or(u32::MAX);
            let mut available_hardware: Vec<String> = eligible
                .iter()
                .map(|candidate| candidate.hardware_type.clone())
                .collect();
            available_hardware.sort();
            available_hardware.dedup();
            // Shared layers serve only their own account, so another caller does not see them.
            let shared = llm_layers::ready(&self.db_pool, &owner, &entry.model_id)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
            let (shared_complete, layer_replicas) = llm_layers::coverage(&shared);
            let shared_output = shared
                .iter()
                .filter(|_| shared_complete)
                .map(|worker| worker.context_size.saturating_sub(1))
                .max();
            let max_output_tokens = eligible
                .iter()
                .map(|candidate| candidate.max_output_tokens)
                .chain(shared_output)
                .max()
                .unwrap_or(0);

            models.push(OnlineModelInfo {
                model_id: entry.model_id.clone(),
                display_name: entry.display_name.clone(),
                quantization: entry.quantization.clone(),
                context_length: entry.context_length,
                input_cpt_per_million: entry.prices.input_cpt_per_million_tokens,
                output_cpt_per_million: entry.prices.output_cpt_per_million_tokens,
                online_single_workers: single_count,
                distributed_layer_replicas: layer_replicas,
                distributed_complete: single_count > 0 || shared_complete,
                available_hardware,
                available_formats: vec![entry.artifact_format.as_str().to_owned()],
                max_output_tokens,
                artifact_format: entry.artifact_format.as_str().to_owned(),
            });
        }

        Ok(Response::new(ListOnlineModelsResponse {
            success: true,
            status_message: "ok".into(),
            models,
        }))
    }

    async fn report_worker_model_status(
        &self,
        request: Request<ReportWorkerModelStatusRequest>,
    ) -> Result<Response<ReportWorkerModelStatusResponse>, Status> {
        let req = request.into_inner();
        let (owner, _worker) = self
            .authenticate_enrolled_worker(&req.token, &req.worker_id)
            .await?;
        if req.backend_id.len() > 64 || req.quantization.len() > 16 {
            return Err(Status::invalid_argument(
                "backend_id is at most 64 characters and quantization at most 16",
            ));
        }
        // What a Worker says about its own seeding, round trip, and token rate is not stored for routing: Nodepool
        // measures the round trip and token rate, and the swarm tracker decides seeding. The model's backend,
        // quantization, output limit, and window are stored as reported.
        sqlx::query(
            "INSERT INTO llm_worker_models (
                worker_id, owner, model_id, state,
                start_layer, end_layer, total_layers, rtt_ms, tokens_per_sec,
                hardware_type, trust_tier, lan_endpoint, artifact_format, max_concurrent,
                backend_id, quantization, max_output_tokens, context_size, accepts_public, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, NOW())
             ON CONFLICT (worker_id, model_id) DO UPDATE SET
                state = EXCLUDED.state,
                start_layer = EXCLUDED.start_layer,
                end_layer = EXCLUDED.end_layer,
                total_layers = EXCLUDED.total_layers,
                rtt_ms = EXCLUDED.rtt_ms,
                tokens_per_sec = EXCLUDED.tokens_per_sec,
                hardware_type = EXCLUDED.hardware_type,
                trust_tier = EXCLUDED.trust_tier,
                lan_endpoint = EXCLUDED.lan_endpoint,
                artifact_format = EXCLUDED.artifact_format,
                max_concurrent = EXCLUDED.max_concurrent,
                backend_id = EXCLUDED.backend_id,
                quantization = EXCLUDED.quantization,
                max_output_tokens = EXCLUDED.max_output_tokens,
                context_size = EXCLUDED.context_size,
                accepts_public = EXCLUDED.accepts_public,
                updated_at = NOW()",
        )
        .bind(&req.worker_id)
        .bind(&owner)
        .bind(&req.model_id)
        .bind(&req.state)
        .bind(req.start_layer as i32)
        .bind(req.end_layer as i32)
        .bind(req.total_layers as i32)
        .bind(req.rtt_ms.max(0.1))
        .bind(req.tokens_per_sec.max(0.1))
        .bind(if req.hardware_type.is_empty() {
            "cpu"
        } else {
            &req.hardware_type
        })
        .bind(TrustTier::parse_str(&req.trust_tier).as_str())
        .bind(&req.lan_endpoint)
        .bind(if req.artifact_format.is_empty() {
            "gguf"
        } else {
            &req.artifact_format
        })
        .bind(i32::try_from(req.max_concurrent.max(1)).unwrap_or(i32::MAX))
        .bind(&req.backend_id)
        .bind(&req.quantization)
        .bind(i32::try_from(req.max_output_tokens).unwrap_or(i32::MAX))
        .bind(i32::try_from(req.context_size).unwrap_or(i32::MAX))
        .bind(req.accepts_public_requests)
        .execute(&self.db_pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(ReportWorkerModelStatusResponse {
            success: true,
            status_message: "model status recorded".into(),
            recent_demand: sqlx::query_as::<_, (String, i64)>(
                "SELECT model_id, COUNT(*) FROM llm_inference_requests
                 WHERE status = 'settled' AND created_at > NOW() - INTERVAL '7 days'
                 GROUP BY model_id",
            )
            .fetch_all(&self.db_pool)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .into_iter()
            .map(|(model, count)| (model, u32::try_from(count).unwrap_or(u32::MAX)))
            .collect(),
        }))
    }

    async fn sync_llm_layers(
        &self,
        request: Request<SyncLlmLayersRequest>,
    ) -> Result<Response<SyncLlmLayersResponse>, Status> {
        let req = request.into_inner();
        let (owner, worker) = self
            .authenticate_enrolled_worker(&req.token, &req.worker_id)
            .await?;
        let database = |e: sqlx::Error| Status::internal(e.to_string());
        if req.model_id.is_empty() {
            llm_layers::forget(&self.db_pool, &req.worker_id)
                .await
                .map_err(database)?;
            return Ok(Response::new(SyncLlmLayersResponse {
                success: true,
                ..Default::default()
            }));
        }
        let (_, _, _, catalog) = self
            .load_latest_catalog()
            .await?
            .ok_or_else(|| Status::failed_precondition("no model catalog published"))?;
        catalog
            .model(&req.model_id)
            .map_err(|e| Status::not_found(e.to_string()))?;
        let layout = req
            .layout
            .filter(llm_layers::layout_is_sane)
            .ok_or_else(|| Status::invalid_argument("the layer sizes make no sense"))?;
        // Other Workers will connect to this address, so it must be the machine Nodepool knows as this Worker.
        if !same_host(&req.endpoint, &worker.ip) {
            return Err(Status::invalid_argument(
                "the layer endpoint is not at this Worker's registered address",
            ));
        }
        self.state
            .node_manager
            .worker_address_policy()
            .check(&req.endpoint)
            .map_err(Status::invalid_argument)?;
        let response = llm_layers::sync(
            &self.db_pool,
            &LayerReport {
                worker_id: &req.worker_id,
                owner: &owner,
                model_id: &req.model_id,
                layout,
                free_bytes: req.free_bytes,
                endpoint: &req.endpoint,
                max_concurrent: req.max_concurrent,
                ready: req.ready_start_layer..req.ready_end_layer,
                ready_context: req.ready_context_size,
            },
        )
        .await
        .map_err(database)?;
        Ok(Response::new(response))
    }

    async fn llm_infer(
        &self,
        request: Request<LlmInferRequest>,
    ) -> Result<Response<LlmInferResponse>, Status> {
        let req = request.into_inner();
        let owner = self.authenticate_user(&req.token).await?;
        let (model, criteria, request_id, max_tokens) = self.plan_request(&owner, &req).await?;
        let mut tried: Vec<String> = Vec::new();
        let mut last_error: Option<Status> = None;
        for attempt in 0..MAX_DISPATCH_ATTEMPTS {
            let (target, _slot) = match self.acquire_target(&model, &criteria, &tried).await {
                Ok(taken) => taken,
                Err(status) => return Err(last_error.unwrap_or(status)),
            };
            tried.push(target.candidate.worker_id.clone());
            let attempt_id = attempt_request_id(&request_id, attempt);
            let tier = effective_tier(&owner, &target);
            // The Worker enforces its own output limit, so the reservation and the call use the smaller of the two.
            let attempt_max = target_output_limit(max_tokens, target.candidate.max_output_tokens);
            let admitted = admit_llm_request_tx(
                &self.db_pool,
                &attempt_id,
                &owner,
                &model,
                attempt_max,
                &target.candidate.worker_id,
                &target.candidate.owner,
                &criteria.route_mode,
                tier,
                target.execution_mode(),
            )
            .await
            .map_err(|e| admission_status(&e))?;
            let started = Instant::now();
            match self
                .dispatch_to_worker(
                    &owner,
                    &target,
                    &request_id,
                    &model.model_id,
                    &req,
                    attempt_max,
                )
                .await
            {
                Ok(reply) if reply.success => {
                    self.record_completion(
                        &target.candidate,
                        reply.completion_tokens,
                        started.elapsed(),
                    );
                    if self.checks_answer(tier) {
                        self.check_later(
                            &attempt_id,
                            &target.candidate,
                            &req,
                            reply.content.clone(),
                            reply.completion_tokens,
                        );
                    }
                    settle_delivered_request(
                        &self.db_pool,
                        &attempt_id,
                        capped_count(
                            u64::from(reply.prompt_tokens),
                            prompt_token_bound(&req),
                            admitted.reserved_input_tokens,
                        ),
                        capped_count(
                            u64::from(reply.completion_tokens),
                            reply.content.len() as u64 + SPECIAL_TOKENS,
                            admitted.reserved_output_tokens,
                        ),
                    )
                    .await?;
                    return Ok(Response::new(LlmInferResponse {
                        success: true,
                        status_message: "ok".into(),
                        request_id,
                        model_id: model.model_id.clone(),
                        content: reply.content,
                        finish_reason: reply.finish_reason,
                        prompt_tokens: reply.prompt_tokens,
                        completion_tokens: reply.completion_tokens,
                        charged_cpt: admitted.charged_cpt,
                        worker_id: target.candidate.worker_id.clone(),
                        worker_chain: target.chain(reply.worker_chain),
                        execution_mode: target.execution_mode().into(),
                        trust_tier: tier.as_str().into(),
                        data_privacy: tier.privacy_disclosure_header().into(),
                        lan_direct: target.lan_direct,
                        quantization: target.candidate.quantization.clone(),
                        backend_id: target.candidate.backend_id.clone(),
                        max_output_tokens: attempt_max,
                    }));
                }
                Ok(reply) => {
                    refund_failed_request(&self.db_pool, &attempt_id, "worker_refused").await;
                    self.record_drop(&target.candidate.worker_id);
                    last_error = Some(Status::unavailable(format!(
                        "worker refused the request: {}",
                        reply.status_message
                    )));
                }
                Err(status) => {
                    refund_failed_request(&self.db_pool, &attempt_id, "worker_failed").await;
                    if refused_by_smaller_window(
                        &status,
                        target.candidate.context_size,
                        model.context_length,
                    ) {
                        last_error = Some(status);
                        continue;
                    }
                    if !worker_unable_to_serve(&status) {
                        return Err(status);
                    }
                    self.record_drop(&target.candidate.worker_id);
                    last_error = Some(status);
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| Status::unavailable("no eligible worker online for model")))
    }

    async fn llm_infer_stream(
        &self,
        request: Request<LlmInferRequest>,
    ) -> Result<Response<Self::LlmInferStreamStream>, Status> {
        let req = request.into_inner();
        let owner = self.authenticate_user(&req.token).await?;
        let (model, criteria, request_id, max_tokens) = self.plan_request(&owner, &req).await?;
        // The first worker is chosen and its slot taken before the stream opens, so "no worker"
        // and "busy" stay plain errors.
        let first = self.acquire_target(&model, &criteria, &[]).await?;
        let (tx, rx) = mpsc::channel(64);
        let service = self.clone();
        tokio::spawn(async move {
            service
                .stream_attempts(
                    owner, criteria, model, req, request_id, max_tokens, first, tx,
                )
                .await;
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn list_account_devices(
        &self,
        request: Request<ListAccountDevicesRequest>,
    ) -> Result<Response<ListAccountDevicesResponse>, Status> {
        let req = request.into_inner();
        let owner = self.authenticate_user(&req.token).await?;
        let rows = sqlx::query(
            "SELECT worker_id, owner, alias, tags_json, device_role, trust_tier,
                    overflow_policy, lan_endpoint, paused
             FROM worker_device_metadata
             WHERE owner = $1
             ORDER BY worker_id ASC",
        )
        .bind(&owner)
        .fetch_all(&self.db_pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;

        let mut devices = Vec::with_capacity(rows.len());
        for row in rows {
            let worker_id: String = row.get("worker_id");
            let tags_json: String = row.get("tags_json");
            let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
            let loaded_models: Vec<String> = sqlx::query_scalar(
                "SELECT model_id FROM llm_worker_models WHERE worker_id = $1 AND state = 'loaded'",
            )
            .bind(&worker_id)
            .fetch_all(&self.db_pool)
            .await
            .unwrap_or_default();
            let paused: bool = row.get("paused");
            devices.push(AccountDeviceView {
                worker_id,
                owner: row.get("owner"),
                alias: row.get("alias"),
                tags,
                role: row.get("device_role"),
                status: if paused {
                    "paused".into()
                } else {
                    "online".into()
                },
                trust_tier: row.get("trust_tier"),
                overflow_policy: row.get("overflow_policy"),
                lan_endpoint: row.get("lan_endpoint"),
                paused,
                hardware_type: "gpu".into(),
                loaded_models,
            });
        }

        Ok(Response::new(ListAccountDevicesResponse {
            success: true,
            status_message: "ok".into(),
            devices,
        }))
    }

    async fn update_device_metadata(
        &self,
        request: Request<UpdateDeviceMetadataRequest>,
    ) -> Result<Response<UpdateDeviceMetadataResponse>, Status> {
        let req = request.into_inner();
        let owner = self.authenticate_user(&req.token).await?;
        if req.worker_id.trim().is_empty() {
            return Err(Status::invalid_argument("worker_id is required"));
        }

        if req.remove_device {
            sqlx::query("DELETE FROM worker_device_metadata WHERE worker_id = $1 AND owner = $2")
                .bind(&req.worker_id)
                .bind(&owner)
                .execute(&self.db_pool)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
            return Ok(Response::new(UpdateDeviceMetadataResponse {
                success: true,
                status_message: "device removed".into(),
                device: None,
            }));
        }

        let tags_json = serde_json::to_string(&req.tags)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let trust_tier = TrustTier::parse_str(&req.trust_tier).as_str();
        let overflow_policy = OverflowPolicy::parse_str(&req.overflow_policy).as_str();
        let role = if req.role.trim().is_empty() {
            "worker"
        } else {
            req.role.trim()
        };

        sqlx::query(
            "INSERT INTO worker_device_metadata (
                worker_id, owner, alias, tags_json, device_role,
                trust_tier, overflow_policy, lan_endpoint, paused, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW())
             ON CONFLICT (worker_id) DO UPDATE SET
                alias = EXCLUDED.alias,
                tags_json = EXCLUDED.tags_json,
                device_role = EXCLUDED.device_role,
                trust_tier = EXCLUDED.trust_tier,
                overflow_policy = EXCLUDED.overflow_policy,
                lan_endpoint = EXCLUDED.lan_endpoint,
                paused = EXCLUDED.paused,
                updated_at = NOW()
             WHERE worker_device_metadata.owner = $2",
        )
        .bind(&req.worker_id)
        .bind(&owner)
        .bind(&req.alias)
        .bind(&tags_json)
        .bind(role)
        .bind(trust_tier)
        .bind(overflow_policy)
        .bind(&req.lan_endpoint)
        .bind(req.paused)
        .execute(&self.db_pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(UpdateDeviceMetadataResponse {
            success: true,
            status_message: "device metadata updated".into(),
            device: Some(AccountDeviceView {
                worker_id: req.worker_id,
                owner,
                alias: req.alias,
                tags: req.tags,
                role: role.to_owned(),
                status: if req.paused {
                    "paused".into()
                } else {
                    "online".into()
                },
                trust_tier: trust_tier.to_owned(),
                overflow_policy: overflow_policy.to_owned(),
                lan_endpoint: req.lan_endpoint,
                paused: req.paused,
                hardware_type: "gpu".into(),
                loaded_models: Vec::new(),
            }),
        }))
    }

    async fn get_public_network_status(
        &self,
        _request: Request<GetPublicNetworkStatusRequest>,
    ) -> Result<Response<GetPublicNetworkStatusResponse>, Status> {
        let rows = sqlx::query(
            "SELECT model_id, trust_tier, rtt_ms
             FROM llm_worker_models
             WHERE state = 'loaded'",
        )
        .fetch_all(&self.db_pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;

        let mut total = 0u32;
        let mut private_count = 0u32;
        let mut public_count = 0u32;
        let mut rtt_sum = 0.0_f64;
        let mut by_model: HashMap<String, (u32, f64)> = HashMap::new();

        for r in rows {
            total += 1;
            let tier: String = r.get("trust_tier");
            let rtt: f64 = r.get("rtt_ms");
            rtt_sum += rtt;
            if TrustTier::parse_str(&tier) == TrustTier::Tier0Private {
                private_count += 1;
            } else {
                public_count += 1;
            }
            let mid: String = r.get("model_id");
            let entry = by_model.entry(mid).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += rtt;
        }

        let avg_latency_ms = if total == 0 {
            0.0
        } else {
            rtt_sum / f64::from(total)
        };

        let models: Vec<PublicModelStatus> = by_model
            .into_iter()
            .map(|(model_id, (count, sum_rtt))| PublicModelStatus {
                display_name: model_id.clone(),
                model_id,
                online_workers: count,
                min_layer_replicas: count,
                layer_coverage_complete: count > 0,
                avg_ttft_ms: if count > 0 {
                    sum_rtt / f64::from(count)
                } else {
                    0.0
                },
            })
            .collect();

        Ok(Response::new(GetPublicNetworkStatusResponse {
            success: true,
            total_online_devices: total,
            private_pool_devices: private_count,
            public_pool_devices: public_count,
            avg_latency_ms,
            success_rate: 1.0,
            models,
            updated_at: chrono::Utc::now().to_rfc3339(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(
        id: &str,
        owner: &str,
        hw: &str,
        tier: TrustTier,
        lan: &str,
        rtt: f64,
        tags: &[&str],
    ) -> WorkerModelCandidate {
        WorkerModelCandidate {
            worker_id: id.into(),
            owner: owner.into(),
            model_id: "qwen2.5-7b-q4".into(),
            state: "loaded".into(),
            seeding_eligible: true,
            hardware_type: hw.into(),
            trust_tier: tier,
            tags: tags.iter().map(|s| (*s).to_owned()).collect(),
            lan_endpoint: lan.into(),
            rtt_ms: rtt,
            active_load: 0.1,
            max_concurrent: 1,
            tokens_per_sec: 40.0,
            cost_cpt_per_million: 50,
            reputation_weight: 0.95,
            upload_share: 0.0,
            paused: false,
            backend_id: "llamacpp-cpu".into(),
            quantization: "Q4_K_M".into(),
            max_output_tokens: 4096,
            context_size: 8192,
            accepts_public: true,
        }
    }

    #[test]
    fn other_accounts_reach_only_workers_that_share_publicly() {
        let mut private = candidate(
            "w-private",
            "owner-b",
            "cpu",
            TrustTier::Tier1Public,
            "",
            10.0,
            &[],
        );
        private.accepts_public = false;
        let criteria = |requester: &str| RoutingCriteria {
            requester_owner: requester.into(),
            route_mode: "auto".into(),
            ..Default::default()
        };
        let candidates = [private];
        assert!(rank_inference_candidates(&candidates, &criteria("owner-a")).is_empty());
        assert_eq!(
            rank_inference_candidates(&candidates, &criteria("owner-b")).len(),
            1
        );
    }

    #[test]
    fn hybrid_overflow_prefers_lan_direct_then_own_wan_then_public_and_strict_private_isolates() {
        let pool = vec![
            candidate(
                "pub-fast",
                "bob",
                "gpu",
                TrustTier::Tier1Public,
                "",
                5.0,
                &[],
            ),
            candidate(
                "my-home-lan",
                "alice",
                "gpu",
                TrustTier::Tier0Private,
                "192.168.1.20:50053",
                12.0,
                &["desk"],
            ),
            candidate(
                "my-office-wan",
                "alice",
                "gpu",
                TrustTier::Tier0Private,
                "10.8.0.5:50053",
                8.0,
                &["office"],
            ),
        ];

        // Hybrid overflow with LAN subnet puts LAN-direct own device first, own WAN second, public third.
        let ranked = rank_inference_candidates(
            &pool,
            &RoutingCriteria {
                requester_owner: "alice".into(),
                requester_lan_subnet: Some("192.168.1.99:0".into()),
                overflow_policy: OverflowPolicy::PreferPrivateThenPublic,
                ..Default::default()
            },
        );
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].0.worker_id, "my-home-lan");
        assert!(ranked[0].1, "LAN direct flag must be true");
        assert_eq!(ranked[1].0.worker_id, "my-office-wan");
        assert!(!ranked[1].1);
        assert_eq!(ranked[2].0.worker_id, "pub-fast");

        // StrictPrivate (Tier 0) excludes bob's public worker completely!
        let strict = rank_inference_candidates(
            &pool,
            &RoutingCriteria {
                requester_owner: "alice".into(),
                overflow_policy: OverflowPolicy::StrictPrivate,
                ..Default::default()
            },
        );
        assert_eq!(strict.len(), 2);
        assert!(strict.iter().all(|(c, _)| c.owner == "alice"));

        // Manual device tag & hardware filter
        let tagged = rank_inference_candidates(
            &pool,
            &RoutingCriteria {
                requester_owner: "alice".into(),
                device_tag: Some("desk".into()),
                hardware_type: Some("gpu".into()),
                ..Default::default()
            },
        );
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].0.worker_id, "my-home-lan");
    }

    #[test]
    fn multi_target_workers_act_as_candidate_whitelist_and_single_target_still_works() {
        let pool = vec![
            candidate(
                "pub-fast",
                "bob",
                "gpu",
                TrustTier::Tier1Public,
                "203.0.113.10:50053",
                5.0,
                &[],
            ),
            candidate(
                "my-home-lan",
                "alice",
                "gpu",
                TrustTier::Tier0Private,
                "192.168.1.20:50053",
                12.0,
                &["desk"],
            ),
            candidate(
                "my-office-wan",
                "alice",
                "gpu",
                TrustTier::Tier0Private,
                "10.8.0.5:50053",
                8.0,
                &["office"],
            ),
        ];

        // Multi-target list acts as whitelist (order in list does not override preference ranking).
        let multi_criteria = routing_criteria(
            "alice",
            LlmRoutingOptions {
                target_worker_ids: vec!["pub-fast".into(), "my-office-wan".into()],
                ..Default::default()
            },
        );
        let multi = rank_inference_candidates(&pool, &multi_criteria);
        let multi_ids: Vec<&str> = multi.iter().map(|(c, _)| c.worker_id.as_str()).collect();
        assert_eq!(multi_ids, vec!["my-office-wan", "pub-fast"]);

        // Single target_worker_id behavior remains intact.
        let single_criteria = routing_criteria(
            "alice",
            LlmRoutingOptions {
                target_worker_id: "my-home-lan".into(),
                ..Default::default()
            },
        );
        let single = rank_inference_candidates(&pool, &single_criteria);
        let single_ids: Vec<&str> = single.iter().map(|(c, _)| c.worker_id.as_str()).collect();
        assert_eq!(single_ids, vec!["my-home-lan"]);

        // Combining target_worker_id and target_worker_ids yields their union whitelist.
        let merged_criteria = routing_criteria(
            "alice",
            LlmRoutingOptions {
                target_worker_id: "my-home-lan".into(),
                target_worker_ids: vec!["pub-fast".into()],
                ..Default::default()
            },
        );
        let merged = rank_inference_candidates(&pool, &merged_criteria);
        let merged_ids: Vec<&str> = merged.iter().map(|(c, _)| c.worker_id.as_str()).collect();
        assert_eq!(merged_ids, vec!["my-home-lan", "pub-fast"]);
    }

    #[test]
    fn an_answer_goes_on_elsewhere_only_when_every_shown_token_is_known() {
        let chunk = |text: &str, tokens: &[i32]| WorkerLlmInferChunk {
            delta_content: text.into(),
            tokens: tokens.to_vec(),
            ..Default::default()
        };
        let limit = |token_limit| Delivered {
            token_limit,
            ..Default::default()
        };
        let mut sent = limit(4);
        assert!(!sent.resumable(), "nothing was generated yet");
        // A token whose text is still held back counts too.
        for (text, token) in [("a", 1), ("", 2), ("bc", 3)] {
            sent.note(&chunk(text, &[token]));
        }
        assert_eq!(sent.tokens, [1, 2, 3]);
        assert!(sent.resumable());
        sent.note(&chunk("d", &[4]));
        assert!(!sent.resumable(), "only the end is missing");

        let mut unnamed = limit(4);
        unnamed.note(&chunk("a", &[1]));
        unnamed.note(&chunk("b", &[]));
        assert!(!unnamed.resumable());
        let mut flooded = limit(4);
        flooded.note(&chunk("a", &[1; 5]));
        assert!(!flooded.resumable() && flooded.tokens.is_empty());
    }

    /// Answers one piece, then stays silent with the stream open.
    struct SilentWorker;

    #[tonic::async_trait]
    impl hivemind_proto::worker_llm_service_server::WorkerLlmService for SilentWorker {
        type InferStreamStream =
            tokio_stream::wrappers::ReceiverStream<Result<WorkerLlmInferChunk, Status>>;

        async fn infer(
            &self,
            _: Request<WorkerLlmInferRequest>,
        ) -> Result<Response<WorkerLlmInferResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn infer_stream(
            &self,
            _: Request<WorkerLlmInferRequest>,
        ) -> Result<Response<Self::InferStreamStream>, Status> {
            let (tx, rx) = mpsc::channel(2);
            tokio::spawn(async move {
                let first = WorkerLlmInferChunk {
                    delta_content: "a".into(),
                    ..Default::default()
                };
                let _ = tx.send(Ok(first)).await;
                tx.closed().await;
            });
            Ok(Response::new(tokio_stream::wrappers::ReceiverStream::new(
                rx,
            )))
        }

        async fn score(
            &self,
            _: Request<hivemind_proto::WorkerLlmScoreRequest>,
        ) -> Result<Response<hivemind_proto::WorkerLlmScoreResponse>, Status> {
            Err(Status::unimplemented("not used"))
        }
    }

    #[tokio::test]
    async fn a_worker_that_vanishes_without_closing_its_connection_is_noticed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let worker = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(
                    hivemind_proto::worker_llm_service_server::WorkerLlmServiceServer::new(
                        SilentWorker,
                    ),
                )
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        // The network between them: once cut it carries nothing, and tells neither side.
        let (cut, is_cut) = tokio::sync::watch::channel(false);
        let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = front.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut near, _) = front.accept().await.unwrap();
            let mut far = tokio::net::TcpStream::connect(worker).await.unwrap();
            let mut is_cut = is_cut;
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut near, &mut far) => return,
                _ = is_cut.changed() => {}
            }
            // Both sockets stay open.
            std::future::pending::<()>().await;
        });

        // As in open_worker_stream, only the stream outlives the call.
        let mut stream = {
            let channel = connect_worker(&address).await.unwrap();
            WorkerLlmServiceClient::new(channel)
                .infer_stream(WorkerLlmInferRequest::default())
                .await
                .unwrap()
                .into_inner()
        };
        assert_eq!(stream.message().await.unwrap().unwrap().delta_content, "a");
        // A silent Worker that is still there is left alone.
        let patience = WORKER_KEEP_ALIVE * 2 + Duration::from_secs(5);
        assert!(tokio::time::timeout(patience, stream.message())
            .await
            .is_err());
        cut.send(true).unwrap();
        let end = tokio::time::timeout(patience, stream.message())
            .await
            .expect("the lost Worker is noticed");
        assert!(end.is_err());
    }

    #[test]
    fn layers_are_shared_only_with_workers_the_caller_allows() {
        let worker = ReadyLayers {
            worker_id: "w1".into(),
            endpoint: "100.64.0.9:50055".into(),
            layers: 0..4,
            total: 8,
            context_size: 4096,
            sequences: 1,
            tags: vec!["office".into()],
        };
        let allowed = |change: fn(&mut RoutingCriteria)| {
            let mut criteria = RoutingCriteria::default();
            change(&mut criteria);
            shares_allowed(&worker, &criteria)
        };
        assert!(allowed(|_| {}));
        assert!(allowed(|c| c.device_tag = Some("Office".into())));
        assert!(!allowed(|c| c.device_tag = Some("home".into())));
        assert!(!allowed(|c| c.target_worker_ids = vec!["w2".into()]));
        assert!(!allowed(|c| c.hardware_type = Some("gpu".into())));
        assert!(!allowed(
            |c| c.requested_trust_tier = Some(TrustTier::Tier2ConfidentialTee)
        ));
    }

    #[test]
    fn uploading_to_others_decides_only_between_similar_workers() {
        let criteria = routing_criteria("user", LlmRoutingOptions::default());
        let first = |a: &WorkerModelCandidate, b: &WorkerModelCandidate| {
            let ranked = rank_inference_candidates(&[a.clone(), b.clone()], &criteria);
            ranked[0].0.worker_id.clone()
        };
        let plain = candidate(
            "plain",
            "alice",
            "cpu",
            TrustTier::Tier1Public,
            "",
            10.0,
            &[],
        );
        let mut uploader = plain.clone();
        uploader.worker_id = "uploader".into();
        uploader.upload_share = 1.0;
        assert_eq!(first(&plain, &uploader), "uploader");
        uploader.rtt_ms = plain.rtt_ms + 30.0;
        assert_eq!(first(&plain, &uploader), "plain");
    }

    #[test]
    fn a_layer_endpoint_must_be_on_the_registered_machine() {
        assert!(same_host("100.64.0.9:50055", "100.64.0.9:50053"));
        assert!(same_host("100.64.0.9:50055", "http://100.64.0.9:50053"));
        assert!(!same_host("100.64.0.8:50055", "100.64.0.9:50053"));
        assert!(!same_host("100.64.0.9:0", "100.64.0.9:50053"));
        assert!(!same_host("100.64.0.9:50055:x", "100.64.0.9:50053"));
        assert!(!same_host("evil.example:50055", "evil.example:50053"));
    }

    #[test]
    fn worker_call_forwards_top_p_and_stop_to_worker() {
        let req = LlmInferRequest {
            token: "user-jwt".into(),
            request_id: "req-42".into(),
            model_id: "smollm2".into(),
            messages: Vec::new(),
            prompt: "Hello".into(),
            max_tokens: 64,
            temperature: 0.7,
            top_p: 0.85,
            stop: vec!["END".into(), "\n\n".into()],
            stream: false,
            routing: None,
        };
        let call = worker_call("exec-jwt".into(), "req-42", "smollm2", &req, 64, Vec::new());
        assert!((call.top_p - 0.85).abs() < 1e-6);
        assert_eq!(call.stop, vec!["END".to_owned(), "\n\n".to_owned()]);
    }

    #[tokio::test]
    async fn pre_first_token_failover_skips_dead_worker_and_succeeds_on_next() {
        let candidates = vec![
            (
                candidate(
                    "w-dead",
                    "alice",
                    "gpu",
                    TrustTier::Tier0Private,
                    "",
                    2.0,
                    &[],
                ),
                true,
            ),
            (
                candidate(
                    "w-healthy",
                    "bob",
                    "gpu",
                    TrustTier::Tier1Public,
                    "",
                    15.0,
                    &[],
                ),
                false,
            ),
        ];

        let (winner, _, reply, failures) =
            execute_with_pre_first_token_failover(&candidates, |cand, _| async move {
                if cand.worker_id == "w-dead" {
                    Err("connection refused".into())
                } else {
                    Ok("hello world".to_owned())
                }
            })
            .await
            .expect("failover should succeed on second candidate");

        assert_eq!(winner.worker_id, "w-healthy");
        assert_eq!(reply, "hello world");
        assert_eq!(failures, 1);
    }

    #[tokio::test]
    async fn postgres_atomic_llm_billing_admission_settlement_and_race_safety() {
        let config = hivemind_config::HivemindConfig::for_test();
        let Ok(fixture) = hivemind_database::postgres::create_isolated_test_pool_with_config(
            &config,
            "llm_billing_race",
        )
        .await
        else {
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .expect("run migrations");

        // Seed alice (balance 500 CPT) and worker owner bob (balance 100 CPT).
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'h', $2) ON CONFLICT (username) DO UPDATE SET balance = EXCLUDED.balance")
            .bind("pg_llm_alice")
            .bind(500i64)
            .execute(&pool)
            .await
            .expect("seed alice");
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'h', $2) ON CONFLICT (username) DO UPDATE SET balance = EXCLUDED.balance")
            .bind("pg_llm_bob")
            .bind(100i64)
            .execute(&pool)
            .await
            .expect("seed bob");
        sqlx::query("DELETE FROM llm_inference_requests WHERE owner = 'pg_llm_alice'")
            .execute(&pool)
            .await
            .expect("clean requests");
        sqlx::query("DELETE FROM llm_block_quotas WHERE owner = 'pg_llm_alice'")
            .execute(&pool)
            .await
            .expect("clean quotas");

        let model = ModelEntry {
            artifact_format: hivemind_model_catalog::ArtifactFormat::Gguf,
            model_id: "qwen2.5-7b-test".to_owned(),
            family: "qwen2.5-7b-test".to_owned(),
            display_name: "Qwen 2.5 7B Test".to_owned(),
            quantization: "Q4_K_M".to_owned(),
            context_length: 8192,
            ram_bytes: 6 * 1024 * 1024 * 1024,
            gguf: hivemind_model_catalog::GgufPin {
                file_name: "qwen.gguf".to_owned(),
                size_bytes: 4_000_000_000,
                sha256: "a".repeat(64),
            },
            swarm: hivemind_model_catalog::SwarmPin {
                metainfo_sha256: "b".repeat(64),
                infohash: "c".repeat(40),
                piece_length: 262_144,
            },
            license: hivemind_model_catalog::LicensePin {
                spdx: "Apache-2.0".to_owned(),
                text_sha256: "d".repeat(64),
                text_source: "https://example.invalid/license".to_owned(),
                model_card: "https://example.invalid/card".to_owned(),
            },
            prices: hivemind_model_catalog::PricePin {
                input_cpt_per_million_tokens: 40,
                output_cpt_per_million_tokens: 60,
            },
        };

        // 1. Concurrent admissions serialize cleanly via FOR UPDATE: first buys 1M/1M blocks (100 CPT),
        //    second reuses remaining prepaid quota (0 CPT)!
        let (r1, r2) = tokio::join!(
            admit_llm_request_tx(
                &pool,
                "pg-req-1",
                "pg_llm_alice",
                &model,
                512,
                "w-bob-1",
                "pg_llm_bob",
                "auto",
                TrustTier::Tier1Public,
                "single_worker",
            ),
            admit_llm_request_tx(
                &pool,
                "pg-req-2",
                "pg_llm_alice",
                &model,
                512,
                "w-bob-1",
                "pg_llm_bob",
                "auto",
                TrustTier::Tier1Public,
                "single_worker",
            ),
        );
        let a1 = r1.expect("first concurrent admit");
        let a2 = r2.expect("second concurrent admit");
        assert_eq!(a1.charged_cpt + a2.charged_cpt, 100);

        let alice_bal: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = 'pg_llm_alice'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(alice_bal, 400);

        // 2. Normal settlement refunds unused reserved tokens and credits worker owner bob.
        let s1 = settle_llm_request_tx(&pool, "pg-req-1", 100, 50, None)
            .await
            .expect("settle req 1");
        assert_eq!(s1.status, "settled");
        assert_eq!(s1.refunded_input_tokens, a1.reserved_input_tokens - 100);
        assert_eq!(s1.refunded_output_tokens, a1.reserved_output_tokens - 50);

        // Double-settle MUST fail idempotently.
        assert!(matches!(
            settle_llm_request_tx(&pool, "pg-req-1", 100, 50, None).await,
            Err(LlmBillingError::AlreadySettled(_, _))
        ));

        let bob_bal: i64 =
            sqlx::query_scalar("SELECT balance FROM users WHERE username = 'pg_llm_bob'")
                .fetch_one(&pool)
                .await
                .unwrap();
        // 100*40 + 50*60 = 7000 micro-CPT of usage. After the 10% fee bob is owed 6300, which is
        // under one CPT: it accrues and is not paid yet.
        assert_eq!(bob_bal, 100);
        assert_eq!(s1.worker_credited_cpt, 0);
        let accrued: i64 = sqlx::query_scalar(
            "SELECT micro_cpt FROM llm_provider_accruals WHERE provider_user = 'pg_llm_bob'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(accrued, 6300);

        // Usage that crosses one CPT pays whole CPT, keeps the remainder and writes the ledger.
        let big = admit_llm_request_tx(
            &pool,
            "pg-req-big",
            "pg_llm_alice",
            &model,
            512,
            "w-bob-1",
            "pg_llm_bob",
            "auto",
            TrustTier::Tier1Public,
            "single_worker",
        )
        .await
        .expect("admit big");
        assert_eq!(big.charged_cpt, 0);
        // A later catalog price does not change what this admission pays.
        sqlx::query(
            "UPDATE llm_inference_requests SET input_cpt_per_million = 1000000 WHERE request_id = 'pg-req-big'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let paid = settle_llm_request_tx(&pool, "pg-req-big", 3, 0, None)
            .await
            .expect("settle big");
        assert_eq!(paid.worker_credited_cpt, 2); // 6300 + 2_700_000 = 2_706_300
        let (bob_bal, accrued, ledger): (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT balance FROM users WHERE username = 'pg_llm_bob'),
                    (SELECT micro_cpt FROM llm_provider_accruals WHERE provider_user = 'pg_llm_bob'),
                    (SELECT COALESCE(SUM(amount_cpt), 0)::BIGINT FROM ledger_entries
                      WHERE kind = 'llm_provider_credit' AND provider_user = 'pg_llm_bob')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((bob_bal, accrued, ledger), (102, 706_300, 2));

        // 3. 0-token failure refunds 100% of reservation!
        let s2 = settle_llm_request_tx(&pool, "pg-req-2", 0, 0, Some("worker_timeout"))
            .await
            .expect("zero-token refund settle");
        assert_eq!(s2.status, "failed_refunded");
        assert_eq!(s2.refunded_input_tokens, a2.reserved_input_tokens);
        assert_eq!(s2.refunded_output_tokens, a2.reserved_output_tokens);

        // 4. Overrun fault marks status='overrun_fault' and withholds refund.
        let a3 = admit_llm_request_tx(
            &pool,
            "pg-req-3",
            "pg_llm_alice",
            &model,
            64,
            "w-bob-1",
            "pg_llm_bob",
            "auto",
            TrustTier::Tier1Public,
            "single_worker",
        )
        .await
        .expect("admit req 3");
        let s3 =
            settle_llm_request_tx(&pool, "pg-req-3", a3.reserved_input_tokens + 10, 10, None).await;
        assert!(matches!(
            s3,
            Err(LlmBillingError::Quota(QuotaError::Overrun))
        ));
        let s3_status: String = sqlx::query_scalar(
            "SELECT status FROM llm_inference_requests WHERE request_id = 'pg-req-3'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(s3_status, "overrun_fault");

        // Verify token conservation: 1M - 100 - a3.reserved_input_tokens input remaining!
        let (in_avail, out_avail): (i64, i64) = sqlx::query_as(
            "SELECT input_available_tokens, output_available_tokens FROM llm_block_quotas WHERE owner = 'pg_llm_alice' AND model_id = 'qwen2.5-7b-test'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            in_avail as u64,
            TOKENS_PER_BLOCK - 100 - 3 - a3.reserved_input_tokens
        );
        assert_eq!(
            out_avail as u64,
            TOKENS_PER_BLOCK - 50 - a3.reserved_output_tokens
        );
    }

    #[test]
    fn an_interrupted_stream_bills_only_what_reached_the_caller() {
        // Nothing delivered: nothing billed, whatever the prompt was.
        assert_eq!(interrupted_usage(4000, 0, 8192, 512), (0, 0));
        // Three relayed pieces and a 401 byte prompt: at least 3 output and about 101 input tokens.
        assert_eq!(interrupted_usage(401, 3, 8192, 512), (101, 3));
        // Never more than was reserved.
        assert_eq!(interrupted_usage(1_000_000, 10_000, 8192, 512), (8192, 512));
    }

    #[test]
    fn a_workers_token_counts_are_capped_by_what_was_relayed() {
        assert_eq!(capped_count(50, 1000, 512), 50);
        assert_eq!(capped_count(500, 20, 512), 20);
        // More than the reservation stays as reported, so settlement still faults it.
        assert_eq!(capped_count(600, 20, 512), 600);
    }
}
