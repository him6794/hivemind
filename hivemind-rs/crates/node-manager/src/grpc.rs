#![allow(clippy::result_large_err)]

use crate::account;
use hivemind_config::{HivemindConfig, ManagedConsensusRolloutMode};
use hivemind_proto::{
    batch_runtime_service_server::BatchRuntimeService,
    general_compute_artifact_service_server::GeneralComputeArtifactService,
    master_node_service_server::MasterNodeService,
    node_manager_service_server::NodeManagerService,
    user_service_server::UserService,
    AccountRequestResponse,
    AdminAuditLogEntry,
    AdminWorkerTrustEntry,
    ApiTokenInfo,
    CacheAnomalyEntry,
    ChangePasswordRequest,
    ChangePasswordResponse,
    CheckEmailRequest,
    CheckEmailResponse,
    ClaimDailyAllowanceRequest,
    ClaimDailyAllowanceResponse,
    CleanupAdminArtifactsRequest,
    CleanupAdminArtifactsResponse,
    CompleteBatchRequest,
    CompleteBatchResponse,
    CreateApiTokenRequest,
    CreateApiTokenResponse,
    DownloadTaskArtifactRequest,
    DownloadTaskArtifactResponse,
    ExecutionObservation as ProtoExecutionObservation,
    ExecutionPackage,
    GeneralComputeArtifactChunkUpload,
    GeneralComputeArtifactChunkUploadResponse,
    GetAccountRequest,
    GetAccountResponse,
    GetAdminArtifactOverviewRequest,
    GetAdminArtifactOverviewResponse,
    // Admin RPC types
    GetAdminBillingOverviewRequest,
    GetAdminBillingOverviewResponse,
    GetAdminSchedulingCacheAlertRequest,
    GetAdminSchedulingCacheAlertResponse,
    GetAdminSchedulingCacheMetricsRequest,
    GetAdminSchedulingCacheMetricsResponse,
    GetAllUserTasksRequest,
    GetAllUserTasksResponse,
    GetBalanceRequest,
    GetBalanceResponse,
    GetProviderEarningsRequest,
    GetProviderEarningsResponse,
    GetProviderWorkerAssignmentsRequest,
    GetProviderWorkerAssignmentsResponse,
    GetProviderWorkerSettingsRequest,
    GetProviderWorkerSettingsResponse,
    GetTaskResultRequest,
    GetTaskResultResponse,
    GetWorkerTrustProfileRequest,
    GetWorkerTrustProfileResponse,
    HardwareBenchmarkReport as ProtoHardwareBenchmarkReport,
    HeartbeatRequest,
    HeartbeatResponse,
    IssueEnrollmentCredentialRequest,
    IssueEnrollmentCredentialResponse,
    ListAdminAuditLogsRequest,
    ListAdminAuditLogsResponse,
    ListAdminSchedulingCacheAnomaliesRequest,
    ListAdminSchedulingCacheAnomaliesResponse,
    ListAdminWorkerTrustRequest,
    ListAdminWorkerTrustResponse,
    ListApiTokensRequest,
    ListApiTokensResponse,
    ListWorkersRequest,
    ListWorkersResponse,
    LoginRequest,
    LoginResponse,
    LogoutRequest,
    LogoutResponse,
    ManagedConsensusSummary,
    PricingBreakdown,
    ProviderEarningsEntry,
    ProviderWorkerAssignment,
    ProviderWorkerSettings,
    PullBatchRequest,
    PullBatchResponse,
    QuoteTaskRequest,
    QuoteTaskResponse,
    RedeemEnrollmentCredentialRequest,
    RedeemEnrollmentCredentialResponse,
    RefreshTokenRequest,
    RefreshTokenResponse,
    RegisterUserRequest,
    RegisterUserResponse,
    RegisterWorkerNodeRequest,
    RemoveWorkerRequest,
    RequestPasswordResetRequest,
    RequestUsernameReminderRequest,
    ResendVerificationRequest,
    ResendVerificationResponse,
    ResetPasswordRequest,
    ResetPasswordResponse,
    ResourceObservation as ProtoResourceObservation,
    ResourceSpec as ProtoResourceSpec,
    RevokeApiTokenRequest,
    RevokeApiTokenResponse,
    RunningStatusRequest,
    RunningStatusResponse,
    StatusResponse,
    StopTaskExecutionRequest,
    StopTaskRequest,
    StopTaskResponse,
    TaskInfo,
    TaskLease,
    TaskOutputUploadRequest,
    TaskOutputUploadResponse,
    TaskResultUploadRequest,
    TaskResultUploadResponse,
    TaskUsageRequest,
    TaskUsageResponse,
    TasklogRequest,
    TasklogResponse,
    TransferCptRequest,
    TransferCptResponse,
    UpdateProviderWorkerSettingsRequest,
    UpdateProviderWorkerSettingsResponse,
    UpdateWorkerTrustControlRequest,
    UpdateWorkerTrustControlResponse,
    UploadTaskRequest,
    UploadTaskResponse,
    ValidateGeneralComputeTransferLeaseRequest,
    ValidateGeneralComputeTransferLeaseResponse,
    VerifyEmailRequest,
    VerifyEmailResponse,
    WorkerCacheAffinityMetric,
    WorkerCapabilityReport,
    WorkerInfo,
    WorkerNodeServiceClient,
    WorkerTrustProfile,
};
use hivemind_task_scheduler::output_storage::{Job, OutputStorage};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tonic::{Request, Response, Status};

use general_compute_runtime::managed_gpu::{ManagedGpuResult, ManagedGpuStatus};

use crate::service::{
    dynamic_capability_observation, NodeManagerService as NmSvc, WorkerRegistration,
};
use crate::NodeManager;
use hivemind_auth::passwords::Refused;
use hivemind_auth::{enrollment, AuthManager};
use hivemind_client_core::SharedSessionRegistry;
use hivemind_models::{
    Claims, Task, TaskStatus, WorkerCapabilityReport as ModelWorkerCapabilityReport, WorkerNode,
    WORKER_CAPABILITY_REPORT_MAX_BYTES,
};
use hivemind_task_scheduler::{
    dispatcher::worker_endpoint,
    dispatcher::Dispatcher,
    task_repository::{
        managed_v1_total_budget_hold, ManagedConsensusStopTarget,
        MANAGED_CONSENSUS_POLICY_PENDING_MESSAGE,
    },
    BatchTaskReport, TaskScheduler,
};

const MAX_TASK_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_RESULT_REFERENCE_BYTES: usize = 4096;
const MAX_DOWNLOAD_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;

fn checked_consensus_u16(value: u32, field: &'static str) -> Result<u16, String> {
    u16::try_from(value).map_err(|_| format!("managed consensus {field} is out of range"))
}

fn managed_gpu_result_status_message(result: &ManagedGpuResult) -> String {
    match result.status {
        ManagedGpuStatus::Completed => "OK".into(),
        ManagedGpuStatus::Failed => format!(
            "Managed GPU task failed: {}",
            result.error_code.as_deref().unwrap_or("unknown error")
        ),
        ManagedGpuStatus::Cancelled => "Managed GPU task was cancelled".into(),
        ManagedGpuStatus::TimedOut => "Managed GPU task timed out".into(),
        ManagedGpuStatus::ResourceExhausted => "Managed GPU task exhausted its resources".into(),
        ManagedGpuStatus::BackendUnavailable => "Managed GPU backend is unavailable".into(),
    }
}

pub(crate) fn parse_worker_capability_report(
    report: Option<WorkerCapabilityReport>,
    required: bool,
) -> Result<Option<ModelWorkerCapabilityReport>, String> {
    let Some(report) = report else {
        return if required {
            Err("public dynamic admission requires a capability report".into())
        } else {
            Ok(None)
        };
    };
    let report_bytes = report
        .capabilities_json
        .len()
        .saturating_add(report.newer_capabilities_json.len())
        .saturating_add(report.readiness_reason.len());
    if report_bytes > WORKER_CAPABILITY_REPORT_MAX_BYTES {
        return Err(format!(
            "worker capability report exceeds {WORKER_CAPABILITY_REPORT_MAX_BYTES} byte limit"
        ));
    }
    let parse = |json: &str| {
        serde_json::from_str::<Vec<hivemind_models::WorkerRuntimeCapability>>(json)
            .map_err(|error| format!("worker capability list is invalid JSON: {error}"))
    };
    let mut capabilities = parse(&report.capabilities_json)?;
    if !report.newer_capabilities_json.is_empty() {
        capabilities.extend(parse(&report.newer_capabilities_json)?);
    }
    let model = ModelWorkerCapabilityReport {
        protocol_version: report.protocol_version,
        capabilities,
        ready: report.ready,
        readiness_reason: report.readiness_reason,
    };
    model.validate_public_dynamic()?;
    let canonical = model.split_capabilities_json()?;
    if canonical != (report.capabilities_json, report.newer_capabilities_json) {
        return Err("worker capability list must use canonical JSON".into());
    }
    Ok(Some(model))
}

/// Verifies a worker's hardware benchmark claim from its raw samples and
/// returns the canonical JSON to persist. Nodepool recomputes every score and
/// re-checks suite/identity/correctness here; a report is stored only after it
/// passes, so callers cannot supply a rating or a partial measurement.
/// `None` means the worker sent no report this registration, which preserves
/// any previously verified report (the upsert uses COALESCE).
pub(crate) fn verify_worker_benchmark_report(
    report: Option<ProtoHardwareBenchmarkReport>,
) -> Result<Option<String>, String> {
    let Some(report) = report else {
        return Ok(None);
    };
    let payload = hivemind_proto::validate_hardware_benchmark_envelope(&report)
        .map_err(|message| format!("invalid benchmark report envelope: {message}"))?;
    let parsed = hivemind_models::observations::HardwareBenchmarkReport::parse(payload.as_bytes())
        .map_err(|message| format!("invalid benchmark report: {message}"))?;
    serde_json::to_string(&parsed)
        .map(Some)
        .map_err(|error| format!("invalid benchmark report: {error}"))
}

/// Verifies a worker's resource observation from its envelope and returns the
/// canonical JSON to persist. The observation is a bounded, versioned,
/// presence-aware snapshot (absent gauges stay absent); Nodepool stores it only
/// after it passes the envelope and field checks, mirroring the benchmark
/// report's fail-closed path. `None` means the worker sent no observation.
pub(crate) fn verify_worker_resource_observation(
    report: Option<ProtoResourceObservation>,
) -> Result<Option<String>, String> {
    let Some(report) = report else {
        return Ok(None);
    };
    let payload = hivemind_proto::validate_resource_observation_envelope(&report)
        .map_err(|message| format!("invalid resource observation envelope: {message}"))?;
    let parsed = hivemind_models::observations::ResourceObservation::parse(payload.as_bytes())
        .map_err(|message| format!("invalid resource observation: {message}"))?;
    serde_json::to_string(&parsed)
        .map(Some)
        .map_err(|error| format!("invalid resource observation: {error}"))
}

/// Verifies a worker's per-task execution observation from its envelope and
/// returns the canonical JSON to persist. Like the resource observation it is
/// a bounded, versioned, presence-aware payload (absent gauges stay absent);
/// Nodepool stores it only after it passes the envelope and field checks, so
/// the worker cannot report an out-of-range or unmeasured-as-zero reading.
/// `None` means the worker sent no observation for this attempt.
pub(crate) fn verify_worker_execution_observation(
    report: Option<ProtoExecutionObservation>,
) -> Result<Option<String>, String> {
    let Some(report) = report else {
        return Ok(None);
    };
    let payload = hivemind_proto::validate_execution_observation_envelope(&report)
        .map_err(|message| format!("invalid execution observation envelope: {message}"))?;
    let parsed = hivemind_models::observations::ExecutionObservation::parse(payload.as_bytes())
        .map_err(|message| format!("invalid execution observation: {message}"))?;
    serde_json::to_string(&parsed)
        .map(Some)
        .map_err(|error| format!("invalid execution observation: {error}"))
}

pub struct NodepoolState {
    pub auth: AuthManager,
    pub worker_execution_private_key_pem: String,
    pub worker_execution_public_key_pem: String,
    pub managed_consensus_rollout_mode: ManagedConsensusRolloutMode,
    pub managed_consensus_replica_count: u16,
    pub managed_consensus_quorum: u16,
    pub managed_consensus_max_replicas: u16,
    pub managed_consensus_timeout_secs: u64,
    pub node_manager: Arc<NodeManager>,
    pub session_registry: SharedSessionRegistry,
    pub dispatcher: Option<Arc<Dispatcher>>,
    pub scheduler: TaskScheduler,
    pub artifact_root: PathBuf,
}

fn task_create_error_message(error: &anyhow::Error) -> String {
    if error.to_string().contains("tasks_task_id_key") {
        "task_id already exists".into()
    } else {
        error.to_string()
    }
}

pub fn artifact_root_for_config(config: &HivemindConfig) -> PathBuf {
    std::env::var("HIVEMIND_ARTIFACT_ROOT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&config.torrent.api_dir).join("artifacts"))
}

// UserService
pub struct GrpcUserService {
    state: Arc<NodepoolState>,
    account: account::AccountSettings,
    allowance: crate::allowance::AllowanceSettings,
}
impl GrpcUserService {
    pub fn new(state: Arc<NodepoolState>) -> Self {
        Self {
            state,
            account: account::AccountSettings::from_env(),
            allowance: crate::allowance::AllowanceSettings::from_env(),
        }
    }

    /// Replaces the allowance settings. Tests use this to turn the allowance on without the environment.
    pub fn with_allowance_settings(
        mut self,
        allowance: crate::allowance::AllowanceSettings,
    ) -> Self {
        self.allowance = allowance;
        self
    }

    /// Replaces the account settings. Tests use this to write mail to a temporary directory.
    pub fn with_account_settings(mut self, account: account::AccountSettings) -> Self {
        self.account = account;
        self
    }
}

const INVALID_VERIFICATION_LINK: &str = "This verification link is invalid or has expired.";

fn internal_status(error: impl std::fmt::Display) -> Status {
    Status::internal(error.to_string())
}

/// Every account-recovery reply has this shape. It never says whether an account exists.
fn account_request_response(
    success: bool,
    message: &str,
) -> Result<Response<AccountRequestResponse>, Status> {
    Ok(Response::new(AccountRequestResponse {
        success,
        status_message: message.into(),
    }))
}

impl GrpcUserService {
    /// The claims of a sign-in session. Token management needs one: an API token cannot mint or revoke
    /// tokens, so a leaked token cannot widen its own reach.
    async fn session_claims(&self, token: &str) -> Result<hivemind_models::Claims, Status> {
        if hivemind_auth::api_tokens::is_api_token(token) {
            return Err(Status::permission_denied(
                "API token management needs a sign-in session",
            ));
        }
        self.state
            .auth
            .validate_session(token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))
    }
}

fn api_token_info(record: hivemind_auth::api_tokens::ApiTokenRecord) -> ApiTokenInfo {
    ApiTokenInfo {
        token_id: record.id.to_string(),
        name: record.name,
        token_prefix: record.token_prefix,
        created_at: record.created_at.to_rfc3339(),
        expires_at: record.expires_at.to_rfc3339(),
        last_used_at: record
            .last_used_at
            .map(|at| at.to_rfc3339())
            .unwrap_or_default(),
        revoked_at: record
            .revoked_at
            .map(|at| at.to_rfc3339())
            .unwrap_or_default(),
    }
}

#[tonic::async_trait]
impl UserService for GrpcUserService {
    async fn register_user(
        &self,
        request: Request<RegisterUserRequest>,
    ) -> Result<Response<RegisterUserResponse>, Status> {
        let req = request.into_inner();
        let username = req.username.trim();
        let password = req.password;
        let rejected = |message: &str| {
            Ok::<_, Status>(Response::new(RegisterUserResponse {
                success: false,
                status_message: message.into(),
            }))
        };
        if username.len() < 3 {
            return rejected("Username must be at least 3 characters");
        }
        if is_admin(username)
            || username.eq_ignore_ascii_case(hivemind_models::SYSTEM_ACCOUNT_USERNAME)
        {
            return rejected("Username is unavailable");
        }
        let email = match account::normalize_email(&req.email) {
            Ok(email) => email,
            Err(message) => return rejected(message),
        };
        if let Err(message) = account::validate_password(&password) {
            return rejected(message);
        }

        // The account starts with no CPT. The welcome grant is paid only after the email is verified.
        let pool = &self.state.scheduler.database().pool;
        // Fast feedback before hashing; create_unverified_user repeats the check under
        // the email claim lock and releases only expired, unverified reservations.
        if account::find_registered_by_email(pool, &email)
            .await
            .map_err(internal_status)?
            .is_some()
        {
            return rejected("This email address is already in use.");
        }
        let password_hash = self
            .state
            .auth
            .passwords()
            .hash(&password)
            .await
            .map_err(internal_status)?;
        let user_id =
            match account::create_unverified_user(pool, username, &password_hash, &email).await {
                Ok(user_id) => user_id,
                Err(error) => {
                    if let Some(claim_error) = error.downcast_ref::<account::EmailClaimError>() {
                        return rejected(&claim_error.to_string());
                    }
                    let constraint = error
                        .downcast_ref::<sqlx::Error>()
                        .and_then(sqlx::Error::as_database_error)
                        .and_then(|error| error.constraint());
                    return match constraint {
                        Some("users_username_key") => rejected("Username already exists"),
                        Some("users_email_key" | "users_verified_email_key") => {
                            rejected("This email address is already in use.")
                        }
                        _ => Err(internal_status(error)),
                    };
                }
            };
        let status_message = match account::send_verification_mail(
            &self.account,
            pool,
            user_id,
            &email,
        )
        .await
        {
            Ok(()) => "Account created. Check your email to verify it.".to_string(),
            Err(error) => {
                tracing::warn!(%error, "verification email could not be sent");
                if self.account.mail_is_off() {
                    "Account created, but email verification is turned off on this server. Contact the operator to receive the welcome credit.".to_string()
                } else {
                    "Account created, but the verification email could not be sent. Sign in and use Resend verification.".to_string()
                }
            }
        };
        Ok(Response::new(RegisterUserResponse {
            success: true,
            status_message,
        }))
    }

    async fn login(
        &self,
        request: Request<LoginRequest>,
    ) -> Result<Response<LoginResponse>, Status> {
        let req = request.into_inner();
        match self
            .state
            .auth
            .authenticate(&req.username, &req.password)
            .await
        {
            Ok(Some(token)) => Ok(Response::new(LoginResponse {
                success: true,
                status_message: "OK".into(),
                token,
            })),
            Ok(None) => Ok(Response::new(LoginResponse {
                success: false,
                status_message: "Invalid credentials".into(),
                token: String::new(),
            })),
            Err(error) => Ok(Response::new(LoginResponse {
                success: false,
                status_message: match error.downcast_ref::<Refused>() {
                    Some(refused) => refused.to_string(),
                    None => {
                        tracing::error!(%error, "sign-in failed");
                        "Sign-in is not available right now. Try again later.".into()
                    }
                },
                token: String::new(),
            })),
        }
    }
    async fn issue_enrollment_credential(
        &self,
        request: Request<IssueEnrollmentCredentialRequest>,
    ) -> Result<Response<IssueEnrollmentCredentialResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let role = match enrollment::EnrollmentRole::parse(&req.role) {
            Ok(role) => role,
            Err(error) => {
                return Ok(Response::new(IssueEnrollmentCredentialResponse {
                    success: false,
                    status_message: error.to_string(),
                    credential: String::new(),
                    credential_id: String::new(),
                    owner: String::new(),
                    role: String::new(),
                    expires_at_unix: 0,
                }))
            }
        };
        let client_instance_id =
            match enrollment::validate_client_instance_id(&req.client_instance_id) {
                Ok(value) => value,
                Err(error) => {
                    return Ok(Response::new(IssueEnrollmentCredentialResponse {
                        success: false,
                        status_message: error.to_string(),
                        credential: String::new(),
                        credential_id: String::new(),
                        owner: String::new(),
                        role: String::new(),
                        expires_at_unix: 0,
                    }))
                }
            };
        let active: Option<bool> =
            sqlx::query_scalar("SELECT is_active FROM users WHERE username = $1")
                .bind(&claims.sub)
                .fetch_optional(&self.state.scheduler.database().pool)
                .await
                .map_err(|error| Status::internal(error.to_string()))?;
        if active != Some(true) {
            return Err(Status::unauthenticated("User is not active"));
        }

        let issued = enrollment::issue_credential(&claims.sub, role, &client_instance_id)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if enrollment::store_credential(&self.state.scheduler.database().pool, &issued)
            .await
            .is_err()
        {
            return Ok(Response::new(IssueEnrollmentCredentialResponse {
                success: false,
                status_message: "failed to create enrollment credential".into(),
                credential: String::new(),
                credential_id: String::new(),
                owner: String::new(),
                role: String::new(),
                expires_at_unix: 0,
            }));
        }
        Ok(Response::new(IssueEnrollmentCredentialResponse {
            success: true,
            status_message: "OK".into(),
            credential: issued.token,
            credential_id: issued.credential_id.to_string(),
            owner: issued.owner,
            role: issued.role.as_str().into(),
            expires_at_unix: issued.expires_at.timestamp(),
        }))
    }

    async fn redeem_enrollment_credential(
        &self,
        request: Request<RedeemEnrollmentCredentialRequest>,
    ) -> Result<Response<RedeemEnrollmentCredentialResponse>, Status> {
        let token = request.into_inner().credential;
        let failure = || RedeemEnrollmentCredentialResponse {
            success: false,
            status_message: "invalid, expired, or already redeemed enrollment credential".into(),
            credential_id: String::new(),
            identity_id: String::new(),
            owner: String::new(),
            role: String::new(),
            client_instance_id: String::new(),
            worker_id: String::new(),
            expires_at_unix: 0,
        };
        if token.trim().is_empty() || token.len() > enrollment::ENROLLMENT_CREDENTIAL_MAX_BYTES {
            return Ok(Response::new(failure()));
        }
        let redeemed = match enrollment::redeem_credential(
            &self.state.scheduler.database().pool,
            &token,
        )
        .await
        {
            Ok(redeemed) => redeemed,
            Err(_) => return Ok(Response::new(failure())),
        };
        Ok(Response::new(RedeemEnrollmentCredentialResponse {
            success: true,
            status_message: "OK".into(),
            credential_id: redeemed.credential_id.to_string(),
            identity_id: redeemed.identity_id.to_string(),
            owner: redeemed.owner,
            role: redeemed.role.as_str().into(),
            client_instance_id: redeemed.client_instance_id,
            worker_id: redeemed.worker_id.unwrap_or_default(),
            expires_at_unix: redeemed.expires_at.timestamp(),
        }))
    }

    async fn get_balance(
        &self,
        request: Request<GetBalanceRequest>,
    ) -> Result<Response<GetBalanceResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !req.username.is_empty() && req.username != claims.sub {
            return Err(Status::permission_denied("Forbidden"));
        }
        let balance: Option<i64> = sqlx::query_scalar(
            "SELECT balance FROM users WHERE username = $1 AND is_active = true",
        )
        .bind(&claims.sub)
        .fetch_optional(&self.state.scheduler.database().pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        let Some(balance) = balance else {
            return Err(Status::not_found("User not found"));
        };
        Ok(Response::new(GetBalanceResponse {
            success: true,
            status_message: "OK".into(),
            balance,
        }))
    }

    async fn transfer_cpt(
        &self,
        request: Request<TransferCptRequest>,
    ) -> Result<Response<TransferCptResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let from_user = claims.sub.trim().to_string();
        let to_user = req.to_username.trim().to_string();
        if to_user.is_empty() {
            return Ok(Response::new(TransferCptResponse {
                success: false,
                status_message: "to_username is required".into(),
                from_balance: 0,
                to_balance: 0,
                transfer_id: String::new(),
            }));
        }
        if to_user == from_user {
            return Ok(Response::new(TransferCptResponse {
                success: false,
                status_message: "cannot transfer to the same account".into(),
                from_balance: 0,
                to_balance: 0,
                transfer_id: String::new(),
            }));
        }
        if req.amount_cpt <= 0 {
            return Ok(Response::new(TransferCptResponse {
                success: false,
                status_message: "amount_cpt must be positive".into(),
                from_balance: 0,
                to_balance: 0,
                transfer_id: String::new(),
            }));
        }

        if to_user.eq_ignore_ascii_case(hivemind_models::SYSTEM_ACCOUNT_USERNAME) {
            return Ok(Response::new(TransferCptResponse {
                success: false,
                status_message: "recipient not found".into(),
                from_balance: 0,
                to_balance: 0,
                transfer_id: String::new(),
            }));
        }
        // Transfers are open only to accounts whose email has been verified. This stops
        // unverified accounts from moving credit around.
        let sender_verified: Option<bool> = sqlx::query_scalar(
            "SELECT email_verified_at IS NOT NULL FROM users WHERE username = $1 AND is_active = true",
        )
        .bind(&from_user)
        .fetch_optional(&self.state.scheduler.database().pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        if sender_verified != Some(true) {
            return Ok(Response::new(TransferCptResponse {
                success: false,
                status_message: "Verify your email before you transfer CPT".into(),
                from_balance: 0,
                to_balance: 0,
                transfer_id: String::new(),
            }));
        }

        let transfer_id = if req.idempotency_key.trim().is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            req.idempotency_key.trim().to_string()
        };
        if transfer_id.len() > 200 {
            return Ok(Response::new(TransferCptResponse {
                success: false,
                status_message: "idempotency_key is too long".into(),
                from_balance: 0,
                to_balance: 0,
                transfer_id: String::new(),
            }));
        }

        let debit_key = format!("user-transfer:{transfer_id}:debit");
        let credit_key = format!("user-transfer:{transfer_id}:credit");
        let pool = &self.state.scheduler.database().pool;

        // Idempotent replay: if debit already settled, return current balances.
        let existing: Option<(String, Option<String>, i64)> = sqlx::query_as(
            "SELECT payer_user, provider_user, amount_cpt
             FROM ledger_entries
             WHERE idempotency_key = $1 AND kind = 'user_transfer_debit' AND status = 'settled'",
        )
        .bind(&debit_key)
        .fetch_optional(pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        if let Some((payer, provider, amount)) = existing {
            if payer != from_user {
                return Ok(Response::new(TransferCptResponse {
                    success: false,
                    status_message: "idempotency_key belongs to another user".into(),
                    from_balance: 0,
                    to_balance: 0,
                    transfer_id: String::new(),
                }));
            }
            if provider.as_deref() != Some(to_user.as_str()) || amount != req.amount_cpt {
                return Ok(Response::new(TransferCptResponse {
                    success: false,
                    status_message: "idempotency_key already used with different transfer details"
                        .into(),
                    from_balance: 0,
                    to_balance: 0,
                    transfer_id: String::new(),
                }));
            }
            let from_balance: i64 = sqlx::query_scalar(
                "SELECT balance FROM users WHERE username = $1 AND is_active = true",
            )
            .bind(&from_user)
            .fetch_optional(pool)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .unwrap_or(0);
            let to_balance: i64 = sqlx::query_scalar(
                "SELECT balance FROM users WHERE username = $1 AND is_active = true",
            )
            .bind(&to_user)
            .fetch_optional(pool)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .unwrap_or(0);
            return Ok(Response::new(TransferCptResponse {
                success: true,
                status_message: "Transfer already settled".into(),
                from_balance,
                to_balance,
                transfer_id,
            }));
        }

        let mut tx = pool
            .begin()
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        let recipient_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM users WHERE username = $1 AND is_active = true)",
        )
        .bind(&to_user)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        if !recipient_exists {
            return Ok(Response::new(TransferCptResponse {
                success: false,
                status_message: "recipient not found".into(),
                from_balance: 0,
                to_balance: 0,
                transfer_id: String::new(),
            }));
        }

        // Debit and credit touch two balances, so both are locked in name order first.
        hivemind_database::postgres::lock_user_accounts(&mut tx, &[&*from_user, &*to_user])
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let debited = sqlx::query(
            "UPDATE users SET balance = balance - $1, updated_at = NOW()
             WHERE username = $2 AND is_active = true AND balance >= $1",
        )
        .bind(req.amount_cpt)
        .bind(&from_user)
        .execute(&mut *tx)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .rows_affected()
            > 0;
        if !debited {
            return Ok(Response::new(TransferCptResponse {
                success: false,
                status_message: "insufficient balance".into(),
                from_balance: 0,
                to_balance: 0,
                transfer_id: String::new(),
            }));
        }

        let credited = sqlx::query(
            "UPDATE users SET balance = balance + $1, updated_at = NOW()
             WHERE username = $2 AND is_active = true",
        )
        .bind(req.amount_cpt)
        .bind(&to_user)
        .execute(&mut *tx)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .rows_affected()
            > 0;
        if !credited {
            return Ok(Response::new(TransferCptResponse {
                success: false,
                status_message: "recipient not found".into(),
                from_balance: 0,
                to_balance: 0,
                transfer_id: String::new(),
            }));
        }

        let task_id = format!("user-transfer:{transfer_id}");
        sqlx::query(
            "INSERT INTO ledger_entries (
                task_id, payer_user, provider_worker_id, provider_user,
                kind, amount_cpt, currency, status, idempotency_key
             ) VALUES
             ($1, $2, NULL, $3, 'user_transfer_debit', $4, 'CPT', 'settled', $5),
             ($1, $2, NULL, $3, 'user_transfer_credit', $4, 'CPT', 'settled', $6)
             ON CONFLICT (idempotency_key) DO NOTHING",
        )
        .bind(&task_id)
        .bind(&from_user)
        .bind(&to_user)
        .bind(req.amount_cpt)
        .bind(&debit_key)
        .bind(&credit_key)
        .execute(&mut *tx)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;

        let from_balance: i64 = sqlx::query_scalar(
            "SELECT balance FROM users WHERE username = $1 AND is_active = true",
        )
        .bind(&from_user)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        let to_balance: i64 = sqlx::query_scalar(
            "SELECT balance FROM users WHERE username = $1 AND is_active = true",
        )
        .bind(&to_user)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(TransferCptResponse {
            success: true,
            status_message: "Transfer settled".into(),
            from_balance,
            to_balance,
            transfer_id,
        }))
    }

    async fn verify_email(
        &self,
        request: Request<VerifyEmailRequest>,
    ) -> Result<Response<VerifyEmailResponse>, Status> {
        let token = request.into_inner().verification_token;
        let token = token.trim();
        let failure = |message: &str| {
            Ok::<_, Status>(Response::new(VerifyEmailResponse {
                success: false,
                status_message: message.into(),
                welcome_grant_status: String::new(),
            }))
        };
        if token.is_empty() {
            return failure(INVALID_VERIFICATION_LINK);
        }

        let pool = &self.state.scheduler.database().pool;
        let mut tx = pool.begin().await.map_err(internal_status)?;
        let Some(user_id) =
            account::consume_token(&mut tx, token, account::PURPOSE_EMAIL_VERIFICATION)
                .await
                .map_err(internal_status)?
        else {
            return failure(INVALID_VERIFICATION_LINK);
        };
        let (email, verified, grant): (Option<String>, bool, String) = sqlx::query_as(
            "SELECT email, email_verified_at IS NOT NULL, welcome_grant_status
             FROM users WHERE id = $1 FOR UPDATE",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal_status)?;
        let Some(email) = email else {
            return failure(INVALID_VERIFICATION_LINK);
        };
        if verified {
            tx.commit().await.map_err(internal_status)?;
            return Ok(Response::new(VerifyEmailResponse {
                success: true,
                status_message: "This email is already verified.".into(),
                welcome_grant_status: grant,
            }));
        }
        if account::email_used_by_verified_account(&mut tx, &email, user_id)
            .await
            .map_err(internal_status)?
        {
            return failure("This email address is already in use.");
        }

        // The unique indexes remain a final ownership guard at verification time.
        if let Err(error) = sqlx::query(
            "UPDATE users SET email_verified_at = NOW(), updated_at = NOW() WHERE id = $1",
        )
        .bind(user_id)
        .execute(&mut *tx)
        .await
        {
            if error.to_string().contains("users_verified_email_key") {
                return failure("This email address is already in use.");
            }
            return Err(internal_status(error));
        }
        let grant = account::grant_welcome_if_eligible(&mut tx, user_id)
            .await
            .map_err(internal_status)?;
        tx.commit().await.map_err(internal_status)?;
        Ok(Response::new(VerifyEmailResponse {
            success: true,
            status_message: "Email verified.".into(),
            welcome_grant_status: grant.to_string(),
        }))
    }

    async fn resend_verification(
        &self,
        request: Request<ResendVerificationRequest>,
    ) -> Result<Response<ResendVerificationResponse>, Status> {
        let claims = self
            .state
            .auth
            .validate_session(&request.into_inner().token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let pool = &self.state.scheduler.database().pool;
        let account = account::find_active_account(pool, &claims.sub)
            .await
            .map_err(internal_status)?
            .ok_or_else(|| Status::unauthenticated("User is not active"))?;
        let Some(email) = account.email.clone() else {
            return Ok(Response::new(ResendVerificationResponse {
                success: false,
                status_message: "Add an email address to your account first.".into(),
            }));
        };
        if account.email_verified {
            return Ok(Response::new(ResendVerificationResponse {
                success: true,
                status_message: "Your email is already verified.".into(),
            }));
        }
        // A verified account already owns this address, so the link could never be used. No mail is sent.
        if account::find_verified_by_email(pool, &email)
            .await
            .map_err(internal_status)?
            .is_some()
        {
            return Ok(Response::new(ResendVerificationResponse {
                success: false,
                status_message: "This email address is already in use.".into(),
            }));
        }
        // With no mail transport, waiting cannot help, so say so before the resend cooldown,
        // which the failed sign-up attempt may already have started.
        if self.account.mail_is_off() {
            return Ok(Response::new(ResendVerificationResponse {
                success: false,
                status_message:
                    "Email verification is turned off on this server. Contact the operator.".into(),
            }));
        }
        if account::cooldown_active(pool, account.id, account::PURPOSE_EMAIL_VERIFICATION)
            .await
            .map_err(internal_status)?
        {
            return Ok(Response::new(ResendVerificationResponse {
                success: false,
                status_message: "Wait a minute before requesting another verification email."
                    .into(),
            }));
        }
        match account::send_verification_mail(&self.account, pool, account.id, &email).await {
            Ok(()) => Ok(Response::new(ResendVerificationResponse {
                success: true,
                status_message: "We sent a new verification email.".into(),
            })),
            Err(error) => {
                tracing::warn!(%error, "verification email could not be sent");
                Ok(Response::new(ResendVerificationResponse {
                    success: false,
                    status_message: "We could not send the email. Try again later.".into(),
                }))
            }
        }
    }

    async fn bind_email(
        &self,
        request: Request<hivemind_proto::BindEmailRequest>,
    ) -> Result<Response<hivemind_proto::BindEmailResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let rejected = |message: &str| {
            Ok(Response::new(hivemind_proto::BindEmailResponse {
                success: false,
                status_message: message.into(),
            }))
        };
        let email = match account::normalize_email(&req.email) {
            Ok(email) => email,
            Err(message) => return rejected(message),
        };
        let pool = &self.state.scheduler.database().pool;
        let owner = account::find_active_account(pool, &claims.sub)
            .await
            .map_err(internal_status)?
            .ok_or_else(|| Status::unauthenticated("User is not active"))?;
        let guess = match self.state.auth.passwords().guess(&claims.sub).await {
            Ok(guess) => guess,
            Err(refused) => return rejected(&refused.to_string()),
        };
        if req.current_password.len() > 72
            || !guess
                .check(&req.current_password, Some(&owner.password_hash))
                .await
        {
            return rejected("Current password is incorrect.");
        }
        if let Err(error) = account::bind_email(pool, owner.id, &owner.password_hash, &email).await
        {
            if let Some(claim_error) = error.downcast_ref::<account::EmailClaimError>() {
                return rejected(&claim_error.to_string());
            }
            return Err(internal_status(error));
        }
        let status_message = match account::send_verification_mail(
            &self.account,
            pool,
            owner.id,
            &email,
        )
        .await
        {
            Ok(()) => "Email added. Check your email to verify it.",
            Err(error) => {
                tracing::warn!(%error, "verification email could not be sent after binding");
                if self.account.mail_is_off() {
                    "Email added, but email verification is turned off on this server. Contact the operator to receive the welcome credit."
                } else {
                    "Email added, but the verification email could not be sent. Use Resend verification."
                }
            }
        };
        Ok(Response::new(hivemind_proto::BindEmailResponse {
            success: true,
            status_message: status_message.into(),
        }))
    }

    async fn get_account(
        &self,
        request: Request<GetAccountRequest>,
    ) -> Result<Response<GetAccountResponse>, Status> {
        let claims = self
            .state
            .auth
            .validate_session(&request.into_inner().token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let pool = &self.state.scheduler.database().pool;
        let account = account::find_active_account(pool, &claims.sub)
            .await
            .map_err(internal_status)?
            .ok_or_else(|| Status::not_found("User not found"))?;
        Ok(Response::new(GetAccountResponse {
            success: true,
            status_message: "OK".into(),
            username: account.username,
            email: account.email.unwrap_or_default(),
            email_verified: account.email_verified,
            balance: account.balance,
            welcome_grant_status: account.welcome_grant_status,
        }))
    }

    async fn change_password(
        &self,
        request: Request<ChangePasswordRequest>,
    ) -> Result<Response<ChangePasswordResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let failure = |message: &str| ChangePasswordResponse {
            success: false,
            status_message: message.into(),
        };
        let pool = &self.state.scheduler.database().pool;
        let account = account::find_active_account(pool, &claims.sub)
            .await
            .map_err(internal_status)?
            .ok_or_else(|| Status::not_found("User not found"))?;
        let guess = match self.state.auth.passwords().guess(&claims.sub).await {
            Ok(guess) => guess,
            Err(refused) => return Ok(Response::new(failure(&refused.to_string()))),
        };
        if !guess
            .check(&req.current_password, Some(&account.password_hash))
            .await
        {
            return Ok(Response::new(failure("Current password is incorrect.")));
        }
        if let Err(message) = account::validate_password(&req.new_password) {
            return Ok(Response::new(failure(message)));
        }
        if req.new_password == req.current_password {
            return Ok(Response::new(failure(
                "The new password must be different from the current password.",
            )));
        }
        let hash = self
            .state
            .auth
            .passwords()
            .hash(&req.new_password)
            .await
            .map_err(internal_status)?;
        // The session that made the change stays signed in. Every other session of the account ends in the
        // same transaction as the new password, so no session survives a commit that changed the password.
        let keep = self
            .state
            .auth
            .jwt_service()
            .session_id(&req.token)
            .map_err(internal_status)?;
        // The application clock stamps the change. It is the clock that stamps a token's iat, so the two compare.
        let changed_at = chrono::Utc::now();
        let mut tx = pool.begin().await.map_err(internal_status)?;
        let updated = sqlx::query(
            "UPDATE users SET password_hash = $1, password_changed_at = $2, updated_at = NOW()
             WHERE id = $3 AND password_hash = $4 AND is_active = true",
        )
        .bind(&hash)
        .bind(changed_at)
        .bind(account.id)
        .bind(&account.password_hash)
        .execute(&mut *tx)
        .await
        .map_err(internal_status)?;
        if updated.rows_affected() != 1 {
            return Err(Status::unauthenticated(
                "Account credentials changed; sign in again",
            ));
        }
        // Retire recovery grants under the account lock, alongside the new password.
        sqlx::query(
            "UPDATE account_tokens SET used_at = NOW()
             WHERE user_id = $1 AND purpose = $2 AND used_at IS NULL",
        )
        .bind(account.id)
        .bind(account::PURPOSE_PASSWORD_RESET)
        .execute(&mut *tx)
        .await
        .map_err(internal_status)?;
        hivemind_auth::session_store::end_account_sessions(&mut tx, account.id, keep.as_deref())
            .await
            .map_err(internal_status)?;
        tx.commit().await.map_err(internal_status)?;
        Ok(Response::new(ChangePasswordResponse {
            success: true,
            status_message: "Password changed.".into(),
        }))
    }

    async fn request_password_reset(
        &self,
        request: Request<RequestPasswordResetRequest>,
    ) -> Result<Response<AccountRequestResponse>, Status> {
        const ACCEPTED: &str = "If an account uses this email address, we sent a reset link.";
        let Ok(email) = account::normalize_email(&request.into_inner().email) else {
            return account_request_response(true, ACCEPTED);
        };
        let pool = &self.state.scheduler.database().pool;
        if let Some(account) = account::find_verified_by_email(pool, &email)
            .await
            .map_err(internal_status)?
        {
            let cooling_down =
                account::cooldown_active(pool, account.id, account::PURPOSE_PASSWORD_RESET)
                    .await
                    .map_err(internal_status)?;
            if !cooling_down {
                if let Err(error) =
                    account::send_reset_mail(&self.account, pool, account.id, &email).await
                {
                    tracing::warn!(%error, "password reset email could not be sent");
                }
            }
        }
        account_request_response(true, ACCEPTED)
    }

    async fn reset_password(
        &self,
        request: Request<ResetPasswordRequest>,
    ) -> Result<Response<ResetPasswordResponse>, Status> {
        let req = request.into_inner();
        let failure = |message: &str| ResetPasswordResponse {
            success: false,
            status_message: message.into(),
        };
        if let Err(message) = account::validate_password(&req.new_password) {
            return Ok(Response::new(failure(message)));
        }
        let pool = &self.state.scheduler.database().pool;
        let mut tx = pool.begin().await.map_err(internal_status)?;
        let Some(user_id) = account::consume_token(
            &mut tx,
            req.reset_token.trim(),
            account::PURPOSE_PASSWORD_RESET,
        )
        .await
        .map_err(internal_status)?
        else {
            return Ok(Response::new(failure(
                "This reset link is invalid or has expired.",
            )));
        };
        let hash = self
            .state
            .auth
            .passwords()
            .hash(&req.new_password)
            .await
            .map_err(internal_status)?;
        let changed_at = chrono::Utc::now();
        sqlx::query(
            "UPDATE users SET password_hash = $1, password_changed_at = $2, updated_at = NOW() WHERE id = $3",
        )
        .bind(&hash)
        .bind(changed_at)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(internal_status)?;
        // A reset comes from someone who cannot sign in, so no session is kept. Every session ends.
        hivemind_auth::session_store::end_account_sessions(&mut tx, user_id, None)
            .await
            .map_err(internal_status)?;
        tx.commit().await.map_err(internal_status)?;
        Ok(Response::new(ResetPasswordResponse {
            success: true,
            status_message: "Password updated. Sign in with the new password.".into(),
        }))
    }

    async fn request_username_reminder(
        &self,
        request: Request<RequestUsernameReminderRequest>,
    ) -> Result<Response<AccountRequestResponse>, Status> {
        const ACCEPTED: &str = "If an account uses this email address, we sent its username.";
        let Ok(email) = account::normalize_email(&request.into_inner().email) else {
            return account_request_response(true, ACCEPTED);
        };
        let pool = &self.state.scheduler.database().pool;
        if let Some(username) = account::reserve_username_reminder(pool, &email)
            .await
            .map_err(internal_status)?
        {
            if let Err(error) = account::send_username_mail(&self.account, &email, &username).await
            {
                tracing::warn!(%error, "username reminder could not be sent");
            }
        }
        account_request_response(true, ACCEPTED)
    }

    async fn refresh_token(
        &self,
        request: Request<RefreshTokenRequest>,
    ) -> Result<Response<RefreshTokenResponse>, Status> {
        let req = request.into_inner();
        match self.state.auth.renew_token(&req.old_token).await {
            Ok(token) => Ok(Response::new(RefreshTokenResponse {
                success: true,
                status_message: "OK".into(),
                new_token: token,
            })),
            Err(_) => Ok(Response::new(RefreshTokenResponse {
                success: false,
                status_message: "Invalid token".into(),
                new_token: String::new(),
            })),
        }
    }

    async fn logout(
        &self,
        request: Request<LogoutRequest>,
    ) -> Result<Response<LogoutResponse>, Status> {
        let req = request.into_inner();
        // Ending the session is what stops the token from working. A token that is not valid has nothing to end.
        match self.state.auth.end_session(&req.token).await {
            Ok(_) => Ok(Response::new(LogoutResponse {
                success: true,
                status_message: "OK".into(),
            })),
            Err(_) => Ok(Response::new(LogoutResponse {
                success: false,
                status_message: "Could not end the session".into(),
            })),
        }
    }

    async fn create_api_token(
        &self,
        request: Request<CreateApiTokenRequest>,
    ) -> Result<Response<CreateApiTokenResponse>, Status> {
        let req = request.into_inner();
        let claims = self.session_claims(&req.token).await?;
        let days = if req.expires_in_days == 0 {
            hivemind_auth::api_tokens::API_TOKEN_DEFAULT_DAYS
        } else {
            req.expires_in_days
        };
        match self
            .state
            .auth
            .api_tokens()
            .create(&claims.sub, &req.name, days)
            .await
        {
            Ok(created) => Ok(Response::new(CreateApiTokenResponse {
                success: true,
                status_message: "OK".into(),
                token_id: created.id.to_string(),
                api_token: created.token,
                expires_at: created.expires_at.to_rfc3339(),
            })),
            // A rule the request broke is an answer, so its message reaches the caller. A database failure is not.
            Err(hivemind_auth::api_tokens::ApiTokenError::Rejected(message)) => {
                Ok(Response::new(CreateApiTokenResponse {
                    success: false,
                    status_message: message,
                    token_id: String::new(),
                    api_token: String::new(),
                    expires_at: String::new(),
                }))
            }
            Err(hivemind_auth::api_tokens::ApiTokenError::Storage(error)) => {
                Err(internal_status(error))
            }
        }
    }

    async fn list_api_tokens(
        &self,
        request: Request<ListApiTokensRequest>,
    ) -> Result<Response<ListApiTokensResponse>, Status> {
        let req = request.into_inner();
        let claims = self.session_claims(&req.token).await?;
        let records = self
            .state
            .auth
            .api_tokens()
            .list(&claims.sub)
            .await
            .map_err(internal_status)?;
        Ok(Response::new(ListApiTokensResponse {
            success: true,
            status_message: "OK".into(),
            tokens: records.into_iter().map(api_token_info).collect(),
        }))
    }

    async fn revoke_api_token(
        &self,
        request: Request<RevokeApiTokenRequest>,
    ) -> Result<Response<RevokeApiTokenResponse>, Status> {
        let req = request.into_inner();
        let claims = self.session_claims(&req.token).await?;
        let Ok(id) = uuid::Uuid::parse_str(&req.token_id) else {
            return Ok(Response::new(RevokeApiTokenResponse {
                success: false,
                status_message: "token_id is not valid".into(),
            }));
        };
        let revoked = self
            .state
            .auth
            .api_tokens()
            .revoke(&claims.sub, id)
            .await
            .map_err(internal_status)?;
        Ok(Response::new(RevokeApiTokenResponse {
            success: revoked,
            status_message: if revoked {
                "OK".into()
            } else {
                "Token not found or already revoked".into()
            },
        }))
    }

    async fn claim_daily_allowance(
        &self,
        request: Request<ClaimDailyAllowanceRequest>,
    ) -> Result<Response<ClaimDailyAllowanceResponse>, Status> {
        let req = request.into_inner();
        // API tokens may claim too: the allowance credits the account, and a script acts for the account.
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let pool = &self.state.scheduler.database().pool;
        let outcome = crate::allowance::claim(pool, &self.allowance, &claims.sub)
            .await
            .map_err(internal_status)?;
        let refused = |message: String,
                       next: String|
         -> Result<Response<ClaimDailyAllowanceResponse>, Status> {
            Ok(Response::new(ClaimDailyAllowanceResponse {
                success: false,
                status_message: message,
                granted_cpt: 0,
                balance: 0,
                next_claim_at: next,
            }))
        };
        match outcome {
            crate::allowance::AllowanceOutcome::Disabled => refused(
                "the daily allowance is not offered on this network".into(),
                String::new(),
            ),
            crate::allowance::AllowanceOutcome::UnknownAccount => {
                refused("account not found or inactive".into(), String::new())
            }
            crate::allowance::AllowanceOutcome::TooSoon { next_claim_at } => refused(
                format!(
                    "already claimed; the next claim is at {}",
                    next_claim_at.to_rfc3339()
                ),
                next_claim_at.to_rfc3339(),
            ),
            crate::allowance::AllowanceOutcome::PoolTooLow => refused(
                "the allowance is paused: the system pool is at or below its floor".into(),
                String::new(),
            ),
            crate::allowance::AllowanceOutcome::Granted {
                amount_cpt,
                balance_cpt,
                next_claim_at,
            } => Ok(Response::new(ClaimDailyAllowanceResponse {
                success: true,
                status_message: "OK".into(),
                granted_cpt: amount_cpt,
                balance: balance_cpt,
                next_claim_at: next_claim_at.to_rfc3339(),
            })),
        }
    }

    async fn check_email(
        &self,
        request: Request<CheckEmailRequest>,
    ) -> Result<Response<CheckEmailResponse>, Status> {
        let req = request.into_inner();
        // Availability uses the same verified ownership and reservation deadline as sign-up.
        let email = match account::normalize_email(&req.email) {
            Ok(email) => email,
            Err(message) => {
                return Ok(Response::new(CheckEmailResponse {
                    success: false,
                    status_message: message.into(),
                    available: false,
                    verified: false,
                }))
            }
        };
        let pool = &self.state.scheduler.database().pool;
        match account::find_registered_by_email(pool, &email).await {
            Ok(existing) => Ok(Response::new(CheckEmailResponse {
                success: true,
                status_message: "OK".into(),
                available: existing.is_none(),
                verified: existing.is_some_and(|account| account.email_verified),
            })),
            Err(_) => Ok(Response::new(CheckEmailResponse {
                success: false,
                status_message: "Could not check the address".into(),
                available: false,
                verified: false,
            })),
        }
    }
}

// NodeManagerService
pub struct GrpcNodeManagerService {
    state: Arc<NodepoolState>,
}
impl GrpcNodeManagerService {
    pub fn new(state: Arc<NodepoolState>) -> Self {
        Self { state }
    }

    async fn authorize_worker_report(
        &self,
        token: &str,
        worker_id: &str,
    ) -> Result<ReportAuthorization, Status> {
        authorize_worker_identity(&self.state, token, worker_id).await
    }

    async fn register_reported_artifact_ref(
        &self,
        task_id: &str,
        artifact_ref: &str,
    ) -> Result<(), Status> {
        register_reported_artifact_ref(
            &self.state.scheduler.database().pool,
            &self.state.artifact_root,
            task_id,
            artifact_ref,
        )
        .await
    }
}

enum ReportAuthorization {
    Authorized,
    Denied(String),
}

async fn authorize_worker_identity(
    state: &NodepoolState,
    token: &str,
    worker_id: &str,
) -> Result<ReportAuthorization, Status> {
    if worker_id.trim().is_empty() {
        return Ok(ReportAuthorization::Denied("worker_id is required".into()));
    }
    let claims = state
        .auth
        .validate_session(token)
        .await
        .map_err(|_| Status::unauthenticated("Invalid token"))?;
    let worker = state
        .node_manager
        .get_worker(worker_id)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
    let Some(worker) = worker else {
        return Ok(ReportAuthorization::Denied("Worker not found".into()));
    };
    if claims.sub != worker.worker_id && claims.sub != worker.username && !is_admin(&claims.sub) {
        return Ok(ReportAuthorization::Denied("Not authorized".into()));
    }
    Ok(ReportAuthorization::Authorized)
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

fn validate_worker_report_task_id(task_id: &str) -> Result<(), &'static str> {
    if is_safe_task_id(task_id) {
        Ok(())
    } else {
        Err("Task id is required")
    }
}

#[cfg(test)]
fn validate_runtime_contract(
    runtime: &str,
    task_source: &str,
    input: &str,
    budget: i64,
) -> Result<(), &'static str> {
    validate_runtime_contract_with_manifest(runtime, task_source, &[], &[], input, budget)
}

fn validate_runtime_contract_with_manifest(
    runtime: &str,
    task_source: &str,
    manifest_json: &[u8],
    managed_gpu_manifest_json: &[u8],
    input: &str,
    budget: i64,
) -> Result<(), &'static str> {
    if runtime.trim() == "managed-function-v0" {
        return Err("managed-function-v0 has been retired; use hcode");
    }
    if runtime.trim() == "managed-function-v1" {
        return Err("managed-function-v1 has been retired; use hcode");
    }
    if runtime.trim() == "managed-function-gpu-v1" {
        return Err("managed-function-gpu-v1 has been retired; use hcode-gpu");
    }
    if !manifest_json.is_empty() && !managed_gpu_manifest_json.is_empty() {
        return Err("general-compute and managed GPU manifests cannot be combined");
    }
    if !manifest_json.is_empty() && runtime.trim() != "general-compute-v1alpha1" {
        return Err("general-compute request manifest requires runtime general-compute-v1alpha1");
    }
    if !managed_gpu_manifest_json.is_empty()
        && runtime.trim() != general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION
    {
        return Err("managed GPU request manifest requires runtime hcode-gpu");
    }
    match runtime.trim() {
        "" => Ok(()),
        "hcode" => {
            if task_source.trim().is_empty() {
                return Err("hcode requires non-empty task_source");
            }
            if task_source.len() > hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES {
                return Err("hcode task_source exceeds the byte limit");
            }
            if input.trim().is_empty() {
                return Err("hcode requires non-empty JSON input");
            }
            if input.len() > hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES {
                return Err("hcode JSON input exceeds the byte limit");
            }
            if budget <= 0 {
                return Err("hcode budget must be positive");
            }
            Ok(())
        }
        hivemind_wasm_runtime::RUNTIME => {
            hivemind_wasm_runtime::decode_module(task_source).map_err(|_| {
                "wasm-wasi-v1 needs a WebAssembly program of at most 1 MiB, in base64"
            })?;
            if input.len() > hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES
                || serde_json::from_str::<serde_json::Value>(input).is_err()
            {
                return Err("wasm-wasi-v1 needs a JSON input within the size limit");
            }
            if budget <= 0 {
                return Err("wasm-wasi-v1 budget must be positive");
            }
            Ok(())
        }
        "production_sandboxed_dsl" => {
            if task_source.trim().is_empty() {
                return Err("production_sandboxed_dsl requires non-empty task_source");
            }
            if task_source.len() > hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES {
                return Err("production_sandboxed_dsl task_source exceeds the byte limit");
            }
            if input.trim().is_empty() {
                return Err("production_sandboxed_dsl requires non-empty JSON input");
            }
            if input.len() > hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES {
                return Err("production_sandboxed_dsl JSON input exceeds the byte limit");
            }
            if budget <= 0 {
                return Err("production_sandboxed_dsl budget must be positive");
            }
            if budget > hivemind_proto::MANAGED_BUDGET_MAX_USAGE_UNITS {
                return Err("production_sandboxed_dsl budget exceeds the usage-unit limit");
            }
            Ok(())
        }
        "general-compute-v1alpha1" => {
            if manifest_json.is_empty() {
                return Err("general-compute-v1alpha1 requires a non-empty request manifest");
            }
            if manifest_json.len() > hivemind_proto::GENERAL_COMPUTE_MANIFEST_MAX_BYTES {
                return Err("general-compute-v1alpha1 request manifest exceeds the byte limit");
            }
            let request = serde_json::from_slice::<general_compute_runtime::GeneralComputeRequest>(
                manifest_json,
            )
            .map_err(|_| "general-compute-v1alpha1 request manifest is invalid")?;
            request
                .validate()
                .map_err(|_| "general-compute-v1alpha1 request manifest is invalid")?;
            Ok(())
        }
        general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION => {
            if !task_source.trim().is_empty() || !input.trim().is_empty() {
                return Err("hcode-gpu uses manifest source and input only");
            }
            if managed_gpu_manifest_json.is_empty() {
                return Err("hcode-gpu requires a non-empty request manifest");
            }
            if managed_gpu_manifest_json.len() > hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES {
                return Err("hcode-gpu request manifest exceeds the byte limit");
            }
            let request = serde_json::from_slice::<
                general_compute_runtime::managed_gpu::ManagedGpuRequest,
            >(managed_gpu_manifest_json)
            .map_err(|_| "hcode-gpu request manifest is invalid")?;
            request
                .validate()
                .map_err(|_| "hcode-gpu request manifest is invalid")?;
            if u64::try_from(budget).ok() != Some(request.reservation_cpt) {
                return Err("hcode-gpu max_cpt must equal reservation_cpt");
            }
            Ok(())
        }
        _ => Err("unsupported task runtime"),
    }
}

fn validate_task_input_contract(
    runtime: &str,
    torrent: &str,
    manifest_json: &[u8],
    managed_gpu_manifest_json: &[u8],
) -> Result<(), &'static str> {
    match runtime.trim() {
        "general-compute-v1alpha1" => {
            if manifest_json.is_empty() {
                return Err("general-compute-v1alpha1 requires a non-empty request manifest");
            }
            if !managed_gpu_manifest_json.is_empty() {
                return Err("general-compute-v1alpha1 cannot carry a managed GPU manifest");
            }
            if !torrent.trim().is_empty() {
                return Err("general-compute-v1alpha1 uses manifest input instead of torrent");
            }
            Ok(())
        }
        general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION => {
            if managed_gpu_manifest_json.is_empty() {
                return Err("hcode-gpu requires a non-empty request manifest");
            }
            if !manifest_json.is_empty() {
                return Err("hcode-gpu cannot carry a general-compute manifest");
            }
            if !torrent.trim().is_empty() {
                return Err("hcode-gpu uses manifest input instead of torrent");
            }
            Ok(())
        }
        _ if torrent.trim().is_empty() => Err("torrent is required"),
        "hcode" => general_compute_runtime::hcode_artifacts::parse_input(torrent)
            .map(|_| ())
            .map_err(|_| "invalid hcode JSON input or tensor artifact envelope"),
        _ => Ok(()),
    }
}

fn is_safe_worker_id(worker_id: &str) -> bool {
    is_safe_task_id(worker_id)
}

fn worker_authorization_response(status_message: String) -> Status {
    match status_message.as_str() {
        "worker_id is required" => Status::invalid_argument(status_message),
        "Worker not found" => Status::not_found(status_message),
        _ => Status::permission_denied(status_message),
    }
}

async fn register_reported_artifact_ref(
    pool: &sqlx::PgPool,
    artifact_root: &Path,
    task_id: &str,
    artifact_ref: &str,
) -> Result<(), Status> {
    let artifact_ref = artifact_ref.trim();
    if artifact_ref.is_empty() {
        return Ok(());
    }
    let path = match resolve_reported_artifact_ref(artifact_root, artifact_ref).await {
        Ok(Some(path)) => path,
        Ok(None) => return Ok(()),
        Err(status) => {
            tracing::warn!(
                task_id,
                artifact_ref,
                reason = status.message(),
                "Reported artifact reference was not registered for download"
            );
            return Ok(());
        }
    };
    let metadata = match artifact_file_metadata(task_id, artifact_ref, &path).await {
        Ok(metadata) => metadata,
        Err(status) => {
            tracing::warn!(
                task_id,
                artifact_ref,
                reason = status.message(),
                "Reported artifact file was not registered for download"
            );
            return Ok(());
        }
    };
    let artifact_key = artifact_key_for_ref(task_id, artifact_ref);
    sqlx::query(
        "INSERT INTO artifacts (task_id, artifact_key, checksum_sha1, size_bytes, storage_path, status)
         VALUES ($1, $2, $3, $4, $5, 'ready')
         ON CONFLICT (artifact_key) DO UPDATE SET
             checksum_sha1 = EXCLUDED.checksum_sha1,
             size_bytes = EXCLUDED.size_bytes,
             storage_path = EXCLUDED.storage_path,
             status = 'ready',
             created_at = NOW()",
    )
    .bind(task_id)
    .bind(artifact_key)
    .bind(metadata.sha1)
    .bind(metadata.size_bytes)
    .bind(path.to_string_lossy().as_ref())
    .execute(pool)
    .await
    .map_err(|e| Status::internal(e.to_string()))?;
    Ok(())
}

struct ArtifactFileMetadata {
    sha1: String,
    size_bytes: i64,
}

async fn artifact_file_metadata(
    task_id: &str,
    artifact_ref: &str,
    path: &Path,
) -> Result<ArtifactFileMetadata, Status> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|e| Status::internal(format!("Failed to read artifact metadata: {e}")))?;
    if !metadata.is_file() {
        return Err(Status::invalid_argument("Artifact path is not a file"));
    }
    if metadata.len() > MAX_DOWNLOAD_ARTIFACT_BYTES as u64 {
        return Err(Status::resource_exhausted(format!(
            "Artifact is too large: {} bytes > {} bytes",
            metadata.len(),
            MAX_DOWNLOAD_ARTIFACT_BYTES
        )));
    }
    Ok(ArtifactFileMetadata {
        sha1: artifact_metadata_checksum(task_id, artifact_ref, path, metadata.len()),
        size_bytes: metadata.len() as i64,
    })
}

async fn resolve_reported_artifact_ref(
    artifact_root: &Path,
    artifact_ref: &str,
) -> Result<Option<PathBuf>, Status> {
    let candidate = if let Some(relative) = artifact_ref.strip_prefix("artifact://") {
        if relative.trim().is_empty() {
            return Ok(None);
        }
        artifact_root.join(safe_artifact_relative_path(relative).map_err(Status::invalid_argument)?)
    } else {
        let path = PathBuf::from(artifact_ref);
        if !path.is_absolute() {
            return Ok(None);
        }
        path
    };
    Ok(Some(
        canonical_artifact_path(artifact_root, &candidate).await?,
    ))
}

fn safe_artifact_relative_path(value: &str) -> Result<PathBuf, &'static str> {
    let path = Path::new(value);
    if path.is_absolute() {
        return Err("Artifact reference must be relative");
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => return Err("Artifact reference contains unsafe path components"),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("Artifact reference is empty");
    }
    Ok(clean)
}

async fn canonical_artifact_path(artifact_root: &Path, path: &Path) -> Result<PathBuf, Status> {
    let root = ensure_artifact_root(artifact_root).await?;
    let canonical = tokio::fs::canonicalize(path)
        .await
        .map_err(|e| Status::not_found(format!("Artifact file not found: {e}")))?;
    if !canonical.starts_with(&root) {
        return Err(Status::permission_denied(
            "Artifact storage path is outside the configured artifact root",
        ));
    }
    Ok(canonical)
}

async fn ensure_artifact_root(artifact_root: &Path) -> Result<PathBuf, Status> {
    tokio::fs::create_dir_all(artifact_root)
        .await
        .map_err(|e| Status::internal(format!("Failed to create artifact root: {e}")))?;
    tokio::fs::canonicalize(artifact_root)
        .await
        .map_err(|e| Status::internal(format!("Failed to resolve artifact root: {e}")))
}

fn artifact_key_for_ref(task_id: &str, artifact_ref: &str) -> String {
    format!(
        "task-artifact:{:016x}",
        artifact_ref_hash(task_id, artifact_ref)
    )
}

fn artifact_metadata_checksum(
    task_id: &str,
    artifact_ref: &str,
    path: &Path,
    size_bytes: u64,
) -> String {
    let mut hasher = DefaultHasher::new();
    task_id.hash(&mut hasher);
    artifact_ref.hash(&mut hasher);
    path.hash(&mut hasher);
    size_bytes.hash(&mut hasher);
    format!("metadata:{:016x}", hasher.finish())
}

fn artifact_ref_hash(task_id: &str, artifact_ref: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    task_id.hash(&mut hasher);
    artifact_ref.hash(&mut hasher);
    hasher.finish()
}

#[tonic::async_trait]
impl NodeManagerService for GrpcNodeManagerService {
    async fn register_worker_node(
        &self,
        request: Request<RegisterWorkerNodeRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        let req = request.into_inner();
        let r = req.resources.unwrap_or_default();
        let username = req.username.trim().to_string();
        let worker_id = if req.worker_id.trim().is_empty() {
            username.clone()
        } else {
            req.worker_id.trim().to_string()
        };
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_safe_worker_id(&worker_id) {
            return Ok(Response::new(StatusResponse {
                success: false,
                status_message: "Invalid worker_id".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }));
        }
        // Nodepool dials this address with inference requests and task payloads, so it
        // must pass the address policy before anything is stored.
        if let Err(reason) = self
            .state
            .node_manager
            .worker_address_policy()
            .check(&req.ip)
        {
            return Ok(Response::new(StatusResponse {
                success: false,
                status_message: format!("Worker address refused: {reason}"),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }));
        }
        let admin = is_admin(&claims.sub);
        if !admin && username != claims.sub {
            return Ok(Response::new(StatusResponse {
                success: false,
                status_message: "Not authorized".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }));
        }
        if !admin {
            if let Some(existing) = self
                .state
                .node_manager
                .get_worker(&worker_id)
                .await
                .map_err(|e| Status::internal(e.to_string()))?
            {
                if existing.username != claims.sub {
                    return Ok(Response::new(StatusResponse {
                        success: false,
                        status_message: "Worker is owned by another user".into(),
                        effective_cpu_threads: None,
                        worker_policy_generation: 0,
                    }));
                }
            }
        }
        if let Err(message) = validate_worker_registration_resources(&r) {
            return Ok(Response::new(StatusResponse {
                success: false,
                status_message: message.into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }));
        }
        let public_dynamic = self.state.node_manager.is_public_dynamic_admission();
        let dynamic_capability_report = if public_dynamic {
            match parse_worker_capability_report(req.capability_report, true) {
                Ok(report) => report,
                Err(message) => {
                    return Ok(Response::new(StatusResponse {
                        success: false,
                        status_message: message,
                        effective_cpu_threads: None,
                        worker_policy_generation: 0,
                    }));
                }
            }
        } else {
            None
        };
        let benchmark_report_json = match verify_worker_benchmark_report(req.benchmark_report) {
            Ok(json) => json,
            Err(message) => {
                return Ok(Response::new(StatusResponse {
                    success: false,
                    status_message: message,
                    effective_cpu_threads: None,
                    worker_policy_generation: 0,
                }));
            }
        };
        let resource_observation_json =
            match verify_worker_resource_observation(req.resource_observation) {
                Ok(json) => json,
                Err(message) => {
                    return Ok(Response::new(StatusResponse {
                        success: false,
                        status_message: message,
                        effective_cpu_threads: None,
                        worker_policy_generation: 0,
                    }));
                }
            };
        let svc = NmSvc::new((*self.state.node_manager).clone());
        let (general_compute_capabilities_json, managed_dsl_capabilities_json) = if public_dynamic {
            (None, None)
        } else {
            (
                self.state
                    .node_manager
                    .trusted_general_compute_capabilities_json_for_owner(
                        &worker_id,
                        &claims.sub,
                        admin,
                    )
                    .map_err(|e| Status::permission_denied(e.to_string()))?,
                self.state
                    .node_manager
                    .trusted_managed_dsl_capabilities_json_for_owner(&worker_id, &claims.sub, admin)
                    .map_err(|e| Status::permission_denied(e.to_string()))?,
            )
        };
        let reg = WorkerRegistration {
            worker_id,
            username,
            ip: req.ip,
            resources: proto_resource_spec_to_model(r),
            location: req.location,
            general_compute_capabilities_json,
            managed_dsl_capabilities_json,
            admission_mode: self.state.node_manager.admission_mode().to_string(),
            dynamic_capability_report,
            benchmark_report_json,
            resource_observation_json,
        };
        match svc
            .register_worker_for_owner(&reg, &claims.sub, admin)
            .await
        {
            Ok(w) => {
                sqlx::query(
                    "INSERT INTO worker_reputation (worker_id) VALUES ($1) ON CONFLICT (worker_id) DO NOTHING",
                )
                .bind(&w.worker_id)
                .execute(&self.state.scheduler.database().pool)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
                tracing::info!("Worker registered: {}", w.worker_id);
                Ok(Response::new(StatusResponse {
                    success: true,
                    status_message: "OK".into(),
                    effective_cpu_threads: None,
                    worker_policy_generation: 0,
                }))
            }
            Err(e) => Ok(Response::new(StatusResponse {
                success: false,
                status_message: e.to_string(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            })),
        }
    }
    async fn report_status(
        &self,
        request: Request<RunningStatusRequest>,
    ) -> Result<Response<RunningStatusResponse>, Status> {
        let req = request.into_inner();
        let u = req.usage.unwrap_or_default();
        let worker_id = if req.worker_id.trim().is_empty() {
            req.username.trim().to_string()
        } else {
            req.worker_id.trim().to_string()
        };
        match self.authorize_worker_report(&req.token, &worker_id).await? {
            ReportAuthorization::Authorized => {}
            ReportAuthorization::Denied(status_message) => {
                return Ok(Response::new(RunningStatusResponse {
                    success: false,
                    status_message,
                    effective_cpu_threads: None,
                    worker_policy_generation: 0,
                }));
            }
        }
        // The same shape/length guard register_worker_node applies before it
        // touches a worker row, so a beat cannot write the new benchmark and
        // observation columns under a key the other paths would reject.
        if !is_safe_worker_id(&worker_id) {
            return Ok(Response::new(RunningStatusResponse {
                success: false,
                status_message: "Invalid worker_id".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }));
        }
        let public_dynamic = self.state.node_manager.is_public_dynamic_admission();
        let dynamic_capability_report = if public_dynamic {
            match parse_worker_capability_report(req.capability_report, true) {
                Ok(report) => report,
                Err(message) => {
                    return Ok(Response::new(RunningStatusResponse {
                        success: false,
                        status_message: message,
                        effective_cpu_threads: None,
                        worker_policy_generation: 0,
                    }));
                }
            }
        } else {
            None
        };
        let dynamic_observation = match dynamic_capability_report
            .as_ref()
            .map(dynamic_capability_observation)
            .transpose()
        {
            Ok(observation) => observation,
            Err(error) => {
                return Ok(Response::new(RunningStatusResponse {
                    success: false,
                    status_message: error.to_string(),
                    effective_cpu_threads: None,
                    worker_policy_generation: 0,
                }));
            }
        };
        // A benchmark report carried on a heartbeat is a verified claim, not a
        // liveness signal. Nodepool re-validates it from the raw samples: a
        // malformed report fails the beat (mirroring the capability report above)
        // so a bad claim is never silently dropped, and a valid one updates the
        // stored report without requiring a full re-registration.
        let heartbeat_benchmark = match verify_worker_benchmark_report(req.benchmark_report) {
            Ok(json) => json,
            Err(message) => {
                return Ok(Response::new(RunningStatusResponse {
                    success: false,
                    status_message: message,
                    effective_cpu_threads: None,
                    worker_policy_generation: 0,
                }));
            }
        };
        if let Some(json) = heartbeat_benchmark {
            self.state
                .node_manager
                .update_worker_benchmark(&worker_id, &json)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        // A resource observation on a heartbeat is a fresh host snapshot.
        // Nodepool validates it from the envelope and field checks; a valid one
        // refreshes the stored snapshot, a malformed one fails the beat. A beat
        // without one leaves the prior snapshot untouched (it is short-lived and
        // its own TTL decides freshness downstream).
        let heartbeat_observation =
            match verify_worker_resource_observation(req.resource_observation) {
                Ok(json) => json,
                Err(message) => {
                    return Ok(Response::new(RunningStatusResponse {
                        success: false,
                        status_message: message,
                        effective_cpu_threads: None,
                        worker_policy_generation: 0,
                    }));
                }
            };
        if let Some(json) = heartbeat_observation {
            self.state
                .node_manager
                .update_worker_resource_observation(&worker_id, &json)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        let heartbeat_result = if let Some((capabilities_json, digest, ready, readiness_reason)) =
            dynamic_observation.as_ref()
        {
            self.state
                .node_manager
                .update_heartbeat_with_dynamic_capabilities(
                    &worker_id,
                    &req.status,
                    u.cpu_percent as f64,
                    u.memory_percent as f64,
                    u.gpu_percent as f64,
                    u.vram_percent as f64,
                    capabilities_json,
                    digest,
                    *ready,
                    readiness_reason.as_deref(),
                )
                .await
        } else {
            self.state
                .node_manager
                .update_heartbeat(
                    &worker_id,
                    &req.status,
                    u.cpu_percent as f64,
                    u.memory_percent as f64,
                    u.gpu_percent as f64,
                    u.vram_percent as f64,
                )
                .await
        };
        match heartbeat_result {
            Ok(_) => Ok(Response::new(RunningStatusResponse {
                success: true,
                status_message: "OK".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            })),
            Err(e) => Ok(Response::new(RunningStatusResponse {
                success: false,
                status_message: e.to_string(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            })),
        }
    }

    async fn validate_general_compute_transfer_lease(
        &self,
        request: Request<ValidateGeneralComputeTransferLeaseRequest>,
    ) -> Result<Response<ValidateGeneralComputeTransferLeaseResponse>, Status> {
        let request = request.into_inner();
        if hivemind_proto::validate_general_compute_transfer_lease_request(&request).is_err() {
            return Ok(Response::new(ValidateGeneralComputeTransferLeaseResponse {
                success: false,
                status_message: "invalid transfer lease request".into(),
            }));
        }
        let verifier = hivemind_auth::worker_execution::WorkerExecutionVerifier::from_pem(
            &self.state.worker_execution_public_key_pem,
        )
        .map_err(|error| Status::internal(error.to_string()))?;
        let claims = match verifier.decode_execution_claims(&request.token) {
            Ok(claims) => claims,
            Err(_) => {
                return Ok(Response::new(ValidateGeneralComputeTransferLeaseResponse {
                    success: false,
                    status_message: "invalid worker execution token".into(),
                }));
            }
        };
        if claims.claims.role.as_deref() != Some("worker-execution")
            || claims.claims.task_id.as_deref() != Some(request.task_id.as_str())
            || claims.claims.worker_id.as_deref() != Some(request.worker_id.as_str())
            || claims.execution_id.as_deref() != Some(request.execution_id.as_str())
            || claims.attempt_id.as_deref() != Some(request.attempt_id.as_str())
            || claims.idempotency_key.as_deref() != Some(request.idempotency_key.as_str())
            || claims.request_digest.as_deref() != Some(request.request_digest.as_str())
            || claims.transfer_generation != Some(request.transfer_generation)
        {
            return Ok(Response::new(ValidateGeneralComputeTransferLeaseResponse {
                success: false,
                status_message: "worker execution token is not bound to this transfer lease".into(),
            }));
        }

        let lease = self
            .state
            .scheduler
            .general_compute_transfer_lease(&request.task_id)
            .await
            .map_err(|error| Status::internal(error.to_string()))?;
        let active = lease.is_some_and(|lease| {
            lease.generation == request.transfer_generation
                && lease.matches_assignment(
                    &request.task_id,
                    &request.execution_id,
                    &request.attempt_id,
                    &request.worker_id,
                )
        });
        Ok(Response::new(ValidateGeneralComputeTransferLeaseResponse {
            success: active,
            status_message: if active {
                "active".into()
            } else {
                "transfer lease is no longer active".into()
            },
        }))
    }

    async fn task_output_upload(
        &self,
        request: Request<TaskOutputUploadRequest>,
    ) -> Result<Response<TaskOutputUploadResponse>, Status> {
        let req = request.into_inner();
        if let Err(status_message) = validate_worker_report_task_id(&req.task_id) {
            return Ok(Response::new(TaskOutputUploadResponse {
                success: false,
                status_message: status_message.into(),
            }));
        }
        if req.output.len() > MAX_TASK_OUTPUT_BYTES {
            return Ok(Response::new(TaskOutputUploadResponse {
                success: false,
                status_message: format!("Task output exceeds {} byte limit", MAX_TASK_OUTPUT_BYTES),
            }));
        }
        match self
            .authorize_worker_report(&req.token, &req.worker_id)
            .await?
        {
            ReportAuthorization::Authorized => {}
            ReportAuthorization::Denied(status_message) => {
                return Ok(Response::new(TaskOutputUploadResponse {
                    success: false,
                    status_message,
                }));
            }
        }

        if req.retry_count < 0 {
            return Ok(Response::new(TaskOutputUploadResponse {
                success: false,
                status_message: "retry_count must not be negative".into(),
            }));
        }
        match self
            .state
            .scheduler
            .record_task_output_for_worker_attempt(
                &req.task_id,
                &req.worker_id,
                req.retry_count,
                &req.output,
            )
            .await
        {
            Ok(Some(_)) => Ok(Response::new(TaskOutputUploadResponse {
                success: true,
                status_message: "OK".into(),
            })),
            Ok(None) => Ok(Response::new(TaskOutputUploadResponse {
                success: false,
                status_message: "task assignment changed or retry_count is stale".into(),
            })),
            Err(e) => Ok(Response::new(TaskOutputUploadResponse {
                success: false,
                status_message: e.to_string(),
            })),
        }
    }

    async fn task_result_upload(
        &self,
        request: Request<TaskResultUploadRequest>,
    ) -> Result<Response<TaskResultUploadResponse>, Status> {
        let req = request.into_inner();
        if let Err(status_message) = validate_worker_report_task_id(&req.task_id) {
            return Ok(Response::new(TaskResultUploadResponse {
                success: false,
                status_message: status_message.into(),
            }));
        }
        if req.result_torrent.trim().is_empty() {
            return Ok(Response::new(TaskResultUploadResponse {
                success: false,
                status_message: "Result reference is required".into(),
            }));
        }
        if req.result_torrent.len() > MAX_RESULT_REFERENCE_BYTES {
            return Ok(Response::new(TaskResultUploadResponse {
                success: false,
                status_message: format!(
                    "Result reference exceeds {} byte limit",
                    MAX_RESULT_REFERENCE_BYTES
                ),
            }));
        }
        match self
            .authorize_worker_report(&req.token, &req.worker_id)
            .await?
        {
            ReportAuthorization::Authorized => {}
            ReportAuthorization::Denied(status_message) => {
                return Ok(Response::new(TaskResultUploadResponse {
                    success: false,
                    status_message,
                }));
            }
        }

        if req.retry_count < 0 {
            return Ok(Response::new(TaskResultUploadResponse {
                success: false,
                status_message: "retry_count must not be negative".into(),
            }));
        }
        match self
            .state
            .scheduler
            .complete_task_result_for_worker_attempt(
                &req.task_id,
                &req.worker_id,
                req.retry_count,
                &req.result_torrent,
            )
            .await
        {
            Ok(Some(_)) => {
                if let Err(status) = self
                    .register_reported_artifact_ref(&req.task_id, &req.result_torrent)
                    .await
                {
                    return Ok(Response::new(TaskResultUploadResponse {
                        success: false,
                        status_message: status.to_string(),
                    }));
                }
                Ok(Response::new(TaskResultUploadResponse {
                    success: true,
                    status_message: "OK".into(),
                }))
            }
            Ok(None) => Ok(Response::new(TaskResultUploadResponse {
                success: false,
                status_message: "task assignment changed or retry_count is stale".into(),
            })),
            Err(e) => Ok(Response::new(TaskResultUploadResponse {
                success: false,
                status_message: e.to_string(),
            })),
        }
    }

    async fn task_usage(
        &self,
        request: Request<TaskUsageRequest>,
    ) -> Result<Response<TaskUsageResponse>, Status> {
        let req = request.into_inner();
        if let Err(status_message) = validate_worker_report_task_id(&req.task_id) {
            return Ok(Response::new(TaskUsageResponse {
                success: false,
                status_message: status_message.into(),
            }));
        }
        let Some(usage) = req.usage else {
            return Ok(Response::new(TaskUsageResponse {
                success: false,
                status_message: "Usage payload is required".into(),
            }));
        };
        if !resource_usage_is_finite(&usage) {
            return Ok(Response::new(TaskUsageResponse {
                success: false,
                status_message: "Task usage contains non-finite values".into(),
            }));
        }
        match self
            .authorize_worker_report(&req.token, &req.worker_id)
            .await?
        {
            ReportAuthorization::Authorized => {}
            ReportAuthorization::Denied(status_message) => {
                return Ok(Response::new(TaskUsageResponse {
                    success: false,
                    status_message,
                }));
            }
        }

        if req.retry_count < 0 {
            return Ok(Response::new(TaskUsageResponse {
                success: false,
                status_message: "retry_count must not be negative".into(),
            }));
        }
        // The execution observation, when present, is a worker claim about this
        // attempt. Validate it fail-closed before the beat: a malformed payload
        // fails the beat rather than clobbering a previously stored reading.
        let observation = match verify_worker_execution_observation(req.execution_observation) {
            Ok(observation) => observation,
            Err(status_message) => {
                return Ok(Response::new(TaskUsageResponse {
                    success: false,
                    status_message,
                }));
            }
        };
        match self
            .state
            .scheduler
            .update_task_resource_usage_for_worker_attempt(
                &req.task_id,
                &req.worker_id,
                req.retry_count,
                usage.cpu_percent as f64,
                usage.memory_percent as f64,
                usage.gpu_percent as f64,
                usage.vram_percent as f64,
            )
            .await
        {
            Ok(true) => {
                // The usage beat accepted; persist the observation for the same
                // attempt. A stale write is a no-op (the attempt changed), so it
                // does not fail the beat; a storage error does.
                if let Some(observation) = observation {
                    match self
                        .state
                        .scheduler
                        .record_execution_observation_for_worker_attempt(
                            &req.task_id,
                            &req.worker_id,
                            req.retry_count,
                            Some(observation.as_str()),
                        )
                        .await
                    {
                        Ok(false) => {
                            tracing::debug!(
                                task_id = %req.task_id,
                                worker_id = %req.worker_id,
                                "execution observation arrived after the active attempt changed; leaving stored value untouched"
                            );
                        }
                        Ok(true) => {}
                        Err(error) => {
                            return Ok(Response::new(TaskUsageResponse {
                                success: false,
                                status_message: format!(
                                    "stored usage but failed to store the execution observation: {error}"
                                ),
                            }));
                        }
                    }
                }
                Ok(Response::new(TaskUsageResponse {
                    success: true,
                    status_message: "OK".into(),
                }))
            }
            Ok(false) => Ok(Response::new(TaskUsageResponse {
                success: false,
                status_message: "task assignment changed or retry_count is stale".into(),
            })),
            Err(e) => Ok(Response::new(TaskUsageResponse {
                success: false,
                status_message: e.to_string(),
            })),
        }
    }

    async fn list_workers(
        &self,
        request: Request<ListWorkersRequest>,
    ) -> Result<Response<ListWorkersResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let workers = self
            .state
            .node_manager
            .list_workers(req.include_offline)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let workers = if is_admin(&claims.sub) {
            workers
        } else {
            workers
                .into_iter()
                .filter(|worker| worker.username == claims.sub)
                .collect()
        };
        Ok(Response::new(ListWorkersResponse {
            success: true,
            status_message: "OK".into(),
            workers: workers.into_iter().map(worker_info_from_model).collect(),
        }))
    }

    async fn remove_worker(
        &self,
        request: Request<RemoveWorkerRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        let req = request.into_inner();
        let worker_id = req.worker_id.trim();
        if !is_safe_worker_id(worker_id) {
            return Ok(Response::new(StatusResponse {
                success: false,
                status_message: "Invalid worker_id".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }));
        }
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let worker = self
            .state
            .node_manager
            .get_worker(worker_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let Some(worker) = worker else {
            return Ok(Response::new(StatusResponse {
                success: false,
                status_message: "Worker not found".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }));
        };
        if worker.username != claims.sub && !is_admin(&claims.sub) {
            return Ok(Response::new(StatusResponse {
                success: false,
                status_message: "Not authorized".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }));
        }
        let removed = self
            .state
            .node_manager
            .remove_worker(worker_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(StatusResponse {
            success: removed,
            status_message: if removed { "OK" } else { "Worker not found" }.into(),
            effective_cpu_threads: None,
            worker_policy_generation: 0,
        }))
    }

    async fn get_performance_contract(
        &self,
        request: Request<hivemind_proto::GetPerformanceContractRequest>,
    ) -> Result<Response<hivemind_proto::GetPerformanceContractResponse>, Status> {
        let req = request.into_inner();
        self.state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        Ok(Response::new(
            hivemind_proto::GetPerformanceContractResponse {
                success: true,
                status_message: "OK".into(),
                supported: true,
                protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
                score_suite: hivemind_models::observations::HARDWARE_SUITE.to_string(),
                max_cpu_threads: hivemind_models::observations::BENCHMARK_MAX_THREADS as i32,
                benchmark_ttl_seconds: hivemind_models::observations::BENCHMARK_TTL_SECONDS,
                resource_ttl_seconds: hivemind_models::observations::RESOURCE_TTL_SECONDS,
            },
        ))
    }
}

// MasterNodeService
pub struct GrpcMasterNodeService {
    state: Arc<NodepoolState>,
}
impl GrpcMasterNodeService {
    /// Creates a task owned by `owner`. The caller has authenticated the owner. The RPC and the job runner
    /// both come through here, so validation and balance checks are the same for both.
    pub(crate) async fn create_task_for_owner(
        &self,
        owner: &str,
        req: UploadTaskRequest,
    ) -> Result<Response<UploadTaskResponse>, Status> {
        let runtime = req.runtime.trim().to_owned();
        if !is_safe_task_id(&req.task_id) {
            return Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: "task_id is required and must be a safe file name".into(),
            }));
        }
        if let Err(message) = validate_runtime_contract_with_manifest(
            &runtime,
            &req.task_source,
            &req.general_compute_manifest_json,
            &req.managed_gpu_manifest_json,
            &req.torrent,
            req.max_cpt,
        ) {
            return Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: message.into(),
            }));
        }
        if runtime == "production_sandboxed_dsl" {
            if req.managed_dsl_backend_id.trim().is_empty() {
                return Ok(Response::new(UploadTaskResponse {
                    success: false,
                    status_message: "production_sandboxed_dsl requires managed_dsl_backend_id"
                        .into(),
                }));
            }
            if req.managed_dsl_semantics_manifest_sha256
                != general_compute_runtime::MANAGED_DSL_SEMANTICS_MANIFEST_SHA256
            {
                return Ok(Response::new(UploadTaskResponse {
                    success: false,
                    status_message:
                        "production_sandboxed_dsl requires the canonical semantics digest".into(),
                }));
            }
        } else if !req.managed_dsl_backend_id.is_empty()
            || !req.managed_dsl_semantics_manifest_sha256.is_empty()
        {
            return Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: "managed DSL identity requires runtime production_sandboxed_dsl"
                    .into(),
            }));
        }
        if self
            .state
            .scheduler
            .get_task(&req.task_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .is_some()
        {
            return Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: "task_id already exists".into(),
            }));
        }
        let r = req.requirements.unwrap_or_default();
        if let Err(message) = validate_task_submission_resources(&r, req.host_count, req.max_cpt) {
            return Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: message.into(),
            }));
        }

        // Nodepool stores the legacy input reference only for legacy/managed
        // tasks. General-compute requests carry source and input artifacts in
        // their validated manifest and must not fall back to `torrent`.
        if let Err(message) = validate_task_input_contract(
            &runtime,
            &req.torrent,
            &req.general_compute_manifest_json,
            &req.managed_gpu_manifest_json,
        ) {
            return Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: message.into(),
            }));
        }
        let expected_btih = None;
        let managed_v1_runtime = hivemind_models::is_usage_settled(Some(&runtime));
        let managed_runtime = managed_v1_runtime || runtime == "production_sandboxed_dsl";
        if managed_v1_runtime
            && self.state.managed_consensus_rollout_mode == ManagedConsensusRolloutMode::Disabled
        {
            return Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: format!("{runtime} requires managed consensus"),
            }));
        }
        if req.p2p_artifacts {
            let has_artifacts = runtime == "hcode"
                && general_compute_runtime::hcode_artifacts::parse_input(&req.torrent)
                    .ok()
                    .flatten()
                    .is_some_and(|inputs| !inputs.artifacts.is_empty());
            if !has_artifacts {
                return Ok(Response::new(UploadTaskResponse {
                    success: false,
                    status_message: "p2p_artifacts requires an hcode task with tensor artifacts"
                        .into(),
                }));
            }
        }
        let explicit_consensus_policy = req.managed_consensus_version > 0
            || req.managed_replica_count > 0
            || req.managed_quorum > 0;
        if explicit_consensus_policy && !managed_runtime {
            return Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: "managed consensus policy requires a managed DSL runtime".into(),
            }));
        }
        if explicit_consensus_policy
            && self.state.managed_consensus_rollout_mode == ManagedConsensusRolloutMode::Disabled
        {
            return Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: "managed consensus is disabled for new tasks".into(),
            }));
        }
        let consensus_requested = managed_runtime
            && self.state.managed_consensus_rollout_mode != ManagedConsensusRolloutMode::Disabled;
        let consensus_version = if consensus_requested {
            if req.managed_consensus_version == 0 {
                1
            } else {
                req.managed_consensus_version
            }
        } else {
            0
        };
        let requested_replica_count =
            match checked_consensus_u16(req.managed_replica_count, "replica count") {
                Ok(value) => value,
                Err(message) => {
                    return Ok(Response::new(UploadTaskResponse {
                        success: false,
                        status_message: message,
                    }));
                }
            };
        let consensus_replica_count = if requested_replica_count == 0 {
            self.state.managed_consensus_replica_count
        } else {
            requested_replica_count
        };
        let requested_quorum = match checked_consensus_u16(req.managed_quorum, "quorum") {
            Ok(value) => value,
            Err(message) => {
                return Ok(Response::new(UploadTaskResponse {
                    success: false,
                    status_message: message,
                }));
            }
        };
        let consensus_quorum = if requested_quorum == 0 {
            self.state.managed_consensus_quorum
        } else {
            requested_quorum
        };
        if consensus_requested {
            if consensus_version != 1 {
                return Ok(Response::new(UploadTaskResponse {
                    success: false,
                    status_message: "unsupported managed consensus protocol version".into(),
                }));
            }
            if consensus_replica_count > self.state.managed_consensus_max_replicas {
                return Ok(Response::new(UploadTaskResponse {
                    success: false,
                    status_message: format!(
                        "managed consensus replica count exceeds the configured maximum of {}",
                        self.state.managed_consensus_max_replicas
                    ),
                }));
            }
            if let Err(error) = hivemind_managed_consensus::QuorumPolicy::new(
                consensus_replica_count,
                consensus_quorum,
            ) {
                return Ok(Response::new(UploadTaskResponse {
                    success: false,
                    status_message: format!("invalid managed consensus policy: {error}"),
                }));
            }
        }

        // V1 requires a positive allowance for every replica, even in
        // shadow-only observe mode where no financial hold is created.
        let managed_v1_hold = if managed_v1_runtime {
            match managed_v1_total_budget_hold(req.max_cpt, consensus_replica_count) {
                Ok((_, _, _, held_total_cpt)) => Some(held_total_cpt),
                Err(error) => {
                    return Ok(Response::new(UploadTaskResponse {
                        success: false,
                        status_message: error.to_string(),
                    }));
                }
            }
        } else {
            None
        };
        // Balance admission is only a preflight check. Enforce-mode v1 splits
        // the task-total, fee-inclusive max_cpt across all consensus replicas;
        // the scheduler repeats the check and deduction atomically when it
        // creates the attempt. Observe mode remains shadow-only.
        let balance_requirement = if managed_v1_runtime
            && self.state.managed_consensus_rollout_mode == ManagedConsensusRolloutMode::Observe
        {
            None
        } else if let Some(held_total_cpt) = managed_v1_hold {
            Some((held_total_cpt, "the hcode total task budget"))
        } else if req.max_cpt > 0 {
            Some((req.max_cpt, "max_cpt"))
        } else {
            None
        };
        if let Some((required_balance, description)) = balance_requirement {
            let balance: Option<i64> = sqlx::query_scalar(
                "SELECT balance FROM users WHERE username = $1 AND is_active = true",
            )
            .bind(owner)
            .fetch_optional(&self.state.scheduler.database().pool)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
            match balance {
                Some(balance) if balance >= required_balance => {}
                Some(_) => {
                    return Ok(Response::new(UploadTaskResponse {
                        success: false,
                        status_message: format!(
                            "insufficient balance: need {} CPT to cover {}",
                            required_balance, description
                        ),
                    }));
                }
                None => {
                    return Ok(Response::new(UploadTaskResponse {
                        success: false,
                        status_message: "account not found or inactive".into(),
                    }));
                }
            }
        }

        let task = Task {
            id: uuid::Uuid::new_v4(),
            task_id: req.task_id,
            owner: owner.to_owned(),
            worker_id: None,
            worker_ip: None,
            status: TaskStatus::Pending,
            status_message: consensus_requested
                .then_some(MANAGED_CONSENSUS_POLICY_PENDING_MESSAGE.to_owned()),
            output: None,
            result_torrent: None,
            torrent_source: if runtime
                == general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION
                || runtime == "general-compute-v1alpha1"
            {
                None
            } else {
                Some(req.torrent)
            },
            runtime: if runtime.is_empty() {
                None
            } else {
                Some(runtime)
            },
            task_source: if req.task_source.trim().is_empty() {
                None
            } else {
                Some(req.task_source)
            },
            general_compute_manifest_json: if req.general_compute_manifest_json.is_empty() {
                None
            } else {
                Some(req.general_compute_manifest_json)
            },
            managed_gpu_manifest_json: if req.managed_gpu_manifest_json.is_empty() {
                None
            } else {
                Some(req.managed_gpu_manifest_json)
            },
            managed_dsl_backend_id: if req.managed_dsl_backend_id.trim().is_empty() {
                None
            } else {
                Some(req.managed_dsl_backend_id)
            },
            managed_dsl_semantics_manifest_sha256: if req
                .managed_dsl_semantics_manifest_sha256
                .trim()
                .is_empty()
            {
                None
            } else {
                Some(req.managed_dsl_semantics_manifest_sha256)
            },
            expected_btih,
            cpu_usage: 0.0,
            memory_usage: 0.0,
            gpu_usage: 0.0,
            gpu_memory_usage: 0.0,
            req_cpu_score: r.cpu_score,
            req_gpu_score: r.gpu_score,
            req_memory_gb: (r.memory_mb / 1024) as i32,
            req_gpu_memory_gb: (r.vram_mb / 1024) as i32,
            req_storage_gb: r.storage_total_gb,
            host_count: req.host_count,
            max_cpt: req.max_cpt,
            billing_settled: false,
            billed_amount: 0,
            managed_executed_ops: 0,
            managed_output_bytes: 0,
            managed_receipt_json: None,
            retry_count: 0,
            // A platform-funded retry account does not exist yet. Never start
            // another owner-paid managed-function consensus attempt.
            max_retries: if managed_v1_runtime { 0 } else { 3 },
            deadline: None,
            deterministic: consensus_requested,
            side_effects: false,
            priority: 0,
            cpu_time_ms: 0,
            wall_time_ms: 0,
            peak_memory_mb: 0,
            download_bytes: 0,
            cache_hits: 0,
            execution_observation_json: None,
            created_at: chrono::Utc::now(),
            last_update: chrono::Utc::now(),
            completed_at: None,
        };
        let p2p_artifacts = req.p2p_artifacts;
        if !req.output_recipient_key.is_empty() || !req.output_salt.is_empty() {
            let stored = output_storage(&self.state)
                .set_task_key(
                    &task.task_id,
                    &task.owner,
                    &req.output_recipient_key,
                    &req.output_salt,
                    req.output_retention_secs,
                )
                .await;
            if let Err(error) = stored {
                return Ok(Response::new(UploadTaskResponse {
                    success: false,
                    status_message: format!("output storage request rejected: {error}"),
                }));
            }
        }
        match self.state.scheduler.create_task(&task).await {
            Ok(t) => {
                if p2p_artifacts {
                    // The artifacts cannot be complete before upload, so the task
                    // cannot dispatch between create and this switch.
                    let marked = self
                        .state
                        .scheduler
                        .set_hcode_artifact_transport(&t.task_id, true)
                        .await;
                    if !matches!(marked, Ok(rows) if rows > 0) {
                        tracing::error!(task_id = %t.task_id, "failed to select p2p artifact transport");
                        let _ = self
                            .state
                            .scheduler
                            .fail_task(&t.task_id, "p2p artifact transport could not be selected")
                            .await;
                        return Ok(Response::new(UploadTaskResponse {
                            success: false,
                            status_message: "p2p artifact transport could not be selected".into(),
                        }));
                    }
                }
                if consensus_requested {
                    if let Err(error) = self
                        .state
                        .scheduler
                        .set_managed_consensus_policy(
                            &t.task_id,
                            consensus_version,
                            consensus_replica_count,
                            consensus_quorum,
                            self.state.managed_consensus_rollout_mode.as_str(),
                        )
                        .await
                    {
                        tracing::error!(
                            task_id = %t.task_id,
                            error = %error,
                            "failed to persist managed consensus policy"
                        );
                        if let Err(failure) = self
                            .state
                            .scheduler
                            .fail_task(
                                &t.task_id,
                                "managed consensus policy could not be persisted",
                            )
                            .await
                        {
                            tracing::error!(
                                task_id = %t.task_id,
                                error = %failure,
                                "failed to quarantine task after consensus policy persistence failure"
                            );
                        }
                        return Ok(Response::new(UploadTaskResponse {
                            success: false,
                            status_message: "managed consensus policy could not be persisted"
                                .into(),
                        }));
                    }
                }
                tracing::info!("Task {} created via gRPC", t.task_id);
                Ok(Response::new(UploadTaskResponse {
                    success: true,
                    status_message: format!("Task {} created", t.task_id),
                }))
            }
            Err(e) => Ok(Response::new(UploadTaskResponse {
                success: false,
                status_message: task_create_error_message(&e),
            })),
        }
    }

    /// Stops a task owned by `owner`. The caller has authenticated the owner.
    pub(crate) async fn stop_task_for_owner(
        &self,
        owner: &str,
        task_id: &str,
    ) -> Result<Response<StopTaskResponse>, Status> {
        if !is_safe_task_id(task_id) {
            return Err(Status::invalid_argument("Invalid task_id"));
        }
        match self.state.scheduler.get_task(task_id).await {
            Ok(Some(t)) if t.owner != owner => {
                return Ok(Response::new(StopTaskResponse {
                    success: false,
                    status_message: "Not authorized".into(),
                }));
            }
            // A finished task has nothing left to stop. Say so, instead of passing the storage error from the
            // cancellation on to the user.
            Ok(Some(t))
                if matches!(
                    t.status,
                    TaskStatus::Completed
                        | TaskStatus::Failed
                        | TaskStatus::Cancelled
                        | TaskStatus::TimedOut
                ) =>
            {
                return Ok(Response::new(StopTaskResponse {
                    success: false,
                    status_message: format!(
                        "Task has already finished (status: {})",
                        t.status.as_str()
                    ),
                }));
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return Ok(Response::new(StopTaskResponse {
                    success: false,
                    status_message: "Not found".into(),
                }));
            }
            Err(e) => return Err(Status::internal(e.to_string())),
        }
        let consensus_attempt = self
            .state
            .scheduler
            .managed_consensus_attempt_for_task(task_id)
            .await
            .map_err(|error| Status::internal(error.to_string()))?;
        let consensus_targets = if let Some(attempt) = consensus_attempt {
            self.state
                .scheduler
                .managed_consensus_stop_targets(task_id, attempt.id)
                .await
                .map_err(|error| Status::internal(error.to_string()))?
        } else {
            Vec::new()
        };
        match self.state.scheduler.cancel_task(task_id).await {
            Ok(task) => {
                if let Some(dispatcher) = self.state.dispatcher.as_ref() {
                    dispatcher.cancel_session_delivery(&task);
                }
                let status_message = if consensus_targets.is_empty() {
                    let stop_dispatch = match worker_stop_credentials(
                        &self.state.worker_execution_private_key_pem,
                        &task,
                    ) {
                        Ok(credentials) => {
                            request_worker_stop(
                                &task,
                                &credentials.token,
                                credentials.attempt_id.as_deref(),
                                credentials.idempotency_key.as_deref(),
                            )
                            .await
                        }
                        Err(error) => {
                            tracing::warn!(
                                task_id = %task.task_id,
                                error = %error,
                                "Task cancellation recorded but the attempt-bound worker stop identity could not be created"
                            );
                            WorkerStopDispatch::NotConfirmed(
                                "managed execution identity is unavailable".into(),
                            )
                        }
                    };
                    match stop_dispatch {
                        WorkerStopDispatch::NotAssigned => "Task cancellation recorded".to_string(),
                        WorkerStopDispatch::Requested => {
                            "Task cancellation recorded; worker stop requested".to_string()
                        }
                        WorkerStopDispatch::NotConfirmed(message) => {
                            format!(
                                "Task cancellation recorded; worker stop not confirmed: {message}"
                            )
                        }
                    }
                } else {
                    // All at once, so that one Worker that is gone does not hold up the others.
                    let stops = consensus_targets.iter().map(|target| async {
                        let credentials = match worker_stop_credentials_for_consensus(
                            &self.state.worker_execution_private_key_pem,
                            &task,
                            target,
                        ) {
                            Ok(credentials) => credentials,
                            Err(error) => {
                                tracing::warn!(
                                    task_id = %task.task_id,
                                    worker_id = %target.worker_id,
                                    error = %error,
                                    "managed consensus cancellation identity could not be created"
                                );
                                return false;
                            }
                        };
                        let mut replica_task = task.clone();
                        replica_task.worker_id = Some(target.worker_id.clone());
                        replica_task.worker_ip = Some(target.worker_ip.clone());
                        match request_worker_stop(
                            &replica_task,
                            &credentials.token,
                            credentials.attempt_id.as_deref(),
                            credentials.idempotency_key.as_deref(),
                        )
                        .await
                        {
                            WorkerStopDispatch::Requested | WorkerStopDispatch::NotAssigned => true,
                            WorkerStopDispatch::NotConfirmed(message) => {
                                tracing::warn!(
                                    task_id = %task.task_id,
                                    worker_id = %target.worker_id,
                                    "managed consensus Worker stop was not confirmed: {}",
                                    message
                                );
                                false
                            }
                        }
                    });
                    let stopped = futures_util::future::join_all(stops).await;
                    let requested = stopped.iter().filter(|stopped| **stopped).count();
                    let failures = stopped.len() - requested;
                    if failures == 0 {
                        format!(
                            "Task cancellation recorded; worker stop requested for {requested}/{} consensus replicas",
                            consensus_targets.len()
                        )
                    } else {
                        format!(
                            "Task cancellation recorded; worker stop requested for {requested}/{} consensus replicas ({failures} not confirmed)",
                            consensus_targets.len()
                        )
                    }
                };
                Ok(Response::new(StopTaskResponse {
                    success: true,
                    status_message,
                }))
            }
            Err(e) => Ok(Response::new(StopTaskResponse {
                success: false,
                status_message: e.to_string(),
            })),
        }
    }

    pub fn new(state: Arc<NodepoolState>) -> Self {
        Self { state }
    }
}

pub struct GrpcBatchRuntimeService {
    state: Arc<NodepoolState>,
}

/// Nodepool artifact control plane and compatibility byte storage.
/// Uploads require an owner/admin session and immutable manifest coordinates;
/// hcode reads require an execution token and the current replica assignment.
/// The configured storage rate, `HIVEMIND_OUTPUT_CPT_PER_MIB_DAY`.
pub fn output_storage(state: &NodepoolState) -> OutputStorage {
    let rate = std::env::var("HIVEMIND_OUTPUT_CPT_PER_MIB_DAY")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(hivemind_task_scheduler::output_storage::DEFAULT_CPT_PER_MIB_DAY);
    OutputStorage::new(state.scheduler.database().pool.clone(), rate)
}

/// Relays sealed shards between Workers and back to the task owner.
pub struct GrpcOutputStorageService {
    state: Arc<NodepoolState>,
}

impl GrpcOutputStorageService {
    pub fn new(state: Arc<NodepoolState>) -> Self {
        Self { state }
    }

    async fn worker(&self, token: &str, worker_id: &str) -> Result<(), Status> {
        if !is_safe_worker_id(worker_id) {
            return Err(Status::invalid_argument("Invalid worker_id"));
        }
        let nodes = GrpcNodeManagerService::new(self.state.clone());
        match nodes.authorize_worker_report(token, worker_id).await? {
            ReportAuthorization::Authorized => Ok(()),
            ReportAuthorization::Denied(message) => Err(Status::permission_denied(message)),
        }
    }
}

fn storage_failure(error: anyhow::Error) -> Status {
    tracing::error!(error = %error, "output storage request failed");
    Status::internal("output storage is unavailable")
}

fn shard_ref(object_id: &str, index: u32) -> Result<(uuid::Uuid, i16), Status> {
    let object_id = uuid::Uuid::parse_str(object_id)
        .map_err(|_| Status::invalid_argument("invalid object_id"))?;
    let index = i16::try_from(index)
        .ok()
        .filter(|index| (0..5).contains(index))
        .ok_or_else(|| Status::invalid_argument("invalid shard index"))?;
    Ok((object_id, index))
}

#[tonic::async_trait]
impl hivemind_proto::output_storage_service_server::OutputStorageService
    for GrpcOutputStorageService
{
    async fn poll(
        &self,
        request: Request<hivemind_proto::StoragePollRequest>,
    ) -> Result<Response<hivemind_proto::StoragePollResponse>, Status> {
        let req = request.into_inner();
        self.worker(&req.token, &req.worker_id).await?;
        let pool = &self.state.scheduler.database().pool;
        let handovers = crate::pipeline_files::wanted_from(pool, &req.worker_id)
            .await
            .map_err(storage_failure)?
            .into_iter()
            .map(|file| hivemind_proto::StorageJob {
                kind: "handover".into(),
                object_id: file.id.to_string(),
                shard_index: 0,
                sha256: file.sha256,
                bytes: Vec::new(),
                size_bytes: file.size_bytes,
            });
        let jobs = output_storage(&self.state)
            .jobs_for(&req.worker_id)
            .await
            .map_err(storage_failure)?
            .into_iter()
            .map(|job| {
                let (kind, object_id, shard_index, sha256, bytes) = match job {
                    Job::Upload {
                        object_id,
                        sealed_sha256,
                    } => ("upload", object_id, 0, sealed_sha256, Vec::new()),
                    Job::Store {
                        object_id,
                        index,
                        sha256,
                        bytes,
                    } => ("store", object_id, index, sha256, bytes),
                    Job::Return {
                        object_id,
                        index,
                        sha256,
                    } => ("return", object_id, index, sha256, Vec::new()),
                    Job::Delete { object_id, index } => {
                        ("delete", object_id, index, String::new(), Vec::new())
                    }
                };
                hivemind_proto::StorageJob {
                    kind: kind.into(),
                    object_id: object_id.to_string(),
                    shard_index: shard_index as u32,
                    sha256,
                    bytes,
                    size_bytes: 0,
                }
            })
            .chain(handovers)
            .collect();
        Ok(Response::new(hivemind_proto::StoragePollResponse { jobs }))
    }

    async fn put_shard(
        &self,
        request: Request<hivemind_proto::PutShardRequest>,
    ) -> Result<Response<hivemind_proto::StorageAck>, Status> {
        let req = request.into_inner();
        self.worker(&req.token, &req.worker_id).await?;
        let (object_id, index) = shard_ref(&req.object_id, req.shard_index)?;
        let pool = &self.state.scheduler.database().pool;
        if let Some(accepted) =
            crate::pipeline_files::receive(pool, &req.worker_id, object_id, &req.bytes)
                .await
                .map_err(storage_failure)?
        {
            return Ok(Response::new(hivemind_proto::StorageAck { accepted }));
        }
        let accepted = output_storage(&self.state)
            .put_shard(&req.worker_id, object_id, index, &req.bytes)
            .await
            .map_err(storage_failure)?;
        Ok(Response::new(hivemind_proto::StorageAck { accepted }))
    }

    async fn confirm(
        &self,
        request: Request<hivemind_proto::ConfirmShardRequest>,
    ) -> Result<Response<hivemind_proto::StorageAck>, Status> {
        let req = request.into_inner();
        self.worker(&req.token, &req.worker_id).await?;
        let (object_id, index) = shard_ref(&req.object_id, req.shard_index)?;
        let storage = output_storage(&self.state);
        let accepted = if req.deleted {
            storage
                .confirm_deleted(&req.worker_id, object_id, index)
                .await
        } else {
            storage
                .accept_stored(&req.worker_id, object_id, index, &req.sha256)
                .await
        }
        .map_err(storage_failure)?;
        Ok(Response::new(hivemind_proto::StorageAck { accepted }))
    }

    async fn fetch_output(
        &self,
        request: Request<hivemind_proto::FetchOutputRequest>,
    ) -> Result<Response<hivemind_proto::FetchOutputResponse>, Status> {
        let req = request.into_inner();
        if !is_safe_task_id(&req.task_id) {
            return Err(Status::invalid_argument("Invalid task_id"));
        }
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let index = match req.shard_index {
            Some(index) => Some(
                i16::try_from(index)
                    .map_err(|_| Status::invalid_argument("invalid shard index"))?,
            ),
            None => None,
        };
        let storage = output_storage(&self.state);
        let Some(found) = storage
            .fetch(&claims.sub, &req.task_id, &req.name, index)
            .await
            .map_err(storage_failure)?
        else {
            let reason = storage
                .why_missing(&claims.sub, &req.task_id, &req.name)
                .await
                .map_err(storage_failure)?;
            return Err(Status::not_found(
                reason.unwrap_or_else(|| "output not found".into()),
            ));
        };
        Ok(Response::new(hivemind_proto::FetchOutputResponse {
            sealed_sha256: found.sealed_sha256,
            sealed_size: found.sealed_size,
            available_shards: found.available.into_iter().map(|i| i as u32).collect(),
            bytes: found.bytes.unwrap_or_default(),
            expires_at_unix_ms: found.expires_at.timestamp_millis(),
        }))
    }
}

pub struct GrpcGeneralComputeArtifactService {
    state: Arc<NodepoolState>,
}

impl GrpcGeneralComputeArtifactService {
    pub fn new(state: Arc<NodepoolState>) -> Self {
        Self { state }
    }

    /// Verify the Nodepool-issued execution token against the public key and
    /// its task binding. Shared by the byte download and the metadata-only
    /// authorization so neither can accept a token the other would reject.
    fn hcode_artifact_execution_claims(
        &self,
        req: &hivemind_proto::HcodeArtifactChunkDownload,
    ) -> Result<hivemind_auth::worker_execution::WorkerExecutionClaims, Status> {
        if !is_safe_task_id(&req.task_id)
            || req.offset < 0
            || req.token.len() > hivemind_proto::HCODE_ARTIFACT_EXECUTION_TOKEN_MAX_BYTES
        {
            return Err(Status::invalid_argument(
                "invalid hcode artifact chunk request",
            ));
        }
        general_compute_runtime::validate_artifact_id(&req.artifact_id)
            .map_err(Status::invalid_argument)?;
        let verifier = hivemind_auth::worker_execution::WorkerExecutionVerifier::from_pem(
            &self.state.worker_execution_public_key_pem,
        )
        .map_err(|_| Status::internal("Worker execution public key is invalid"))?;
        let claims = verifier
            .decode_execution_claims(&req.token)
            .map_err(|_| Status::unauthenticated("Invalid worker execution token"))?;
        if claims.claims.role.as_deref() != Some("worker-execution")
            || claims.claims.task_id.as_deref() != Some(req.task_id.as_str())
        {
            return Err(Status::permission_denied(
                "artifact access is not bound to this task",
            ));
        }
        Ok(claims)
    }
}

#[tonic::async_trait]
impl GeneralComputeArtifactService for GrpcGeneralComputeArtifactService {
    async fn download_hcode_chunk(
        &self,
        request: Request<hivemind_proto::HcodeArtifactChunkDownload>,
    ) -> Result<Response<hivemind_proto::HcodeArtifactChunkDownloadResponse>, Status> {
        let req = request.into_inner();
        let claims = self.hcode_artifact_execution_claims(&req)?;
        let bytes = self
            .state
            .scheduler
            .hcode_artifact_chunk_for_replica(&claims, &req.artifact_id, req.offset)
            .await
            .map_err(|error| Status::internal(error.to_string()))?
            .ok_or_else(|| {
                Status::permission_denied("artifact or active replica assignment is unavailable")
            })?;
        Ok(Response::new(
            hivemind_proto::HcodeArtifactChunkDownloadResponse { bytes },
        ))
    }

    /// Metadata-only authorization for one hcode artifact chunk. It re-runs
    /// the same live assignment gates as `DownloadHcodeChunk` through the
    /// shared repository predicate, but returns only immutable manifest
    /// metadata and no bytes. The reply is not a lease: each later P2P or CAS
    /// fetch must still pass the live gates on its own.
    async fn list_task_outputs(
        &self,
        request: Request<hivemind_proto::ListTaskOutputsRequest>,
    ) -> Result<Response<hivemind_proto::ListTaskOutputsResponse>, Status> {
        let req = request.into_inner();
        if !is_safe_task_id(&req.task_id) {
            return Err(Status::invalid_argument("Invalid task_id"));
        }
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        // Only the task's owner may see what it kept. A missing task and a
        // foreign task answer identically, so ids cannot be probed.
        let owned = matches!(
            self.state.scheduler.get_task(&req.task_id).await,
            Ok(Some(task)) if task.owner == claims.sub
        );
        if !owned {
            return Err(Status::not_found("task not found"));
        }
        let outputs = self
            .state
            .scheduler
            .task_output_artifacts(&req.task_id)
            .await
            .map_err(|error| {
                tracing::error!(task_id = %req.task_id, error = %error, "task outputs are unavailable");
                Status::internal("task outputs are unavailable")
            })?;
        Ok(Response::new(hivemind_proto::ListTaskOutputsResponse {
            outputs: outputs
                .into_iter()
                .map(|output| hivemind_proto::TaskOutputInfo {
                    name: output.name,
                    sha256: output.sha256,
                    size_bytes: output.size_bytes as i64,
                    holder_count: output.holder_worker_ids.len() as u32,
                })
                .collect(),
        }))
    }

    async fn authorize_hcode_chunk(
        &self,
        request: Request<hivemind_proto::HcodeArtifactChunkDownload>,
    ) -> Result<Response<hivemind_proto::HcodeArtifactChunkAuthorization>, Status> {
        let req = request.into_inner();
        let claims = self.hcode_artifact_execution_claims(&req)?;
        let authorization = self
            .state
            .scheduler
            .authorize_hcode_artifact_chunk(&claims, &req.artifact_id, req.offset)
            .await
            .map_err(|error| Status::internal(error.to_string()))?
            .ok_or_else(|| {
                Status::permission_denied("artifact or active replica assignment is unavailable")
            })?;
        Ok(Response::new(
            hivemind_proto::HcodeArtifactChunkAuthorization {
                artifact_sha256: authorization.artifact_sha256,
                artifact_size_bytes: authorization.artifact_size_bytes,
                chunk_sha256: authorization.chunk_sha256,
                chunk_size_bytes: authorization.chunk_size_bytes,
            },
        ))
    }

    async fn upload_chunk(
        &self,
        request: Request<GeneralComputeArtifactChunkUpload>,
    ) -> Result<Response<GeneralComputeArtifactChunkUploadResponse>, Status> {
        let req = request.into_inner();
        if !is_safe_task_id(&req.task_id) {
            return Err(Status::invalid_argument("Invalid task_id"));
        }
        hivemind_proto::validate_general_compute_artifact_chunk_upload(&req)
            .map_err(Status::invalid_argument)?;
        let size_bytes = u64::try_from(req.size_bytes)
            .map_err(|_| Status::invalid_argument("artifact chunk size is invalid"))?;

        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let task = self
            .state
            .scheduler
            .get_task(&req.task_id)
            .await
            .map_err(|error| Status::internal(error.to_string()))?
            .ok_or_else(|| Status::not_found("Task not found"))?;
        if claims.sub != task.owner && !is_admin(&claims.sub) {
            return Err(Status::permission_denied("Not authorized for task"));
        }
        if !matches!(
            task.status,
            TaskStatus::Pending | TaskStatus::Queued | TaskStatus::Assigned | TaskStatus::Running
        ) {
            return Err(Status::failed_precondition(
                "task is not accepting artifact chunks",
            ));
        }
        if !matches!(
            task.runtime.as_deref(),
            Some("general-compute-v1alpha1" | "hcode")
        ) {
            return Err(Status::failed_precondition(
                "task does not accept input artifacts",
            ));
        }

        self.state
            .scheduler
            .put_general_compute_artifact_chunk(
                &req.task_id,
                &req.artifact_id,
                u64::try_from(req.offset)
                    .map_err(|_| Status::invalid_argument("artifact chunk offset is invalid"))?,
                size_bytes,
                &req.sha256,
                &req.bytes,
            )
            .await
            .map_err(|error| {
                let message = error.to_string();
                if message.contains("conflicts") {
                    Status::already_exists(message)
                } else if message.contains("expired") {
                    Status::failed_precondition(message)
                } else if message.contains("manifest")
                    || message.contains("identity")
                    || message.contains("coordinates")
                    || message.contains("digest")
                    || message.contains("size")
                    || message.contains("limit")
                {
                    Status::invalid_argument(message)
                } else {
                    Status::internal(message)
                }
            })?;

        Ok(Response::new(GeneralComputeArtifactChunkUploadResponse {
            success: true,
            status_message: "Chunk persisted".into(),
            accepted_chunks: 1,
        }))
    }
}
impl GrpcBatchRuntimeService {
    pub fn new(state: Arc<NodepoolState>) -> Self {
        Self { state }
    }
}

#[tonic::async_trait]
impl MasterNodeService for GrpcMasterNodeService {
    async fn upload_task(
        &self,
        request: Request<UploadTaskRequest>,
    ) -> Result<Response<UploadTaskResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        self.create_task_for_owner(&claims.sub, req).await
    }

    async fn get_all_user_tasks(
        &self,
        request: Request<GetAllUserTasksRequest>,
    ) -> Result<Response<GetAllUserTasksResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if req.task_ids.len() > 100 || req.task_ids.iter().any(|id| !is_safe_task_id(id)) {
            return Err(Status::invalid_argument(
                "Provide at most 100 valid task IDs",
            ));
        }
        match self
            .state
            .scheduler
            .list_user_tasks(&claims.sub, &req.task_ids)
            .await
        {
            Ok(tasks) => {
                let pool = &self.state.scheduler.database().pool;
                let mut task_infos = Vec::with_capacity(tasks.len());
                for task in tasks {
                    task_infos.push(
                        task_info_from_task(pool, task)
                            .await
                            .map_err(|e| Status::internal(e.to_string()))?,
                    );
                }
                Ok(Response::new(GetAllUserTasksResponse { tasks: task_infos }))
            }
            Err(e) => Err(Status::internal(e.to_string())),
        }
    }

    async fn get_task_result(
        &self,
        request: Request<GetTaskResultRequest>,
    ) -> Result<Response<GetTaskResultResponse>, Status> {
        const RESULT_NOT_AVAILABLE_YET: &str =
            "Result is not available yet; the task has not completed";
        const MANAGED_OUTPUT_GUIDANCE: &str = "This managed-function task stores its output as a task log, not a result torrent; retrieve it from the task log or the artifact download endpoint";

        let req = request.into_inner();
        if !is_safe_task_id(&req.task_id) {
            return Err(Status::invalid_argument("Invalid task_id"));
        }
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        match self.state.scheduler.get_task(&req.task_id).await {
            Ok(Some(t)) => {
                if t.owner != claims.sub {
                    return Ok(Response::new(GetTaskResultResponse {
                        success: false,
                        status_message: "Not authorized".into(),
                        result_torrent: String::new(),
                        managed_gpu_result_json: Vec::new(),
                        managed_consensus: None,
                    }));
                }
                let managed_consensus = task_info_from_task(
                    &self.state.scheduler.database().pool,
                    t.clone(),
                )
                .await
                .map_err(|error| {
                    tracing::error!(task_id = %req.task_id, error = %error, "failed to load managed consensus summary");
                    Status::internal("managed consensus summary is unavailable")
                })?
                .managed_consensus;

                if t.runtime.as_deref().map(str::trim)
                    == Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION)
                {
                    let typed_result = self
                        .state
                        .scheduler
                        .managed_gpu_result_for_task(&req.task_id)
                        .await
                        .map_err(|error| {
                            tracing::error!(
                                task_id = %req.task_id,
                                error = %error,
                                "Nodepool refused to expose an invalid managed GPU result"
                            );
                            Status::internal("managed GPU result failed Nodepool validation")
                        })?;

                    if let Some(result_json) = typed_result {
                        let result = serde_json::from_slice::<ManagedGpuResult>(&result_json)
                            .map_err(|error| {
                                tracing::error!(
                                    task_id = %req.task_id,
                                    error = %error,
                                    "Nodepool result getter returned malformed managed GPU JSON"
                                );
                                Status::internal("managed GPU result is malformed")
                            })?;
                        let status_message = managed_gpu_result_status_message(&result);
                        return Ok(Response::new(GetTaskResultResponse {
                            success: result.status == ManagedGpuStatus::Completed,
                            status_message,
                            result_torrent: String::new(),
                            managed_gpu_result_json: result_json,
                            managed_consensus: managed_consensus.clone(),
                        }));
                    }

                    if t.status == TaskStatus::Completed {
                        tracing::error!(
                            task_id = %req.task_id,
                            "Completed managed GPU task has no Nodepool-validated typed result"
                        );
                        return Err(Status::internal(
                            "completed managed GPU task has no validated result",
                        ));
                    }

                    return Ok(Response::new(GetTaskResultResponse {
                        success: false,
                        status_message: match t.status {
                            TaskStatus::Observed => {
                                "Task was collected in observe-only mode; no user result or settlement is available".into()
                            }
                            TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::TimedOut => {
                                format!(
                                    "Task did not complete successfully (status: {}); no typed result is available",
                                    t.status.as_str()
                                )
                            }
                            _ => RESULT_NOT_AVAILABLE_YET.to_string(),
                        },
                        result_torrent: String::new(),
                        managed_gpu_result_json: Vec::new(),
                        managed_consensus: managed_consensus.clone(),
                    }));
                }

                let torrent_available = t
                    .result_torrent
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|torrent| !torrent.is_empty());
                match &t.status {
                    TaskStatus::Observed => {
                        return Ok(Response::new(GetTaskResultResponse {
                            success: false,
                            status_message: "Task was collected in observe-only mode; no user result or settlement is available".into(),
                            result_torrent: String::new(),
                            managed_gpu_result_json: Vec::new(),
                            managed_consensus: managed_consensus.clone(),
                        }));
                    }
                    TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::TimedOut => {
                        return Ok(Response::new(GetTaskResultResponse {
                            success: false,
                            status_message: format!(
                                "Task did not complete successfully (status: {}); no result is available",
                                t.status.as_str()
                            ),
                            result_torrent: String::new(),
                            managed_gpu_result_json: Vec::new(),
                            managed_consensus: managed_consensus.clone(),
                        }));
                    }
                    TaskStatus::Completed if torrent_available => {
                        return Ok(Response::new(GetTaskResultResponse {
                            success: true,
                            status_message: "OK".into(),
                            result_torrent: t.result_torrent.unwrap_or_default(),
                            managed_gpu_result_json: Vec::new(),
                            managed_consensus: managed_consensus.clone(),
                        }));
                    }
                    _ => {}
                }
                let status_message = match &t.status {
                    TaskStatus::Completed => MANAGED_OUTPUT_GUIDANCE.to_string(),
                    _ => RESULT_NOT_AVAILABLE_YET.to_string(),
                };
                Ok(Response::new(GetTaskResultResponse {
                    success: false,
                    status_message,
                    result_torrent: String::new(),
                    managed_gpu_result_json: Vec::new(),
                    managed_consensus: managed_consensus.clone(),
                }))
            }
            Ok(None) => Ok(Response::new(GetTaskResultResponse {
                success: false,
                status_message: "Not found".into(),
                result_torrent: String::new(),
                managed_gpu_result_json: Vec::new(),
                managed_consensus: None,
            })),
            Err(e) => Err(Status::internal(e.to_string())),
        }
    }

    async fn stop_task(
        &self,
        request: Request<StopTaskRequest>,
    ) -> Result<Response<StopTaskResponse>, Status> {
        let req = request.into_inner();
        if !is_safe_task_id(&req.task_id) {
            return Err(Status::invalid_argument("Invalid task_id"));
        }
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        self.stop_task_for_owner(&claims.sub, &req.task_id).await
    }

    async fn get_tasklog(
        &self,
        request: Request<TasklogRequest>,
    ) -> Result<Response<TasklogResponse>, Status> {
        let req = request.into_inner();
        if !is_safe_task_id(&req.task_id) {
            return Err(Status::invalid_argument("Invalid task_id"));
        }
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        match self.state.scheduler.get_task(&req.task_id).await {
            Ok(Some(t)) => {
                if t.owner != claims.sub {
                    return Ok(Response::new(TasklogResponse {
                        success: false,
                        log: "Not authorized".into(),
                    }));
                }
                Ok(Response::new(TasklogResponse {
                    success: true,
                    log: t.output.unwrap_or_default(),
                }))
            }
            Ok(None) => Ok(Response::new(TasklogResponse {
                success: false,
                log: "Not found".into(),
            })),
            Err(e) => Err(Status::internal(e.to_string())),
        }
    }

    async fn download_task_artifact(
        &self,
        request: Request<DownloadTaskArtifactRequest>,
    ) -> Result<Response<DownloadTaskArtifactResponse>, Status> {
        let req = request.into_inner();
        if !is_safe_task_id(&req.task_id) {
            return Err(Status::invalid_argument("Invalid task_id"));
        }
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let Some(task) = self
            .state
            .scheduler
            .get_task(&req.task_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
        else {
            return Ok(Response::new(DownloadTaskArtifactResponse {
                success: false,
                status_message: "Task not found".into(),
                filename: String::new(),
                content_type: String::new(),
                data: vec![],
            }));
        };
        if task.owner != claims.sub && !is_admin(&claims.sub) {
            return Ok(Response::new(DownloadTaskArtifactResponse {
                success: false,
                status_message: "Not authorized".into(),
                filename: String::new(),
                content_type: String::new(),
                data: vec![],
            }));
        }

        #[derive(sqlx::FromRow)]
        struct ArtifactRow {
            artifact_key: String,
            storage_path: String,
        }
        let requested_artifact_key = req.artifact_key.trim();
        if (!req.artifact_key.is_empty() && requested_artifact_key.is_empty())
            || requested_artifact_key.len() > 255
        {
            return Ok(Response::new(DownloadTaskArtifactResponse {
                success: false,
                status_message: "Invalid artifact key".into(),
                filename: String::new(),
                content_type: String::new(),
                data: vec![],
            }));
        }
        let artifact: Option<ArtifactRow> = if requested_artifact_key.is_empty() {
            sqlx::query_as(
                "SELECT artifact_key, storage_path
                 FROM artifacts
                 WHERE task_id = $1 AND status = 'ready'
                 ORDER BY created_at DESC
                 LIMIT 1",
            )
            .bind(&req.task_id)
            .fetch_optional(&self.state.scheduler.database().pool)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
        } else {
            sqlx::query_as(
                "SELECT artifact_key, storage_path
                 FROM artifacts
                 WHERE task_id = $1 AND artifact_key = $2 AND status = 'ready'
                 LIMIT 1",
            )
            .bind(&req.task_id)
            .bind(requested_artifact_key)
            .fetch_optional(&self.state.scheduler.database().pool)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
        };
        let Some(artifact) = artifact else {
            if requested_artifact_key.is_empty() {
                if let Some(output) = task.output.as_deref().filter(|value| !value.is_empty()) {
                    if output.len() <= MAX_DOWNLOAD_ARTIFACT_BYTES {
                        return Ok(Response::new(DownloadTaskArtifactResponse {
                            success: true,
                            status_message: "Task output artifact".into(),
                            filename: format!("{}-output.txt", task.task_id),
                            content_type: "text/plain; charset=utf-8".into(),
                            data: output.as_bytes().to_vec(),
                        }));
                    }
                }
            }
            return Ok(Response::new(DownloadTaskArtifactResponse {
                success: false,
                status_message: "Artifact not found".into(),
                filename: String::new(),
                content_type: String::new(),
                data: vec![],
            }));
        };
        let path = match canonical_artifact_path(
            &self.state.artifact_root,
            &PathBuf::from(&artifact.storage_path),
        )
        .await
        {
            Ok(path) => path,
            Err(status) => {
                return Ok(Response::new(DownloadTaskArtifactResponse {
                    success: false,
                    status_message: status.message().to_string(),
                    filename: String::new(),
                    content_type: String::new(),
                    data: vec![],
                }));
            }
        };
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata,
            Err(e) => {
                return Ok(Response::new(DownloadTaskArtifactResponse {
                    success: false,
                    status_message: format!("Failed to read artifact metadata: {e}"),
                    filename: String::new(),
                    content_type: String::new(),
                    data: vec![],
                }));
            }
        };
        if !metadata.is_file() {
            return Ok(Response::new(DownloadTaskArtifactResponse {
                success: false,
                status_message: "artifact storage path is not a file".into(),
                filename: String::new(),
                content_type: String::new(),
                data: vec![],
            }));
        }
        if metadata.len() > MAX_DOWNLOAD_ARTIFACT_BYTES as u64 {
            return Ok(Response::new(DownloadTaskArtifactResponse {
                success: false,
                status_message: format!(
                    "artifact is too large: {} bytes > {} bytes",
                    metadata.len(),
                    MAX_DOWNLOAD_ARTIFACT_BYTES
                ),
                filename: String::new(),
                content_type: String::new(),
                data: vec![],
            }));
        }
        let data = tokio::fs::read(&path)
            .await
            .map_err(|e| Status::internal(format!("Failed to read artifact: {}", e)))?;
        let filename = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(&artifact.artifact_key)
            .to_string();
        Ok(Response::new(DownloadTaskArtifactResponse {
            success: true,
            status_message: "OK".into(),
            filename,
            content_type: "application/octet-stream".into(),
            data,
        }))
    }

    // ============================================================
    // Admin RPCs
    // ============================================================

    async fn get_admin_billing_overview(
        &self,
        request: Request<GetAdminBillingOverviewRequest>,
    ) -> Result<Response<GetAdminBillingOverviewResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Ok(Response::new(GetAdminBillingOverviewResponse {
                success: false,
                status_message: "Forbidden".into(),
                total_payer_debit_cpt: 0,
                total_provider_credit_cpt: 0,
                total_platform_fee_cpt: 0,
                pending_billing_tasks: 0,
                currency: "CPT".into(),
            }));
        }
        let r: (i64, i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(CASE WHEN kind='payer_debit' THEN amount_cpt ELSE 0 END),0)::BIGINT, COALESCE(SUM(CASE WHEN kind='provider_credit' THEN amount_cpt ELSE 0 END),0)::BIGINT, COALESCE(SUM(CASE WHEN kind='platform_fee' THEN amount_cpt ELSE 0 END),0)::BIGINT FROM ledger_entries WHERE status='settled'"
        ).fetch_one(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        let pending: (i64,) = sqlx::query_as(
            "SELECT COUNT(*)::bigint FROM tasks WHERE billing_settled=false AND status IN ('COMPLETED','FAILED')"
        ).fetch_one(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(GetAdminBillingOverviewResponse {
            success: true,
            status_message: "OK".into(),
            total_payer_debit_cpt: r.0,
            total_provider_credit_cpt: r.1,
            total_platform_fee_cpt: r.2,
            pending_billing_tasks: pending.0,
            currency: "CPT".into(),
        }))
    }

    async fn get_admin_artifact_overview(
        &self,
        request: Request<GetAdminArtifactOverviewRequest>,
    ) -> Result<Response<GetAdminArtifactOverviewResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Ok(Response::new(GetAdminArtifactOverviewResponse {
                success: false,
                status_message: "Forbidden".into(),
                total_artifacts: 0,
                total_size_bytes: 0,
                dedup_hits: 0,
                resumable_artifacts: 0,
                expiring_in_24h: 0,
            }));
        }
        let r: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT COUNT(*)::bigint, COALESCE(SUM(size_bytes),0)::bigint, COALESCE(SUM(CASE WHEN dedup_hit THEN 1 ELSE 0 END),0)::bigint, COALESCE(SUM(CASE WHEN resume_supported THEN 1 ELSE 0 END),0)::bigint, COALESCE(SUM(CASE WHEN expires_at IS NOT NULL AND expires_at <= NOW() + INTERVAL '24 hours' THEN 1 ELSE 0 END),0)::bigint FROM artifacts WHERE status='ready'"
        ).fetch_one(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(GetAdminArtifactOverviewResponse {
            success: true,
            status_message: "OK".into(),
            total_artifacts: r.0,
            total_size_bytes: r.1,
            dedup_hits: r.2,
            resumable_artifacts: r.3,
            expiring_in_24h: r.4,
        }))
    }

    async fn cleanup_admin_artifacts(
        &self,
        request: Request<CleanupAdminArtifactsRequest>,
    ) -> Result<Response<CleanupAdminArtifactsResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Ok(Response::new(CleanupAdminArtifactsResponse {
                success: false,
                status_message: "Forbidden".into(),
                dry_run: req.dry_run,
                expired_candidates: 0,
                deleted_rows: 0,
                deleted_files: 0,
                file_delete_errors: 0,
            }));
        }
        let expired: (i64,) = sqlx::query_as("SELECT COUNT(*)::bigint FROM artifacts WHERE expires_at IS NOT NULL AND expires_at <= NOW()").fetch_one(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        if req.dry_run {
            return Ok(Response::new(CleanupAdminArtifactsResponse {
                success: true,
                status_message: "Dry run".into(),
                dry_run: true,
                expired_candidates: expired.0,
                deleted_rows: 0,
                deleted_files: 0,
                file_delete_errors: 0,
            }));
        }
        let deleted: u64 = sqlx::query(
            "DELETE FROM artifacts WHERE expires_at IS NOT NULL AND expires_at <= NOW()",
        )
        .execute(&self.state.scheduler.database().pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .rows_affected();
        Ok(Response::new(CleanupAdminArtifactsResponse {
            success: true,
            status_message: "OK".into(),
            dry_run: false,
            expired_candidates: expired.0,
            deleted_rows: deleted as i64,
            deleted_files: 0,
            file_delete_errors: 0,
        }))
    }

    async fn get_admin_scheduling_cache_metrics(
        &self,
        request: Request<GetAdminSchedulingCacheMetricsRequest>,
    ) -> Result<Response<GetAdminSchedulingCacheMetricsResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Ok(Response::new(GetAdminSchedulingCacheMetricsResponse {
                success: false,
                status_message: "Forbidden".into(),
                total_completed_tasks: 0,
                total_cache_hits: 0,
                cache_hit_rate: 0.0,
                top_workers: vec![],
            }));
        }
        let total: (i64, i64) = sqlx::query_as("SELECT COUNT(*)::bigint, COALESCE(SUM(cache_hits),0)::bigint FROM tasks WHERE status='COMPLETED'").fetch_one(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        let hit_rate = if total.0 > 0 {
            total.1 as f64 / total.0 as f64 * 100.0
        } else {
            0.0
        };
        #[derive(sqlx::FromRow)]
        struct CacheW {
            worker_id: String,
            completed_tasks: i64,
            cache_hits: i64,
            recent_completed_tasks_7d: i64,
        }
        let top: Vec<CacheW> = sqlx::query_as("SELECT w.worker_id, COUNT(*) FILTER(WHERE t.status='COMPLETED')::bigint as completed_tasks, COALESCE(SUM(t.cache_hits),0)::bigint as cache_hits, COUNT(*) FILTER(WHERE t.status='COMPLETED' AND t.completed_at >= NOW() - INTERVAL '7 days')::bigint as recent_completed_tasks_7d FROM worker_nodes w INNER JOIN tasks t ON t.worker_id = w.worker_id GROUP BY w.worker_id ORDER BY completed_tasks DESC LIMIT 10").fetch_all(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        let workers = top
            .into_iter()
            .map(|w| WorkerCacheAffinityMetric {
                worker_id: w.worker_id,
                completed_tasks: w.completed_tasks,
                cache_hits: w.cache_hits,
                recent_completed_tasks_7d: w.recent_completed_tasks_7d,
            })
            .collect();
        Ok(Response::new(GetAdminSchedulingCacheMetricsResponse {
            success: true,
            status_message: "OK".into(),
            total_completed_tasks: total.0,
            total_cache_hits: total.1,
            cache_hit_rate: hit_rate,
            top_workers: workers,
        }))
    }

    async fn get_admin_scheduling_cache_alert(
        &self,
        request: Request<GetAdminSchedulingCacheAlertRequest>,
    ) -> Result<Response<GetAdminSchedulingCacheAlertResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Ok(Response::new(GetAdminSchedulingCacheAlertResponse {
                success: false,
                status_message: "Forbidden".into(),
                low_threshold: 0.0,
                high_threshold: 0.0,
                cache_hit_rate: 0.0,
                severity: "unknown".into(),
                message: "Forbidden".into(),
            }));
        }
        let total: (i64, i64) = sqlx::query_as("SELECT COUNT(*)::bigint, COALESCE(SUM(cache_hits),0)::bigint FROM tasks WHERE status='COMPLETED'").fetch_one(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        let hit_rate = if total.0 > 0 {
            total.1 as f64 / total.0 as f64 * 100.0
        } else {
            0.0
        };
        let low = if req.low_threshold > 0.0 {
            req.low_threshold
        } else {
            5.0
        };
        let high = if req.high_threshold > 0.0 {
            req.high_threshold
        } else {
            80.0
        };
        let (severity, msg) = if hit_rate < low {
            (
                "critical",
                format!(
                    "Cache hit rate {:.1}% below low threshold {:.1}%",
                    hit_rate, low
                ),
            )
        } else if hit_rate > high {
            (
                "warning",
                format!(
                    "Cache hit rate {:.1}% above high threshold {:.1}%",
                    hit_rate, high
                ),
            )
        } else {
            (
                "normal",
                format!("Cache hit rate {:.1}% within range", hit_rate),
            )
        };
        Ok(Response::new(GetAdminSchedulingCacheAlertResponse {
            success: true,
            status_message: "OK".into(),
            low_threshold: low,
            high_threshold: high,
            cache_hit_rate: hit_rate,
            severity: severity.into(),
            message: msg,
        }))
    }

    async fn list_admin_scheduling_cache_anomalies(
        &self,
        request: Request<ListAdminSchedulingCacheAnomaliesRequest>,
    ) -> Result<Response<ListAdminSchedulingCacheAnomaliesResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Ok(Response::new(ListAdminSchedulingCacheAnomaliesResponse {
                success: false,
                status_message: "Forbidden".into(),
                entries: vec![],
            }));
        }
        let limit = req.limit.clamp(1, 100);
        #[derive(sqlx::FromRow)]
        struct A {
            severity: String,
            cache_hit_rate: f64,
            low_threshold: f64,
            high_threshold: f64,
            message: String,
            created_at: chrono::DateTime<chrono::Utc>,
        }
        let rows: Vec<A> = sqlx::query_as("SELECT severity, cache_hit_rate, low_threshold, high_threshold, message, created_at FROM cache_alert_anomalies ORDER BY created_at DESC LIMIT $1").bind(limit).fetch_all(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(ListAdminSchedulingCacheAnomaliesResponse {
            success: true,
            status_message: "OK".into(),
            entries: rows
                .into_iter()
                .map(|r| CacheAnomalyEntry {
                    severity: r.severity,
                    cache_hit_rate: r.cache_hit_rate,
                    low_threshold: r.low_threshold,
                    high_threshold: r.high_threshold,
                    message: r.message,
                    created_at: r.created_at.to_rfc3339(),
                })
                .collect(),
        }))
    }

    async fn get_worker_trust_profile(
        &self,
        request: Request<GetWorkerTrustProfileRequest>,
    ) -> Result<Response<GetWorkerTrustProfileResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let worker = self
            .state
            .node_manager
            .get_worker(&req.worker_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let Some(worker) = worker else {
            return Ok(Response::new(GetWorkerTrustProfileResponse {
                success: false,
                status_message: "Worker not found".into(),
                trust: None,
            }));
        };
        if worker.username != claims.sub && !is_admin(&claims.sub) {
            return Ok(Response::new(GetWorkerTrustProfileResponse {
                success: false,
                status_message: "Not authorized".into(),
                trust: None,
            }));
        }
        let pool = &self.state.scheduler.database().pool;
        sqlx::query(
            "INSERT INTO worker_reputation (worker_id) VALUES ($1) ON CONFLICT (worker_id) DO NOTHING",
        )
        .bind(&req.worker_id)
        .execute(pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        #[derive(sqlx::FromRow)]
        struct TrustR {
            worker_id: String,
            successful_tasks: i64,
            failed_tasks: i64,
            score: i32,
            banned: bool,
            last_attested_at: Option<chrono::DateTime<chrono::Utc>>,
        }
        let row: TrustR = sqlx::query_as("SELECT worker_id, successful_tasks, failed_tasks, score, banned, last_attested_at FROM worker_reputation WHERE worker_id = $1").bind(&req.worker_id).fetch_one(pool).await.map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(GetWorkerTrustProfileResponse {
            success: true,
            status_message: "OK".into(),
            trust: Some(WorkerTrustProfile {
                worker_id: row.worker_id,
                successful_tasks: row.successful_tasks,
                failed_tasks: row.failed_tasks,
                score: row.score,
                banned: row.banned,
                last_attested_at: row
                    .last_attested_at
                    .map(|t| t.to_rfc3339())
                    .unwrap_or_default(),
            }),
        }))
    }

    async fn update_worker_trust_control(
        &self,
        request: Request<UpdateWorkerTrustControlRequest>,
    ) -> Result<Response<UpdateWorkerTrustControlResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Ok(Response::new(UpdateWorkerTrustControlResponse {
                success: false,
                status_message: "Forbidden".into(),
                worker_id: req.worker_id.clone(),
                banned: false,
                score: 0,
            }));
        }
        let worker_id = req.worker_id.trim().to_string();
        if !is_safe_worker_id(&worker_id) {
            return Ok(Response::new(UpdateWorkerTrustControlResponse {
                success: false,
                status_message: "Invalid worker_id".into(),
                worker_id: String::new(),
                banned: false,
                score: 0,
            }));
        }
        let exists: (bool,) =
            sqlx::query_as("SELECT EXISTS(SELECT 1 FROM worker_reputation WHERE worker_id=$1)")
                .bind(&worker_id)
                .fetch_one(&self.state.scheduler.database().pool)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        if exists.0 {
            sqlx::query("UPDATE worker_reputation SET banned=$1, score=$2, updated_at=NOW() WHERE worker_id=$3").bind(req.banned).bind(req.score).bind(&worker_id).execute(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        } else {
            sqlx::query("INSERT INTO worker_reputation (worker_id, banned, score, successful_tasks, failed_tasks) VALUES ($1, $2, $3, 0, 0)").bind(&worker_id).bind(req.banned).bind(req.score).execute(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        }
        Ok(Response::new(UpdateWorkerTrustControlResponse {
            success: true,
            status_message: "OK".into(),
            worker_id,
            banned: req.banned,
            score: req.score,
        }))
    }

    async fn list_admin_worker_trust(
        &self,
        request: Request<ListAdminWorkerTrustRequest>,
    ) -> Result<Response<ListAdminWorkerTrustResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Ok(Response::new(ListAdminWorkerTrustResponse {
                success: false,
                status_message: "Forbidden".into(),
                entries: vec![],
            }));
        }
        #[derive(sqlx::FromRow)]
        struct TrustLR {
            worker_id: String,
            username: String,
            worker_status: String,
            score: i32,
            banned: bool,
            successful_tasks: i64,
            failed_tasks: i64,
            last_attested_at: Option<chrono::DateTime<chrono::Utc>>,
        }
        let pool = &self.state.scheduler.database().pool;
        sqlx::query(
            "INSERT INTO worker_reputation (worker_id)
             SELECT worker_id FROM worker_nodes
             ON CONFLICT (worker_id) DO NOTHING",
        )
        .execute(pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        let rows: Vec<TrustLR> = sqlx::query_as("SELECT w.worker_id, w.username, w.status as worker_status, r.score, r.banned, r.successful_tasks, r.failed_tasks, r.last_attested_at FROM worker_nodes w INNER JOIN worker_reputation r ON r.worker_id = w.worker_id ORDER BY r.score DESC").fetch_all(pool).await.map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(ListAdminWorkerTrustResponse {
            success: true,
            status_message: "OK".into(),
            entries: rows
                .into_iter()
                .map(|r| AdminWorkerTrustEntry {
                    worker_id: r.worker_id,
                    username: r.username,
                    worker_status: r.worker_status,
                    score: r.score,
                    banned: r.banned,
                    successful_tasks: r.successful_tasks,
                    failed_tasks: r.failed_tasks,
                    last_attested_at: r
                        .last_attested_at
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_default(),
                })
                .collect(),
        }))
    }

    async fn list_admin_audit_logs(
        &self,
        request: Request<ListAdminAuditLogsRequest>,
    ) -> Result<Response<ListAdminAuditLogsResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Ok(Response::new(ListAdminAuditLogsResponse {
                success: false,
                status_message: "Forbidden".into(),
                entries: vec![],
            }));
        }
        let limit = req.limit.clamp(1, 500);
        #[derive(sqlx::FromRow)]
        struct AuditR {
            id: uuid::Uuid,
            admin_user: String,
            action: String,
            target_type: String,
            target_id: String,
            detail: sqlx::types::Json<serde_json::Value>,
            created_at: chrono::DateTime<chrono::Utc>,
        }
        let rows: Vec<AuditR> = sqlx::query_as("SELECT id, admin_user, action, target_type, target_id, detail, created_at FROM admin_audit_logs ORDER BY created_at DESC LIMIT $1").bind(limit).fetch_all(&self.state.scheduler.database().pool).await.map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(ListAdminAuditLogsResponse {
            success: true,
            status_message: "OK".into(),
            entries: rows
                .into_iter()
                .map(|r| AdminAuditLogEntry {
                    id: r.id.to_string(),
                    username: r.admin_user,
                    action: r.action,
                    resource: format!("{}:{}", r.target_type, r.target_id),
                    details: r.detail.to_string(),
                    created_at: r.created_at.to_rfc3339(),
                })
                .collect(),
        }))
    }

    async fn quote_task(
        &self,
        request: Request<QuoteTaskRequest>,
    ) -> Result<Response<QuoteTaskResponse>, Status> {
        let req = request.into_inner();
        self.state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if validate_quote_resources(
            req.cpu_score,
            req.gpu_score,
            req.memory_gb,
            req.gpu_memory_gb,
            req.storage_gb,
            req.host_count,
        )
        .is_err()
        {
            return Ok(Response::new(QuoteTaskResponse {
                success: false,
                quoted_cpt: 0,
                currency: "CPT".into(),
                breakdown: None,
                score_suite: req.score_suite.clone(),
            }));
        }
        let breakdown = quote_breakdown(
            req.cpu_score,
            req.gpu_score,
            req.memory_gb,
            req.gpu_memory_gb,
            req.storage_gb,
            req.host_count,
        );
        Ok(Response::new(QuoteTaskResponse {
            success: true,
            quoted_cpt: breakdown.total,
            currency: "CPT".into(),
            breakdown: Some(breakdown),
            score_suite: req.score_suite.clone(),
        }))
    }

    async fn get_provider_earnings(
        &self,
        request: Request<GetProviderEarningsRequest>,
    ) -> Result<Response<GetProviderEarningsResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let pool = &self.state.scheduler.database().pool;
        let total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(amount_cpt), 0)::BIGINT
             FROM ledger_entries
             WHERE status = 'settled'
               AND (kind IN ('provider_credit', 'output_storage_provider_credit', 'llm_provider_credit')
                    OR kind ~ '^consensus_provider_credit_[0-9]+$')
               AND (provider_user = $1 OR (provider_user IS NULL AND provider_worker_id IN (
                    SELECT worker_id FROM worker_nodes WHERE username = $1
               )))",
        )
        .bind(&claims.sub)
        .fetch_one(pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        let limit = req.limit.clamp(1, 100);
        #[derive(sqlx::FromRow)]
        struct EarningsRow {
            task_id: String,
            payer_user: String,
            provider_worker_id: Option<String>,
            amount_cpt: i64,
            status: String,
            created_at: chrono::DateTime<chrono::Utc>,
        }
        let rows: Vec<EarningsRow> = sqlx::query_as(
            "SELECT task_id, payer_user, provider_worker_id, amount_cpt, status, created_at
             FROM ledger_entries
             WHERE status = 'settled'
               AND (kind IN ('provider_credit', 'output_storage_provider_credit', 'llm_provider_credit')
                    OR kind ~ '^consensus_provider_credit_[0-9]+$')
               AND (provider_user = $1 OR (provider_user IS NULL AND provider_worker_id IN (
                    SELECT worker_id FROM worker_nodes WHERE username = $1
               )))
             ORDER BY created_at DESC
             LIMIT $2",
        )
        .bind(&claims.sub)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(GetProviderEarningsResponse {
            success: true,
            status_message: "OK".into(),
            total_earned_cpt: total,
            currency: "CPT".into(),
            entries: rows
                .into_iter()
                .map(|row| ProviderEarningsEntry {
                    task_id: row.task_id,
                    payer_user: row.payer_user,
                    provider_worker_id: row.provider_worker_id.unwrap_or_default(),
                    amount_cpt: row.amount_cpt,
                    status: row.status,
                    created_at: row.created_at.to_rfc3339(),
                })
                .collect(),
        }))
    }

    async fn get_provider_worker_assignments(
        &self,
        request: Request<GetProviderWorkerAssignmentsRequest>,
    ) -> Result<Response<GetProviderWorkerAssignmentsResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let worker_id = req.worker_id.trim();
        if worker_id.is_empty() {
            return Err(Status::invalid_argument("worker_id is required"));
        }

        let pool = &self.state.scheduler.database().pool;
        let owner: Option<String> =
            sqlx::query_scalar("SELECT username FROM worker_nodes WHERE worker_id = $1")
                .bind(worker_id)
                .fetch_optional(pool)
                .await
                .map_err(|error| Status::internal(error.to_string()))?;
        if owner.as_deref() != Some(claims.sub.as_str()) {
            return Err(Status::permission_denied(
                "Worker is not available to this account",
            ));
        }

        #[derive(sqlx::FromRow)]
        struct AssignmentRow {
            task_id: String,
            submitter: String,
            status: String,
            max_cpt: i64,
            reported_usage_cpt: Option<i64>,
            usage_basis: String,
            usage_updated_at: Option<chrono::DateTime<chrono::Utc>>,
        }

        let rows: Vec<AssignmentRow> = sqlx::query_as(
            "SELECT task_id, submitter, status, max_cpt, reported_usage_cpt,
                    usage_basis, usage_updated_at
             FROM (
                SELECT t.task_id,
                       t.owner AS submitter,
                       CASE WHEN t.status = 'RUNNING' THEN 'active' ELSE 'queued' END AS status,
                       t.max_cpt,
                       NULL::BIGINT AS reported_usage_cpt,
                       'not_reported'::TEXT AS usage_basis,
                       NULL::TIMESTAMPTZ AS usage_updated_at,
                       t.created_at
                FROM tasks t
                WHERE t.worker_id = $1
                  AND (t.managed_consensus_version IS NULL OR t.managed_consensus_version = 0)
                  AND t.status IN ('ASSIGNED', 'RUNNING')

                UNION ALL

                SELECT t.task_id,
                       t.owner AS submitter,
                       CASE
                           WHEN r.state = 'running' THEN 'active'
                           ELSE 'queued'
                       END AS status,
                       t.max_cpt,
                       r.usage_units AS reported_usage_cpt,
                       CASE
                           WHEN r.usage_units IS NULL THEN 'not_reported'
                           ELSE 'worker_reported_managed_usage'
                       END AS usage_basis,
                       r.reported_at AS usage_updated_at,
                       t.created_at
                FROM tasks t
                JOIN managed_consensus_replicas r
                  ON r.task_id = t.task_id
                 AND r.attempt_id = t.managed_consensus_attempt_id
                WHERE r.worker_id = $1
                  AND t.managed_consensus_version IS NOT NULL
                  AND t.managed_consensus_version > 0
                  AND t.status IN ('ASSIGNED', 'RUNNING')
                  AND r.state IN ('assigned', 'running')
             ) assignments
             ORDER BY created_at DESC, task_id",
        )
        .bind(worker_id)
        .fetch_all(pool)
        .await
        .map_err(|error| Status::internal(error.to_string()))?;

        Ok(Response::new(GetProviderWorkerAssignmentsResponse {
            success: true,
            status_message: "OK".into(),
            worker_id: worker_id.to_string(),
            assignments: rows
                .into_iter()
                .map(|row| ProviderWorkerAssignment {
                    task_id: row.task_id,
                    submitter: row.submitter,
                    status: row.status,
                    max_cpt: row.max_cpt,
                    reported_usage_cpt: row.reported_usage_cpt,
                    usage_basis: row.usage_basis,
                    usage_updated_at: row.usage_updated_at.map(|value| value.to_rfc3339()),
                })
                .collect(),
        }))
    }

    async fn get_provider_worker_settings(
        &self,
        request: Request<GetProviderWorkerSettingsRequest>,
    ) -> Result<Response<GetProviderWorkerSettingsResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let Some(worker) = self
            .state
            .node_manager
            .get_worker(&req.worker_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
        else {
            return Ok(Response::new(GetProviderWorkerSettingsResponse {
                success: false,
                message: "Worker not found".into(),
                worker_id: req.worker_id,
                settings: None,
            }));
        };
        if worker.username != claims.sub && !is_admin(&claims.sub) {
            return Ok(Response::new(GetProviderWorkerSettingsResponse {
                success: false,
                message: "Not authorized".into(),
                worker_id: req.worker_id,
                settings: None,
            }));
        }
        Ok(Response::new(GetProviderWorkerSettingsResponse {
            success: true,
            message: "OK".into(),
            worker_id: worker.worker_id.clone(),
            settings: Some(provider_settings_from_worker(&worker)),
        }))
    }

    async fn update_provider_worker_settings(
        &self,
        request: Request<UpdateProviderWorkerSettingsRequest>,
    ) -> Result<Response<UpdateProviderWorkerSettingsResponse>, Status> {
        let req = request.into_inner();
        let claims = self
            .state
            .auth
            .validate_session(&req.token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        let Some(current) = self
            .state
            .node_manager
            .get_worker(&req.worker_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
        else {
            return Ok(Response::new(UpdateProviderWorkerSettingsResponse {
                success: false,
                message: "Worker not found".into(),
                worker_id: req.worker_id,
                settings: None,
            }));
        };
        if current.username != claims.sub && !is_admin(&claims.sub) {
            return Ok(Response::new(UpdateProviderWorkerSettingsResponse {
                success: false,
                message: "Not authorized".into(),
                worker_id: req.worker_id,
                settings: None,
            }));
        }
        let Some(settings) = req.settings else {
            return Ok(Response::new(UpdateProviderWorkerSettingsResponse {
                success: false,
                message: "settings is required".into(),
                worker_id: req.worker_id,
                settings: None,
            }));
        };
        let updated: WorkerNode = sqlx::query_as(
            "UPDATE worker_nodes
             SET provider_enabled = $1,
                 cpu_cores_limit = $2,
                 memory_gb_limit = $3,
                 gpu_memory_gb_limit = $4,
                 storage_gb_limit = $5,
                 min_cpt_per_hour = $6,
                 updated_at = NOW()
             WHERE worker_id = $7
             RETURNING *",
        )
        .bind(settings.enabled)
        .bind(settings.cpu_cores_limit.max(0))
        .bind(settings.memory_gb_limit.max(0))
        .bind(settings.gpu_memory_gb_limit.max(0))
        .bind(settings.storage_gb_limit.max(0))
        .bind(settings.min_cpt_per_hour.max(0))
        .bind(&req.worker_id)
        .fetch_one(&self.state.scheduler.database().pool)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(UpdateProviderWorkerSettingsResponse {
            success: true,
            message: "OK".into(),
            worker_id: updated.worker_id.clone(),
            settings: Some(provider_settings_from_worker(&updated)),
        }))
    }
}

#[tonic::async_trait]
impl BatchRuntimeService for GrpcBatchRuntimeService {
    async fn pull_batch(
        &self,
        request: Request<PullBatchRequest>,
    ) -> Result<Response<PullBatchResponse>, Status> {
        let req = request.into_inner();
        match authorize_worker_identity(&self.state, &req.token, &req.worker_id).await? {
            ReportAuthorization::Authorized => {}
            ReportAuthorization::Denied(status_message) => {
                return Err(worker_authorization_response(status_message));
            }
        }

        let worker = match self.state.node_manager.get_worker(&req.worker_id).await {
            Ok(Some(worker)) => worker,
            Ok(None) => return Err(Status::not_found("Worker not found")),
            Err(e) => return Err(Status::internal(e.to_string())),
        };

        let limit = req.max_inflight_batches.max(1) as i64;
        let claimed = self
            .state
            .scheduler
            .claim_pending_for_worker(&worker.worker_id, &worker.ip, limit)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let leases = claimed.iter().map(task_lease_from_task).collect();

        Ok(Response::new(PullBatchResponse {
            success: true,
            status_message: "OK".into(),
            batch_id: uuid::Uuid::new_v4().to_string(),
            tasks: leases,
        }))
    }

    async fn complete_batch(
        &self,
        request: Request<CompleteBatchRequest>,
    ) -> Result<Response<CompleteBatchResponse>, Status> {
        let req = request.into_inner();
        match authorize_worker_identity(&self.state, &req.token, &req.worker_id).await? {
            ReportAuthorization::Authorized => {}
            ReportAuthorization::Denied(status_message) => {
                return Err(worker_authorization_response(status_message));
            }
        }
        if req.batch_id.trim().is_empty() || req.batch_id.len() > 128 {
            return Err(Status::invalid_argument("batch_id is required and bounded"));
        }
        if req.tasks.iter().any(|task| !is_safe_task_id(&task.task_id)) {
            return Err(Status::invalid_argument("Invalid task_id"));
        }
        if req.tasks.iter().any(|task| task.retry_count < 0) {
            return Err(Status::invalid_argument("retry_count must not be negative"));
        }
        for task in req.tasks {
            let artifact_refs: Vec<String> = task
                .result_artifact_refs
                .iter()
                .chain(std::iter::once(&task.stdout_artifact_ref))
                .chain(std::iter::once(&task.stderr_artifact_ref))
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
                .collect();
            let report_output = batch_task_output_refs(&task);
            let metrics = task.metrics.as_ref();
            if task.status.eq_ignore_ascii_case("COMPLETED") {
                let completed = self
                    .state
                    .scheduler
                    .complete_task_for_worker_attempt(
                        &task.task_id,
                        &req.worker_id,
                        task.retry_count,
                        task.result_artifact_refs.first().map(String::as_str),
                        None,
                    )
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?;
                if completed.is_none() {
                    return Err(Status::failed_precondition(
                        "task assignment changed or retry_count is stale",
                    ));
                }
            } else {
                let failed = self
                    .state
                    .scheduler
                    .fail_task_for_worker_attempt(
                        &task.task_id,
                        &req.worker_id,
                        task.retry_count,
                        &format!("Batch task ended with status {}", task.status),
                    )
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?;
                if failed.is_none() {
                    return Err(Status::failed_precondition(
                        "task assignment changed or retry_count is stale",
                    ));
                }
            }
            let report = self
                .state
                .scheduler
                .record_batch_task_report_for_worker_attempt(
                    &task.task_id,
                    &req.worker_id,
                    task.retry_count,
                    BatchTaskReport {
                        output: report_output.as_deref(),
                        cpu_time_ms: metrics.map(|m| m.cpu_time_ms).unwrap_or(0),
                        wall_time_ms: metrics.map(|m| m.wall_time_ms).unwrap_or(0),
                        peak_memory_mb: metrics.map(|m| m.peak_memory_mb).unwrap_or(0),
                        download_bytes: metrics.map(|m| m.download_bytes).unwrap_or(0),
                        cache_hits: metrics.map(|m| m.cache_hits).unwrap_or(0),
                    },
                )
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
            if report.is_none() {
                return Err(Status::failed_precondition(
                    "task assignment changed or retry_count is stale",
                ));
            }

            for artifact_ref in artifact_refs {
                register_reported_artifact_ref(
                    &self.state.scheduler.database().pool,
                    &self.state.artifact_root,
                    &task.task_id,
                    &artifact_ref,
                )
                .await?;
            }
        }

        Ok(Response::new(CompleteBatchResponse {
            success: true,
            status_message: "OK".into(),
        }))
    }

    async fn heartbeat(
        &self,
        request: Request<HeartbeatRequest>,
    ) -> Result<Response<HeartbeatResponse>, Status> {
        let req = request.into_inner();
        match authorize_worker_identity(&self.state, &req.token, &req.worker_id).await? {
            ReportAuthorization::Authorized => {}
            ReportAuthorization::Denied(status_message) => {
                return Err(worker_authorization_response(status_message));
            }
        }
        self.state
            .node_manager
            .update_heartbeat(&req.worker_id, &req.status, 0.0, 0.0, 0.0, 0.0)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(HeartbeatResponse {
            success: true,
            status_message: "OK".into(),
        }))
    }
}

fn batch_task_output_refs(task: &hivemind_proto::CompletedTask) -> Option<String> {
    let mut refs = Vec::new();
    if !task.stdout_artifact_ref.trim().is_empty() {
        refs.push(format!(
            "stdout_artifact_ref={}",
            task.stdout_artifact_ref.trim()
        ));
    }
    if !task.stderr_artifact_ref.trim().is_empty() {
        refs.push(format!(
            "stderr_artifact_ref={}",
            task.stderr_artifact_ref.trim()
        ));
    }
    if refs.is_empty() {
        None
    } else {
        Some(refs.join("\n"))
    }
}

fn task_lease_from_task(task: &Task) -> TaskLease {
    TaskLease {
        task_id: task.task_id.clone(),
        execution_package: Some(ExecutionPackage {
            runtime_version: "hivemind-rs".into(),
            task_code_ref: task.torrent_source.clone().unwrap_or_default(),
            artifact_refs: vec![],
            constraints: Default::default(),
        }),
        artifacts: vec![],
        resource_limits: Some(ProtoResourceSpec {
            cpu_cores: 0,
            memory_mb: task.req_memory_gb as i64 * 1024,
            gpu_count: 0,
            gpu_name: String::new(),
            vram_mb: task.req_gpu_memory_gb as i64 * 1024,
            cpu_score: task.req_cpu_score,
            gpu_score: task.req_gpu_score,
            storage_total_gb: task.req_storage_gb,
            storage_available_gb: task.req_storage_gb,
            score_suite: None,
        }),
        deadline_unix: task
            .deadline
            .map(|deadline| deadline.timestamp())
            .unwrap_or_default(),
        priority: task.priority,
        retry_count: task.retry_count,
    }
}

async fn task_info_from_task(pool: &sqlx::PgPool, task: Task) -> Result<TaskInfo, sqlx::Error> {
    // Settlement records are the authoritative provider identity. For work
    // that has not settled yet, the registered worker owner is the only
    // trusted fallback available to the nodepool.
    let provider_user: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(
            (SELECT provider_user
             FROM ledger_entries
             WHERE task_id = $1
               AND (kind IN ('provider_credit', 'llm_provider_credit') OR kind LIKE 'consensus_provider_credit_%')
               AND status = 'settled'
               AND provider_user IS NOT NULL
             ORDER BY created_at DESC
             LIMIT 1),
            (SELECT username FROM worker_nodes WHERE worker_id = $2)
        )",
    )
    .bind(&task.task_id)
    .bind(&task.worker_id)
    .fetch_one(pool)
    .await?;

    let dispatch_status = if task.retry_count > 0
        || task
            .status_message
            .as_deref()
            .is_some_and(|message| message.eq_ignore_ascii_case("Redispatched"))
    {
        "REDISPATCHED"
    } else if task.worker_id.is_some() {
        "DISPATCHED"
    } else if matches!(task.status, TaskStatus::Pending | TaskStatus::Queued) {
        "QUEUED"
    } else {
        "NOT_DISPATCHED"
    };

    let consensus: Option<ManagedConsensusSummary> = sqlx::query_as::<
        _,
        (
            Option<i32>,
            Option<String>,
            Option<i32>,
            Option<i32>,
            i32,
            i32,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<chrono::DateTime<chrono::Utc>>,
            Option<String>,
            bool,
        ),
    >(
        "SELECT COALESCE(t.managed_consensus_version, p.protocol_version),
                COALESCE(t.managed_consensus_state,
                         CASE WHEN p.task_id IS NOT NULL THEN 'pending' ELSE NULL END),
                COALESCE(t.managed_replica_count, p.replica_count),
                COALESCE(t.managed_quorum, p.quorum),
                t.managed_votes_received, t.managed_winning_votes,
                t.managed_result_digest,
                COALESCE(t.managed_consensus_mode, p.mode),
                t.managed_certificate_id::text,
                (SELECT created_at FROM managed_consensus_certificates c
                 WHERE c.id = t.managed_certificate_id),
                (SELECT s.id::text FROM managed_consensus_settlements s
                 WHERE s.task_id = t.task_id),
                COALESCE((SELECT c.settlement_authorized
                          FROM managed_consensus_certificates c
                          WHERE c.id = t.managed_certificate_id), false)
         FROM tasks t
         LEFT JOIN managed_consensus_policies p
           ON p.task_id = t.task_id
         WHERE t.task_id = $1",
    )
    .bind(&task.task_id)
    .fetch_optional(pool)
    .await?
    .and_then(
        |(
            protocol_version,
            state,
            replica_count,
            required_quorum,
            votes_received,
            matching_votes,
            result_digest,
            mode,
            certificate_id,
            decided_at,
            settlement_id,
            settlement_authorized,
        )| {
            protocol_version.map(|protocol_version| ManagedConsensusSummary {
                protocol_version: protocol_version as u32,
                state: state.clone().unwrap_or_default(),
                replica_count: replica_count.unwrap_or_default() as u32,
                required_quorum: required_quorum.unwrap_or_default() as u32,
                votes_received: votes_received.max(0) as u32,
                matching_votes: matching_votes.max(0) as u32,
                result_digest: result_digest.unwrap_or_default(),
                certificate_id: certificate_id.unwrap_or_default(),
                evidence_level: if matches!(
                    state.as_deref(),
                    Some("quorum_reached") | Some("quorum_stop_pending")
                ) {
                    "replicated".into()
                } else if matches!(
                    state.as_deref(),
                    Some("shadow_quorum_reached") | Some("shadow_stop_pending")
                ) {
                    "shadow".into()
                } else {
                    String::new()
                },
                decided_at: decided_at
                    .map(|timestamp| timestamp.to_rfc3339())
                    .unwrap_or_default(),
                mode: mode.unwrap_or_default(),
                settlement_id: settlement_id.unwrap_or_default(),
                settlement_authorized,
            })
        },
    );

    let execution_observation = stored_execution_observation_envelope(
        parsed_stored_execution_observation(&task.task_id, &task).as_ref(),
    );

    Ok(TaskInfo {
        task_id: task.task_id,
        owner: task.owner,
        status: task.status.as_str().into(),
        status_message: task.status_message.unwrap_or_default(),
        worker_ip: task.worker_ip.unwrap_or_default(),
        output: task.output.unwrap_or_default(),
        result_torrent: task.result_torrent.unwrap_or_default(),
        billed_amount: task.billed_amount,
        billing_settled: task.billing_settled,
        retry_count: task.retry_count,
        wall_time_ms: task.wall_time_ms,
        peak_memory_mb: task.peak_memory_mb,
        cpu_usage: task.cpu_usage,
        memory_usage: task.memory_usage,
        gpu_usage: task.gpu_usage,
        gpu_memory_usage: task.gpu_memory_usage,
        deterministic: task.deterministic,
        worker_id: task.worker_id.unwrap_or_default(),
        provider_user: provider_user.unwrap_or_default(),
        dispatch_status: dispatch_status.into(),
        usage_units: task.managed_executed_ops,
        max_cpt: task.max_cpt,
        runtime: task.runtime.unwrap_or_default(),
        managed_consensus: consensus,
        execution_observation,
        performance_suite: String::new(),
    })
}

fn proto_resource_spec_to_model(r: hivemind_proto::ResourceSpec) -> hivemind_models::ResourceSpec {
    hivemind_models::ResourceSpec {
        cpu_cores: r.cpu_cores,
        memory_mb: r.memory_mb,
        gpu_count: r.gpu_count,
        gpu_name: r.gpu_name,
        vram_mb: r.vram_mb,
        cpu_score: r.cpu_score,
        gpu_score: r.gpu_score,
        storage_total_gb: r.storage_total_gb,
        storage_available_gb: r.storage_available_gb,
    }
}

fn validate_worker_registration_resources(
    resources: &ProtoResourceSpec,
) -> Result<(), &'static str> {
    if resources.cpu_cores < 0
        || resources.memory_mb < 0
        || resources.gpu_count < 0
        || resources.vram_mb < 0
        || resources.cpu_score < 0
        || resources.gpu_score < 0
        || resources.storage_total_gb < 0
        || resources.storage_available_gb < 0
    {
        return Err("worker capacity values must be non-negative");
    }
    if resources.storage_available_gb > resources.storage_total_gb {
        return Err("worker storage_available_gb cannot exceed storage_total_gb");
    }
    Ok(())
}

fn worker_info_from_model(worker: WorkerNode) -> WorkerInfo {
    // The stored report is parsed and re-validated once; both the displayed
    // score and the wire envelope use that single parse. An unmeasured
    // component projects to 0, which the frontend treats as "absent" (not a
    // real zero); a stored value that no longer validates projects to no
    // envelope at all.
    let benchmark_report = worker.parsed_benchmark_report();
    if benchmark_report.is_none() && worker.benchmark_report_json.is_some() {
        tracing::warn!(
            worker_id = %worker.worker_id,
            "stored benchmark report failed re-validation and was dropped from the projection"
        );
    }
    let (measured_cpu, measured_gpu) = match &benchmark_report {
        Some(report) => worker.scores_from_report(report),
        None => (None, None),
    };
    let benchmark_report =
        stored_benchmark_report_envelope(&worker.worker_id, benchmark_report.as_ref());
    let resource_observation = stored_resource_observation_envelope(
        &worker.worker_id,
        worker.resource_observation_json.as_deref(),
    );
    WorkerInfo {
        worker_id: worker.worker_id,
        username: worker.username,
        ip: worker.ip,
        status: worker.status.as_str().into(),
        cpu_cores: worker.cpu_cores,
        memory_gb: worker.memory_gb,
        cpu_score: measured_cpu.unwrap_or(0),
        gpu_score: measured_gpu.unwrap_or(0),
        gpu_memory_gb: worker.gpu_memory_gb,
        gpu_name: worker.gpu_name.unwrap_or_default(),
        vram_mb: worker.vram_mb,
        storage_total_gb: worker.storage_total_gb,
        storage_available_gb: worker.storage_available_gb,
        provider_enabled: worker.provider_enabled,
        cpu_cores_limit: worker.cpu_cores_limit,
        memory_gb_limit: worker.memory_gb_limit,
        gpu_memory_gb_limit: worker.gpu_memory_gb_limit,
        storage_gb_limit: worker.storage_gb_limit,
        min_cpt_per_hour: worker.min_cpt_per_hour,
        location: worker.location,
        cpu_usage: worker.cpu_usage,
        memory_usage: worker.memory_usage,
        gpu_usage: worker.gpu_usage,
        gpu_memory_usage: worker.gpu_memory_usage,
        benchmark_report,
        resource_observation,
        effective_cpu_threads: None,
        worker_policy_generation: 0,
    }
}

/// Projects an already-validated stored benchmark report onto the wire as the
/// canonical envelope. The caller parses and re-validates once (via
/// `WorkerNode::parsed_benchmark_report`) and reuses that for both the score
/// projection and this envelope, so a single worker row costs one parse, not
/// one per consumer. A `None` report projects to no envelope at all.
fn stored_benchmark_report_envelope(
    _worker_id: &str,
    report: Option<&hivemind_models::observations::HardwareBenchmarkReport>,
) -> Option<ProtoHardwareBenchmarkReport> {
    let parsed = report?;
    let payload = serde_json::to_string(parsed).ok()?;
    Some(ProtoHardwareBenchmarkReport {
        protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
        report_json: payload,
    })
}

/// Projects the stored resource observation onto the wire, but only while it is
/// fresh. The observation is a short-lived host snapshot (30-second TTL); once
/// it is stale the worker's last-known state no longer represents the present,
/// so the projection is `None` ("absent") rather than a dated reading. A stored
/// value that fails re-validation is likewise projected as absent, with a warn
/// naming the worker.
fn stored_resource_observation_envelope(
    worker_id: &str,
    observation_json: Option<&str>,
) -> Option<ProtoResourceObservation> {
    let observation_json = observation_json?;
    let parsed = match hivemind_models::observations::ResourceObservation::parse(
        observation_json.as_bytes(),
    ) {
        Ok(observation) => observation,
        Err(message) => {
            tracing::warn!(
                worker_id = %worker_id,
                error = %message,
                "stored resource observation failed re-validation and was dropped from the projection"
            );
            return None;
        }
    };
    if !parsed.fresh(chrono::Utc::now()) {
        return None;
    }
    let payload = match serde_json::to_string(&parsed) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!(
                worker_id = %worker_id,
                error = %error,
                "stored resource observation failed re-serialization and was dropped from the projection"
            );
            return None;
        }
    };
    Some(ProtoResourceObservation {
        protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
        observation_json: payload,
    })
}

/// Projects the Nodepool-validated execution observation for the current task
/// attempt onto the wire. The caller re-validates the stored payload once (via
/// `parsed_stored_execution_observation`); a stored value that no longer
/// validates, or a task with no stored observation, projects as absent
/// (unavailable) rather than a fabricated zero. Unlike the resource observation
/// there is no freshness window: the reading is bound to the attempt that
/// produced it, not a live host snapshot, so a settled reading stays visible.
fn stored_execution_observation_envelope(
    observation: Option<&hivemind_models::observations::ExecutionObservation>,
) -> Option<ProtoExecutionObservation> {
    let observation = observation?;
    let payload = serde_json::to_string(observation).ok()?;
    Some(ProtoExecutionObservation {
        protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
        observation_json: payload,
    })
}

/// Re-validate a stored execution observation, logging the task when it fails,
/// so "no stored reading" is distinguishable from "stored reading dropped on
/// the way out". Returns the parsed, validated observation, or `None`.
fn parsed_stored_execution_observation(
    task_id: &str,
    task: &hivemind_models::Task,
) -> Option<hivemind_models::observations::ExecutionObservation> {
    let json = task.execution_observation_json.as_deref()?;
    match hivemind_models::observations::ExecutionObservation::parse(json.as_bytes()) {
        Ok(observation) => Some(observation),
        Err(message) => {
            tracing::warn!(
                task_id = %task_id,
                error = %message,
                "stored execution observation failed re-validation and was dropped from the projection"
            );
            None
        }
    }
}

fn provider_settings_from_worker(worker: &WorkerNode) -> ProviderWorkerSettings {
    ProviderWorkerSettings {
        enabled: worker.provider_enabled,
        cpu_cores_limit: worker.cpu_cores_limit,
        memory_gb_limit: worker.memory_gb_limit,
        gpu_memory_gb_limit: worker.gpu_memory_gb_limit,
        storage_gb_limit: worker.storage_gb_limit,
        min_cpt_per_hour: worker.min_cpt_per_hour,
    }
}

fn validate_quote_resources(
    cpu_score: i32,
    gpu_score: i32,
    memory_gb: i32,
    gpu_memory_gb: i32,
    storage_gb: i64,
    host_count: i32,
) -> Result<(), &'static str> {
    if cpu_score < 0 || gpu_score < 0 || memory_gb < 0 || gpu_memory_gb < 0 || storage_gb < 0 {
        return Err("task resource values must be non-negative");
    }
    if host_count < 1 {
        return Err("host_count must be at least 1");
    }
    Ok(())
}

fn validate_task_submission_resources(
    resources: &ProtoResourceSpec,
    host_count: i32,
    max_cpt: i64,
) -> Result<(), &'static str> {
    if resources.cpu_score < 0
        || resources.gpu_score < 0
        || resources.memory_mb < 0
        || resources.vram_mb < 0
        || resources.storage_total_gb < 0
        || resources.storage_available_gb < 0
    {
        return Err("task resource values must be non-negative");
    }
    if host_count < 1 {
        return Err("host_count must be at least 1");
    }
    if max_cpt < 0 {
        return Err("max_cpt must be non-negative");
    }
    Ok(())
}

fn quote_breakdown(
    cpu_score: i32,
    gpu_score: i32,
    memory_gb: i32,
    gpu_memory_gb: i32,
    storage_gb: i64,
    host_count: i32,
) -> PricingBreakdown {
    let base = 10;
    let cpu = i64::from(cpu_score.max(0)) / 10;
    let gpu = i64::from(gpu_score.max(0)) / 5;
    let memory = i64::from(memory_gb.max(0)) * 2;
    let gpu_memory = i64::from(gpu_memory_gb.max(0)) * 3;
    let storage = storage_gb.max(0);
    let hosts = i64::from(host_count.max(1));
    let per_host_total = base + cpu + gpu + memory + gpu_memory + storage;
    PricingBreakdown {
        base,
        cpu,
        gpu,
        memory,
        gpu_memory,
        storage,
        host_count: hosts,
        per_host_total,
        total: per_host_total * hosts,
    }
}

// Admin helpers
pub(crate) fn is_admin(sub: &str) -> bool {
    admin_list_contains(
        &std::env::var("HIVEMIND_ADMIN_USERS").unwrap_or_default(),
        sub,
    )
}

/// Whether `sub` is one of the comma-separated administrator names in `users`.
pub(crate) fn admin_list_contains(users: &str, sub: &str) -> bool {
    users
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|s| s == sub)
}

fn resource_usage_is_finite(usage: &hivemind_proto::ResourceUsage) -> bool {
    usage.cpu_percent.is_finite()
        && usage.memory_percent.is_finite()
        && usage.gpu_percent.is_finite()
        && usage.vram_percent.is_finite()
        && usage.storage_percent.is_finite()
}

enum WorkerStopDispatch {
    NotAssigned,
    Requested,
    NotConfirmed(String),
}

fn encode_worker_execution_claims(
    private_key_pem: &str,
    claims: &Claims,
) -> anyhow::Result<String> {
    hivemind_auth::worker_execution::WorkerExecutionSigner::from_pem(private_key_pem)?
        .encode_claims(claims)
}

fn worker_stop_credentials_for_consensus(
    private_key_pem: &str,
    task: &Task,
    target: &ManagedConsensusStopTarget,
) -> anyhow::Result<WorkerStopCredentials> {
    let now = chrono::Utc::now().timestamp() as usize;
    let claims = Claims {
        sub: task.owner.clone(),
        user_id: task.owner.clone(),
        role: Some("worker-execution".into()),
        task_id: Some(task.task_id.clone()),
        worker_id: Some(target.worker_id.clone()),
        exp: now + 300,
        iat: now,
    };
    let token = hivemind_auth::worker_execution::WorkerExecutionSigner::from_pem(private_key_pem)?
        .encode_consensus_claims(
            &claims,
            &hivemind_auth::worker_execution::WorkerExecutionIdentity {
                execution_id: target.execution_id.clone(),
                attempt_id: target.worker_attempt_id.clone(),
                idempotency_key: target.idempotency_key.clone(),
                request_digest: target.request_digest.clone(),
                transfer_generation: 1,
            },
            &target.round_id,
            &target.replica_id,
            hivemind_managed_consensus::CONSENSUS_PROTOCOL_VERSION,
        )?;
    Ok(WorkerStopCredentials {
        token,
        attempt_id: Some(target.worker_attempt_id.clone()),
        idempotency_key: Some(target.idempotency_key.clone()),
    })
}

struct WorkerStopCredentials {
    token: String,
    attempt_id: Option<String>,
    idempotency_key: Option<String>,
}

fn worker_stop_credentials(
    private_key_pem: &str,
    task: &Task,
) -> anyhow::Result<WorkerStopCredentials> {
    let now = chrono::Utc::now().timestamp() as usize;
    let claims = Claims {
        sub: task.owner.clone(),
        user_id: task.owner.clone(),
        role: Some("worker-execution".into()),
        task_id: Some(task.task_id.clone()),
        worker_id: task.worker_id.clone(),
        exp: now + 300,
        iat: now,
    };
    if task.runtime.as_deref().map(str::trim)
        == Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION)
    {
        let worker_id = task
            .worker_id
            .as_deref()
            .filter(|worker_id| !worker_id.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("managed GPU worker identity is unavailable"))?;
        let manifest = task
            .managed_gpu_manifest_json
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("managed GPU request manifest is unavailable"))?;
        let request = serde_json::from_slice::<
            general_compute_runtime::managed_gpu::ManagedGpuRequest,
        >(manifest)
        .map_err(|error| anyhow::anyhow!("managed GPU request manifest is malformed: {error}"))?;
        request.validate().map_err(|error| {
            anyhow::anyhow!("managed GPU request manifest is invalid: {error:?}")
        })?;
        let attempt_generation = i64::from(task.retry_count)
            .checked_add(1)
            .filter(|generation| *generation > 0)
            .ok_or_else(|| anyhow::anyhow!("managed GPU attempt generation is invalid"))?;
        let token =
            hivemind_auth::worker_execution::WorkerExecutionSigner::from_pem(private_key_pem)?
                .encode_execution_claims(
                    &Claims {
                        worker_id: Some(worker_id.to_owned()),
                        ..claims
                    },
                    &hivemind_auth::worker_execution::WorkerExecutionIdentity {
                        execution_id: request.execution_id.clone(),
                        attempt_id: request.attempt_id.clone(),
                        idempotency_key: request.idempotency_key.clone(),
                        request_digest: request.request_digest.clone(),
                        // GPU-v1 has no transfer lease. Keep the attempt generation in
                        // the shared positive field so the token remains attempt-bound.
                        transfer_generation: attempt_generation,
                    },
                )?;
        return Ok(WorkerStopCredentials {
            token,
            attempt_id: Some(request.attempt_id),
            idempotency_key: Some(request.idempotency_key),
        });
    }

    Ok(WorkerStopCredentials {
        token: encode_worker_execution_claims(private_key_pem, &claims)?,
        attempt_id: None,
        idempotency_key: None,
    })
}

/// How long a user who cancels a task waits for a Worker to answer. The cancellation is already recorded.
const WORKER_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn request_worker_stop(
    task: &Task,
    token: &str,
    attempt_id: Option<&str>,
    idempotency_key: Option<&str>,
) -> WorkerStopDispatch {
    let stop = send_worker_stop(task, token, attempt_id, idempotency_key);
    tokio::time::timeout(WORKER_STOP_TIMEOUT, stop)
        .await
        .unwrap_or_else(|_| WorkerStopDispatch::NotConfirmed("the Worker did not answer".into()))
}

async fn send_worker_stop(
    task: &Task,
    token: &str,
    attempt_id: Option<&str>,
    idempotency_key: Option<&str>,
) -> WorkerStopDispatch {
    let Some(worker_ip) = task
        .worker_ip
        .as_deref()
        .map(str::trim)
        .filter(|ip| !ip.is_empty())
    else {
        return WorkerStopDispatch::NotAssigned;
    };
    let endpoint = match worker_endpoint(worker_ip) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            tracing::warn!(
                "Task {} cancellation recorded but worker stop endpoint is invalid for {}: {}",
                task.task_id,
                worker_ip,
                error
            );
            return WorkerStopDispatch::NotConfirmed(format!("invalid worker endpoint: {error}"));
        }
    };
    let mut client = match WorkerNodeServiceClient::connect(endpoint.clone()).await {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(
                "Task {} cancellation recorded but worker stop connect failed at {}: {}",
                task.task_id,
                endpoint,
                error
            );
            return WorkerStopDispatch::NotConfirmed(format!("connect failed at {endpoint}"));
        }
    };
    match client
        .stop_task_execution(StopTaskExecutionRequest {
            task_id: task.task_id.clone(),
            token: token.to_string(),
            attempt_id: attempt_id.unwrap_or_default().to_owned(),
            idempotency_key: idempotency_key.unwrap_or_default().to_owned(),
        })
        .await
    {
        Ok(response) => {
            let response = response.into_inner();
            if response.success {
                WorkerStopDispatch::Requested
            } else {
                let message = if response.status_message.trim().is_empty() {
                    "worker returned an unsuccessful stop response".to_string()
                } else {
                    response.status_message
                };
                tracing::warn!(
                    "Task {} cancellation recorded but worker stop was not confirmed: {}",
                    task.task_id,
                    message
                );
                WorkerStopDispatch::NotConfirmed(message)
            }
        }
        Err(error) => {
            tracing::warn!(
                "Task {} cancellation recorded but worker stop RPC failed: {}",
                task.task_id,
                error
            );
            WorkerStopDispatch::NotConfirmed("RPC failed".into())
        }
    }
}
#[cfg(test)]
pub(crate) mod tests {
    include!("hcode_artifact_tests.rs");

    use super::*;
    use chrono::Utc;
    use hivemind_config::HivemindConfig;
    use hivemind_models::Claims;
    use hivemind_proto::{
        general_compute_artifact_service_server::GeneralComputeArtifactService,
        node_manager_service_client::NodeManagerServiceClient,
        node_manager_service_server::NodeManagerServiceServer,
        worker_node_service_server::{WorkerNodeService, WorkerNodeServiceServer},
        ExecuteTaskRequest, ExecuteTaskResponse, GeneralComputeArtifactChunkUpload,
        StopTaskExecutionRequest, StopTaskExecutionResponse, TaskOutputRequest, TaskOutputResponse,
        TaskOutputUploadRequest, TaskOutputUploadResponse, TaskResultUploadRequest,
        TaskResultUploadResponse, TaskUsageRequest, TaskUsageResponse,
    };
    use std::net::SocketAddr;
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    #[tokio::test]
    async fn a_worker_that_never_answers_does_not_hold_up_a_cancellation() {
        // It accepts the connection and stays silent.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut task = make_task("silent-worker", "owner");
        task.worker_ip = Some(listener.local_addr().unwrap().to_string());
        let started = tokio::time::Instant::now();
        let stop = super::request_worker_stop(&task, "token", None, None).await;
        assert!(matches!(stop, super::WorkerStopDispatch::NotConfirmed(_)));
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    pub(crate) fn grpc_db_lock() -> Arc<tokio::sync::Mutex<()>> {
        static LOCK: OnceLock<Arc<tokio::sync::Mutex<()>>> = OnceLock::new();
        LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) struct AdminUsersEnvGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl AdminUsersEnvGuard {
        pub(crate) fn set(value: &str) -> Self {
            let previous = std::env::var_os("HIVEMIND_ADMIN_USERS");
            std::env::set_var("HIVEMIND_ADMIN_USERS", value);
            Self { previous }
        }
    }

    impl Drop for AdminUsersEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("HIVEMIND_ADMIN_USERS", value),
                None => std::env::remove_var("HIVEMIND_ADMIN_USERS"),
            }
        }
    }

    #[test]
    fn consensus_u32_overrides_are_checked_before_narrowing() {
        assert_eq!(checked_consensus_u16(0, "quorum").unwrap(), 0);
        assert_eq!(
            checked_consensus_u16(u16::MAX as u32, "quorum").unwrap(),
            u16::MAX
        );
        assert_eq!(
            checked_consensus_u16(u32::from(u16::MAX) + 1, "quorum").unwrap_err(),
            "managed consensus quorum is out of range"
        );
        assert_eq!(
            checked_consensus_u16(u32::MAX, "replica count").unwrap_err(),
            "managed consensus replica count is out of range"
        );
    }

    #[test]
    fn cancellation_token_uses_worker_execution_private_key() {
        // Given: cancellation claims and platform execution key material.
        let now = Utc::now().timestamp() as usize;
        let claims = Claims {
            sub: "task-owner".into(),
            user_id: "task-owner".into(),
            role: Some("worker-execution".into()),
            task_id: Some("cancel-task".into()),
            worker_id: Some("worker-7".into()),
            exp: now + 300,
            iat: now,
        };
        let (private_key, public_key) = hivemind_config::generate_worker_execution_test_key_pair();
        let control_secret = "unit-test-control-plane-secret-at-least-32-bytes";

        // When: nodepool creates the cancellation token with the platform private key.
        let token = encode_worker_execution_claims(&private_key, &claims).unwrap();

        // Then: only the worker-execution public key trust domain can decode it.
        assert!(
            hivemind_auth::worker_execution::WorkerExecutionVerifier::from_pem(&public_key)
                .unwrap()
                .decode(&token)
                .is_ok()
        );
        assert!(
            hivemind_auth::jwt_service::JwtService::new(control_secret, 1)
                .decode(&token)
                .is_err()
        );
    }

    #[test]
    fn managed_gpu_cancellation_token_carries_attempt_identity() {
        let (private_key, public_key) = hivemind_config::generate_worker_execution_test_key_pair();
        let requirement = general_compute_runtime::managed_gpu::ManagedGpuRequirement::new(
            "sm_89",
            "12.6",
            "550.54",
            16 * 1024 * 1024 * 1024,
            8,
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        let mut request = general_compute_runtime::managed_gpu::ManagedGpuRequest {
            protocol_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_REQUEST_PROTOCOL_VERSION.into(),
            execution_id: "execution-cancel-gpu".into(),
            attempt_id: "attempt-cancel-gpu".into(),
            idempotency_key: "idempotency-cancel-gpu".into(),
            request_digest: String::new(),
            runtime_version: general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION
                .into(),
            semantics_manifest_sha256:
                general_compute_runtime::managed_gpu::MANAGED_GPU_SEMANTICS_MANIFEST_SHA256.into(),
            operation_registry_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_OPERATION_REGISTRY_VERSION.into(),
            backend_id: "managed-cuda-ada".into(),
            guest_image_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            source: "let result = gpu_relu([1.0]);".into(),
            input_json: "{}".into(),
            gpu_requirement: requirement,
            limits: general_compute_runtime::managed_gpu::ManagedGpuLimits::default(),
            reservation_cpt: 777,
            billing_version: general_compute_runtime::managed_gpu::MANAGED_GPU_BILLING_VERSION
                .into(),
            cost_model_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_COST_MODEL_VERSION.into(),
            settlement_basis: general_compute_runtime::managed_gpu::MANAGED_GPU_SETTLEMENT_BASIS
                .into(),
        };
        request.request_digest = request.canonical_request_digest();

        let mut task = make_task("managed-gpu-cancel", "task-owner");
        task.runtime =
            Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION.into());
        task.worker_id = Some("worker-7".into());
        task.retry_count = 4;
        task.managed_gpu_manifest_json = Some(serde_json::to_vec(&request).unwrap());

        let credentials = worker_stop_credentials(&private_key, &task).unwrap();
        assert_eq!(
            credentials.attempt_id.as_deref(),
            Some("attempt-cancel-gpu")
        );
        assert_eq!(
            credentials.idempotency_key.as_deref(),
            Some("idempotency-cancel-gpu")
        );
        let identity =
            hivemind_auth::worker_execution::WorkerExecutionVerifier::from_pem(&public_key)
                .unwrap()
                .decode_execution_claims(&credentials.token)
                .unwrap();
        assert_eq!(
            identity.claims.task_id.as_deref(),
            Some(task.task_id.as_str())
        );
        assert_eq!(identity.claims.worker_id.as_deref(), Some("worker-7"));
        assert_eq!(
            identity.execution_id.as_deref(),
            Some("execution-cancel-gpu")
        );
        assert_eq!(identity.attempt_id.as_deref(), Some("attempt-cancel-gpu"));
        assert_eq!(
            identity.idempotency_key.as_deref(),
            Some("idempotency-cancel-gpu")
        );
        assert_eq!(
            identity.request_digest.as_deref(),
            Some(request.request_digest.as_str())
        );
        assert_eq!(identity.transfer_generation, Some(5));
    }

    #[test]
    fn public_capability_report_parser_requires_bounded_canonical_reports() {
        let model = hivemind_models::WorkerCapabilityReport::public_managed_dsl();
        let (canonical, newer) = model.split_capabilities_json().unwrap();
        let proto = WorkerCapabilityReport {
            protocol_version: model.protocol_version,
            capabilities_json: canonical.clone(),
            newer_capabilities_json: newer,
            ready: model.ready,
            readiness_reason: model.readiness_reason.clone(),
        };
        let parsed = parse_worker_capability_report(Some(proto), true)
            .unwrap()
            .expect("valid public report should parse");
        assert_eq!(parsed, model);

        assert!(parse_worker_capability_report(None, true)
            .unwrap_err()
            .contains("requires a capability report"));
        assert!(parse_worker_capability_report(
            Some(WorkerCapabilityReport {
                protocol_version: model.protocol_version,
                capabilities_json: "not-json".into(),
                newer_capabilities_json: String::new(),
                ready: true,
                readiness_reason: String::new(),
            }),
            true,
        )
        .unwrap_err()
        .contains("invalid JSON"));
        assert!(parse_worker_capability_report(
            Some(WorkerCapabilityReport {
                protocol_version: model.protocol_version,
                capabilities_json: format!(" {canonical}"),
                newer_capabilities_json: String::new(),
                ready: true,
                readiness_reason: String::new(),
            }),
            true,
        )
        .unwrap_err()
        .contains("canonical JSON"));
        assert!(parse_worker_capability_report(
            Some(WorkerCapabilityReport {
                protocol_version: model.protocol_version + 1,
                capabilities_json: canonical.clone(),
                newer_capabilities_json: String::new(),
                ready: true,
                readiness_reason: String::new(),
            }),
            true,
        )
        .unwrap_err()
        .contains("protocol version"));
        assert!(parse_worker_capability_report(
            Some(WorkerCapabilityReport {
                protocol_version: model.protocol_version,
                capabilities_json: "[]".into(),
                newer_capabilities_json: String::new(),
                ready: false,
                readiness_reason: "initializing".into(),
            }),
            true,
        )
        .unwrap()
        .is_some_and(|report| !report.ready));
        assert!(parse_worker_capability_report(
            Some(WorkerCapabilityReport {
                protocol_version: model.protocol_version,
                capabilities_json: "[]".into(),
                newer_capabilities_json: String::new(),
                ready: false,
                readiness_reason: String::new(),
            }),
            true,
        )
        .unwrap_err()
        .contains("needs a reason"));
        assert!(parse_worker_capability_report(
            Some(WorkerCapabilityReport {
                protocol_version: model.protocol_version,
                capabilities_json: "x"
                    .repeat(hivemind_models::WORKER_CAPABILITY_REPORT_MAX_BYTES + 1),
                newer_capabilities_json: String::new(),
                ready: true,
                readiness_reason: String::new(),
            }),
            true,
        )
        .unwrap_err()
        .contains("byte limit"));
    }

    async fn test_service() -> Option<(GrpcMasterNodeService, String, String, String)> {
        test_service_with_config_and_owner(HivemindConfig::for_test(), None).await
    }

    async fn test_service_with_config_and_owner(
        config: HivemindConfig,
        configured_owner: Option<String>,
    ) -> Option<(GrpcMasterNodeService, String, String, String)> {
        let fixture = hivemind_database::postgres::create_isolated_test_pool_with_config(
            &config,
            "node_manager_grpc",
        )
        .await
        .ok()?;
        if hivemind_database::postgres::run_migrations(&fixture.pool)
            .await
            .is_err()
        {
            fixture.cleanup().await.ok();
            return None;
        }
        let db = hivemind_database::DatabaseManager {
            pool: fixture.pool.clone(),
        };
        let auth = AuthManager::new(&db, "grpc-owner-test-secret", 24);
        let scheduler = TaskScheduler::new(db.clone(), auth.clone());
        let node_manager = Arc::new(NodeManager::new(&config, db.clone()));
        let state = Arc::new(NodepoolState {
            auth: auth.clone(),
            worker_execution_private_key_pem: config.auth.worker_execution_private_key_pem.clone(),
            worker_execution_public_key_pem: config.auth.worker_execution_public_key_pem.clone(),
            managed_consensus_rollout_mode: config.managed_consensus.rollout_mode,
            managed_consensus_replica_count: config.managed_consensus.replica_count,
            managed_consensus_quorum: config.managed_consensus.quorum,
            managed_consensus_max_replicas: config.managed_consensus.max_replicas,
            managed_consensus_timeout_secs: config.managed_consensus.timeout_secs,
            node_manager,
            session_registry: hivemind_client_core::SessionRegistry::shared(Default::default()),
            dispatcher: None,
            scheduler: scheduler.clone(),
            artifact_root: artifact_root_for_config(&config),
        });
        let service = GrpcMasterNodeService::new(state);
        let unique = uuid::Uuid::new_v4().to_string();
        let task_id = format!("grpc-owner-task-{unique}");
        let owner = configured_owner.unwrap_or_else(|| format!("grpc-owner-{unique}"));
        let other = format!("grpc-other-{unique}");
        let task = make_task(&task_id, &owner);
        if scheduler.create_task(&task).await.is_err() {
            fixture.cleanup().await.ok();
            return None;
        }
        let other_token = token_for(&auth, &other);
        Some((service, task_id, other_token, owner))
    }

    #[test]
    fn task_id_admission_accepts_255_bytes_and_rejects_256() {
        assert!(is_safe_task_id(
            &"a".repeat(hivemind_proto::TASK_ID_MAX_BYTES)
        ));
        assert!(!is_safe_task_id(
            &"a".repeat(hivemind_proto::TASK_ID_MAX_BYTES + 1)
        ));
    }

    #[test]
    fn worker_report_task_id_admission_uses_the_shared_cap_and_stable_error() {
        let exact = "a".repeat(hivemind_proto::TASK_ID_MAX_BYTES);
        let oversized = "a".repeat(hivemind_proto::TASK_ID_MAX_BYTES + 1);

        assert_eq!(validate_worker_report_task_id(&exact), Ok(()));
        assert_eq!(
            validate_worker_report_task_id(&oversized),
            Err("Task id is required")
        );
    }

    #[tokio::test]
    async fn worker_report_rpcs_reject_oversized_task_id_before_authorization() {
        let node_service = node_manager_service_without_database();
        let oversized_task_id = "a".repeat(hivemind_proto::TASK_ID_MAX_BYTES + 1);

        let output = node_service
            .task_output_upload(Request::new(TaskOutputUploadRequest {
                task_id: oversized_task_id.clone(),
                worker_id: String::new(),
                retry_count: 0,
                output: "stdout".into(),
                token: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        let result = node_service
            .task_result_upload(Request::new(TaskResultUploadRequest {
                task_id: oversized_task_id.clone(),
                worker_id: String::new(),
                retry_count: 0,
                result_torrent: "btih:result".into(),
                token: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        let usage = node_service
            .task_usage(Request::new(TaskUsageRequest {
                execution_observation: None,
                resource_observation: None,
                usage_received: false,
                task_id: oversized_task_id,
                worker_id: String::new(),
                retry_count: 0,
                usage: Some(hivemind_proto::ResourceUsage {
                    cpu_percent: 1.0,
                    memory_percent: 1.0,
                    gpu_percent: 0.0,
                    vram_percent: 0.0,
                    storage_percent: 0.0,
                }),
                token: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!output.success);
        assert_eq!(output.status_message, "Task id is required");
        assert!(!result.success);
        assert_eq!(result.status_message, "Task id is required");
        assert!(!usage.success);
        assert_eq!(usage.status_message, "Task id is required");
    }

    #[tokio::test]
    async fn master_task_id_rpcs_reject_oversized_ids_before_state_access() {
        let service = GrpcMasterNodeService::new(nodepool_state_without_database());
        let oversized_task_id = "a".repeat(hivemind_proto::TASK_ID_MAX_BYTES + 1);

        let result_error = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: String::new(),
                task_id: oversized_task_id.clone(),
            }))
            .await
            .expect_err("oversized result task ID must fail admission");
        let stop_error = service
            .stop_task(Request::new(StopTaskRequest {
                token: String::new(),
                task_id: oversized_task_id.clone(),
            }))
            .await
            .expect_err("oversized stop task ID must fail admission");
        let log_error = service
            .get_tasklog(Request::new(TasklogRequest {
                token: String::new(),
                task_id: oversized_task_id.clone(),
            }))
            .await
            .expect_err("oversized log task ID must fail admission");
        let artifact_error = service
            .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                token: String::new(),
                task_id: oversized_task_id,
                artifact_key: String::new(),
            }))
            .await
            .expect_err("oversized artifact task ID must fail admission");

        for error in [result_error, stop_error, log_error, artifact_error] {
            assert_eq!(error.code(), tonic::Code::InvalidArgument);
            assert_eq!(error.message(), "Invalid task_id");
        }
    }

    fn node_manager_service_without_database() -> GrpcNodeManagerService {
        GrpcNodeManagerService::new(nodepool_state_without_database())
    }

    fn nodepool_state_without_database() -> Arc<NodepoolState> {
        let config = HivemindConfig::for_test();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://postgres:postgres@127.0.0.1/hivemind_test")
            .unwrap();
        let db = hivemind_database::DatabaseManager { pool };
        let auth = AuthManager::new(&db, "worker-report-task-id-test", 24);
        let scheduler = TaskScheduler::new(db.clone(), auth.clone());
        let node_manager = Arc::new(NodeManager::new(&config, db));
        Arc::new(NodepoolState {
            auth,
            worker_execution_private_key_pem: config.auth.worker_execution_private_key_pem.clone(),
            worker_execution_public_key_pem: config.auth.worker_execution_public_key_pem.clone(),
            managed_consensus_rollout_mode: config.managed_consensus.rollout_mode,
            managed_consensus_replica_count: config.managed_consensus.replica_count,
            managed_consensus_quorum: config.managed_consensus.quorum,
            managed_consensus_max_replicas: config.managed_consensus.max_replicas,
            managed_consensus_timeout_secs: config.managed_consensus.timeout_secs,
            node_manager,
            session_registry: hivemind_client_core::SessionRegistry::shared(Default::default()),
            dispatcher: None,
            scheduler,
            artifact_root: artifact_root_for_config(&config),
        })
    }

    #[test]
    fn managed_upload_contract_enforces_source_and_input_caps_without_a_v0_budget_ceiling() {
        let exact_source = "s".repeat(hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES);
        let oversized_source = "s".repeat(hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES + 1);
        let exact_input = "i".repeat(hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES);
        let oversized_input = "i".repeat(hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES + 1);

        assert_eq!(
            validate_runtime_contract(
                "hcode",
                &exact_source,
                &exact_input,
                hivemind_proto::MANAGED_BUDGET_MAX_USAGE_UNITS,
            ),
            Ok(())
        );
        assert_eq!(
            validate_runtime_contract("hcode", &oversized_source, "{}", 1,),
            Err("hcode task_source exceeds the byte limit")
        );
        assert_eq!(
            validate_runtime_contract("hcode", "return 1;", &oversized_input, 1,),
            Err("hcode JSON input exceeds the byte limit")
        );
        assert_eq!(
            validate_runtime_contract(
                "hcode",
                "return 1;",
                "{}",
                hivemind_proto::MANAGED_BUDGET_MAX_USAGE_UNITS + 1,
            ),
            Ok(())
        );
    }

    #[test]
    fn managed_upload_contract_rejects_blank_fields_and_nonpositive_budget() {
        assert_eq!(
            validate_runtime_contract("hcode", "", "{}", 1),
            Err("hcode requires non-empty task_source")
        );
        assert_eq!(
            validate_runtime_contract("hcode", "return 1;", "", 1),
            Err("hcode requires non-empty JSON input")
        );
        assert_eq!(
            validate_runtime_contract("hcode", "return 1;", "{}", 0),
            Err("hcode budget must be positive")
        );
        assert_eq!(
            validate_runtime_contract("hcode", "return 1;", "{}", -1),
            Err("hcode budget must be positive")
        );
    }

    #[test]
    fn retired_runtime_upload_returns_the_hcode_migration_error() {
        for (runtime, replacement) in [
            ("managed-function-v0", "hcode"),
            ("managed-function-v1", "hcode"),
            ("managed-function-gpu-v1", "hcode-gpu"),
        ] {
            assert_eq!(
                validate_runtime_contract(&format!(" {runtime} "), "return 1;", "{}", 1)
                    .unwrap_err(),
                format!("{runtime} has been retired; use {replacement}")
            );
        }
    }

    #[test]
    fn upload_runtime_contract_fails_closed_without_breaking_non_managed_tasks() {
        assert_eq!(
            validate_runtime_contract("native-v1", "", "", 0),
            Err("unsupported task runtime")
        );
        assert_eq!(validate_runtime_contract("", "", "btih:input", 0), Ok(()));
    }

    #[test]
    fn production_sandboxed_dsl_runtime_accepts_valid_task_contract() {
        assert_eq!(
            validate_runtime_contract("production_sandboxed_dsl", "return input;", "{}", 1,),
            Ok(())
        );
    }
    #[test]
    fn general_compute_runtime_requires_manifest_bytes() {
        assert_eq!(
            validate_runtime_contract_with_manifest(
                "general-compute-v1alpha1",
                "",
                &[],
                &[],
                "{}",
                1,
            ),
            Err("general-compute-v1alpha1 requires a non-empty request manifest")
        );
    }

    #[test]
    fn general_compute_runtime_accepts_a_valid_manifest() {
        let request = valid_general_compute_request();
        let bytes = serde_json::to_vec(&request).unwrap();

        assert_eq!(
            validate_runtime_contract_with_manifest(
                "general-compute-v1alpha1",
                "",
                &bytes,
                &[],
                "{}",
                1,
            ),
            Ok(())
        );
    }

    #[test]
    fn general_compute_submission_uses_manifest_as_input_reference() {
        let request = valid_general_compute_request();
        let bytes = serde_json::to_vec(&request).unwrap();

        assert_eq!(
            validate_task_input_contract("general-compute-v1alpha1", "", &bytes, &[],),
            Ok(())
        );
    }

    pub(crate) fn valid_general_compute_request() -> general_compute_runtime::GeneralComputeRequest
    {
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
        request
    }

    pub(crate) fn valid_managed_gpu_request(
        task_id: &str,
    ) -> general_compute_runtime::managed_gpu::ManagedGpuRequest {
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
            execution_id: format!("gpu-execution-{task_id}"),
            attempt_id: format!("gpu-attempt-{task_id}"),
            idempotency_key: format!("gpu-idempotency-{task_id}"),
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
            reservation_cpt: 1_000,
            billing_version: general_compute_runtime::managed_gpu::MANAGED_GPU_BILLING_VERSION
                .into(),
            cost_model_version:
                general_compute_runtime::managed_gpu::MANAGED_GPU_COST_MODEL_VERSION.into(),
            settlement_basis: general_compute_runtime::managed_gpu::MANAGED_GPU_SETTLEMENT_BASIS
                .into(),
        };
        request.request_digest = request.canonical_request_digest();
        request
    }

    fn valid_managed_gpu_capability(
        request: &general_compute_runtime::managed_gpu::ManagedGpuRequest,
    ) -> general_compute_runtime::managed_gpu::ManagedGpuCapability {
        general_compute_runtime::managed_gpu::ManagedGpuCapability::new(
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

    fn valid_managed_gpu_registration(
        request: &general_compute_runtime::managed_gpu::ManagedGpuRequest,
        capability: &general_compute_runtime::managed_gpu::ManagedGpuCapability,
    ) -> general_compute_runtime::TrustedWorkerCapabilityRegistration {
        general_compute_runtime::TrustedWorkerCapabilityRegistration {
            worker: general_compute_runtime::WorkerCapabilities {
                guest_image_digests: vec![request.guest_image_digest.clone()],
                capabilities: vec!["cuda".into()],
                max_threads: 4,
                gpu_available: true,
            },
            gpu_capabilities: vec![],
            managed_gpu_backends: vec![
                general_compute_runtime::managed_gpu::ManagedGpuBackendRegistration {
                    backend_id: request.backend_id.clone(),
                    runtime_version:
                        general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION.into(),
                    semantics_manifest_sha256:
                        general_compute_runtime::managed_gpu::MANAGED_GPU_SEMANTICS_MANIFEST_SHA256
                            .into(),
                    operation_registry_version:
                        general_compute_runtime::managed_gpu::MANAGED_GPU_OPERATION_REGISTRY_VERSION
                            .into(),
                    guest_image_digest: request.guest_image_digest.clone(),
                    billing_version:
                        general_compute_runtime::managed_gpu::MANAGED_GPU_BILLING_VERSION.into(),
                    cost_model_version:
                        general_compute_runtime::managed_gpu::MANAGED_GPU_COST_MODEL_VERSION.into(),
                    reservation_cpt: request.reservation_cpt,
                    max_source_bytes: 256 * 1024,
                    max_input_bytes: 16 * 1024 * 1024,
                    max_output_bytes: 16 * 1024 * 1024,
                    max_operations: 1_000_000,
                    max_gpu_time_ms: 120_000,
                    capabilities: vec![capability.clone()],
                },
            ],
            backends: vec![],
        }
    }

    fn valid_managed_gpu_result(
        request: &general_compute_runtime::managed_gpu::ManagedGpuRequest,
        capability: &general_compute_runtime::managed_gpu::ManagedGpuCapability,
        status: general_compute_runtime::managed_gpu::ManagedGpuStatus,
        output: &str,
    ) -> general_compute_runtime::managed_gpu::ManagedGpuResult {
        let completed = status == general_compute_runtime::managed_gpu::ManagedGpuStatus::Completed;
        let failed = status == general_compute_runtime::managed_gpu::ManagedGpuStatus::Failed;
        let executed_operations = if completed { 1 } else { 0 };
        general_compute_runtime::managed_gpu::ManagedGpuResult {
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
            exit_code: completed.then_some(0).or_else(|| failed.then_some(1)),
            error_code: (!completed).then(|| "gpu_execution_error".into()),
            output: output.into(),
            output_sha256: general_compute_runtime::sha256_digest(output.as_bytes()),
            selected_gpu: capability.clone(),
            usage: general_compute_runtime::managed_gpu::ManagedGpuUsage {
                source_bytes: request.source.len() as u64,
                input_bytes: request.input_json.len() as u64,
                output_bytes: output.len() as u64,
                executed_operations,
                operation_cost_units: executed_operations * 10,
                wall_time_ms: 1,
                gpu_time_ms: 1,
                gpu_memory_bytes: 1024,
            },
            evidence: general_compute_runtime::managed_gpu::ManagedGpuEvidence::default(),
        }
    }

    async fn seed_managed_gpu_result(
        service: &GrpcMasterNodeService,
        task_id: &str,
        request: &general_compute_runtime::managed_gpu::ManagedGpuRequest,
        worker_id: &str,
        result: &general_compute_runtime::managed_gpu::ManagedGpuResult,
        task_status: &str,
    ) {
        let pool = &service.state.scheduler.database().pool;
        let billing_settled = task_status == "COMPLETED";
        let billed_amount = if billing_settled {
            i64::try_from(request.reservation_cpt).expect("reservation fits in task amount")
        } else {
            0
        };
        let capability = result.selected_gpu.clone();
        let registration = valid_managed_gpu_registration(request, &capability);
        let manifest = serde_json::to_vec(request).unwrap();
        sqlx::query(
            "UPDATE tasks
             SET runtime = $1,
                 worker_id = $2,
                 managed_gpu_manifest_json = $3,
                 torrent_source = NULL,
                 task_source = NULL,
                 result_torrent = NULL,
                 status = $4,
                 billing_settled = $5,
                 billed_amount = $6,
                 retry_count = 0
             WHERE task_id = $7",
        )
        .bind(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION)
        .bind(worker_id)
        .bind(&manifest)
        .bind(task_status)
        .bind(billing_settled)
        .bind(billed_amount)
        .bind(task_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO managed_gpu_attempt_bindings
                (task_id, attempt_generation, worker_id,
                 capability_snapshot_json, selected_gpu_json)
             VALUES ($1, 1, $2, $3, $4)",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(serde_json::to_vec(&registration).unwrap())
        .bind(serde_json::to_vec(&capability).unwrap())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO managed_gpu_results
                (task_id, attempt_id, attempt_generation, worker_id, result_json)
             VALUES ($1, $2, 1, $3, $4)",
        )
        .bind(task_id)
        .bind(&request.attempt_id)
        .bind(worker_id)
        .bind(serde_json::to_vec(result).unwrap())
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_get_task_result_returns_completed_managed_gpu_json_without_torrent() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let worker_id = format!("grpc-managed-gpu-result-worker-{task_id}");
        let request = valid_managed_gpu_request(&task_id);
        let capability = valid_managed_gpu_capability(&request);
        let result = valid_managed_gpu_result(
            &request,
            &capability,
            general_compute_runtime::managed_gpu::ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        seed_managed_gpu_result(
            &service,
            &task_id,
            &request,
            &worker_id,
            &result,
            "COMPLETED",
        )
        .await;
        let before: (i64, i32, bool, i64) = sqlx::query_as(
            "SELECT billed_amount, retry_count, billing_settled, managed_output_bytes
             FROM tasks WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&service.state.scheduler.database().pool)
        .await
        .unwrap();

        let response = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let decoded: general_compute_runtime::managed_gpu::ManagedGpuResult =
            serde_json::from_slice(&response.managed_gpu_result_json).unwrap();

        let after: (i64, i32, bool, i64) = sqlx::query_as(
            "SELECT billed_amount, retry_count, billing_settled, managed_output_bytes
             FROM tasks WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(response.success);
        assert_eq!(response.status_message, "OK");
        assert!(response.result_torrent.is_empty());
        assert_eq!(decoded, result);
        assert_eq!(
            after, before,
            "reading a result must not mutate settlement state"
        );
    }

    #[tokio::test]
    async fn test_get_task_result_returns_managed_gpu_failures_as_typed_json() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, base_task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let cases = [
            (
                general_compute_runtime::managed_gpu::ManagedGpuStatus::Failed,
                "FAILED",
            ),
            (
                general_compute_runtime::managed_gpu::ManagedGpuStatus::Cancelled,
                "CANCELLED",
            ),
            (
                general_compute_runtime::managed_gpu::ManagedGpuStatus::TimedOut,
                "TIMED_OUT",
            ),
            (
                general_compute_runtime::managed_gpu::ManagedGpuStatus::ResourceExhausted,
                "FAILED",
            ),
            (
                general_compute_runtime::managed_gpu::ManagedGpuStatus::BackendUnavailable,
                "FAILED",
            ),
        ];
        let mut task_ids = Vec::new();
        for (index, (status, task_status)) in cases.into_iter().enumerate() {
            let task_id = if index == 0 {
                base_task_id.clone()
            } else {
                format!("{base_task_id}-status-{index}")
            };
            if index != 0 {
                service
                    .state
                    .scheduler
                    .create_task(&make_task(&task_id, &owner))
                    .await
                    .unwrap();
            }
            let worker_id = format!("grpc-managed-gpu-failure-worker-{index}-{task_id}");
            let request = valid_managed_gpu_request(&task_id);
            let capability = valid_managed_gpu_capability(&request);
            let result = valid_managed_gpu_result(&request, &capability, status, "");
            seed_managed_gpu_result(
                &service,
                &task_id,
                &request,
                &worker_id,
                &result,
                task_status,
            )
            .await;
            sqlx::query(
                "UPDATE tasks SET result_torrent = 'stale-legacy-torrent' WHERE task_id = $1",
            )
            .bind(&task_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
            let response = service
                .get_task_result(Request::new(GetTaskResultRequest {
                    token: owner_token.clone(),
                    task_id: task_id.clone(),
                }))
                .await
                .unwrap()
                .into_inner();
            let decoded: general_compute_runtime::managed_gpu::ManagedGpuResult =
                serde_json::from_slice(&response.managed_gpu_result_json).unwrap();
            assert!(!response.success);
            assert_eq!(decoded.status, status);
            assert!(response.result_torrent.is_empty());
            assert!(response.status_message.contains(match status {
                general_compute_runtime::managed_gpu::ManagedGpuStatus::Failed => "failed",
                general_compute_runtime::managed_gpu::ManagedGpuStatus::Cancelled => "cancelled",
                general_compute_runtime::managed_gpu::ManagedGpuStatus::TimedOut => "timed out",
                general_compute_runtime::managed_gpu::ManagedGpuStatus::ResourceExhausted =>
                    "exhausted",
                general_compute_runtime::managed_gpu::ManagedGpuStatus::BackendUnavailable =>
                    "unavailable",
                general_compute_runtime::managed_gpu::ManagedGpuStatus::Completed => unreachable!(),
            }));
            task_ids.push(task_id);
        }
        for task_id in task_ids {
            cleanup(&service.state.scheduler, &task_id, &owner).await;
        }
    }

    #[tokio::test]
    async fn test_get_task_result_authorizes_managed_gpu_before_result_validation() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let request = valid_managed_gpu_request(&task_id);
        sqlx::query(
            "UPDATE tasks
             SET runtime = $1, managed_gpu_manifest_json = $2
             WHERE task_id = $3",
        )
        .bind(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION)
        .bind(serde_json::to_vec(&request).unwrap())
        .bind(&task_id)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        let response = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: other_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert_eq!(response.status_message, "Not authorized");
        assert!(response.managed_gpu_result_json.is_empty());
    }

    #[tokio::test]
    async fn test_get_task_result_rejects_malformed_managed_gpu_bytes() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let request = valid_managed_gpu_request(&task_id);
        let capability = valid_managed_gpu_capability(&request);
        let result = valid_managed_gpu_result(
            &request,
            &capability,
            general_compute_runtime::managed_gpu::ManagedGpuStatus::Completed,
            "[[4,6]]",
        );
        let worker_id = format!("grpc-managed-gpu-malformed-worker-{task_id}");
        seed_managed_gpu_result(
            &service,
            &task_id,
            &request,
            &worker_id,
            &result,
            "COMPLETED",
        )
        .await;
        sqlx::query("UPDATE managed_gpu_results SET result_json = $1 WHERE task_id = $2")
            .bind(b"not-json".as_slice())
            .bind(&task_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();

        let error = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .expect_err("Nodepool must fail closed on malformed persisted GPU JSON");
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert_eq!(error.code(), tonic::Code::Internal);
        assert_eq!(
            error.message(),
            "managed GPU result failed Nodepool validation"
        );
    }

    #[tokio::test]
    async fn artifact_chunk_upload_requires_owner_and_allows_identical_replay() {
        let Some((master, task_id, other_token, owner)) = test_service().await else {
            return;
        };
        let service = GrpcGeneralComputeArtifactService::new(master.state.clone());
        let owner_token = token_for(&service.state.auth, &owner);
        let bytes = b"source".to_vec();
        let mut request = valid_general_compute_request();
        request.source_artifact.inline_bytes = None;
        request.source_artifact.chunks = vec![general_compute_runtime::ArtifactChunk {
            offset: 0,
            size_bytes: bytes.len() as u64,
            sha256: general_compute_runtime::sha256_digest(&bytes),
        }];
        request.source_artifact.size_bytes = bytes.len() as u64;
        request.source_artifact.sha256 = general_compute_runtime::sha256_digest(&bytes);
        request.request_digest = request.canonical_request_digest();
        let manifest = serde_json::to_vec(&request).unwrap();
        sqlx::query(
            "UPDATE tasks
             SET runtime = $1, general_compute_manifest_json = $2, status = 'PENDING'
             WHERE task_id = $3",
        )
        .bind(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION)
        .bind(&manifest)
        .bind(&task_id)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();

        let upload = |token: String, payload: Vec<u8>| GeneralComputeArtifactChunkUpload {
            token,
            task_id: task_id.clone(),
            artifact_id: "source".into(),
            offset: 0,
            size_bytes: payload.len() as i64,
            sha256: general_compute_runtime::sha256_digest(&payload),
            bytes: payload,
        };

        let denied = service
            .upload_chunk(Request::new(upload(other_token, bytes.clone())))
            .await
            .expect_err("a non-owner must not upload task artifacts");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);

        let first = service
            .upload_chunk(Request::new(upload(owner_token.clone(), bytes.clone())))
            .await
            .unwrap()
            .into_inner();
        assert!(first.success);
        let replay = service
            .upload_chunk(Request::new(upload(owner_token, bytes.clone())))
            .await
            .unwrap()
            .into_inner();
        assert!(replay.success);

        let conflict = service
            .upload_chunk(Request::new(upload(
                token_for(&service.state.auth, &owner),
                b"tamper".to_vec(),
            )))
            .await
            .expect_err("a conflicting payload must be rejected");
        assert_eq!(conflict.code(), tonic::Code::InvalidArgument);

        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    /// The whole sealed-storage path over real gRPC: the computing Worker seals and
    /// uploads, five storing Workers keep one shard each, and the owner gets the
    /// shards back from any three of them and is the only one able to decrypt.
    #[tokio::test]
    async fn sealed_output_travels_to_storage_workers_and_back_to_its_owner() {
        use hivemind_output_storage::{erasure, seal};
        use hivemind_proto::{
            output_storage_service_client::OutputStorageServiceClient,
            output_storage_service_server::OutputStorageServiceServer, FetchOutputRequest,
        };
        use hivemind_task_scheduler::output_storage::{PlacementRequest, ShardDigest};
        use hivemind_worker_executor::output_agent::{run_once, seal_claims, ShardStore};

        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let Some((master, task_id, _other_token, owner)) = test_service().await else {
            return;
        };
        let state = master.state.clone();
        let pool = state.scheduler.database().pool.clone();
        let nodes = GrpcNodeManagerService::new(state.clone());
        let owner_token = token_for(&state.auth, &owner);
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'h', 1000)
             ON CONFLICT (username) DO UPDATE SET balance = 1000",
        )
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
        // Other tests may leave Workers behind; only these six may be chosen.
        sqlx::query("UPDATE worker_nodes SET provider_enabled = false")
            .execute(&pool)
            .await
            .unwrap();
        let workers: Vec<String> = (0..6)
            .map(|n| format!("sealed-{n}-{}", uuid::Uuid::new_v4().simple()))
            .collect();
        for worker in &workers {
            register_report_worker(&nodes, &owner, worker).await;
        }
        let computer = workers[0].clone();
        sqlx::query(
            "UPDATE worker_nodes SET registered_at = NOW() - INTERVAL '2 days',
                 provider_enabled = (worker_id <> $2) WHERE worker_id = ANY($1)",
        )
        .bind(&workers)
        .bind(&computer)
        .execute(&pool)
        .await
        .unwrap();

        let owner_secret = [21u8; 32];
        let plain: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let dirs: Vec<_> = workers
            .iter()
            .map(|_| tempfile::tempdir().unwrap())
            .collect();
        let stores: Vec<_> = dirs
            .iter()
            .map(|d| ShardStore::open(d.path(), 16 * 1024 * 1024).unwrap())
            .collect();
        let claims = seal_claims(
            &[hivemind_proto::OutputArtifactClaim {
                name: "weights".into(),
                sha256: general_compute_runtime::sha256_digest(&plain),
                size_bytes: plain.len() as u64,
                shard_sha256: Vec::new(),
            }],
            &seal::public_key(&owner_secret),
            &[4; 32],
            &task_id,
            &stores[0],
            |_| Some(plain.clone()),
        )
        .unwrap();
        let claim = &claims[0];
        output_storage(&state)
            .place(&PlacementRequest {
                task_id: task_id.clone(),
                name: claim.name.clone(),
                sealed_sha256: claim.sha256.clone(),
                sealed_size: claim.size_bytes as i64,
                shards: claim
                    .shard_sha256
                    .iter()
                    .map(|sha256| ShardDigest {
                        sha256: sha256.clone(),
                        size_bytes: (claim.size_bytes as i64 + 2) / 3,
                    })
                    .collect(),
                retention_secs: 3600,
                holders: vec![computer.clone()],
            })
            .await
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(OutputStorageServiceServer::new(
                    GrpcOutputStorageService::new(state.clone()),
                ))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let mut client = OutputStorageServiceClient::connect(format!("http://{address}"))
            .await
            .unwrap();
        // One pass lets the computer upload, the next lets the keepers store.
        for _ in 0..2 {
            for (worker, store) in workers.iter().zip(&stores) {
                run_once(&mut client, &owner_token, worker, store)
                    .await
                    .unwrap();
            }
        }
        let stored: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM output_shards s JOIN output_objects o ON o.id = s.object_id
             WHERE o.task_id = $1 AND s.state = 'stored'",
        )
        .bind(&task_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored, 5, "every shard is kept by its Worker");

        let fetch = |index: Option<u32>| FetchOutputRequest {
            token: owner_token.clone(),
            task_id: task_id.clone(),
            name: "weights".into(),
            shard_index: index,
        };
        // Asking makes the keepers send their shards back.
        let asked = client.fetch_output(fetch(None)).await.unwrap().into_inner();
        assert!(asked.available_shards.is_empty());
        // Only three keepers answer: two Workers being offline is tolerated.
        for (worker, store) in workers.iter().zip(&stores).skip(3) {
            run_once(&mut client, &owner_token, worker, store)
                .await
                .unwrap();
        }
        let ready = client.fetch_output(fetch(None)).await.unwrap().into_inner();
        assert_eq!(ready.available_shards.len(), 3);
        let mut shards = Vec::new();
        for index in &ready.available_shards {
            let got = client
                .fetch_output(fetch(Some(*index)))
                .await
                .unwrap()
                .into_inner();
            shards.push(erasure::Shard {
                index: *index as u8,
                bytes: got.bytes,
            });
        }
        let sealed = erasure::decode(&shards, 3, 5, ready.sealed_size as usize).unwrap();
        assert_eq!(
            general_compute_runtime::sha256_digest(&sealed),
            ready.sealed_sha256
        );
        assert_eq!(
            seal::open(&owner_secret, &task_id, "weights", &sealed).unwrap(),
            plain
        );
        server.abort();
        cleanup(&state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn only_the_owner_may_list_task_outputs() {
        let Some((master, task_id, other_token, owner)) = test_service().await else {
            return;
        };
        let service = GrpcGeneralComputeArtifactService::new(master.state.clone());
        let list = |token: String, id: String| {
            service.list_task_outputs(Request::new(hivemind_proto::ListTaskOutputsRequest {
                token,
                task_id: id,
            }))
        };

        // A task without a certificate keeps nothing, which is a valid answer.
        let own = list(token_for(&service.state.auth, &owner), task_id.clone())
            .await
            .unwrap()
            .into_inner();
        assert!(own.outputs.is_empty());

        // Another account, a missing task and a bad token never learn more than "not found".
        let foreign = list(other_token, task_id.clone()).await.unwrap_err();
        assert_eq!(foreign.code(), tonic::Code::NotFound);
        let missing = list(
            token_for(&service.state.auth, &owner),
            "no-such-task".into(),
        )
        .await
        .unwrap_err();
        assert_eq!(missing.code(), tonic::Code::NotFound);
        let bad = list("not-a-token".into(), task_id.clone())
            .await
            .unwrap_err();
        assert_eq!(bad.code(), tonic::Code::Unauthenticated);

        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn artifact_chunk_upload_rejects_terminal_tasks() {
        let Some((master, task_id, _other_token, owner)) = test_service().await else {
            return;
        };
        let service = GrpcGeneralComputeArtifactService::new(master.state.clone());
        let token = token_for(&service.state.auth, &owner);
        sqlx::query("UPDATE tasks SET runtime = $1, status = 'COMPLETED' WHERE task_id = $2")
            .bind(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION)
            .bind(&task_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();

        let error = service
            .upload_chunk(Request::new(GeneralComputeArtifactChunkUpload {
                token,
                task_id: task_id.clone(),
                artifact_id: "source".into(),
                offset: 0,
                size_bytes: 1,
                sha256: general_compute_runtime::sha256_digest(b"x"),
                bytes: b"x".to_vec(),
            }))
            .await
            .expect_err("terminal tasks must not accept new source chunks");
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn upload_task_rejects_unsupported_runtime_from_direct_grpc_caller() {
        // The token is checked against the database (see auth::validate_session), so this test needs one.
        let (service, _task_id, _other_token, _owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner = "grpc-runtime-bypass-owner";
        let rejected_task_id = format!("grpc-runtime-bypass-{}", uuid::Uuid::new_v4());
        let response = service
            .upload_task(Request::new(UploadTaskRequest {
                output_recipient_key: Vec::new(),
                output_retention_secs: 0,
                output_salt: Vec::new(),
                task_id: rejected_task_id.clone(),
                torrent: "{}".into(),
                requirements: Some(ProtoResourceSpec::default()),
                location: String::new(),
                host_count: 1,
                token: token_for(&service.state.auth, owner),
                max_cpt: 1,
                runtime: "native-v1".into(),
                task_source: "return 1;".into(),
                package_data: Default::default(),
                package_filename: String::new(),
                general_compute_manifest_json: Vec::new(),
                managed_dsl_backend_id: String::new(),
                managed_dsl_semantics_manifest_sha256: String::new(),
                managed_gpu_manifest_json: Vec::new(),
                managed_consensus_version: 0,
                managed_replica_count: 0,
                managed_quorum: 0,
                p2p_artifacts: false,
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert_eq!(response.status_message, "unsupported task runtime");
    }

    #[tokio::test]
    async fn upload_task_rejects_retired_runtimes_before_persisting_any_assignment() {
        // The token is checked against the database (see auth::validate_session), so this test needs one.
        let (service, _task_id, _other_token, _owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner = "grpc-retired-runtime-owner";
        for (runtime, replacement) in [
            ("managed-function-v0", "hcode"),
            ("managed-function-v1", "hcode"),
            ("managed-function-gpu-v1", "hcode-gpu"),
        ] {
            let rejected_task_id = format!("grpc-retired-{runtime}-{}", uuid::Uuid::new_v4());
            let response = service
                .upload_task(Request::new(UploadTaskRequest {
                    output_recipient_key: Vec::new(),
                    output_retention_secs: 0,
                    output_salt: Vec::new(),
                    task_id: rejected_task_id,
                    torrent: "{}".into(),
                    requirements: Some(ProtoResourceSpec::default()),
                    location: String::new(),
                    host_count: 1,
                    token: token_for(&service.state.auth, owner),
                    max_cpt: 1,
                    runtime: runtime.into(),
                    task_source: "return 1;".into(),
                    package_data: Default::default(),
                    package_filename: String::new(),
                    general_compute_manifest_json: Vec::new(),
                    managed_dsl_backend_id: String::new(),
                    managed_dsl_semantics_manifest_sha256: String::new(),
                    managed_gpu_manifest_json: Vec::new(),
                    managed_consensus_version: 0,
                    managed_replica_count: 0,
                    managed_quorum: 0,
                    p2p_artifacts: false,
                }))
                .await
                .unwrap()
                .into_inner();

            // Admission must reject retired names before any assignment is persisted.
            assert!(!response.success);
            assert_eq!(
                response.status_message,
                format!("{runtime} has been retired; use {replacement}")
            );
        }
    }

    #[tokio::test]
    async fn test_service_uses_isolated_schema() {
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };

        let schema: String = sqlx::query_scalar("SELECT current_schema()")
            .fetch_one(&service.state.scheduler.database().pool)
            .await
            .unwrap();

        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(
            schema.starts_with("hm_test_"),
            "node-manager gRPC tests must use an isolated schema, got {schema}"
        );
    }

    #[tokio::test]
    async fn validate_general_compute_transfer_lease_accepts_only_fully_bound_active_identity() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };

        let general_task_id = format!("grpc-transfer-lease-{}", uuid::Uuid::new_v4());
        let mut request = valid_general_compute_request();
        request.execution_id = format!("execution-{general_task_id}");
        request.attempt_id = format!("attempt-{general_task_id}");
        request.idempotency_key = format!("idempotency-{general_task_id}");
        request.request_digest = request.canonical_request_digest();
        let mut general_task = make_task(&general_task_id, &owner);
        general_task.runtime =
            Some(general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into());
        general_task.general_compute_manifest_json = Some(serde_json::to_vec(&request).unwrap());
        master_service
            .state
            .scheduler
            .create_task(&general_task)
            .await
            .unwrap();

        let worker_id = format!("grpc-transfer-worker-{}", uuid::Uuid::new_v4());
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&general_task_id, &worker_id, "127.0.0.1:50053")
            .await
            .unwrap();
        let generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM general_compute_transfer_leases
             WHERE task_id = $1 AND state = 'active'",
        )
        .bind(&general_task_id)
        .fetch_one(&master_service.state.scheduler.database().pool)
        .await
        .unwrap();

        let signer = hivemind_auth::worker_execution::WorkerExecutionSigner::from_pem(
            &master_service.state.worker_execution_private_key_pem,
        )
        .unwrap();
        let token = signer
            .encode_execution_claims(
                &Claims {
                    sub: owner.clone(),
                    user_id: owner.clone(),
                    role: Some("worker-execution".into()),
                    task_id: Some(general_task_id.clone()),
                    worker_id: Some(worker_id.clone()),
                    exp: (Utc::now().timestamp() + 300) as usize,
                    iat: Utc::now().timestamp() as usize,
                },
                &hivemind_auth::worker_execution::WorkerExecutionIdentity {
                    execution_id: request.execution_id.clone(),
                    attempt_id: request.attempt_id.clone(),
                    idempotency_key: request.idempotency_key.clone(),
                    request_digest: request.request_digest.clone(),
                    transfer_generation: generation,
                },
            )
            .unwrap();

        let addr = reserve_loopback_addr().expect("loopback address should be available");
        let server_state = master_service.state.clone();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(NodeManagerServiceServer::new(GrpcNodeManagerService::new(
                    server_state,
                )))
                .serve(addr)
                .await
        });
        let mut client = None;
        for _ in 0..30 {
            match NodeManagerServiceClient::connect(format!("http://{addr}")).await {
                Ok(value) => {
                    client = Some(value);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        let mut client = client.expect("Nodepool gRPC authority should become reachable");
        let request_for_authority = || ValidateGeneralComputeTransferLeaseRequest {
            token: token.clone(),
            worker_id: worker_id.clone(),
            task_id: general_task_id.clone(),
            execution_id: request.execution_id.clone(),
            attempt_id: request.attempt_id.clone(),
            transfer_generation: generation,
            idempotency_key: request.idempotency_key.clone(),
            request_digest: request.request_digest.clone(),
        };

        let active = client
            .validate_general_compute_transfer_lease(Request::new(request_for_authority()))
            .await
            .unwrap()
            .into_inner();
        assert!(active.success, "{}", active.status_message);

        let mut invalid_token = request_for_authority();
        invalid_token.token = "not-a-worker-execution-token".into();
        let invalid_token = client
            .validate_general_compute_transfer_lease(Request::new(invalid_token))
            .await
            .unwrap()
            .into_inner();
        assert!(!invalid_token.success);
        assert_eq!(
            invalid_token.status_message,
            "invalid worker execution token"
        );

        let mut drifted = Vec::new();
        let mut value = request_for_authority();
        value.worker_id = "worker-drift".into();
        drifted.push(("worker_id", value));
        let mut value = request_for_authority();
        value.task_id = "task-drift".into();
        drifted.push(("task_id", value));
        let mut value = request_for_authority();
        value.execution_id = "execution-drift".into();
        drifted.push(("execution_id", value));
        let mut value = request_for_authority();
        value.attempt_id = "attempt-drift".into();
        drifted.push(("attempt_id", value));
        let mut value = request_for_authority();
        value.transfer_generation += 1;
        drifted.push(("transfer_generation", value));
        let mut value = request_for_authority();
        value.idempotency_key = "idempotency-drift".into();
        drifted.push(("idempotency_key", value));
        let mut value = request_for_authority();
        value.request_digest =
            "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into();
        drifted.push(("request_digest", value));

        for (field, value) in drifted {
            let rejected = client
                .validate_general_compute_transfer_lease(Request::new(value))
                .await
                .unwrap()
                .into_inner();
            assert!(!rejected.success, "drifted {field} must be rejected");
            assert_eq!(
                rejected.status_message,
                "worker execution token is not bound to this transfer lease",
                "drifted {field} must fail before database authority"
            );
        }

        let repository = hivemind_task_scheduler::task_repository::TaskRepository::new(
            master_service.state.scheduler.database().pool.clone(),
        );
        let pending = repository
            .reset_to_pending_for_worker(&general_task_id, &worker_id)
            .await
            .unwrap();
        let revoked = client
            .validate_general_compute_transfer_lease(Request::new(request_for_authority()))
            .await
            .unwrap()
            .into_inner();
        assert!(!revoked.success);
        assert_eq!(revoked.status_message, "transfer lease is no longer active");

        let replacement: general_compute_runtime::GeneralComputeRequest = serde_json::from_slice(
            pending
                .general_compute_manifest_json
                .as_deref()
                .expect("redispatch must rotate the general-compute manifest"),
        )
        .unwrap();
        let replacement_worker = format!("grpc-transfer-worker-{}", uuid::Uuid::new_v4());
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&general_task_id, &replacement_worker, "127.0.0.1:50054")
            .await
            .unwrap();
        let replacement_lease = master_service
            .state
            .scheduler
            .general_compute_transfer_lease(&general_task_id)
            .await
            .unwrap()
            .expect("replacement assignment must create a transfer lease");
        assert_eq!(replacement_lease.generation, generation + 1);
        let replacement_token = signer
            .encode_execution_claims(
                &Claims {
                    sub: owner.clone(),
                    user_id: owner.clone(),
                    role: Some("worker-execution".into()),
                    task_id: Some(general_task_id.clone()),
                    worker_id: Some(replacement_worker.clone()),
                    exp: (Utc::now().timestamp() + 300) as usize,
                    iat: Utc::now().timestamp() as usize,
                },
                &hivemind_auth::worker_execution::WorkerExecutionIdentity {
                    execution_id: replacement.execution_id.clone(),
                    attempt_id: replacement.attempt_id.clone(),
                    idempotency_key: replacement.idempotency_key.clone(),
                    request_digest: replacement.request_digest.clone(),
                    transfer_generation: replacement_lease.generation,
                },
            )
            .unwrap();
        let replacement_authority = ValidateGeneralComputeTransferLeaseRequest {
            token: replacement_token,
            worker_id: replacement_worker,
            task_id: general_task_id.clone(),
            execution_id: replacement.execution_id,
            attempt_id: replacement.attempt_id,
            transfer_generation: replacement_lease.generation,
            idempotency_key: replacement.idempotency_key,
            request_digest: replacement.request_digest,
        };
        let replacement_active = client
            .validate_general_compute_transfer_lease(Request::new(replacement_authority.clone()))
            .await
            .unwrap()
            .into_inner();
        assert!(
            replacement_active.success,
            "{}",
            replacement_active.status_message
        );

        sqlx::query(
            "UPDATE general_compute_transfer_leases
             SET expires_at = NOW() - INTERVAL '1 second', updated_at = NOW()
             WHERE task_id = $1 AND state = 'active'",
        )
        .bind(&general_task_id)
        .execute(&master_service.state.scheduler.database().pool)
        .await
        .unwrap();
        let expired = client
            .validate_general_compute_transfer_lease(Request::new(replacement_authority))
            .await
            .unwrap()
            .into_inner();
        assert!(!expired.success);
        assert!(expired.status_message.contains("no longer active"));
        let state: String = sqlx::query_scalar(
            "SELECT state FROM general_compute_transfer_leases
             WHERE task_id = $1 AND generation = $2",
        )
        .bind(&general_task_id)
        .bind(replacement_lease.generation)
        .fetch_one(&master_service.state.scheduler.database().pool)
        .await
        .unwrap();
        assert_eq!(state, "expired");

        server.abort();
        cleanup(&master_service.state.scheduler, &general_task_id, &owner).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn validate_general_compute_transfer_lease_applies_wire_bounds_before_authority() {
        let service = GrpcNodeManagerService::new(nodepool_state_without_database());
        let response = service
            .validate_general_compute_transfer_lease(Request::new(
                ValidateGeneralComputeTransferLeaseRequest {
                    token: "x".repeat(hivemind_proto::WORKER_EXECUTION_TOKEN_MAX_BYTES + 1),
                    worker_id: "worker-7".into(),
                    task_id: "task-1".into(),
                    execution_id: "execution-1".into(),
                    attempt_id: "attempt-1".into(),
                    transfer_generation: 1,
                    idempotency_key: "idempotency-1".into(),
                    request_digest:
                        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                            .into(),
                },
            ))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert_eq!(response.status_message, "invalid transfer lease request");
    }

    #[tokio::test]
    async fn the_daily_allowance_is_granted_once_a_day_to_a_session_or_an_api_token() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, _task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        sqlx::query("INSERT INTO users (username, password_hash) VALUES ($1, 'hash')")
            .bind(&owner)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let session = token_for(&service.state.auth, &owner);

        let off = GrpcUserService::new(service.state.clone()).with_allowance_settings(
            crate::allowance::AllowanceSettings {
                amount_cpt: 0,
                pool_floor_cpt: 0,
            },
        );
        let refused = off
            .claim_daily_allowance(Request::new(ClaimDailyAllowanceRequest {
                token: session.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!refused.success);
        assert!(
            refused.status_message.contains("not offered"),
            "{}",
            refused.status_message
        );

        let on = GrpcUserService::new(service.state.clone()).with_allowance_settings(
            crate::allowance::AllowanceSettings {
                amount_cpt: 50,
                pool_floor_cpt: 0,
            },
        );
        let before: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(&owner)
            .fetch_one(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        // A script holds an API token rather than a sign-in session, and it must be able to claim too.
        let created = GrpcUserService::new(service.state.clone())
            .create_api_token(Request::new(CreateApiTokenRequest {
                token: session.clone(),
                name: "script".into(),
                expires_in_days: 0,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(created.success, "{}", created.status_message);
        let granted = on
            .claim_daily_allowance(Request::new(ClaimDailyAllowanceRequest {
                token: created.api_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(granted.success, "{}", granted.status_message);
        assert_eq!(granted.granted_cpt, 50);
        assert_eq!(granted.balance, before + 50);
        assert!(!granted.next_claim_at.is_empty());

        let again = on
            .claim_daily_allowance(Request::new(ClaimDailyAllowanceRequest {
                token: session.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!again.success);
        assert!(
            again.status_message.contains("already claimed"),
            "{}",
            again.status_message
        );
        assert_eq!(again.granted_cpt, 0);

        let invalid = on
            .claim_daily_allowance(Request::new(ClaimDailyAllowanceRequest {
                token: "not-a-token".into(),
            }))
            .await
            .unwrap_err();
        assert_eq!(invalid.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn api_tokens_are_managed_by_sign_in_sessions_and_authenticate_reads() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, _task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        sqlx::query("INSERT INTO users (username, password_hash) VALUES ($1, 'hash')")
            .bind(&owner)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let user_service = GrpcUserService::new(service.state.clone());
        let session = token_for(&service.state.auth, &owner);

        let created = user_service
            .create_api_token(Request::new(CreateApiTokenRequest {
                token: session.clone(),
                name: "sdk".into(),
                expires_in_days: 0,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(created.success, "{}", created.status_message);
        assert!(created.api_token.starts_with("hmk_"));

        // A token cannot mint, list, or revoke tokens, so a leaked token cannot widen its own reach.
        let mint = user_service
            .create_api_token(Request::new(CreateApiTokenRequest {
                token: created.api_token.clone(),
                name: "escalate".into(),
                expires_in_days: 0,
            }))
            .await
            .unwrap_err();
        assert_eq!(mint.code(), tonic::Code::PermissionDenied);
        let list = user_service
            .list_api_tokens(Request::new(ListApiTokensRequest {
                token: created.api_token.clone(),
            }))
            .await
            .unwrap_err();
        assert_eq!(list.code(), tonic::Code::PermissionDenied);

        let listed = user_service
            .list_api_tokens(Request::new(ListApiTokensRequest {
                token: session.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(listed.tokens.len(), 1);
        assert_eq!(listed.tokens[0].token_id, created.token_id);
        assert!(listed.tokens[0].revoked_at.is_empty());

        // Reads that the account owns work with the token, and the balance belongs to the token's account.
        let balance = user_service
            .get_balance(Request::new(GetBalanceRequest {
                username: String::new(),
                token: created.api_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(balance.success);

        let revoked = user_service
            .revoke_api_token(Request::new(RevokeApiTokenRequest {
                token: session.clone(),
                token_id: created.token_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(revoked.success, "{}", revoked.status_message);
        let after = user_service
            .get_balance(Request::new(GetBalanceRequest {
                username: String::new(),
                token: created.api_token.clone(),
            }))
            .await
            .unwrap_err();
        assert_eq!(after.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn enrollment_rpcs_assign_and_recover_server_identity() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        sqlx::query("INSERT INTO users (username, password_hash) VALUES ($1, 'hash')")
            .bind(&owner)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let user_service = GrpcUserService::new(service.state.clone());
        let token = token_for(&service.state.auth, &owner);

        let issued = user_service
            .issue_enrollment_credential(Request::new(IssueEnrollmentCredentialRequest {
                token,
                role: "worker".into(),
                client_instance_id: "device-rpc-1".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(issued.success, "{}", issued.status_message);
        assert!(!issued.credential.is_empty());
        assert_eq!(issued.owner, owner);
        assert_eq!(issued.role, "worker");
        let credential = issued.credential.clone();

        let redeemed = user_service
            .redeem_enrollment_credential(Request::new(RedeemEnrollmentCredentialRequest {
                credential,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(redeemed.success, "{}", redeemed.status_message);
        assert_eq!(redeemed.owner, owner);
        assert_eq!(redeemed.role, "worker");
        assert_eq!(redeemed.client_instance_id, "device-rpc-1");
        assert!(redeemed.worker_id.starts_with("hm-worker-"));

        let mut tampered = issued.credential.clone();
        let last = tampered.pop().expect("issued credential has a secret");
        tampered.push(if last == '0' { '1' } else { '0' });
        let tampered_response = user_service
            .redeem_enrollment_credential(Request::new(RedeemEnrollmentCredentialRequest {
                credential: tampered,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!tampered_response.success);
        assert!(tampered_response.credential_id.is_empty());
        assert!(tampered_response.identity_id.is_empty());
        assert!(tampered_response.owner.is_empty());
        assert!(tampered_response.role.is_empty());
        assert!(tampered_response.client_instance_id.is_empty());
        assert!(tampered_response.worker_id.is_empty());
        assert_eq!(tampered_response.expires_at_unix, 0);

        let replay = user_service
            .redeem_enrollment_credential(Request::new(RedeemEnrollmentCredentialRequest {
                credential: issued.credential,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!replay.success);
        assert!(replay.credential_id.is_empty());
        assert!(replay.worker_id.is_empty());
        assert!(!replay.status_message.contains("hm-enroll-v1"));

        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&owner)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn enrollment_issuance_rejects_inactive_users_without_returning_credential() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        sqlx::query(
            "INSERT INTO users (username, password_hash, is_active) VALUES ($1, 'hash', false)",
        )
        .bind(&owner)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        let user_service = GrpcUserService::new(service.state.clone());
        let token = token_for(&service.state.auth, &owner);

        let error = user_service
            .issue_enrollment_credential(Request::new(IssueEnrollmentCredentialRequest {
                token,
                role: "worker".into(),
                client_instance_id: "device-inactive".into(),
            }))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unauthenticated);

        let persisted: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM enrollment_credentials WHERE owner = $1")
                .bind(&owner)
                .fetch_one(&service.state.scheduler.database().pool)
                .await
                .unwrap();
        assert_eq!(persisted, 0);
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&owner)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }
    #[tokio::test]
    async fn register_user_rejects_configured_admin_username() {
        // Given: a configured admin username and a real isolated registration database.
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let admin_username = format!("reserved-admin-{}", uuid::Uuid::new_v4());
        let _env_guard = AdminUsersEnvGuard::set(&format!("other-admin, {admin_username}"));
        let user_service = GrpcUserService::new(service.state.clone());

        // When: the public gRPC registration surface receives that username.
        let response = user_service
            .register_user(Request::new(RegisterUserRequest {
                username: admin_username.clone(),
                password: "valid-test-password".into(),
                email: format!("{admin_username}@example.com"),
            }))
            .await
            .unwrap()
            .into_inner();

        // Then: registration is denied and no account is persisted.
        let persisted: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE username = $1)")
                .bind(&admin_username)
                .fetch_one(&service.state.scheduler.database().pool)
                .await
                .unwrap();
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&admin_username)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(!persisted);
    }

    fn account_mail_settings(outbox: &std::path::Path) -> account::AccountSettings {
        account::AccountSettings {
            site_url: "http://localhost:3000".into(),
            mail: account::MailTransport::File(outbox.to_path_buf()),
        }
    }

    fn outbox_message_count(outbox: &std::path::Path) -> usize {
        std::fs::read_dir(outbox)
            .map(|entries| entries.count())
            .unwrap_or(0)
    }

    /// Reads the token that follows `marker` in the newest outbox message containing it.
    fn token_from_outbox(outbox: &std::path::Path, marker: &str) -> String {
        let mut paths: Vec<_> = std::fs::read_dir(outbox)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        paths.sort();
        for path in paths.iter().rev() {
            let content = std::fs::read_to_string(path).unwrap();
            if let Some(index) = content.find(marker) {
                return content[index + marker.len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect();
            }
        }
        panic!("no outbox message contains {marker}");
    }

    async fn system_pool_balance(pool: &sqlx::PgPool) -> i64 {
        sqlx::query_scalar("SELECT balance FROM users WHERE username = 'system'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn register_account(
        user_service: &GrpcUserService,
        username: &str,
        email: &str,
    ) -> RegisterUserResponse {
        user_service
            .register_user(Request::new(RegisterUserRequest {
                username: username.into(),
                password: "valid-test-password".into(),
                email: email.into(),
            }))
            .await
            .unwrap()
            .into_inner()
    }

    async fn verify_from_outbox(
        user_service: &GrpcUserService,
        outbox: &std::path::Path,
    ) -> VerifyEmailResponse {
        let token = token_from_outbox(outbox, "/#/verify-email/");
        user_service
            .verify_email(Request::new(VerifyEmailRequest {
                verification_token: token,
            }))
            .await
            .unwrap()
            .into_inner()
    }

    async fn login_response(
        user_service: &GrpcUserService,
        username: &str,
        password: &str,
    ) -> LoginResponse {
        user_service
            .login(Request::new(LoginRequest {
                username: username.into(),
                password: password.into(),
            }))
            .await
            .unwrap()
            .into_inner()
    }

    /// With no mail transport, sign-up and resend say that verification is turned off on this
    /// server. They must not suggest that a later retry will deliver the email.
    #[tokio::test]
    async fn sign_up_and_resend_say_when_verification_mail_is_off() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, _task_id, _other_token, _owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let user_service = GrpcUserService::new(service.state.clone()).with_account_settings(
            account::AccountSettings {
                site_url: "http://localhost:3000".into(),
                mail: account::MailTransport::Disabled,
            },
        );
        let username = format!("mail-off-{}", uuid::Uuid::new_v4().simple());

        let registration =
            register_account(&user_service, &username, &format!("{username}@example.com")).await;
        assert!(registration.success, "{}", registration.status_message);
        assert!(
            registration
                .status_message
                .contains("turned off on this server"),
            "{}",
            registration.status_message
        );

        let login = login_response(&user_service, &username, "valid-test-password").await;
        assert!(login.success, "{}", login.status_message);
        let resend = user_service
            .resend_verification(Request::new(ResendVerificationRequest {
                token: login.token,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!resend.success);
        assert!(
            resend.status_message.contains("turned off on this server"),
            "{}",
            resend.status_message
        );
    }

    #[tokio::test]
    async fn welcome_grant_is_paid_once_after_email_verification() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let pool = service.state.scheduler.database().pool.clone();
        let outbox = std::env::temp_dir().join(format!("hivemind-grant-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let username = format!("grant-user-{}", uuid::Uuid::new_v4());
        let pool_before = system_pool_balance(&pool).await;

        // Registration alone pays nothing.
        let registration =
            register_account(&user_service, &username, &format!("{username}@example.com")).await;
        assert!(registration.success, "{}", registration.status_message);
        let unverified = account::find_active_account(&pool, &username)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unverified.balance, 0);
        assert!(!unverified.email_verified);
        assert_eq!(system_pool_balance(&pool).await, pool_before);

        // Verifying the email pays the grant once, from the system pool.
        let verified = verify_from_outbox(&user_service, &outbox).await;
        assert!(verified.success, "{}", verified.status_message);
        assert_eq!(verified.welcome_grant_status, "granted");
        let granted = account::find_active_account(&pool, &username)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(granted.balance, 1000);
        assert!(granted.email_verified);
        assert_eq!(system_pool_balance(&pool).await, pool_before - 1000);
        let ledger_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM ledger_entries WHERE idempotency_key LIKE 'welcome-grant:%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(ledger_rows, 2);

        // The same link cannot pay again.
        let replay = verify_from_outbox(&user_service, &outbox).await;
        assert!(!replay.success);
        assert_eq!(
            account::find_active_account(&pool, &username)
                .await
                .unwrap()
                .unwrap()
                .balance,
            1000
        );
        assert_eq!(system_pool_balance(&pool).await, pool_before - 1000);

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    #[tokio::test]
    async fn welcome_grant_is_skipped_when_the_pool_is_below_the_grant() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let pool = service.state.scheduler.database().pool.clone();
        let outbox = std::env::temp_dir().join(format!("hivemind-empty-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        sqlx::query("UPDATE users SET balance = 999 WHERE username = 'system'")
            .execute(&pool)
            .await
            .unwrap();
        let username = format!("empty-pool-{}", uuid::Uuid::new_v4());
        let registration =
            register_account(&user_service, &username, &format!("{username}@example.com")).await;
        assert!(registration.success, "{}", registration.status_message);

        let verified = verify_from_outbox(&user_service, &outbox).await;
        assert!(verified.success, "{}", verified.status_message);
        assert_eq!(verified.welcome_grant_status, "pool_empty");
        assert_eq!(
            account::find_active_account(&pool, &username)
                .await
                .unwrap()
                .unwrap()
                .balance,
            0
        );
        assert_eq!(system_pool_balance(&pool).await, 999);

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    #[tokio::test]
    async fn signing_out_ends_the_session_and_stops_its_tokens() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let outbox = std::env::temp_dir().join(format!("hivemind-logout-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let username = format!("logout-user-{}", uuid::Uuid::new_v4());
        let registration =
            register_account(&user_service, &username, &format!("{username}@example.com")).await;
        assert!(registration.success, "{}", registration.status_message);
        let verified = verify_from_outbox(&user_service, &outbox).await;
        assert!(verified.success, "{}", verified.status_message);

        let auth = &service.state.auth;
        let signed_in = login_response(&user_service, &username, "valid-test-password").await;
        assert!(signed_in.success, "{}", signed_in.status_message);
        let token = signed_in.token;
        auth.validate_session(&token)
            .await
            .expect("a fresh sign-in session is active");

        // A refresh keeps the same session, so a refreshed copy of the token is ended with the original.
        let refreshed = user_service
            .refresh_token(Request::new(RefreshTokenRequest {
                old_token: token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(refreshed.success, "{}", refreshed.status_message);
        let refreshed_token = refreshed.new_token;
        assert_eq!(
            auth.jwt_service().session_id(&refreshed_token).unwrap(),
            auth.jwt_service().session_id(&token).unwrap()
        );

        let logout = user_service
            .logout(Request::new(LogoutRequest {
                token: token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(logout.success, "{}", logout.status_message);
        assert!(auth.validate_session(&token).await.is_err());
        assert!(auth.validate_session(&refreshed_token).await.is_err());
        // The signature is still good, so the plain check accepts it. Only the session check refuses it.
        assert!(auth.validate_token(&token).is_ok());

        // Ending a session twice is not an error, and signing in again opens a session that works.
        let again = user_service
            .logout(Request::new(LogoutRequest { token }))
            .await
            .unwrap()
            .into_inner();
        assert!(again.success, "{}", again.status_message);
        let next = login_response(&user_service, &username, "valid-test-password").await;
        assert!(auth.validate_session(&next.token).await.is_ok());

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    #[tokio::test]
    async fn changing_or_resetting_the_password_ends_the_other_sign_ins() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let outbox =
            std::env::temp_dir().join(format!("hivemind-sessions-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let username = format!("session-user-{}", uuid::Uuid::new_v4());
        let email = format!("{username}@example.com");
        assert!(
            register_account(&user_service, &username, &email)
                .await
                .success
        );
        assert!(verify_from_outbox(&user_service, &outbox).await.success);
        let auth = &service.state.auth;

        // Two sign-ins. The one that changes the password stays signed in, and the other one ends.
        let current = login_response(&user_service, &username, "valid-test-password").await;
        assert!(current.success, "{}", current.status_message);
        let other = login_response(&user_service, &username, "valid-test-password").await;
        assert!(other.success, "{}", other.status_message);
        // A token from before sessions existed has no session row. Only the password change can end it.
        let now = Utc::now().timestamp() as usize;
        let legacy = auth
            .jwt_service()
            .encode_claims(&Claims {
                sub: username.clone(),
                user_id: uuid::Uuid::new_v4().to_string(),
                role: None,
                task_id: None,
                worker_id: None,
                exp: now + 3600,
                iat: now - 3600,
            })
            .unwrap();
        auth.validate_session(&legacy)
            .await
            .expect("a token from before any password change is still accepted");

        let changed = user_service
            .change_password(Request::new(ChangePasswordRequest {
                token: current.token.clone(),
                current_password: "valid-test-password".into(),
                new_password: "changed-test-password".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(changed.success, "{}", changed.status_message);
        auth.validate_session(&current.token)
            .await
            .expect("the session that changed the password stays signed in");
        assert!(auth.validate_session(&other.token).await.is_err());
        assert!(auth.validate_session(&legacy).await.is_err());

        // A reset ends every session, including the one that stayed signed in during the change.
        let before_reset = login_response(&user_service, &username, "changed-test-password").await;
        assert!(before_reset.success, "{}", before_reset.status_message);
        let requested = user_service
            .request_password_reset(Request::new(RequestPasswordResetRequest {
                email: email.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(requested.success);
        let reset_token = token_from_outbox(&outbox, "/#/reset-password/");
        let reset = user_service
            .reset_password(Request::new(ResetPasswordRequest {
                reset_token,
                new_password: "reset-test-password".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(reset.success, "{}", reset.status_message);
        assert!(auth.validate_session(&current.token).await.is_err());
        assert!(auth.validate_session(&before_reset.token).await.is_err());

        // A sign-in with the new password works.
        let next = login_response(&user_service, &username, "reset-test-password").await;
        assert!(next.success, "{}", next.status_message);
        auth.validate_session(&next.token)
            .await
            .expect("a sign-in after the reset works");

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    async fn email_available(user_service: &GrpcUserService, email: &str) -> CheckEmailResponse {
        user_service
            .check_email(Request::new(CheckEmailRequest {
                email: email.into(),
            }))
            .await
            .unwrap()
            .into_inner()
    }

    #[tokio::test]
    async fn the_sign_up_email_check_takes_any_registered_address_and_says_whether_it_is_verified()
    {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let outbox =
            std::env::temp_dir().join(format!("hivemind-email-check-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let username = format!("email-check-{}", uuid::Uuid::new_v4());
        let address = format!("{username}@example.com");

        // Nothing owns the address yet.
        let free = email_available(&user_service, &address).await;
        assert!(free.success, "{}", free.status_message);
        assert!(free.available);

        // An account that uses the address takes it, verified or not, so a second account cannot be made with it.
        let registration = register_account(&user_service, &username, &address).await;
        assert!(registration.success, "{}", registration.status_message);
        let unverified = email_available(&user_service, &address).await;
        assert!(unverified.success, "{}", unverified.status_message);
        assert!(!unverified.available);
        assert!(!unverified.verified);
        let second = register_account(&user_service, &format!("{username}-two"), &address).await;
        assert!(
            !second.success,
            "a second account on the same address must be refused"
        );

        // Once verified, the address is still taken, and the answer says it is verified, whatever letter case
        // the visitor types.
        let verified = verify_from_outbox(&user_service, &outbox).await;
        assert!(verified.success, "{}", verified.status_message);
        let taken = email_available(&user_service, &address.to_uppercase()).await;
        assert!(taken.success, "{}", taken.status_message);
        assert!(!taken.available);
        assert!(taken.verified);

        // A value that is not an address is refused, and it is not reported as free or taken.
        let malformed = email_available(&user_service, "not-an-address").await;
        assert!(!malformed.success);

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    #[tokio::test]
    async fn legacy_accounts_can_bind_email_without_losing_assets_or_bypassing_verification() {
        let (service, task_id, _, owner) = test_service()
            .await
            .expect("isolated test database required");
        let outbox = std::env::temp_dir().join(format!("hivemind-bind-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let pool = &service.state.scheduler.database().pool;
        let hash = bcrypt::hash("legacy-password", 4).unwrap();
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, balance, welcome_grant_status) VALUES ('legacy-owner', $1, 2000, 'granted') RETURNING id",
        ).bind(&hash).fetch_one(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ('recipient', $1, 0)",
        )
        .bind(&hash)
        .execute(pool)
        .await
        .unwrap();
        let login = login_response(&user_service, "legacy-owner", "legacy-password").await;
        assert!(login.success);
        let bind = |password: &str| hivemind_proto::BindEmailRequest {
            token: login.token.clone(),
            current_password: password.into(),
            email: "legacy@example.test".into(),
        };
        assert!(
            !user_service
                .bind_email(Request::new(bind("wrong-password")))
                .await
                .unwrap()
                .into_inner()
                .success
        );
        let result = user_service
            .bind_email(Request::new(bind("legacy-password")))
            .await
            .unwrap()
            .into_inner();
        assert!(result.success, "{}", result.status_message);
        let account = account::find_active_account(pool, "legacy-owner")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(account.id, id);
        assert_eq!(account.balance, 2000);
        assert_eq!(account.welcome_grant_status, account::GRANT_GRANTED);
        assert!(!account.email_verified);
        let transfer = || TransferCptRequest {
            token: login.token.clone(),
            to_username: "recipient".into(),
            amount_cpt: 10,
            idempotency_key: uuid::Uuid::new_v4().to_string(),
        };
        assert!(
            !user_service
                .transfer_cpt(Request::new(transfer()))
                .await
                .unwrap()
                .into_inner()
                .success
        );
        let verified = verify_from_outbox(&user_service, &outbox).await;
        assert!(verified.success, "{}", verified.status_message);
        assert_eq!(
            verified.welcome_grant_status,
            account::GRANT_ALREADY_GRANTED
        );
        assert_eq!(
            account::find_active_account(pool, "legacy-owner")
                .await
                .unwrap()
                .unwrap()
                .balance,
            2000
        );
        assert!(
            user_service
                .transfer_cpt(Request::new(transfer()))
                .await
                .unwrap()
                .into_inner()
                .success
        );
        assert!(
            !user_service
                .bind_email(Request::new(bind("legacy-password")))
                .await
                .unwrap()
                .into_inner()
                .success
        );
        service.state.auth.end_session(&login.token).await.unwrap();
        assert_eq!(
            user_service
                .bind_email(Request::new(bind("legacy-password")))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(outbox).unwrap();
    }

    #[tokio::test]
    async fn username_reminder_cooldown_is_atomic_across_service_instances() {
        let (service, task_id, _, owner) = test_service()
            .await
            .expect("isolated test database required");
        let outbox =
            std::env::temp_dir().join(format!("hivemind-reminder-{}", uuid::Uuid::new_v4()));
        let first = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let second = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        assert!(
            register_account(&first, "reminder-owner", "reminder@example.test")
                .await
                .success
        );
        assert!(verify_from_outbox(&first, &outbox).await.success);
        let before = outbox_message_count(&outbox);
        let request = || {
            Request::new(RequestUsernameReminderRequest {
                email: "reminder@example.test".into(),
            })
        };
        let (a, b) = tokio::join!(
            first.request_username_reminder(request()),
            second.request_username_reminder(request())
        );
        assert!(a.unwrap().into_inner().success);
        assert!(b.unwrap().into_inner().success);
        assert_eq!(outbox_message_count(&outbox), before + 1);
        let restarted = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        assert!(
            restarted
                .request_username_reminder(request())
                .await
                .unwrap()
                .into_inner()
                .success
        );
        assert_eq!(outbox_message_count(&outbox), before + 1);
        let pool = &service.state.scheduler.database().pool;
        sqlx::query("UPDATE users SET username_reminder_requested_at = NOW() - INTERVAL '61 seconds' WHERE username = 'reminder-owner'")
            .execute(pool).await.unwrap();
        assert!(
            restarted
                .request_username_reminder(request())
                .await
                .unwrap()
                .into_inner()
                .success
        );
        assert_eq!(outbox_message_count(&outbox), before + 2);
        sqlx::query("UPDATE users SET username_reminder_requested_at = NULL WHERE username = 'reminder-owner'")
            .execute(pool).await.unwrap();
        let failing = GrpcUserService::new(service.state.clone()).with_account_settings(
            account::AccountSettings {
                site_url: "http://localhost".into(),
                mail: account::MailTransport::Disabled,
            },
        );
        assert!(
            failing
                .request_username_reminder(request())
                .await
                .unwrap()
                .into_inner()
                .success
        );
        assert!(
            restarted
                .request_username_reminder(request())
                .await
                .unwrap()
                .into_inner()
                .success
        );
        assert_eq!(
            outbox_message_count(&outbox),
            before + 2,
            "failed delivery still consumes the cooldown"
        );
        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(outbox).unwrap();
    }

    #[tokio::test]
    async fn concurrent_signup_sends_only_one_email_for_one_address() {
        let (service, task_id, _, owner) = test_service()
            .await
            .expect("isolated test database required");
        let outbox =
            std::env::temp_dir().join(format!("hivemind-signup-race-{}", uuid::Uuid::new_v4()));
        let first = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let second = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let (a, b) = tokio::join!(
            register_account(&first, "first-owner", "shared@example.test"),
            register_account(&second, "second-owner", "SHARED@example.test"),
        );
        assert_ne!(a.success, b.success);
        assert_eq!(
            if a.success {
                b.status_message
            } else {
                a.status_message
            },
            "This email address is already in use."
        );
        assert_eq!(outbox_message_count(&outbox), 1);
        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(outbox).unwrap();
    }

    #[tokio::test]
    async fn one_account_per_email_address_at_sign_up() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let outbox = std::env::temp_dir().join(format!("hivemind-dupe-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let pool = service.state.scheduler.database().pool.clone();
        let shared = format!("shared-{}@example.com", uuid::Uuid::new_v4());
        let first = format!("first-{}", uuid::Uuid::new_v4());
        let second = format!("second-{}", uuid::Uuid::new_v4());
        assert!(
            register_account(&user_service, &first, &shared)
                .await
                .success
        );

        // An account that has not verified the address still uses it, so a second account cannot take it.
        let mails_before = outbox_message_count(&outbox);
        let refused = register_account(&user_service, &second, &shared).await;
        assert!(!refused.success);
        assert!(
            refused.status_message.contains("already in use"),
            "{}",
            refused.status_message
        );
        assert!(account::find_active_account(&pool, &second)
            .await
            .unwrap()
            .is_none());
        assert_eq!(outbox_message_count(&outbox), mails_before);

        // Verifying the first account keeps the address with it.
        assert!(verify_from_outbox(&user_service, &outbox).await.success);
        let third = format!("third-{}", uuid::Uuid::new_v4());
        assert!(
            !register_account(&user_service, &third, &shared)
                .await
                .success
        );

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    #[tokio::test]
    async fn a_used_address_gets_no_new_verification_mail() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let outbox = std::env::temp_dir().join(format!("hivemind-taken-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let address = format!("taken-{}@example.com", uuid::Uuid::new_v4());
        let waiting = format!("waiting-{}", uuid::Uuid::new_v4());
        let claimer = format!("claimer-{}", uuid::Uuid::new_v4());
        let late = format!("late-{}", uuid::Uuid::new_v4());
        let pool = &service.state.scheduler.database().pool;

        // Only one account can use an address, verified or not. A refused sign-up writes no mail.
        assert!(
            register_account(&user_service, &waiting, &address)
                .await
                .success
        );
        let mails_before = outbox_message_count(&outbox);
        assert!(
            !register_account(&user_service, &claimer, &address)
                .await
                .success
        );
        assert_eq!(outbox_message_count(&outbox), mails_before);

        // Once the account that uses the address verifies it, the address still opens to no one else.
        assert!(verify_from_outbox(&user_service, &outbox).await.success);
        let mails_after_verify = outbox_message_count(&outbox);
        assert!(
            !register_account(&user_service, &late, &address)
                .await
                .success
        );
        assert!(account::find_active_account(pool, &late)
            .await
            .unwrap()
            .is_none());
        assert_eq!(outbox_message_count(&outbox), mails_after_verify);

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    #[tokio::test]
    async fn transfers_need_a_verified_sender_and_never_pay_the_system_account() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let pool = service.state.scheduler.database().pool.clone();
        let outbox = std::env::temp_dir().join(format!("hivemind-xfer-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let alice = format!("alice-{}", uuid::Uuid::new_v4());
        let bob = format!("bob-{}", uuid::Uuid::new_v4());
        assert!(
            register_account(&user_service, &alice, &format!("{alice}@example.com"))
                .await
                .success
        );
        assert!(verify_from_outbox(&user_service, &outbox).await.success);
        assert!(
            register_account(&user_service, &bob, &format!("{bob}@example.com"))
                .await
                .success
        );

        let alice_token = login_response(&user_service, &alice, "valid-test-password")
            .await
            .token;
        let bob_token = login_response(&user_service, &bob, "valid-test-password")
            .await
            .token;

        // An unverified account cannot send CPT.
        let blocked = user_service
            .transfer_cpt(Request::new(TransferCptRequest {
                token: bob_token,
                to_username: alice.clone(),
                amount_cpt: 10,
                idempotency_key: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!blocked.success);
        assert!(blocked.status_message.contains("Verify your email"));

        // Nothing can be sent to the system account.
        let to_system = user_service
            .transfer_cpt(Request::new(TransferCptRequest {
                token: alice_token.clone(),
                to_username: "system".into(),
                amount_cpt: 10,
                idempotency_key: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!to_system.success);
        assert_eq!(system_pool_balance(&pool).await, 1_000_000_000 - 1000);

        // A verified sender can pay another account.
        let paid = user_service
            .transfer_cpt(Request::new(TransferCptRequest {
                token: alice_token,
                to_username: bob.clone(),
                amount_cpt: 100,
                idempotency_key: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(paid.success, "{}", paid.status_message);
        assert_eq!(
            account::find_active_account(&pool, &alice)
                .await
                .unwrap()
                .unwrap()
                .balance,
            900
        );
        assert_eq!(
            account::find_active_account(&pool, &bob)
                .await
                .unwrap()
                .unwrap()
                .balance,
            100
        );

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    #[tokio::test]
    async fn guessing_a_password_stops_for_sign_in_and_for_a_password_change() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = test_service()
            .await
            .expect("isolated test database required");
        let user_service = GrpcUserService::new(service.state.clone());
        let pool = service.state.scheduler.database().pool.clone();
        let username = format!("guessed-{}", uuid::Uuid::new_v4());
        account::create_unverified_user(
            &pool,
            &username,
            &bcrypt::hash("the-password", 4).unwrap(),
            &format!("{username}@example.com"),
        )
        .await
        .unwrap();
        let signed_in = login_response(&user_service, &username, "the-password").await;
        assert!(signed_in.success, "{}", signed_in.status_message);

        for _ in 0..10 {
            let wrong = login_response(&user_service, &username, "a-guess").await;
            assert_eq!(wrong.status_message, "Invalid credentials");
        }
        let refused = login_response(&user_service, &username, "the-password").await;
        assert!(!refused.success);
        assert!(refused.status_message.contains("Too many wrong passwords"));
        let change = user_service
            .change_password(Request::new(ChangePasswordRequest {
                token: signed_in.token.clone(),
                current_password: "the-password".into(),
                new_password: "another-password".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!change.success);
        assert!(change.status_message.contains("Too many wrong passwords"));
        // The session that is already open goes on.
        assert!(service
            .state
            .auth
            .validate_session(&signed_in.token)
            .await
            .is_ok());

        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn an_inflight_password_change_cannot_overwrite_a_committed_reset() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = test_service()
            .await
            .expect("isolated test database required");
        let user_service = Arc::new(GrpcUserService::new(service.state.clone()));
        let pool = service.state.scheduler.database().pool.clone();
        let username = format!("password-race-{}", uuid::Uuid::new_v4());
        let old_hash = bcrypt::hash("old-password", 4).unwrap();
        let user_id = account::create_unverified_user(
            &pool,
            &username,
            &old_hash,
            &format!("{username}@example.test"),
        )
        .await
        .unwrap();
        let login = login_response(&user_service, &username, "old-password").await;
        assert!(login.success);

        let mut reset = pool.begin().await.unwrap();
        let reset_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *reset)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .execute(&mut *reset)
            .await
            .unwrap();
        let changing = user_service.clone();
        let change = tokio::spawn(async move {
            changing
                .change_password(Request::new(ChangePasswordRequest {
                    token: login.token,
                    current_password: "old-password".into(),
                    new_password: "stale-change-password".into(),
                }))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
                ).bind(reset_pid).fetch_one(&pool).await.unwrap();
                if waiting { break; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("password change must reach its blocked update");
        let new_hash = bcrypt::hash("reset-password", 4).unwrap();
        sqlx::query(
            "UPDATE users SET password_hash = $1, password_changed_at = NOW() WHERE id = $2",
        )
        .bind(&new_hash)
        .bind(user_id)
        .execute(&mut *reset)
        .await
        .unwrap();
        hivemind_auth::session_store::end_account_sessions(&mut reset, user_id, None)
            .await
            .unwrap();
        reset.commit().await.unwrap();
        let result = change.await.unwrap();
        assert!(result.is_err() || !result.unwrap().into_inner().success);
        let stored: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, new_hash);
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn changing_password_revokes_old_reset_links_but_allows_new_ones() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = test_service()
            .await
            .expect("isolated test database required");
        let pool = service.state.scheduler.database().pool.clone();
        let outbox = std::env::temp_dir().join(format!(
            "hivemind-reset-revocation-{}",
            uuid::Uuid::new_v4()
        ));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let username = format!("reset-revocation-{}", uuid::Uuid::new_v4());
        let email = format!("{username}@example.test");
        assert!(
            register_account(&user_service, &username, &email)
                .await
                .success
        );
        assert!(verify_from_outbox(&user_service, &outbox).await.success);
        let user_id = account::find_active_account(&pool, &username)
            .await
            .unwrap()
            .unwrap()
            .id;
        let login = login_response(&user_service, &username, "valid-test-password").await;
        assert!(login.success);
        assert!(
            user_service
                .request_password_reset(Request::new(RequestPasswordResetRequest { email }))
                .await
                .unwrap()
                .into_inner()
                .success
        );
        let old_token = token_from_outbox(&outbox, "/#/reset-password/");

        let wrong = user_service
            .change_password(Request::new(ChangePasswordRequest {
                token: login.token.clone(),
                current_password: "wrong-password".into(),
                new_password: "changed-test-password".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!wrong.success);
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM account_tokens WHERE user_id = $1 AND purpose = $2 AND used_at IS NULL",
        ).bind(user_id).bind(account::PURPOSE_PASSWORD_RESET).fetch_one(&pool).await.unwrap();
        assert_eq!(
            pending, 1,
            "a failed password change must not revoke recovery links"
        );

        // Another account's reset and email-verification grants must stay untouched.
        let other_name = format!("other-reset-{}", uuid::Uuid::new_v4());
        let other_id = account::create_unverified_user(
            &pool,
            &other_name,
            &bcrypt::hash("other-password", 4).unwrap(),
            &format!("{other_name}@example.test"),
        )
        .await
        .unwrap();
        let other_reset = account::issue_token(
            &pool,
            other_id,
            account::PURPOSE_PASSWORD_RESET,
            account::password_reset_ttl(),
        )
        .await
        .unwrap();
        let other_verification = account::issue_token(
            &pool,
            other_id,
            account::PURPOSE_EMAIL_VERIFICATION,
            account::email_verification_ttl(),
        )
        .await
        .unwrap();

        let changed = user_service
            .change_password(Request::new(ChangePasswordRequest {
                token: login.token.clone(),
                current_password: "valid-test-password".into(),
                new_password: "changed-test-password".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(changed.success, "{}", changed.status_message);
        let reset = user_service
            .reset_password(Request::new(ResetPasswordRequest {
                reset_token: old_token,
                new_password: "attacker-password".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(
            !reset.success,
            "a reset link issued before the password change must be rejected"
        );
        assert!(
            login_response(&user_service, &username, "changed-test-password")
                .await
                .success
        );
        assert!(
            !login_response(&user_service, &username, "attacker-password")
                .await
                .success
        );
        assert!(service
            .state
            .auth
            .validate_session(&login.token)
            .await
            .is_ok());

        let mut tx = pool.begin().await.unwrap();
        assert_eq!(
            account::consume_token(&mut tx, &other_reset, account::PURPOSE_PASSWORD_RESET)
                .await
                .unwrap(),
            Some(other_id)
        );
        assert_eq!(
            account::consume_token(
                &mut tx,
                &other_verification,
                account::PURPOSE_EMAIL_VERIFICATION
            )
            .await
            .unwrap(),
            Some(other_id)
        );
        tx.rollback().await.unwrap();

        let fresh_token = account::issue_token(
            &pool,
            user_id,
            account::PURPOSE_PASSWORD_RESET,
            account::password_reset_ttl(),
        )
        .await
        .unwrap();
        let fresh_reset = user_service
            .reset_password(Request::new(ResetPasswordRequest {
                reset_token: fresh_token,
                new_password: "fresh-reset-password".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(fresh_reset.success, "{}", fresh_reset.status_message);
        assert!(
            login_response(&user_service, &username, "fresh-reset-password")
                .await
                .success
        );
        assert!(service
            .state
            .auth
            .validate_session(&login.token)
            .await
            .is_err());
        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    #[tokio::test]
    async fn password_reset_works_once_and_change_password_needs_the_current_password() {
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let outbox = std::env::temp_dir().join(format!("hivemind-reset-{}", uuid::Uuid::new_v4()));
        let user_service = GrpcUserService::new(service.state.clone())
            .with_account_settings(account_mail_settings(&outbox));
        let username = format!("reset-user-{}", uuid::Uuid::new_v4());
        let email = format!("{username}@example.com");
        assert!(
            register_account(&user_service, &username, &email)
                .await
                .success
        );
        assert!(verify_from_outbox(&user_service, &outbox).await.success);

        // An unknown address gets the same reply and no mail.
        let mails_before = outbox_message_count(&outbox);
        let unknown = user_service
            .request_password_reset(Request::new(RequestPasswordResetRequest {
                email: "nobody-here@example.com".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(unknown.success);
        assert_eq!(outbox_message_count(&outbox), mails_before);

        // A verified address gets a single-use reset link.
        let known = user_service
            .request_password_reset(Request::new(RequestPasswordResetRequest {
                email: email.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(known.success);
        assert_eq!(outbox_message_count(&outbox), mails_before + 1);
        let reset_token = token_from_outbox(&outbox, "/#/reset-password/");
        let reset = user_service
            .reset_password(Request::new(ResetPasswordRequest {
                reset_token: reset_token.clone(),
                new_password: "brand-new-password".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(reset.success, "{}", reset.status_message);
        let reused = user_service
            .reset_password(Request::new(ResetPasswordRequest {
                reset_token,
                new_password: "another-password".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!reused.success);

        assert!(
            !login_response(&user_service, &username, "valid-test-password")
                .await
                .success
        );
        let login = login_response(&user_service, &username, "brand-new-password").await;
        assert!(login.success);

        // Changing the password needs the current one.
        let wrong = user_service
            .change_password(Request::new(ChangePasswordRequest {
                token: login.token.clone(),
                current_password: "wrong-current".into(),
                new_password: "third-password-123".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!wrong.success);
        let changed = user_service
            .change_password(Request::new(ChangePasswordRequest {
                token: login.token,
                current_password: "brand-new-password".into(),
                new_password: "third-password-123".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(changed.success, "{}", changed.status_message);
        assert!(
            login_response(&user_service, &username, "third-password-123")
                .await
                .success
        );

        // The username reminder goes to the verified address.
        let reminder = user_service
            .request_username_reminder(Request::new(RequestUsernameReminderRequest {
                email: email.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(reminder.success);
        let reminder_text = std::fs::read_dir(&outbox)
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .any(|content| {
                content.contains(&username) && content.contains("Your Hivemind username")
            });
        assert!(reminder_text);

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        std::fs::remove_dir_all(&outbox).ok();
    }

    #[tokio::test]
    async fn register_user_allows_non_admin_username_when_admin_is_configured() {
        // Given: a configured admin username and a distinct public username.
        let lock = grpc_db_lock();
        let _lock_guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let configured_admin = format!("reserved-admin-{}", uuid::Uuid::new_v4());
        let username = format!("public-user-{}", uuid::Uuid::new_v4());
        let _env_guard = AdminUsersEnvGuard::set(&configured_admin);
        let user_service = GrpcUserService::new(service.state.clone());

        // When: the public gRPC registration surface receives the non-admin username.
        let response = user_service
            .register_user(Request::new(RegisterUserRequest {
                username: username.clone(),
                password: "valid-test-password".into(),
                email: format!("{username}@example.com"),
            }))
            .await
            .unwrap()
            .into_inner();

        // Then: the account is created in the real registration store.
        let persisted: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE username = $1)")
                .bind(&username)
                .fetch_one(&service.state.scheduler.database().pool)
                .await
                .unwrap();
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&username)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(response.success);
        assert!(persisted);
    }

    #[tokio::test]
    async fn test_upload_task_rejects_single_dot_task_id() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);

        let response = service
            .upload_task(Request::new(UploadTaskRequest {
                output_recipient_key: Vec::new(),
                output_retention_secs: 0,
                output_salt: Vec::new(),
                task_id: ".".into(),
                torrent: "btih:test-input".into(),
                requirements: Some(ProtoResourceSpec {
                    cpu_cores: 1,
                    memory_mb: 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 100,
                    gpu_score: 0,
                    storage_total_gb: 1,
                    storage_available_gb: 1,
                    score_suite: None,
                }),
                location: String::new(),
                host_count: 1,
                token: owner_token,
                max_cpt: 10,
                runtime: String::new(),
                task_source: String::new(),
                package_data: Default::default(),
                package_filename: String::new(),
                general_compute_manifest_json: Vec::new(),
                managed_dsl_backend_id: String::new(),
                managed_dsl_semantics_manifest_sha256: String::new(),
                managed_gpu_manifest_json: Vec::new(),
                managed_consensus_version: 0,
                managed_replica_count: 0,
                managed_quorum: 0,
                p2p_artifacts: false,
            }))
            .await
            .unwrap()
            .into_inner();

        let dot_task = service.state.scheduler.get_task(".").await.unwrap();
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response.status_message.contains("task_id"));
        assert!(dot_task.is_none());
    }

    #[tokio::test]
    async fn test_quote_task_rejects_invalid_resource_values() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);

        let response = service
            .quote_task(Request::new(QuoteTaskRequest {
                score_suite: String::new(),
                token: owner_token,
                cpu_score: -10,
                gpu_score: 0,
                memory_gb: -1,
                gpu_memory_gb: 0,
                storage_gb: 1,
                host_count: 1,
            }))
            .await
            .unwrap()
            .into_inner();

        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert_eq!(response.quoted_cpt, 0);
    }

    #[tokio::test]
    async fn test_upload_task_rejects_invalid_resource_values_before_insert() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let invalid_task_id = format!("grpc-invalid-resources-{task_id}");

        let response = service
            .upload_task(Request::new(UploadTaskRequest {
                output_recipient_key: Vec::new(),
                output_retention_secs: 0,
                output_salt: Vec::new(),
                task_id: invalid_task_id.clone(),
                torrent: "btih:test-input".into(),
                requirements: Some(ProtoResourceSpec {
                    cpu_cores: 1,
                    memory_mb: -1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: -100,
                    gpu_score: 0,
                    storage_total_gb: 1,
                    storage_available_gb: 1,
                    score_suite: None,
                }),
                location: String::new(),
                host_count: 0,
                token: owner_token,
                max_cpt: -1,
                runtime: String::new(),
                task_source: String::new(),
                package_data: Default::default(),
                package_filename: String::new(),
                general_compute_manifest_json: Vec::new(),
                managed_dsl_backend_id: String::new(),
                managed_dsl_semantics_manifest_sha256: String::new(),
                managed_gpu_manifest_json: Vec::new(),
                managed_consensus_version: 0,
                managed_replica_count: 0,
                managed_quorum: 0,
                p2p_artifacts: false,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = service
            .state
            .scheduler
            .get_task(&invalid_task_id)
            .await
            .unwrap();
        cleanup(&service.state.scheduler, &invalid_task_id, &owner).await;
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response.status_message.contains("resource"));
        assert!(stored.is_none());
    }

    #[tokio::test]
    async fn test_upload_task_rejects_when_owner_balance_below_max_cpt() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        // Owner has less balance than the task's max_cpt.
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', $2)")
            .bind(&owner)
            .bind(5i64)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let owner_token = token_for(&service.state.auth, &owner);
        let broke_task_id = format!("grpc-broke-{task_id}");

        let response = service
            .upload_task(Request::new(UploadTaskRequest {
                output_recipient_key: Vec::new(),
                output_retention_secs: 0,
                output_salt: Vec::new(),
                task_id: broke_task_id.clone(),
                torrent: "btih:test-input".into(),
                requirements: Some(ProtoResourceSpec {
                    cpu_cores: 1,
                    memory_mb: 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 100,
                    gpu_score: 0,
                    storage_total_gb: 1,
                    storage_available_gb: 1,
                    score_suite: None,
                }),
                location: String::new(),
                host_count: 1,
                token: owner_token,
                max_cpt: 50,
                runtime: String::new(),
                task_source: String::new(),
                package_data: Default::default(),
                package_filename: String::new(),
                general_compute_manifest_json: Vec::new(),
                managed_dsl_backend_id: String::new(),
                managed_dsl_semantics_manifest_sha256: String::new(),
                managed_gpu_manifest_json: Vec::new(),
                managed_consensus_version: 0,
                managed_replica_count: 0,
                managed_quorum: 0,
                p2p_artifacts: false,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = service
            .state
            .scheduler
            .get_task(&broke_task_id)
            .await
            .unwrap();
        cleanup(&service.state.scheduler, &broke_task_id, &owner).await;
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response.status_message.contains("insufficient balance"));
        assert!(stored.is_none());
    }

    #[tokio::test]
    async fn test_upload_task_admits_when_owner_balance_covers_max_cpt() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        // Owner balance is exactly enough to cover max_cpt.
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', $2)")
            .bind(&owner)
            .bind(50i64)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let owner_token = token_for(&service.state.auth, &owner);
        let funded_task_id = format!("grpc-funded-{task_id}");

        let response = service
            .upload_task(Request::new(UploadTaskRequest {
                output_recipient_key: Vec::new(),
                output_retention_secs: 0,
                output_salt: Vec::new(),
                task_id: funded_task_id.clone(),
                torrent: "btih:test-input".into(),
                requirements: Some(ProtoResourceSpec {
                    cpu_cores: 1,
                    memory_mb: 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 100,
                    gpu_score: 0,
                    storage_total_gb: 1,
                    storage_available_gb: 1,
                    score_suite: None,
                }),
                location: String::new(),
                host_count: 1,
                token: owner_token,
                max_cpt: 50,
                runtime: String::new(),
                task_source: String::new(),
                package_data: Default::default(),
                package_filename: String::new(),
                general_compute_manifest_json: Vec::new(),
                managed_dsl_backend_id: String::new(),
                managed_dsl_semantics_manifest_sha256: String::new(),
                managed_gpu_manifest_json: Vec::new(),
                managed_consensus_version: 0,
                managed_replica_count: 0,
                managed_quorum: 0,
                p2p_artifacts: false,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = service
            .state
            .scheduler
            .get_task(&funded_task_id)
            .await
            .unwrap();
        cleanup(&service.state.scheduler, &funded_task_id, &owner).await;
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(response.success, "unexpected: {}", response.status_message);
        assert!(stored.is_some());
    }

    #[tokio::test]
    async fn upload_task_persists_managed_gpu_manifest_without_legacy_torrent() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', $2)")
            .bind(&owner)
            .bind(1_000i64)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();

        let gpu_task_id = format!("grpc-managed-gpu-{task_id}");
        let request = valid_managed_gpu_request(&gpu_task_id);
        let manifest = serde_json::to_vec(&request).unwrap();
        let response = service
            .upload_task(Request::new(UploadTaskRequest {
                output_recipient_key: Vec::new(),
                output_retention_secs: 0,
                output_salt: Vec::new(),
                task_id: gpu_task_id.clone(),
                torrent: String::new(),
                requirements: Some(ProtoResourceSpec::default()),
                location: "local".into(),
                host_count: 1,
                token: token_for(&service.state.auth, &owner),
                max_cpt: request.reservation_cpt as i64,
                runtime: general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION.into(),
                task_source: String::new(),
                package_data: Vec::new(),
                package_filename: String::new(),
                general_compute_manifest_json: Vec::new(),
                managed_dsl_backend_id: String::new(),
                managed_dsl_semantics_manifest_sha256: String::new(),
                managed_gpu_manifest_json: manifest.clone(),
                managed_consensus_version: 0,
                managed_replica_count: 0,
                managed_quorum: 0,
                p2p_artifacts: false,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(response.success, "{}", response.status_message);

        let stored = service
            .state
            .scheduler
            .get_task(&gpu_task_id)
            .await
            .unwrap()
            .expect("accepted managed GPU upload must persist a task");
        assert_eq!(
            stored.runtime.as_deref(),
            Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION)
        );
        assert_eq!(
            stored.managed_gpu_manifest_json.as_deref(),
            Some(manifest.as_slice())
        );
        assert!(stored.torrent_source.is_none());
        assert!(stored.task_source.is_none());
        assert!(stored.general_compute_manifest_json.is_none());
        assert!(stored.result_torrent.is_none());
        assert_eq!(stored.max_cpt, request.reservation_cpt as i64);

        cleanup(&service.state.scheduler, &gpu_task_id, &owner).await;
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn upload_task_rejects_managed_gpu_legacy_input_without_persisting_task() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', $2)")
            .bind(&owner)
            .bind(1_000i64)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();

        for (suffix, torrent, task_source) in [
            ("torrent", "btih:must-not-be-used", ""),
            ("task-source", "", "gpu_add_f32([1.0], [2.0])"),
        ] {
            let gpu_task_id = format!("grpc-managed-gpu-legacy-{suffix}-{task_id}");
            let request = valid_managed_gpu_request(&gpu_task_id);
            let response = service
                .upload_task(Request::new(UploadTaskRequest {
                    output_recipient_key: Vec::new(),
                    output_retention_secs: 0,
                    output_salt: Vec::new(),
                    task_id: gpu_task_id.clone(),
                    torrent: torrent.into(),
                    requirements: Some(ProtoResourceSpec::default()),
                    location: "local".into(),
                    host_count: 1,
                    token: token_for(&service.state.auth, &owner),
                    max_cpt: request.reservation_cpt as i64,
                    runtime: general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION
                        .into(),
                    task_source: task_source.into(),
                    package_data: Vec::new(),
                    package_filename: String::new(),
                    general_compute_manifest_json: Vec::new(),
                    managed_dsl_backend_id: String::new(),
                    managed_dsl_semantics_manifest_sha256: String::new(),
                    managed_gpu_manifest_json: serde_json::to_vec(&request).unwrap(),
                    managed_consensus_version: 0,
                    managed_replica_count: 0,
                    managed_quorum: 0,
                    p2p_artifacts: false,
                }))
                .await
                .unwrap()
                .into_inner();
            let stored = service
                .state
                .scheduler
                .get_task(&gpu_task_id)
                .await
                .unwrap();

            assert!(!response.success);
            assert_eq!(
                response.status_message,
                "hcode-gpu uses manifest source and input only"
            );
            assert!(stored.is_none());
        }

        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_register_worker_node_rejects_single_dot_worker_id() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let owner_token = token_for(&master_service.state.auth, &owner);

        let response = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: ".".into(),
                ip: "10.77.9.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 400,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let dot_worker = master_service
            .state
            .node_manager
            .get_worker(".")
            .await
            .unwrap();
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response.status_message.contains("worker_id"));
        assert!(dot_worker.is_none());
    }

    #[tokio::test]
    async fn test_register_worker_node_rejects_invalid_capacity_before_insert() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-invalid-capacity-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);

        let response = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.9.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: -1,
                    memory_mb: -1024,
                    gpu_count: -1,
                    gpu_name: String::new(),
                    vram_mb: -1024,
                    cpu_score: -10,
                    gpu_score: -10,
                    storage_total_gb: 100,
                    storage_available_gb: 200,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response.status_message.contains("capacity"));
        assert!(stored.is_none());
    }

    #[tokio::test]
    async fn test_register_worker_node_rejects_mismatched_token_subject() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-register-spoof-{task_id}");

        let response = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.9.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 400,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: other_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert_eq!(response.status_message, "Not authorized");
        assert!(stored.is_none());
    }

    #[tokio::test]
    async fn test_public_dynamic_registration_does_not_require_static_worker_map() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let owner = "grpc-public-dynamic-owner".to_string();
        let worker_id = "grpc-public-dynamic-worker".to_string();
        let mut config = HivemindConfig::for_test();
        config.general_compute.admission_mode = hivemind_config::WorkerAdmissionMode::PublicDynamic;
        let (master_service, task_id, _other_token, owner) =
            match test_service_with_config_and_owner(config, Some(owner)).await {
                Some(parts) => parts,
                None => return,
            };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let owner_token = token_for(&master_service.state.auth, &owner);
        let report = hivemind_models::WorkerCapabilityReport::public_managed_dsl();
        let (capabilities_json, newer_capabilities_json) =
            report.split_capabilities_json().unwrap();

        let response = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: Some(WorkerCapabilityReport {
                    protocol_version: report.protocol_version,
                    capabilities_json: capabilities_json.clone(),
                    newer_capabilities_json,
                    ready: report.ready,
                    readiness_reason: report.readiness_reason.clone(),
                }),
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.12.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 400,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "public".into(),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(response.success, "{}", response.status_message);
        let stored = stored.expect("public worker registration should persist");
        assert_eq!(
            stored.admission_mode,
            hivemind_models::PUBLIC_DYNAMIC_ADMISSION_MODE
        );
        assert!(stored.general_compute_capabilities_json.is_none());
        assert!(stored.managed_dsl_capabilities_json.is_none());
        assert_eq!(
            stored.dynamic_capabilities_json.as_deref(),
            Some(report.capabilities_json().unwrap().as_str())
        );
        assert!(stored.dynamic_capabilities_digest.is_some());
        assert!(stored.dynamic_admission_ready);
    }

    #[tokio::test]
    async fn test_register_worker_node_persists_only_operator_trusted_capabilities() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let owner = "grpc-trusted-capability-owner".to_string();
        let worker_id = "grpc-trusted-capability-worker".to_string();
        let mut config = HivemindConfig::for_test();
        let image = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        config.general_compute.trusted_worker_capabilities.insert(
            worker_id.clone(),
            hivemind_config::TrustedGeneralComputeWorkerRegistration {
                owner: owner.clone(),
                registration: general_compute_runtime::TrustedWorkerCapabilityRegistration {
                    worker: general_compute_runtime::WorkerCapabilities {
                        guest_image_digests: vec![image.into()],
                        capabilities: vec!["cpu".into()],
                        max_threads: 4,
                        gpu_available: false,
                    },
                    gpu_capabilities: vec![],
                    managed_gpu_backends: vec![],
                    backends: vec![general_compute_runtime::BackendRegistration {
                        backend_id: "python-cpython-312".into(),
                        execution_mode:
                            general_compute_runtime::sandbox::BackendExecutionMode::ReferenceDirect,
                        guest_image_digest: image.into(),
                        capabilities: vec!["cpu".into()],
                        max_threads: 4,
                        network_allowed: false,
                        filesystem_read_only: true,
                        gpu_allowed: false,
                    }],
                },
            },
        );
        let (master_service, task_id, _other_token, owner) =
            match test_service_with_config_and_owner(config, Some(owner)).await {
                Some(parts) => parts,
                None => return,
            };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let owner_token = token_for(&master_service.state.auth, &owner);

        let response = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.10.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 400,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(response.success, "{}", response.status_message);
        let stored = stored.expect("trusted worker registration should persist");
        assert!(stored
            .general_compute_capabilities_json
            .as_deref()
            .is_some_and(|json| json.contains("python-cpython-312")));
    }

    /// Builds a valid, Ready CPU benchmark report the way the worker runtime
    /// produces it: a fixed case set with five calibrated batches each.
    fn ready_cpu_benchmark_report() -> hivemind_models::observations::HardwareBenchmarkReport {
        use hivemind_models::observations::{
            BenchmarkBatch, BenchmarkCase, BenchmarkMeasurement, BenchmarkState,
            HardwareBenchmarkReport,
        };
        let ready = |name: &str, threads: u32| BenchmarkCase {
            name: name.into(),
            dimension: 128,
            threads,
            batches: vec![
                BenchmarkBatch {
                    repetitions: 1,
                    elapsed_ns: 4_194_304,
                };
                5
            ],
        };
        let mut report = HardwareBenchmarkReport::empty("a".repeat(64), true);
        report.cpu = BenchmarkMeasurement {
            measurement_id: Some(uuid::Uuid::new_v4()),
            state: BenchmarkState::Ready,
            measured_at: Some(Utc::now()),
            identity: "test CPU".into(),
            threads: 2,
            correctness_passed: true,
            reason: None,
            cases: vec![
                ready("cpu-f32-single", 1),
                ready("cpu-f64-single", 1),
                ready("cpu-f32-allocated", 2),
                ready("cpu-f64-allocated", 2),
            ],
        };
        report
    }

    fn benchmark_envelope(
        report: &hivemind_models::observations::HardwareBenchmarkReport,
    ) -> hivemind_proto::HardwareBenchmarkReport {
        let payload = serde_json::to_string(report).unwrap();
        hivemind_proto::HardwareBenchmarkReport {
            protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
            report_json: payload,
        }
    }

    /// A presence-aware resource observation: the gauges a CPU-only worker
    /// reports are set, the GPU ones stay absent, and the sample time controls
    /// freshness.
    fn resource_observation(
        sampled_at: chrono::DateTime<chrono::Utc>,
    ) -> hivemind_models::observations::ResourceObservation {
        hivemind_models::observations::ResourceObservation {
            version: hivemind_models::observations::OBSERVATION_VERSION,
            sampled_at: Some(sampled_at),
            cpu_percent: Some(12.5),
            memory_percent: Some(30.0),
            gpu_percent: None,
            vram_percent: None,
            storage_percent: Some(45.0),
            cpu_cores: Some(4),
            total_memory_mb: Some(16 * 1024),
            available_memory_mb: Some(10 * 1024),
            gpu_count: Some(0),
            storage_total_gb: Some(500),
            storage_available_gb: Some(250),
            queue_capacity: None,
        }
    }

    fn resource_observation_envelope(
        observation: &hivemind_models::observations::ResourceObservation,
    ) -> hivemind_proto::ResourceObservation {
        let payload = serde_json::to_string(observation).unwrap();
        hivemind_proto::ResourceObservation {
            protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
            observation_json: payload,
        }
    }

    #[test]
    fn verify_worker_benchmark_report_round_trips_a_valid_claim() {
        let report = ready_cpu_benchmark_report();
        let verified = verify_worker_benchmark_report(Some(benchmark_envelope(&report))).unwrap();
        let stored = verified.expect("a valid report is stored");
        let parsed: hivemind_models::observations::HardwareBenchmarkReport =
            serde_json::from_str(&stored).unwrap();
        // Nodepool recomputes the score from the raw samples, not from any
        // caller-supplied rating.
        assert_eq!(parsed.cpu.score(false), Ok(Some(200)));
        assert_eq!(parsed.cpu.identity, "test CPU");
    }

    #[test]
    fn verify_worker_benchmark_report_keeps_absence_distinct_from_absent() {
        assert!(verify_worker_benchmark_report(None).unwrap().is_none());
    }

    #[test]
    fn verify_worker_benchmark_report_rejects_mismatched_envelope_version() {
        let report = ready_cpu_benchmark_report();
        let mut envelope = benchmark_envelope(&report);
        envelope.protocol_version = 2;
        assert!(verify_worker_benchmark_report(Some(envelope)).is_err());
    }

    #[test]
    fn verify_worker_benchmark_report_rejects_a_claim_that_fails_score_recomputation() {
        let report = ready_cpu_benchmark_report();
        // Corrupt one sample so recomputed throughput no longer matches a Ready
        // measurement: zero elapsed time must fail, not saturate.
        let mut stored = serde_json::to_string(&report).unwrap();
        stored = stored.replace("4194304", "0");
        let envelope = hivemind_proto::HardwareBenchmarkReport {
            protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
            report_json: stored,
        };
        assert!(verify_worker_benchmark_report(Some(envelope)).is_err());
    }

    #[test]
    fn worker_info_projects_the_stored_verified_benchmark() {
        let report = ready_cpu_benchmark_report();
        let stored = serde_json::to_string(&report).unwrap();
        let mut worker = WorkerNode {
            id: uuid::Uuid::new_v4(),
            worker_id: "w".into(),
            username: "u".into(),
            ip: "1.2.3.4".into(),
            virtual_ip: None,
            hostname: None,
            cpu_cores: 4,
            memory_gb: 16,
            cpu_score: 200,
            gpu_score: 0,
            gpu_memory_gb: 0,
            gpu_name: None,
            vram_mb: 0,
            storage_total_gb: 500,
            storage_available_gb: 250,
            provider_enabled: true,
            cpu_cores_limit: 0,
            memory_gb_limit: 0,
            gpu_memory_gb_limit: 0,
            storage_gb_limit: 0,
            min_cpt_per_hour: 0,
            location: "local".into(),
            status: hivemind_models::WorkerStatus::Active,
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
            benchmark_report_json: Some(stored),
            resource_observation_json: None,
            last_heartbeat: Utc::now(),
            registered_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let info = worker_info_from_model(worker.clone());
        let envelope = info.benchmark_report.expect("stored report is projected");
        let projected: hivemind_models::observations::HardwareBenchmarkReport =
            serde_json::from_str(&envelope.report_json).unwrap();
        assert_eq!(projected.cpu.score(false), Ok(Some(200)));

        worker.benchmark_report_json = None;
        assert!(worker_info_from_model(worker).benchmark_report.is_none());
    }

    #[test]
    fn worker_info_projects_a_fresh_resource_observation_and_drops_a_stale_one() {
        let fresh = resource_observation(Utc::now());
        let stale = resource_observation(Utc::now() - chrono::Duration::seconds(60));
        let worker = |observation_json: Option<String>| WorkerNode {
            id: uuid::Uuid::new_v4(),
            worker_id: "w".into(),
            username: "u".into(),
            ip: "1.2.3.4".into(),
            virtual_ip: None,
            hostname: None,
            cpu_cores: 4,
            memory_gb: 16,
            cpu_score: 0,
            gpu_score: 0,
            gpu_memory_gb: 0,
            gpu_name: None,
            vram_mb: 0,
            storage_total_gb: 500,
            storage_available_gb: 250,
            provider_enabled: true,
            cpu_cores_limit: 0,
            memory_gb_limit: 0,
            gpu_memory_gb_limit: 0,
            storage_gb_limit: 0,
            min_cpt_per_hour: 0,
            location: "local".into(),
            status: hivemind_models::WorkerStatus::Active,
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
            resource_observation_json: observation_json,
            last_heartbeat: Utc::now(),
            registered_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let fresh_payload = serde_json::to_string(&fresh).unwrap();
        let info = worker_info_from_model(worker(Some(fresh_payload.clone())));
        let envelope = info
            .resource_observation
            .expect("a fresh observation is projected");
        let projected: hivemind_models::observations::ResourceObservation =
            serde_json::from_str(&envelope.observation_json).unwrap();
        assert_eq!(projected, fresh);

        // The same snapshot, once past its 30-second TTL, no longer
        // represents the present and projects as absent.
        let stale_payload = serde_json::to_string(&stale).unwrap();
        assert!(worker_info_from_model(worker(Some(stale_payload)))
            .resource_observation
            .is_none());
        assert!(worker_info_from_model(worker(None))
            .resource_observation
            .is_none());
    }

    #[tokio::test]
    async fn register_worker_node_stores_verified_benchmark_and_preserves_it_on_reconnect() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-benchmark-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        let report = ready_cpu_benchmark_report();

        let register = |benchmark_report: Option<hivemind_proto::HardwareBenchmarkReport>| async {
            node_service
                .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                    capability_report: None,
                    benchmark_report,
                    resource_observation: None,
                    username: owner.clone(),
                    worker_id: worker_id.clone(),
                    ip: "10.77.11.11:50053".into(),
                    resources: Some(ProtoResourceSpec {
                        cpu_cores: 4,
                        memory_mb: 16 * 1024,
                        gpu_count: 0,
                        gpu_name: String::new(),
                        vram_mb: 0,
                        cpu_score: 200,
                        gpu_score: 0,
                        storage_total_gb: 500,
                        storage_available_gb: 250,
                        score_suite: None,
                    }),
                    location: "local".into(),
                    token: owner_token.clone(),
                }))
                .await
                .unwrap()
                .into_inner()
        };

        let first = register(Some(benchmark_envelope(&report))).await;
        assert!(first.success, "{}", first.status_message);
        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap()
            .expect("first registration persists");
        let stored_json = stored
            .benchmark_report_json
            .as_deref()
            .expect("report stored");
        let parsed: hivemind_models::observations::HardwareBenchmarkReport =
            serde_json::from_str(stored_json).unwrap();
        assert_eq!(parsed.cpu.score(false), Ok(Some(200)));

        // A reconnect that sends no report must preserve the verified one
        // rather than clearing it.
        let reconnect = register(None).await;
        assert!(reconnect.success, "{}", reconnect.status_message);
        let preserved = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap()
            .expect("reconnect preserves the worker");
        assert_eq!(
            preserved.benchmark_report_json.as_deref(),
            Some(stored_json),
            "re-registration without a report must not clear a verified benchmark"
        );

        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn register_worker_node_refuses_a_lan_address_in_strict_overlay_mode() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let mut config = HivemindConfig::for_test();
        config.vpn.external_overlay_mode = hivemind_config::ExternalOverlayMode::Strict;
        let (master_service, task_id, _other_token, owner) =
            match test_service_with_config_and_owner(config, None).await {
                Some(parts) => parts,
                None => return,
            };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-strict-lan-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);

        let response = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "172.16.100.148:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 200,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert!(
            response
                .status_message
                .starts_with("Worker address refused"),
            "unexpected refusal: {}",
            response.status_message
        );
        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap();
        assert!(stored.is_none(), "a refused Worker is not stored");
    }

    #[tokio::test]
    async fn register_worker_node_rejects_an_invalid_benchmark_report() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-benchmark-bad-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        // Not a Ready measurement but claiming a score: an empty report has no
        // valid score, so it must be rejected rather than stored as a rating.
        let report = ready_cpu_benchmark_report();
        let mut envelope = benchmark_envelope(&report);
        envelope.protocol_version = 2;

        let response = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: Some(envelope),
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.12.12:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 200,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert!(response.status_message.contains("benchmark"));
        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap();
        assert!(
            stored.is_none(),
            "an invalid benchmark must not persist a worker"
        );
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn report_status_records_a_valid_benchmark_and_rejects_a_malformed_one() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, _task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-heartbeat-benchmark-{}", uuid::Uuid::new_v4());
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;

        let beat = |benchmark_report: Option<hivemind_proto::HardwareBenchmarkReport>| async {
            node_service
                .report_status(Request::new(RunningStatusRequest {
                    username: owner.clone(),
                    worker_id: worker_id.clone(),
                    status: "IDLE".into(),
                    usage: Some(hivemind_proto::ResourceUsage {
                        cpu_percent: 10.0,
                        memory_percent: 20.0,
                        gpu_percent: 0.0,
                        vram_percent: 0.0,
                        storage_percent: 0.0,
                    }),
                    token: owner_token.clone(),
                    capability_report: None,
                    benchmark_report,
                    resource_observation: None,
                }))
                .await
                .unwrap()
                .into_inner()
        };

        // A valid report carried on a heartbeat updates the stored claim.
        let report = ready_cpu_benchmark_report();
        let accepted = beat(Some(benchmark_envelope(&report))).await;
        assert!(accepted.success, "{}", accepted.status_message);
        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap()
            .expect("worker still present after a successful heartbeat");
        let stored_report = stored
            .benchmark_report_json
            .as_deref()
            .expect("heartbeat stored the report");
        let parsed: hivemind_models::observations::HardwareBenchmarkReport =
            serde_json::from_str(stored_report).unwrap();
        assert_eq!(parsed.cpu.score(false), Ok(Some(200)));

        // A malformed report fails the beat and must not clobber the valid one.
        let mut bad = benchmark_envelope(&report);
        bad.protocol_version = 2;
        let rejected = beat(Some(bad)).await;
        assert!(!rejected.success);
        assert!(rejected.status_message.contains("benchmark"));
        let preserved = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap()
            .expect("worker survives a rejected heartbeat");
        assert_eq!(
            preserved.benchmark_report_json.as_deref(),
            Some(stored_report),
            "a rejected heartbeat benchmark must not overwrite a verified one"
        );

        cleanup_report_worker(&master_service, &worker_id).await;
    }

    #[tokio::test]
    async fn report_status_records_a_valid_resource_observation_and_rejects_a_malformed_one() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, _task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-heartbeat-resource-{}", uuid::Uuid::new_v4());
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;

        let beat = |resource_observation: Option<hivemind_proto::ResourceObservation>| async {
            node_service
                .report_status(Request::new(RunningStatusRequest {
                    username: owner.clone(),
                    worker_id: worker_id.clone(),
                    status: "IDLE".into(),
                    usage: Some(hivemind_proto::ResourceUsage {
                        cpu_percent: 10.0,
                        memory_percent: 20.0,
                        gpu_percent: 0.0,
                        vram_percent: 0.0,
                        storage_percent: 0.0,
                    }),
                    token: owner_token.clone(),
                    capability_report: None,
                    benchmark_report: None,
                    resource_observation,
                }))
                .await
                .unwrap()
                .into_inner()
        };

        // A valid, fresh observation carried on a heartbeat refreshes the
        // stored snapshot.
        let observation = resource_observation(chrono::Utc::now());
        let accepted = beat(Some(resource_observation_envelope(&observation))).await;
        assert!(accepted.success, "{}", accepted.status_message);
        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap()
            .expect("worker still present after a successful heartbeat");
        let stored_observation = stored
            .resource_observation_json
            .as_deref()
            .expect("heartbeat stored the resource observation");
        let parsed: hivemind_models::observations::ResourceObservation =
            serde_json::from_str(stored_observation).unwrap();
        assert_eq!(parsed.cpu_percent, Some(12.5));
        assert_eq!(parsed.gpu_percent, None, "absent gauges stay absent");

        // A malformed observation fails the beat and must not clobber the
        // valid snapshot.
        let mut bad = resource_observation_envelope(&observation);
        bad.protocol_version = 2;
        let rejected = beat(Some(bad)).await;
        assert!(!rejected.success);
        assert!(rejected.status_message.contains("resource"));
        let preserved = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap()
            .expect("worker survives a rejected heartbeat");
        assert_eq!(
            preserved.resource_observation_json.as_deref(),
            Some(stored_observation),
            "a rejected heartbeat observation must not overwrite a verified one"
        );

        cleanup_report_worker(&master_service, &worker_id).await;
    }

    #[tokio::test]
    async fn register_worker_node_rejects_an_invalid_resource_observation() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, _task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-bad-resource-{}", uuid::Uuid::new_v4());
        let owner_token = token_for(&master_service.state.auth, &owner);

        let observation = resource_observation(chrono::Utc::now());
        let mut bad = resource_observation_envelope(&observation);
        bad.protocol_version = 2;
        let response = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: Some(bad),
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.12.13:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 200,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert!(response.status_message.contains("resource"));
        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap();
        assert!(
            stored.is_none(),
            "an invalid resource observation must not persist a worker"
        );
        cleanup_report_worker(&master_service, &worker_id).await;
    }

    #[tokio::test]
    async fn test_register_worker_node_rejects_registry_entry_for_wrong_owner() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let configured_owner = "grpc-approved-capability-owner".to_string();
        let authenticated_owner = "grpc-wrong-capability-owner".to_string();
        let worker_id = "grpc-wrong-capability-worker".to_string();
        let mut config = HivemindConfig::for_test();
        config.general_compute.trusted_worker_capabilities.insert(
            worker_id.clone(),
            hivemind_config::TrustedGeneralComputeWorkerRegistration {
                owner: configured_owner,
                registration: general_compute_runtime::TrustedWorkerCapabilityRegistration {
                    worker: general_compute_runtime::WorkerCapabilities {
                        guest_image_digests: vec![],
                        capabilities: vec!["cpu".into()],
                        max_threads: 1,
                        gpu_available: false,
                    },
                    gpu_capabilities: vec![],
                    managed_gpu_backends: vec![],
                    backends: vec![],
                },
            },
        );
        let (master_service, task_id, _other_token, owner) =
            match test_service_with_config_and_owner(config, Some(authenticated_owner)).await {
                Some(parts) => parts,
                None => return,
            };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let token = token_for(&master_service.state.auth, &owner);

        let error = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.11.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 1,
                    memory_mb: 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 100,
                    gpu_score: 0,
                    storage_total_gb: 10,
                    storage_available_gb: 5,
                    score_suite: None,
                }),
                location: "local".into(),
                token,
            }))
            .await
            .expect_err("wrong owner must not activate a trusted registry entry");

        let stored = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert_eq!(error.code(), tonic::Code::PermissionDenied);
        assert!(stored.is_none());
    }

    #[tokio::test]
    async fn test_remove_worker_rejects_single_dot_worker_id() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(service.state.clone());
        let owner_token = token_for(&service.state.auth, &owner);

        let response = node_service
            .remove_worker(Request::new(RemoveWorkerRequest {
                worker_id: ".".into(),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response.status_message.contains("worker_id"));
    }

    #[tokio::test]
    async fn test_get_task_result_rejects_non_owner() {
        let (service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };

        let response = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: other_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert_eq!(response.status_message, "Not authorized");
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_get_task_result_succeeds_only_with_a_nonblank_torrent() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        sqlx::query("UPDATE tasks SET status = 'COMPLETED', result_torrent = 'private-result' WHERE task_id = $1")
            .bind(&task_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let blank_torrent_id = format!("{task_id}-blank");
        let mut blank_torrent_task = make_task(&blank_torrent_id, &owner);
        // Whitespace-only torrent references are treated as absent.
        blank_torrent_task.result_torrent = Some("   ".into());
        if service
            .state
            .scheduler
            .create_task(&blank_torrent_task)
            .await
            .is_err()
        {
            cleanup(&service.state.scheduler, &task_id, &owner).await;
            return;
        }

        let completed = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: owner_token.clone(),
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let whitespace = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: owner_token,
                task_id: blank_torrent_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        cleanup(&service.state.scheduler, &task_id, &owner).await;
        sqlx::query("DELETE FROM tasks WHERE task_id = $1")
            .bind(&blank_torrent_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .ok();

        assert!(completed.success, "nonblank torrent is a success");
        assert_eq!(completed.result_torrent, "private-result");
        assert!(!whitespace.success, "whitespace torrent is not a success");
        assert!(whitespace.result_torrent.is_empty());
    }

    #[tokio::test]
    async fn test_get_task_result_pending_without_torrent_reports_not_available() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        // Clear the fixture's torrent so the task models a managed upload.
        sqlx::query("UPDATE tasks SET result_torrent = NULL WHERE task_id = $1")
            .bind(&task_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .ok();

        let response = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert_eq!(
            response.status_message,
            "Result is not available yet; the task has not completed"
        );
        assert!(response.result_torrent.is_empty());
    }

    #[tokio::test]
    async fn test_get_task_result_completed_managed_task_points_at_log_and_artifacts() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let worker_id = format!("grpc-result-managed-worker-{task_id}");
        sqlx::query(
            "UPDATE tasks SET runtime = 'managed-function-v0', worker_id = $2 WHERE task_id = $1",
        )
        .bind(&task_id)
        .bind(&worker_id)
        .execute(&service.state.scheduler.database().pool)
        .await
        .ok();
        // Mirror a Nodepool-verified managed completion: textual output and
        // receipt metadata persist while the legacy torrent stays NULL.
        sqlx::query(
            "UPDATE tasks SET
                status = 'COMPLETED',
                status_message = 'completed with consensus certificate',
                output = 'managed textual output',
                result_torrent = NULL,
                managed_executed_ops = 25,
                managed_output_bytes = 21,
                managed_receipt_json = $2,
                billing_settled = true,
                billed_amount = 26
             WHERE task_id = $1",
        )
        .bind(&task_id)
        .bind(r#"{"executed_ops":25}"#)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        let completed_row = service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .expect("managed fixture task exists");

        let response = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: owner_token.clone(),
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let log = service
            .get_tasklog(Request::new(TasklogRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .ok();
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert_eq!(completed_row.status, TaskStatus::Completed);
        assert!(completed_row.result_torrent.is_none());
        assert!(completed_row.billing_settled);
        assert!(
            !response.success,
            "managed completion has no legacy torrent"
        );
        assert_eq!(
            response.status_message,
            "This managed-function task stores its output as a task log, not a result torrent; \
             retrieve it from the task log or the artifact download endpoint"
        );
        assert!(response.result_torrent.is_empty());
        assert!(
            !response.status_message.contains("managed textual output"),
            "the guidance must not smuggle task output through the message"
        );
        assert!(log.success);
        assert_eq!(log.log, "managed textual output");
    }

    #[tokio::test]
    async fn test_get_task_result_failed_task_is_not_a_success() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        sqlx::query(
            "UPDATE tasks
             SET status = 'FAILED',
                 status_message = 'worker crashed',
                 result_torrent = 'stale-result'
             WHERE task_id = $1",
        )
        .bind(&task_id)
        .execute(&service.state.scheduler.database().pool)
        .await
        .expect("failure is recorded");

        let response = service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(
            response.status_message.contains("FAILED"),
            "failed status is surfaced in the message: {}",
            response.status_message
        );
        assert!(response.result_torrent.is_empty());
    }

    #[tokio::test]
    async fn test_get_tasklog_rejects_non_owner() {
        let (service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };

        let response = service
            .get_tasklog(Request::new(TasklogRequest {
                token: other_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert_eq!(response.log, "Not authorized");
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_stop_task_rejects_non_owner() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };

        let response = service
            .stop_task(Request::new(StopTaskRequest {
                token: other_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert_eq!(response.status_message, "Not authorized");
        let stored = service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, TaskStatus::Pending);
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_stop_task_reports_cancellation_recorded() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);

        let response = service
            .stop_task(Request::new(StopTaskRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(response.success);
        assert_eq!(response.status_message, "Task cancellation recorded");
        let stored = service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, TaskStatus::Cancelled);
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_stop_task_on_a_finished_task_says_so_instead_of_a_storage_error() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        sqlx::query("UPDATE tasks SET status = 'COMPLETED' WHERE task_id = $1")
            .bind(&task_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .expect("completion is recorded");

        let response = service
            .stop_task(Request::new(StopTaskRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert_eq!(
            response.status_message,
            "Task has already finished (status: COMPLETED)"
        );
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_stop_task_sends_stop_execution_to_assigned_worker() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let (worker_addr, mut stop_rx) = match fake_worker_stop_server().await {
            Some(parts) => parts,
            None => return,
        };
        let worker_id = format!("grpc-stop-worker-{task_id}");
        service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, &worker_addr.to_string())
            .await
            .unwrap();

        let response = service
            .stop_task(Request::new(StopTaskRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(response.success, "{}", response.status_message);
        let stopped_task_id = tokio::time::timeout(Duration::from_secs(2), stop_rx.recv())
            .await
            .expect("worker should receive StopTaskExecution")
            .expect("fake worker stop channel should stay open");
        assert_eq!(stopped_task_id, task_id);
        let stored = service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, TaskStatus::Cancelled);
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_stop_task_keeps_cancellation_when_worker_stop_fails() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let unused_worker_addr = match reserve_loopback_addr() {
            Some(addr) => addr,
            None => return,
        };
        let worker_id = format!("grpc-stop-offline-worker-{task_id}");
        service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, &unused_worker_addr.to_string())
            .await
            .unwrap();

        let response = service
            .stop_task(Request::new(StopTaskRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(response.success, "{}", response.status_message);
        assert!(
            response
                .status_message
                .contains("worker stop not confirmed"),
            "{}",
            response.status_message
        );
        let stored = service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, TaskStatus::Cancelled);
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_download_task_artifact_rejects_storage_path_outside_artifact_root() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let outside_path = std::env::temp_dir().join(format!(
            "hivemind-outside-artifact-{}.txt",
            uuid::Uuid::new_v4()
        ));
        tokio::fs::write(&outside_path, b"private outside artifact")
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO artifacts (task_id, artifact_key, checksum_sha1, size_bytes, storage_path, status)
             VALUES ($1, $2, $3, $4, $5, 'ready')",
        )
        .bind(&task_id)
        .bind(format!("outside-artifact-{task_id}"))
        .bind("not-checked")
        .bind(24i64)
        .bind(outside_path.to_string_lossy().as_ref())
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();

        let response = service
            .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                task_id: task_id.clone(),
                token: owner_token,
                artifact_key: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();

        sqlx::query("DELETE FROM artifacts WHERE task_id = $1")
            .bind(&task_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .ok();
        tokio::fs::remove_file(&outside_path).await.ok();
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response
            .status_message
            .to_ascii_lowercase()
            .contains("artifact storage"));
        assert!(response.data.is_empty());
    }

    #[tokio::test]
    async fn test_download_task_artifact_rejects_oversized_file_before_reading() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let max_download_bytes = 16 * 1024 * 1024usize;
        let artifact_root = service.state.artifact_root.clone();
        tokio::fs::create_dir_all(&artifact_root).await.unwrap();
        let big_path = artifact_root.join(format!("big-{}.bin", uuid::Uuid::new_v4()));
        std::fs::File::create(&big_path)
            .unwrap()
            .set_len((max_download_bytes + 1) as u64)
            .unwrap();

        sqlx::query(
            "INSERT INTO artifacts (task_id, artifact_key, checksum_sha1, size_bytes, storage_path, status)
             VALUES ($1, $2, $3, $4, $5, 'ready')",
        )
        .bind(&task_id)
        .bind(format!("big-artifact-{task_id}"))
        .bind("not-checked")
        .bind((max_download_bytes + 1) as i64)
        .bind(big_path.to_string_lossy().as_ref())
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();

        let response = service
            .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                task_id: task_id.clone(),
                token: owner_token,
                artifact_key: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();

        sqlx::query("DELETE FROM artifacts WHERE task_id = $1")
            .bind(&task_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .ok();
        tokio::fs::remove_file(&big_path).await.ok();
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response.status_message.contains("too large"));
        assert!(response.data.is_empty());
    }

    #[tokio::test]
    async fn test_worker_report_rpc_persists_output_result_and_usage_for_provider_worker() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-report-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);

        node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.1.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 400,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token.clone(),
            }))
            .await
            .unwrap();
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.77.1.10:50053")
            .await
            .unwrap();

        let output_response = node_service
            .task_output_upload(Request::new(TaskOutputUploadRequest {
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                output: "persisted stdout".into(),
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(
            output_response.success,
            "{}",
            output_response.status_message
        );

        let usage_response = node_service
            .task_usage(Request::new(TaskUsageRequest {
                execution_observation: None,
                resource_observation: None,
                usage_received: false,
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                usage: Some(hivemind_proto::ResourceUsage {
                    cpu_percent: 12.5,
                    memory_percent: 23.5,
                    gpu_percent: 34.5,
                    vram_percent: 45.5,
                    storage_percent: 56.5,
                }),
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(usage_response.success, "{}", usage_response.status_message);

        let result_response = node_service
            .task_result_upload(Request::new(TaskResultUploadRequest {
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                result_torrent: "btih:reported-result".into(),
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(
            result_response.success,
            "{}",
            result_response.status_message
        );

        let task_log = master_service
            .get_tasklog(Request::new(TasklogRequest {
                token: owner_token.clone(),
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let task_result = master_service
            .get_task_result(Request::new(GetTaskResultRequest {
                token: owner_token,
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();

        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&master_service.state.scheduler.database().pool)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&master_service.state.scheduler.database().pool)
            .await
            .ok();
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(task_log.success);
        assert_eq!(task_log.log, "persisted stdout");
        assert!(task_result.success);
        assert_eq!(task_result.result_torrent, "btih:reported-result");
        assert_eq!(stored.status, TaskStatus::Completed);
        assert_eq!(stored.cpu_usage, 12.5);
        assert_eq!(stored.memory_usage, 23.5);
        assert_eq!(stored.gpu_usage, 34.5);
        assert_eq!(stored.gpu_memory_usage, 45.5);
    }

    #[tokio::test]
    async fn test_task_usage_ingests_validates_and_projects_execution_observation() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(service.state.clone());
        let worker_id = format!("grpc-obs-worker-{task_id}");
        let owner_token = token_for(&service.state.auth, &owner);
        node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.2.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 2,
                    memory_mb: 8 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 200,
                    gpu_score: 0,
                    storage_total_gb: 100,
                    storage_available_gb: 50,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token.clone(),
            }))
            .await
            .unwrap();
        service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.77.2.10:50053")
            .await
            .unwrap();

        let usage = Some(hivemind_proto::ResourceUsage {
            cpu_percent: 10.0,
            memory_percent: 20.0,
            gpu_percent: 0.0,
            vram_percent: 0.0,
            storage_percent: 0.0,
        });

        // A valid, versioned observation is accepted and stored for the attempt.
        let valid = hivemind_models::observations::ExecutionObservation {
            version: hivemind_models::observations::OBSERVATION_VERSION,
            wall_time_ms: Some(9),
            ..Default::default()
        };
        let valid_json = serde_json::to_string(&valid).unwrap();
        let beat = node_service
            .task_usage(Request::new(TaskUsageRequest {
                execution_observation: Some(hivemind_proto::ExecutionObservation {
                    protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
                    observation_json: valid_json.clone(),
                }),
                resource_observation: None,
                usage_received: false,
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                usage,
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(beat.success, "{}", beat.status_message);

        // It round-trips through the store verbatim (canonical, presence-aware).
        let stored = service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.execution_observation_json.as_deref(),
            Some(valid_json.as_str())
        );

        // And projects onto the wire for the owner: the reading stays present,
        // with only the measured gauge set and the rest absent.
        let list = service
            .get_all_user_tasks(Request::new(GetAllUserTasksRequest {
                token: owner_token.clone(),
                task_ids: vec![],
            }))
            .await
            .unwrap()
            .into_inner();
        let info = list
            .tasks
            .iter()
            .find(|task| task.task_id == task_id)
            .expect("owner task present in the list")
            .clone();
        let observation = info
            .execution_observation
            .as_ref()
            .expect("a stored observation must project, not collapse to absent");
        assert_eq!(
            observation.protocol_version,
            hivemind_proto::OBSERVATION_PROTOCOL_VERSION
        );
        // The envelope carries the canonical JSON; parse it back to check the
        // presence-aware gauges survived the round-trip unchanged.
        let projected: hivemind_models::observations::ExecutionObservation =
            serde_json::from_str(&observation.observation_json).unwrap();
        assert_eq!(
            projected.version,
            hivemind_models::observations::OBSERVATION_VERSION
        );
        assert_eq!(projected.wall_time_ms, Some(9));
        assert_eq!(projected.cpu_time_ms, None);
        assert_eq!(projected.peak_memory_mb, None);

        // A beat without an observation leaves the stored reading untouched
        // (absent is not a clear; it only arrives with a real measurement).
        let again = node_service
            .task_usage(Request::new(TaskUsageRequest {
                execution_observation: None,
                resource_observation: None,
                usage_received: false,
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                usage,
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(again.success, "{}", again.status_message);
        let stored = service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.execution_observation_json.as_deref(),
            Some(valid_json.as_str())
        );

        // A malformed payload fails the beat closed rather than clobbering the
        // valid value: first a valid envelope whose inner version is wrong...
        let bad_field =
            serde_json::to_string(&hivemind_models::observations::ExecutionObservation {
                version: 99,
                ..Default::default()
            })
            .unwrap();
        let rejected = node_service
            .task_usage(Request::new(TaskUsageRequest {
                execution_observation: Some(hivemind_proto::ExecutionObservation {
                    protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
                    observation_json: bad_field,
                }),
                resource_observation: None,
                usage_received: false,
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                usage,
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!rejected.success, "{}", rejected.status_message);
        // ...and an envelope with an unsupported protocol version.
        let bad_envelope = node_service
            .task_usage(Request::new(TaskUsageRequest {
                execution_observation: Some(hivemind_proto::ExecutionObservation {
                    protocol_version: 0,
                    observation_json: valid_json.clone(),
                }),
                resource_observation: None,
                usage_received: false,
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                usage,
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!bad_envelope.success, "{}", bad_envelope.status_message);
        let stored = service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.execution_observation_json.as_deref(),
            Some(valid_json.as_str()),
            "a rejected observation must not overwrite the stored value"
        );

        // Redispatching clears the previous attempt's reading: a new attempt
        // must not inherit a measurement the last one made.
        let repository = hivemind_task_scheduler::task_repository::TaskRepository::new(
            service.state.scheduler.database().pool.clone(),
        );
        assert!(
            repository
                .reset_to_pending_for_worker_snapshot(&stored, &worker_id)
                .await
                .unwrap(),
            "the active attempt should still be resettable"
        );
        let stored = service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            stored.execution_observation_json.is_none(),
            "redispatch must clear the prior attempt's observation"
        );

        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_worker_report_rpc_rejects_non_owner_for_assigned_worker() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-report-deny-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);

        node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.2.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 400,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token,
            }))
            .await
            .unwrap();
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.77.2.10:50053")
            .await
            .unwrap();

        let response = node_service
            .task_output_upload(Request::new(TaskOutputUploadRequest {
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                output: "unauthorized output".into(),
                token: other_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&master_service.state.scheduler.database().pool)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&master_service.state.scheduler.database().pool)
            .await
            .ok();
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert_eq!(response.status_message, "Not authorized");
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.output, None);
    }

    #[tokio::test]
    async fn test_worker_report_rpc_accepts_worker_self_token() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-report-self-worker-{task_id}");
        let worker_token = token_for(&master_service.state.auth, &worker_id);
        register_report_worker(&node_service, &owner, &worker_id).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.77.5.10:50053")
            .await
            .unwrap();

        let response = node_service
            .task_output_upload(Request::new(TaskOutputUploadRequest {
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                output: "self token output".into(),
                token: worker_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(response.success, "{}", response.status_message);
        assert_eq!(stored.output.as_deref(), Some("self token output"));
    }

    #[tokio::test]
    async fn test_worker_report_rpc_accepts_output_and_usage_after_result_completion() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-report-result-first-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.77.7.10:50053")
            .await
            .unwrap();

        let result_response = node_service
            .task_result_upload(Request::new(TaskResultUploadRequest {
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                result_torrent: "btih:result-first".into(),
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(
            result_response.success,
            "{}",
            result_response.status_message
        );

        let output_response = node_service
            .task_output_upload(Request::new(TaskOutputUploadRequest {
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                output: "stdout after result".into(),
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let usage_response = node_service
            .task_usage(Request::new(TaskUsageRequest {
                execution_observation: None,
                resource_observation: None,
                usage_received: false,
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                usage: Some(hivemind_proto::ResourceUsage {
                    cpu_percent: 21.0,
                    memory_percent: 22.0,
                    gpu_percent: 23.0,
                    vram_percent: 24.0,
                    storage_percent: 25.0,
                }),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(
            output_response.success,
            "{}",
            output_response.status_message
        );
        assert!(usage_response.success, "{}", usage_response.status_message);
        assert_eq!(stored.status, TaskStatus::Completed);
        assert_eq!(stored.result_torrent.as_deref(), Some("btih:result-first"));
        assert_eq!(stored.output.as_deref(), Some("stdout after result"));
        assert_eq!(stored.cpu_usage, 21.0);
        assert_eq!(stored.gpu_memory_usage, 24.0);
    }

    #[tokio::test]
    async fn test_worker_report_rpc_rejects_same_provider_wrong_assigned_worker() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let assigned_worker = format!("grpc-report-assigned-worker-{task_id}");
        let wrong_worker = format!("grpc-report-wrong-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &assigned_worker).await;
        register_report_worker(&node_service, &owner, &wrong_worker).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &assigned_worker, "10.77.6.10:50053")
            .await
            .unwrap();

        let response = node_service
            .task_output_upload(Request::new(TaskOutputUploadRequest {
                task_id: task_id.clone(),
                worker_id: wrong_worker.clone(),
                retry_count: 0,
                output: "wrong worker output".into(),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &assigned_worker).await;
        cleanup_report_worker(&master_service, &wrong_worker).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.worker_id.as_deref(), Some(assigned_worker.as_str()));
        assert_eq!(stored.output, None);
    }

    #[tokio::test]
    async fn test_worker_report_rpc_rejects_oversized_output_before_persisting() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-report-big-output-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.77.3.10:50053")
            .await
            .unwrap();

        let response = node_service
            .task_output_upload(Request::new(TaskOutputUploadRequest {
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                output: "x".repeat(1024 * 1024 + 1),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response.status_message.contains("byte limit"));
        assert_eq!(stored.output, None);
    }

    #[tokio::test]
    async fn test_worker_report_rpc_rejects_oversized_result_before_completing() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("grpc-report-big-result-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.77.4.10:50053")
            .await
            .unwrap();

        let response = node_service
            .task_result_upload(Request::new(TaskResultUploadRequest {
                task_id: task_id.clone(),
                worker_id: worker_id.clone(),
                retry_count: 0,
                result_torrent: "x".repeat(4097),
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert!(response.status_message.contains("byte limit"));
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.result_torrent, None);
    }

    #[tokio::test]
    async fn test_get_balance_reads_database_value() {
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let user_service = GrpcUserService::new(service.state.clone());
        let username = format!("grpc-balance-{}", uuid::Uuid::new_v4());
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', $2)")
            .bind(&username)
            .bind(4321i64)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let token = token_for(&service.state.auth, &username);
        let response = user_service
            .get_balance(Request::new(GetBalanceRequest {
                username: username.clone(),
                token,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(response.success);
        assert_eq!(response.balance, 4321);
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(&username)
            .execute(&service.state.scheduler.database().pool)
            .await
            .ok();
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_transfer_cpt_moves_balance_atomically() {
        let (service, _task_id, _other_token, _owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let user_service = GrpcUserService::new(service.state.clone());
        let from = format!("xfer-from-{}", uuid::Uuid::new_v4());
        let to = format!("xfer-to-{}", uuid::Uuid::new_v4());
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 500), ($2, 'hash', 10)",
        )
        .bind(&from)
        .bind(&to)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        // The sender must have a verified email before it can transfer CPT.
        sqlx::query("UPDATE users SET email = $1, email_verified_at = NOW() WHERE username = $2")
            .bind(format!("{from}@example.com"))
            .bind(&from)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let token = token_for(&service.state.auth, &from);
        let response = user_service
            .transfer_cpt(Request::new(TransferCptRequest {
                token,
                to_username: to.clone(),
                amount_cpt: 120,
                idempotency_key: format!("idem-{}", uuid::Uuid::new_v4()),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(response.success, "{}", response.status_message);
        assert_eq!(response.from_balance, 380);
        assert_eq!(response.to_balance, 130);

        let from_balance: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(&from)
            .fetch_one(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let to_balance: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(&to)
            .fetch_one(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        assert_eq!(from_balance, 380);
        assert_eq!(to_balance, 130);
    }

    #[tokio::test]
    async fn test_transfer_cpt_rejects_insufficient_balance() {
        let (service, _task_id, _other_token, _owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let user_service = GrpcUserService::new(service.state.clone());
        let from = format!("xfer-poor-{}", uuid::Uuid::new_v4());
        let to = format!("xfer-rich-{}", uuid::Uuid::new_v4());
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 20), ($2, 'hash', 10)",
        )
        .bind(&from)
        .bind(&to)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        // The sender must have a verified email before it can transfer CPT.
        sqlx::query("UPDATE users SET email = $1, email_verified_at = NOW() WHERE username = $2")
            .bind(format!("{from}@example.com"))
            .bind(&from)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        let token = token_for(&service.state.auth, &from);
        let response = user_service
            .transfer_cpt(Request::new(TransferCptRequest {
                token,
                to_username: to.clone(),
                amount_cpt: 50,
                idempotency_key: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!response.success);
        assert!(response.status_message.contains("insufficient"));
        let from_balance: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(&from)
            .fetch_one(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        assert_eq!(from_balance, 20);
    }

    #[tokio::test]
    async fn test_get_worker_trust_profile_missing_worker_returns_not_found() {
        let (service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };

        let response = service
            .get_worker_trust_profile(Request::new(GetWorkerTrustProfileRequest {
                token: other_token,
                worker_id: "missing-worker".into(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert_eq!(response.status_message, "Worker not found");
        assert!(response.trust.is_none());
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_get_worker_trust_profile_rejects_non_owner() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(service.state.clone());
        let worker_id = format!("grpc-trust-profile-worker-{task_id}");
        let owner_token = token_for(&service.state.auth, &owner);

        register_report_worker(&node_service, &owner, &worker_id).await;

        let denied = service
            .get_worker_trust_profile(Request::new(GetWorkerTrustProfileRequest {
                token: other_token,
                worker_id: worker_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let allowed = service
            .get_worker_trust_profile(Request::new(GetWorkerTrustProfileRequest {
                token: owner_token,
                worker_id: worker_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        cleanup_report_worker(&service, &worker_id).await;
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!denied.success);
        assert_eq!(denied.status_message, "Not authorized");
        assert!(denied.trust.is_none());
        assert!(allowed.success);
        assert_eq!(
            allowed.trust.as_ref().map(|trust| trust.worker_id.as_str()),
            Some(worker_id.as_str())
        );
    }

    #[tokio::test]
    async fn provider_worker_assignments_auth_scope_and_dto_are_narrow() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, ordinary_task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(service.state.clone());
        let worker_id = format!("dashboard-worker-{ordinary_task_id}");
        let unrelated_worker_id = format!("dashboard-other-worker-{ordinary_task_id}");
        let owner_token = token_for(&service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;
        register_report_worker(&node_service, &owner, &unrelated_worker_id).await;
        service
            .state
            .scheduler
            .assign_task_to_worker(&ordinary_task_id, &worker_id, "10.77.8.10:50053")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE tasks SET status = 'RUNNING', task_source = 'private source',
                output = 'private output', result_torrent = 'private result'
             WHERE task_id = $1",
        )
        .bind(&ordinary_task_id)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();

        let unrelated_task_id = format!("dashboard-unrelated-{ordinary_task_id}");
        service
            .state
            .scheduler
            .create_task(&make_task(&unrelated_task_id, &owner))
            .await
            .unwrap();
        service
            .state
            .scheduler
            .assign_task_to_worker(&unrelated_task_id, &unrelated_worker_id, "10.77.8.11:50053")
            .await
            .unwrap();

        let consensus_task_id = format!("dashboard-consensus-{ordinary_task_id}");
        service
            .state
            .scheduler
            .create_task(&make_task(&consensus_task_id, &owner))
            .await
            .unwrap();
        let attempt_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO managed_consensus_attempts (
                id, task_id, execution_id, round_id, request_digest, replica_count,
                quorum, mode, state, deadline
             ) VALUES ($1, $2, $3, $4, $5, 3, 2, 'enforce', 'running', NOW() + INTERVAL '5 minutes')",
        )
        .bind(attempt_id)
        .bind(&consensus_task_id)
        .bind(format!("execution-{consensus_task_id}"))
        .bind(format!("round-{consensus_task_id}"))
        .bind("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE tasks SET status = 'RUNNING', worker_id = $1,
                managed_consensus_version = 1, managed_consensus_attempt_id = $2
             WHERE task_id = $3",
        )
        .bind(&unrelated_worker_id)
        .bind(attempt_id)
        .bind(&consensus_task_id)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        for (replica_id, replica_worker, worker_attempt_id, usage_units) in [
            (
                "target-replica",
                worker_id.as_str(),
                "target-attempt",
                Some(7i64),
            ),
            (
                "unrelated-replica",
                unrelated_worker_id.as_str(),
                "unrelated-attempt",
                None,
            ),
        ] {
            sqlx::query(
                "INSERT INTO managed_consensus_replicas (
                    task_id, attempt_id, replica_id, worker_id, execution_id,
                    worker_attempt_id, request_digest, state, usage_units, reported_at
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'running', $8, NOW())",
            )
            .bind(&consensus_task_id)
            .bind(attempt_id)
            .bind(replica_id)
            .bind(replica_worker)
            .bind(format!("execution-{consensus_task_id}"))
            .bind(worker_attempt_id)
            .bind("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .bind(usage_units)
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        }

        let assigned_consensus_task_id = format!("dashboard-consensus-assigned-{ordinary_task_id}");
        service
            .state
            .scheduler
            .create_task(&make_task(&assigned_consensus_task_id, &owner))
            .await
            .unwrap();
        let assigned_attempt_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO managed_consensus_attempts (
                id, task_id, execution_id, round_id, request_digest, replica_count,
                quorum, mode, state, deadline
             ) VALUES ($1, $2, $3, $4, $5, 3, 2, 'enforce', 'running', NOW() + INTERVAL '5 minutes')",
        )
        .bind(assigned_attempt_id)
        .bind(&assigned_consensus_task_id)
        .bind(format!("execution-{assigned_consensus_task_id}"))
        .bind(format!("round-{assigned_consensus_task_id}"))
        .bind("sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE tasks SET status = 'RUNNING', managed_consensus_version = 1,
                managed_consensus_attempt_id = $1
             WHERE task_id = $2",
        )
        .bind(assigned_attempt_id)
        .bind(&assigned_consensus_task_id)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO managed_consensus_replicas (
                task_id, attempt_id, replica_id, worker_id, execution_id,
                worker_attempt_id, request_digest, state
             ) VALUES ($1, $2, 'assigned-replica', $3, $4, 'assigned-attempt', $5, 'assigned')",
        )
        .bind(&assigned_consensus_task_id)
        .bind(assigned_attempt_id)
        .bind(&worker_id)
        .bind(format!("execution-{assigned_consensus_task_id}"))
        .bind("sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();

        let invalid_token = service
            .get_provider_worker_assignments(Request::new(GetProviderWorkerAssignmentsRequest {
                token: "invalid-token".into(),
                worker_id: worker_id.clone(),
            }))
            .await
            .unwrap_err();
        let wrong_owner = service
            .get_provider_worker_assignments(Request::new(GetProviderWorkerAssignmentsRequest {
                token: other_token,
                worker_id: worker_id.clone(),
            }))
            .await
            .unwrap_err();
        let response = service
            .get_provider_worker_assignments(Request::new(GetProviderWorkerAssignmentsRequest {
                token: owner_token,
                worker_id: worker_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        cleanup_report_worker(&service, &worker_id).await;
        cleanup_report_worker(&service, &unrelated_worker_id).await;
        cleanup(&service.state.scheduler, &ordinary_task_id, &owner).await;
        cleanup(&service.state.scheduler, &unrelated_task_id, &owner).await;
        cleanup(&service.state.scheduler, &consensus_task_id, &owner).await;
        cleanup(
            &service.state.scheduler,
            &assigned_consensus_task_id,
            &owner,
        )
        .await;

        assert_eq!(invalid_token.code(), tonic::Code::Unauthenticated);
        assert_eq!(wrong_owner.code(), tonic::Code::PermissionDenied);
        assert!(response.success);
        assert_eq!(response.worker_id, worker_id);
        assert_eq!(response.assignments.len(), 3);
        assert!(response.assignments.iter().any(|assignment| {
            assignment.task_id == ordinary_task_id && assignment.status == "active"
        }));
        let consensus = response
            .assignments
            .iter()
            .find(|assignment| assignment.task_id == consensus_task_id)
            .expect("consensus assignment should be attributed to the replica worker");
        assert_eq!(consensus.status, "active");
        assert_eq!(consensus.reported_usage_cpt, Some(7));
        assert_eq!(consensus.usage_basis, "worker_reported_managed_usage");
        let assigned_consensus = response
            .assignments
            .iter()
            .find(|assignment| assignment.task_id == assigned_consensus_task_id)
            .expect("assigned consensus replica should appear in the provider view");
        assert_eq!(assigned_consensus.status, "queued");
        let dto_debug = format!("{response:?}");
        assert!(!dto_debug.contains("private source"));
        assert!(!dto_debug.contains("private output"));
        assert!(!dto_debug.contains("private result"));
        assert!(!dto_debug.contains("task_source"));
    }

    #[tokio::test]
    async fn provider_earnings_include_only_settled_owned_provider_credits() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(service.state.clone());
        let worker_id = format!("earnings-owned-worker-{task_id}");
        let owner_token = token_for(&service.state.auth, &owner);
        let other = service.state.auth.validate_token(&other_token).unwrap().sub;
        register_report_worker(&node_service, &owner, &worker_id).await;
        let rows = [
            (
                "provider_credit",
                None,
                Some(owner.as_str()),
                10i64,
                "settled",
            ),
            (
                "provider_credit",
                Some(worker_id.as_str()),
                Some(owner.as_str()),
                20,
                "settled",
            ),
            (
                "consensus_provider_credit_0",
                Some(worker_id.as_str()),
                Some(owner.as_str()),
                30,
                "settled",
            ),
            (
                "provider_credit",
                Some(worker_id.as_str()),
                None,
                40,
                "settled",
            ),
            (
                "provider_credit",
                Some(worker_id.as_str()),
                Some(owner.as_str()),
                100,
                "held",
            ),
            (
                "consensus_provider_credit_test",
                Some(worker_id.as_str()),
                Some(owner.as_str()),
                200,
                "settled",
            ),
            (
                "platform_fee",
                Some(worker_id.as_str()),
                Some(owner.as_str()),
                300,
                "settled",
            ),
            (
                "consensus_provider_credit_1",
                Some("not-owned-worker"),
                Some("someone-else"),
                400,
                "settled",
            ),
            (
                "output_storage_provider_credit",
                Some(worker_id.as_str()),
                Some(owner.as_str()),
                50,
                "settled",
            ),
        ];
        for (index, (kind, provider_worker_id, provider_user, amount, status)) in
            rows.into_iter().enumerate()
        {
            sqlx::query(
                "INSERT INTO ledger_entries (
                    task_id, payer_user, provider_worker_id, provider_user,
                    kind, amount_cpt, currency, status, idempotency_key
                 ) VALUES ($1, $2, $3, $4, $5, $6, 'CPT', $7, $8)",
            )
            .bind(&task_id)
            .bind(&owner)
            .bind(provider_worker_id)
            .bind(provider_user)
            .bind(kind)
            .bind(amount)
            .bind(status)
            .bind(format!("{task_id}:provider-earnings-test:{index}"))
            .execute(&service.state.scheduler.database().pool)
            .await
            .unwrap();
        }

        let owner_response = service
            .get_provider_earnings(Request::new(GetProviderEarningsRequest {
                token: owner_token,
                limit: 100,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(owner_response.success);
        assert_eq!(owner_response.total_earned_cpt, 150);
        assert_eq!(owner_response.entries.len(), 5);
        assert!(owner_response
            .entries
            .iter()
            .all(|entry| entry.status == "settled"));
        let mut owner_amounts = owner_response
            .entries
            .iter()
            .map(|entry| entry.amount_cpt)
            .collect::<Vec<_>>();
        owner_amounts.sort_unstable();
        assert_eq!(owner_amounts, vec![10, 20, 30, 40, 50]);
        assert_eq!(
            owner_response
                .entries
                .iter()
                .map(|entry| entry.amount_cpt)
                .sum::<i64>(),
            owner_response.total_earned_cpt
        );

        cleanup_report_worker(&service, &worker_id).await;
        register_report_worker(&node_service, &other, &worker_id).await;
        let other_response = service
            .get_provider_earnings(Request::new(GetProviderEarningsRequest {
                token: other_token,
                limit: 100,
            }))
            .await
            .unwrap()
            .into_inner();
        cleanup_report_worker(&service, &worker_id).await;
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(other_response.success);
        assert_eq!(other_response.total_earned_cpt, 40);
        assert_eq!(other_response.entries.len(), 1);
        assert_eq!(other_response.entries[0].amount_cpt, 40);
        assert_eq!(
            other_response
                .entries
                .iter()
                .map(|entry| entry.amount_cpt)
                .sum::<i64>(),
            other_response.total_earned_cpt
        );
    }

    #[tokio::test]
    async fn test_provider_can_manage_worker_registered_with_distinct_worker_id() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let worker_id = format!("provider-owned-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);

        let registered = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.clone(),
                worker_id: worker_id.clone(),
                ip: "10.77.0.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 400,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: owner_token.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(registered.success, "{}", registered.status_message);

        let response = master_service
            .get_provider_worker_settings(Request::new(GetProviderWorkerSettingsRequest {
                token: owner_token,
                worker_id: worker_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&master_service.state.scheduler.database().pool)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(&worker_id)
            .execute(&master_service.state.scheduler.database().pool)
            .await
            .ok();
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(response.success, "{}", response.message);
        assert_eq!(response.worker_id, worker_id);
        assert!(response.settings.is_some());
    }

    #[tokio::test]
    async fn test_list_workers_scopes_to_owner_and_admin() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(service.state.clone());
        let owner_worker_id = format!("grpc-list-workers-owner-{task_id}");
        let other_user = format!("grpc-list-workers-other-{task_id}");
        let other_worker_id = format!("grpc-list-workers-other-worker-{task_id}");
        let other_token = token_for(&service.state.auth, &other_user);
        let admin = format!("grpc-admin-{}", uuid::Uuid::new_v4());
        let previous_admins = std::env::var("HIVEMIND_ADMIN_USERS").ok();
        std::env::set_var("HIVEMIND_ADMIN_USERS", &admin);
        let admin_token = token_for(&service.state.auth, &admin);

        register_report_worker(&node_service, &owner, &owner_worker_id).await;
        node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: other_user.clone(),
                worker_id: other_worker_id.clone(),
                ip: "10.77.0.11:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 400,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: other_token,
            }))
            .await
            .unwrap()
            .into_inner();

        let owner_view = node_service
            .list_workers(Request::new(ListWorkersRequest {
                include_offline: false,
                token: token_for(&service.state.auth, &owner),
            }))
            .await
            .unwrap()
            .into_inner();
        let allowed = node_service
            .list_workers(Request::new(ListWorkersRequest {
                include_offline: false,
                token: admin_token,
            }))
            .await
            .unwrap()
            .into_inner();

        match previous_admins {
            Some(value) => std::env::set_var("HIVEMIND_ADMIN_USERS", value),
            None => std::env::remove_var("HIVEMIND_ADMIN_USERS"),
        }
        cleanup_report_worker(&service, &owner_worker_id).await;
        cleanup_report_worker(&service, &other_worker_id).await;
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(owner_view.success);
        assert_eq!(owner_view.workers.len(), 1);
        assert_eq!(owner_view.workers[0].worker_id, owner_worker_id);
        assert_eq!(owner_view.workers[0].username, owner);
        assert!(allowed.success);
        assert_eq!(allowed.workers.len(), 2);
        assert!(allowed
            .workers
            .iter()
            .any(|worker| worker.worker_id == owner_worker_id));
        assert!(allowed
            .workers
            .iter()
            .any(|worker| worker.worker_id == other_worker_id));
    }

    #[tokio::test]
    async fn task_id_filter_finds_old_tasks_without_exposing_another_owner() {
        let (service, oldest, other_token, owner) = test_service()
            .await
            .expect("isolated test database required");
        let token = token_for(&service.state.auth, &owner);
        for index in 0..101 {
            service
                .state
                .scheduler
                .create_task(&make_task(&format!("newer-{index}"), &owner))
                .await
                .unwrap();
        }
        sqlx::query("UPDATE tasks SET created_at = NOW() - INTERVAL '1 day', status = 'COMPLETED', output = '42', billed_amount = 7 WHERE task_id = $1")
            .bind(&oldest).execute(&service.state.scheduler.database().pool).await.unwrap();
        let recent = service
            .get_all_user_tasks(Request::new(GetAllUserTasksRequest {
                token: token.clone(),
                task_ids: vec![],
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(recent.tasks.len(), 100);
        assert!(!recent.tasks.iter().any(|task| task.task_id == oldest));
        let filtered = service
            .get_all_user_tasks(Request::new(GetAllUserTasksRequest {
                token: token.clone(),
                task_ids: vec![oldest.clone()],
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(filtered.tasks.len(), 1);
        assert_eq!(filtered.tasks[0].output, "42");
        assert_eq!(filtered.tasks[0].billed_amount, 7);
        let denied = service
            .get_all_user_tasks(Request::new(GetAllUserTasksRequest {
                token: other_token,
                task_ids: vec![oldest.clone()],
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(denied.tasks.is_empty());
        let oversized = service
            .get_all_user_tasks(Request::new(GetAllUserTasksRequest {
                token,
                task_ids: vec![oldest.clone(); 101],
            }))
            .await
            .unwrap_err();
        assert_eq!(oversized.code(), tonic::Code::InvalidArgument);
        cleanup(&service.state.scheduler, &oldest, &owner).await;
    }

    #[tokio::test]
    async fn test_get_all_user_tasks_preserves_persisted_task_fields() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);

        sqlx::query(
            "UPDATE tasks SET
                worker_ip = '10.42.0.9',
                status = 'COMPLETED',
                status_message = 'finished',
                output = 'stdout body',
                result_torrent = 'btih:result',
                billed_amount = 37,
                billing_settled = true,
                retry_count = 2,
                wall_time_ms = 1234,
                peak_memory_mb = 256,
                cpu_usage = 12.5,
                memory_usage = 34.5,
                gpu_usage = 56.5,
                gpu_memory_usage = 78.5,
                deterministic = true
             WHERE task_id = $1",
        )
        .bind(&task_id)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();

        let response = service
            .get_all_user_tasks(Request::new(GetAllUserTasksRequest {
                token: owner_token,
                task_ids: vec![],
            }))
            .await
            .unwrap()
            .into_inner();
        let task = response
            .tasks
            .iter()
            .find(|task| task.task_id == task_id)
            .expect("expected owner task in task list");
        let actual = task.clone();

        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert_eq!(actual.owner, owner);
        assert_eq!(actual.status, "COMPLETED");
        assert_eq!(actual.status_message, "finished");
        assert_eq!(actual.worker_ip, "10.42.0.9");
        assert_eq!(actual.output, "stdout body");
        assert_eq!(actual.result_torrent, "btih:result");
        assert_eq!(actual.billed_amount, 37);
        assert!(actual.billing_settled);
        assert_eq!(actual.retry_count, 2);
        assert_eq!(actual.wall_time_ms, 1234);
        assert_eq!(actual.peak_memory_mb, 256);
        assert_eq!(actual.cpu_usage, 12.5);
        assert_eq!(actual.memory_usage, 34.5);
        assert_eq!(actual.gpu_usage, 56.5);
        assert_eq!(actual.gpu_memory_usage, 78.5);
        assert!(actual.deterministic);
    }

    #[tokio::test]
    async fn test_admin_billing_overview_rejects_non_admin() {
        let (service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };

        let response = service
            .get_admin_billing_overview(Request::new(GetAdminBillingOverviewRequest {
                token: other_token,
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!response.success);
        assert_eq!(response.status_message, "Forbidden");
        cleanup(&service.state.scheduler, &task_id, &owner).await;
    }

    #[tokio::test]
    async fn test_admin_billing_overview_uses_payer_debit_and_failed_pending_tasks() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let admin = format!("grpc-admin-{}", uuid::Uuid::new_v4());
        let previous_admins = std::env::var("HIVEMIND_ADMIN_USERS").ok();
        std::env::set_var("HIVEMIND_ADMIN_USERS", &admin);
        let admin_token = token_for(&service.state.auth, &admin);
        let ledger_task_id = format!("grpc-ledger-{task_id}");
        let pending_failed_task_id = format!("grpc-failed-{task_id}");
        let pool = &service.state.scheduler.database().pool;

        sqlx::query("DELETE FROM ledger_entries WHERE task_id = $1")
            .bind(&ledger_task_id)
            .execute(pool)
            .await
            .ok();
        sqlx::query("DELETE FROM tasks WHERE task_id = $1")
            .bind(&pending_failed_task_id)
            .execute(pool)
            .await
            .ok();
        sqlx::query(
            "INSERT INTO ledger_entries (
                task_id, payer_user, provider_worker_id, provider_user,
                kind, amount_cpt, currency, status, idempotency_key
             ) VALUES
                ($1, $2, NULL, NULL, 'payer_debit', 70, 'CPT', 'settled', $3),
                ($1, $2, NULL, NULL, 'provider_credit', 50, 'CPT', 'settled', $4),
                ($1, $2, NULL, NULL, 'platform_fee', 20, 'CPT', 'settled', $5),
                ($1, $2, NULL, NULL, 'task_debit', 999, 'CPT', 'settled', $6)",
        )
        .bind(&ledger_task_id)
        .bind(&owner)
        .bind(format!("{ledger_task_id}:payer_debit"))
        .bind(format!("{ledger_task_id}:provider_credit"))
        .bind(format!("{ledger_task_id}:platform_fee"))
        .bind(format!("{ledger_task_id}:task_debit"))
        .execute(pool)
        .await
        .unwrap();

        let mut failed_task = make_task(&pending_failed_task_id, &owner);
        failed_task.status = TaskStatus::Failed;
        failed_task.billing_settled = false;
        service
            .state
            .scheduler
            .create_task(&failed_task)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE tasks SET status = 'FAILED', billing_settled = false WHERE task_id = $1",
        )
        .bind(&pending_failed_task_id)
        .execute(pool)
        .await
        .unwrap();

        let expected_pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tasks WHERE billing_settled=false AND status IN ('COMPLETED','FAILED')",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let expected_totals: (i64, i64, i64) = sqlx::query_as(
            "SELECT
                COALESCE(SUM(CASE WHEN kind='payer_debit' THEN amount_cpt ELSE 0 END),0)::BIGINT,
                COALESCE(SUM(CASE WHEN kind='provider_credit' THEN amount_cpt ELSE 0 END),0)::BIGINT,
                COALESCE(SUM(CASE WHEN kind='platform_fee' THEN amount_cpt ELSE 0 END),0)::BIGINT
             FROM ledger_entries WHERE status='settled'",
        )
        .fetch_one(pool)
        .await
        .unwrap();

        let response = service
            .get_admin_billing_overview(Request::new(GetAdminBillingOverviewRequest {
                token: admin_token,
            }))
            .await
            .unwrap()
            .into_inner();

        match previous_admins {
            Some(value) => std::env::set_var("HIVEMIND_ADMIN_USERS", value),
            None => std::env::remove_var("HIVEMIND_ADMIN_USERS"),
        }
        sqlx::query("DELETE FROM ledger_entries WHERE task_id = $1")
            .bind(&ledger_task_id)
            .execute(pool)
            .await
            .ok();
        sqlx::query("DELETE FROM tasks WHERE task_id = $1")
            .bind(&pending_failed_task_id)
            .execute(pool)
            .await
            .ok();
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(response.success);
        assert_eq!(response.total_payer_debit_cpt, expected_totals.0);
        assert_eq!(response.total_provider_credit_cpt, expected_totals.1);
        assert_eq!(response.total_platform_fee_cpt, expected_totals.2);
        assert_eq!(response.pending_billing_tasks, expected_pending);
    }

    #[tokio::test]
    async fn test_update_worker_trust_control_rejects_unsafe_worker_id_before_insert() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let admin = format!("grpc-admin-{}", uuid::Uuid::new_v4());
        let previous_admins = std::env::var("HIVEMIND_ADMIN_USERS").ok();
        std::env::set_var("HIVEMIND_ADMIN_USERS", &admin);
        let admin_token = token_for(&service.state.auth, &admin);
        let unsafe_worker_id = ".";
        let pool = &service.state.scheduler.database().pool;
        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(unsafe_worker_id)
            .execute(pool)
            .await
            .ok();

        let response = service
            .update_worker_trust_control(Request::new(UpdateWorkerTrustControlRequest {
                token: admin_token,
                worker_id: unsafe_worker_id.into(),
                banned: true,
                score: 1,
            }))
            .await
            .unwrap()
            .into_inner();
        let inserted_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM worker_reputation WHERE worker_id = $1")
                .bind(unsafe_worker_id)
                .fetch_one(pool)
                .await
                .unwrap();

        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(unsafe_worker_id)
            .execute(pool)
            .await
            .ok();
        match previous_admins {
            Some(value) => std::env::set_var("HIVEMIND_ADMIN_USERS", value),
            None => std::env::remove_var("HIVEMIND_ADMIN_USERS"),
        }
        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(!response.success);
        assert_eq!(response.status_message, "Invalid worker_id");
        assert_eq!(inserted_count, 0);
    }

    #[tokio::test]
    async fn test_batch_runtime_pull_batch_rejects_missing_token() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let batch_service = GrpcBatchRuntimeService::new(master_service.state.clone());
        let worker_id = format!("grpc-batch-pull-worker-{task_id}");
        register_report_worker(&node_service, &owner, &worker_id).await;

        let response = batch_service
            .pull_batch(Request::new(PullBatchRequest {
                worker_id: worker_id.clone(),
                max_inflight_batches: 1,
                available_memory_gb: 8,
                queue_capacity: 1,
                cache_summary: None,
                ..Default::default()
            }))
            .await;

        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(matches!(response, Err(status) if status.code() == tonic::Code::Unauthenticated));
        assert_eq!(stored.status, TaskStatus::Pending);
        assert_eq!(stored.worker_id, None);
    }

    #[tokio::test]
    async fn test_batch_runtime_complete_batch_rejects_missing_token() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let batch_service = GrpcBatchRuntimeService::new(master_service.state.clone());
        let worker_id = format!("grpc-batch-complete-worker-{task_id}");
        register_report_worker(&node_service, &owner, &worker_id).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.88.1.10:50053")
            .await
            .unwrap();

        let response = batch_service
            .complete_batch(Request::new(CompleteBatchRequest {
                worker_id: worker_id.clone(),
                batch_id: "batch-without-token".into(),
                tasks: vec![hivemind_proto::CompletedTask {
                    task_id: task_id.clone(),
                    status: "COMPLETED".into(),
                    stdout_artifact_ref: String::new(),
                    stderr_artifact_ref: String::new(),
                    result_artifact_refs: vec!["btih:batch-result".into()],
                    metrics: None,
                    retry_count: 0,
                }],
                ..Default::default()
            }))
            .await;

        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(matches!(response, Err(status) if status.code() == tonic::Code::Unauthenticated));
        assert_eq!(stored.status, TaskStatus::Assigned);
        assert_eq!(stored.result_torrent, None);
    }

    #[tokio::test]
    async fn test_batch_runtime_heartbeat_rejects_missing_token() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let batch_service = GrpcBatchRuntimeService::new(master_service.state.clone());
        let worker_id = format!("grpc-batch-heartbeat-worker-{task_id}");
        register_report_worker(&node_service, &owner, &worker_id).await;

        let response = batch_service
            .heartbeat(Request::new(HeartbeatRequest {
                worker_id: worker_id.clone(),
                status: "BUSY".into(),
                available_memory_gb: 7,
                queue_capacity: 2,
                ..Default::default()
            }))
            .await;

        let worker = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(matches!(response, Err(status) if status.code() == tonic::Code::Unauthenticated));
        assert_eq!(worker.status, hivemind_models::WorkerStatus::Active);
    }

    #[tokio::test]
    async fn test_batch_runtime_pull_batch_authorizes_registered_worker_owner_only() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let batch_service = GrpcBatchRuntimeService::new(master_service.state.clone());
        let worker_id = format!("grpc-batch-pull-owner-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;

        let denied = batch_service
            .pull_batch(Request::new(PullBatchRequest {
                worker_id: worker_id.clone(),
                max_inflight_batches: 1,
                available_memory_gb: 8,
                queue_capacity: 1,
                cache_summary: None,
                token: other_token,
            }))
            .await;
        let stored_after_denied = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();

        let allowed = batch_service
            .pull_batch(Request::new(PullBatchRequest {
                worker_id: worker_id.clone(),
                max_inflight_batches: 1,
                available_memory_gb: 8,
                queue_capacity: 1,
                cache_summary: None,
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();
        let stored_after_allowed = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(matches!(denied, Err(status) if status.code() == tonic::Code::PermissionDenied));
        assert_eq!(stored_after_denied.status, TaskStatus::Pending);
        assert_eq!(stored_after_denied.worker_id, None);
        assert!(allowed.success, "{}", allowed.status_message);
        assert_eq!(allowed.tasks.len(), 1);
        assert_eq!(allowed.tasks[0].task_id, task_id);
        assert_eq!(stored_after_allowed.status, TaskStatus::Assigned);
        assert_eq!(
            stored_after_allowed.worker_id.as_deref(),
            Some(worker_id.as_str())
        );
    }

    #[tokio::test]
    async fn test_batch_runtime_complete_batch_authorizes_registered_worker_owner_only() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let batch_service = GrpcBatchRuntimeService::new(master_service.state.clone());
        let worker_id = format!("grpc-batch-complete-owner-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.88.2.10:50053")
            .await
            .unwrap();

        let denied = batch_service
            .complete_batch(Request::new(batch_complete_request(
                &worker_id,
                &task_id,
                other_token,
            )))
            .await;
        let stored_after_denied = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();

        let allowed = batch_service
            .complete_batch(Request::new(batch_complete_request(
                &worker_id,
                &task_id,
                owner_token,
            )))
            .await
            .unwrap()
            .into_inner();
        let stored_after_allowed = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(matches!(denied, Err(status) if status.code() == tonic::Code::PermissionDenied));
        assert_eq!(stored_after_denied.status, TaskStatus::Assigned);
        assert_eq!(stored_after_denied.result_torrent, None);
        assert!(allowed.success, "{}", allowed.status_message);
        assert_eq!(stored_after_allowed.status, TaskStatus::Completed);
        assert_eq!(
            stored_after_allowed.result_torrent.as_deref(),
            Some("btih:batch-result")
        );
    }

    #[tokio::test]
    async fn test_batch_runtime_complete_batch_rejects_bad_task_id_before_mutating_any_task() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let batch_service = GrpcBatchRuntimeService::new(master_service.state.clone());
        let worker_id = format!("grpc-batch-prevalidate-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        let second_task_id = format!("grpc-batch-prevalidate-second-{task_id}");
        let second_task = make_task(&second_task_id, &owner);
        master_service
            .state
            .scheduler
            .create_task(&second_task)
            .await
            .unwrap();
        register_report_worker(&node_service, &owner, &worker_id).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.88.7.10:50053")
            .await
            .unwrap();
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&second_task_id, &worker_id, "10.88.7.10:50053")
            .await
            .unwrap();

        let mut request = batch_complete_request(&worker_id, &task_id, owner_token);
        request.tasks.push(hivemind_proto::CompletedTask {
            task_id: ".".into(),
            status: "COMPLETED".into(),
            stdout_artifact_ref: String::new(),
            stderr_artifact_ref: String::new(),
            result_artifact_refs: vec!["btih:bad-task-id-result".into()],
            metrics: None,
            retry_count: 0,
        });
        let response = batch_service.complete_batch(Request::new(request)).await;
        let first_after = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        let second_after = master_service
            .state
            .scheduler
            .get_task(&second_task_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &second_task_id, &owner).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(matches!(response, Err(status) if status.code() == tonic::Code::InvalidArgument));
        assert_eq!(first_after.status, TaskStatus::Assigned);
        assert_eq!(second_after.status, TaskStatus::Assigned);
    }

    #[tokio::test]
    async fn test_batch_runtime_complete_batch_persists_artifact_refs_and_metrics() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let batch_service = GrpcBatchRuntimeService::new(master_service.state.clone());
        let worker_id = format!("grpc-batch-metrics-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.88.3.10:50053")
            .await
            .unwrap();

        let response = batch_service
            .complete_batch(Request::new(batch_complete_request_with_report(
                &worker_id,
                &task_id,
                owner_token,
                "artifact://stdout.log",
                "artifact://stderr.log",
                Some(hivemind_proto::ExecutionMetrics {
                    execution_observation: None,
                    cpu_time_ms: 101,
                    wall_time_ms: 202,
                    peak_memory_mb: 303,
                    download_bytes: 404,
                    cache_hits: 5,
                }),
            )))
            .await
            .unwrap()
            .into_inner();

        let stored = master_service
            .state
            .scheduler
            .get_task(&task_id)
            .await
            .unwrap()
            .unwrap();
        let task_log = master_service
            .get_tasklog(Request::new(TasklogRequest {
                token: token_for(&master_service.state.auth, &owner),
                task_id: task_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(response.success, "{}", response.status_message);
        assert_eq!(stored.status, TaskStatus::Completed);
        assert_eq!(stored.result_torrent.as_deref(), Some("btih:batch-result"));
        assert_eq!(stored.cpu_time_ms, 101);
        assert_eq!(stored.wall_time_ms, 202);
        assert_eq!(stored.peak_memory_mb, 303);
        assert_eq!(stored.download_bytes, 404);
        assert_eq!(stored.cache_hits, 5);
        assert!(task_log.success);
        assert_eq!(
            task_log.log,
            "stdout_artifact_ref=artifact://stdout.log\nstderr_artifact_ref=artifact://stderr.log"
        );
    }

    #[tokio::test]
    async fn test_batch_runtime_complete_batch_registers_local_stdout_artifact_for_download() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let batch_service = GrpcBatchRuntimeService::new(master_service.state.clone());
        let worker_id = format!("grpc-batch-artifact-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        let artifact_root = master_service.state.artifact_root.clone();
        tokio::fs::create_dir_all(&artifact_root).await.unwrap();
        let stdout_path = artifact_root.join("stdout.log");
        tokio::fs::write(&stdout_path, b"batch stdout bytes")
            .await
            .unwrap();

        register_report_worker(&node_service, &owner, &worker_id).await;
        master_service
            .state
            .scheduler
            .assign_task_to_worker(&task_id, &worker_id, "10.88.4.10:50053")
            .await
            .unwrap();

        let response = batch_service
            .complete_batch(Request::new(batch_complete_request_with_report(
                &worker_id,
                &task_id,
                owner_token.clone(),
                "artifact://stdout.log",
                "",
                None,
            )))
            .await
            .unwrap()
            .into_inner();
        let artifact_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM artifacts WHERE task_id = $1")
                .bind(&task_id)
                .fetch_one(&master_service.state.scheduler.database().pool)
                .await
                .unwrap();
        let download = master_service
            .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                task_id: task_id.clone(),
                token: owner_token,
                artifact_key: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();

        sqlx::query("DELETE FROM artifacts WHERE task_id = $1")
            .bind(&task_id)
            .execute(&master_service.state.scheduler.database().pool)
            .await
            .ok();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;
        tokio::fs::remove_file(&stdout_path).await.ok();

        assert!(response.success, "{}", response.status_message);
        assert_eq!(artifact_count, 1);
        assert!(download.success, "{}", download.status_message);
        assert_eq!(download.data, b"batch stdout bytes");
    }

    #[tokio::test]
    async fn test_download_task_artifact_can_select_specific_artifact_key() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let artifact_root = service.state.artifact_root.clone();
        tokio::fs::create_dir_all(&artifact_root).await.unwrap();
        let first_path = artifact_root.join(format!("first-{}.log", uuid::Uuid::new_v4()));
        let second_path = artifact_root.join(format!("second-{}.log", uuid::Uuid::new_v4()));
        tokio::fs::write(&first_path, b"first artifact bytes")
            .await
            .unwrap();
        tokio::fs::write(&second_path, b"second artifact bytes")
            .await
            .unwrap();
        let first_key = format!("stdout-{task_id}");
        let second_key = format!("stderr-{task_id}");

        sqlx::query(
            "INSERT INTO artifacts (task_id, artifact_key, checksum_sha1, size_bytes, storage_path, status, created_at)
             VALUES ($1, $2, $3, $4, $5, 'ready', NOW() - INTERVAL '1 minute'),
                    ($1, $6, $7, $8, $9, 'ready', NOW())",
        )
        .bind(&task_id)
        .bind(&first_key)
        .bind("first-checksum")
        .bind(20i64)
        .bind(first_path.to_string_lossy().as_ref())
        .bind(&second_key)
        .bind("second-checksum")
        .bind(21i64)
        .bind(second_path.to_string_lossy().as_ref())
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();

        let selected = service
            .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                task_id: task_id.clone(),
                token: owner_token.clone(),
                artifact_key: first_key.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let missing = service
            .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                task_id: task_id.clone(),
                token: owner_token.clone(),
                artifact_key: format!("missing-{task_id}"),
            }))
            .await
            .unwrap()
            .into_inner();
        let latest = service
            .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                task_id: task_id.clone(),
                token: owner_token.clone(),
                artifact_key: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        let whitespace_key = service
            .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                task_id: task_id.clone(),
                token: owner_token,
                artifact_key: "   ".into(),
            }))
            .await
            .unwrap()
            .into_inner();

        sqlx::query("DELETE FROM artifacts WHERE task_id = $1")
            .bind(&task_id)
            .execute(&service.state.scheduler.database().pool)
            .await
            .ok();
        cleanup(&service.state.scheduler, &task_id, &owner).await;
        tokio::fs::remove_file(&first_path).await.ok();
        tokio::fs::remove_file(&second_path).await.ok();

        assert!(selected.success, "{}", selected.status_message);
        assert_eq!(
            selected.filename,
            first_path.file_name().unwrap().to_string_lossy()
        );
        assert_eq!(selected.data, b"first artifact bytes");
        assert!(!missing.success);
        assert_eq!(missing.status_message, "Artifact not found");
        assert!(missing.data.is_empty());
        assert!(latest.success, "{}", latest.status_message);
        assert_eq!(latest.data, b"second artifact bytes");
        assert!(!whitespace_key.success);
        assert_eq!(whitespace_key.status_message, "Invalid artifact key");
        assert!(whitespace_key.data.is_empty());
    }

    #[tokio::test]
    async fn test_download_task_artifact_falls_back_to_task_output() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (service, task_id, _other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let owner_token = token_for(&service.state.auth, &owner);
        let expected_output = "worker stdout is available as the default artifact";

        sqlx::query(
            "UPDATE tasks
             SET status = 'COMPLETED', output = $1, completed_at = NOW()
             WHERE task_id = $2",
        )
        .bind(expected_output)
        .bind(&task_id)
        .execute(&service.state.scheduler.database().pool)
        .await
        .unwrap();

        let download = service
            .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                task_id: task_id.clone(),
                token: owner_token,
                artifact_key: String::new(),
            }))
            .await
            .unwrap()
            .into_inner();

        cleanup(&service.state.scheduler, &task_id, &owner).await;

        assert!(download.success, "{}", download.status_message);
        assert_eq!(download.filename, format!("{task_id}-output.txt"));
        assert_eq!(download.content_type, "text/plain; charset=utf-8");
        assert_eq!(download.data, expected_output.as_bytes());
    }

    #[tokio::test]
    async fn test_batch_runtime_heartbeat_authorizes_registered_worker_owner_only() {
        let lock = grpc_db_lock();
        let _guard = lock.lock().await;
        let (master_service, task_id, other_token, owner) = match test_service().await {
            Some(parts) => parts,
            None => return,
        };
        let node_service = GrpcNodeManagerService::new(master_service.state.clone());
        let batch_service = GrpcBatchRuntimeService::new(master_service.state.clone());
        let worker_id = format!("grpc-batch-heartbeat-owner-worker-{task_id}");
        let owner_token = token_for(&master_service.state.auth, &owner);
        register_report_worker(&node_service, &owner, &worker_id).await;

        let denied = batch_service
            .heartbeat(Request::new(HeartbeatRequest {
                benchmark_report: None,
                resource_observation: None,
                worker_id: worker_id.clone(),
                status: "BUSY".into(),
                available_memory_gb: 7,
                queue_capacity: 2,
                token: other_token,
            }))
            .await;
        let worker_after_denied = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap()
            .unwrap();

        let allowed = batch_service
            .heartbeat(Request::new(HeartbeatRequest {
                benchmark_report: None,
                resource_observation: None,
                worker_id: worker_id.clone(),
                status: "BUSY".into(),
                available_memory_gb: 7,
                queue_capacity: 2,
                token: owner_token,
            }))
            .await
            .unwrap()
            .into_inner();
        let worker_after_allowed = master_service
            .state
            .node_manager
            .get_worker(&worker_id)
            .await
            .unwrap()
            .unwrap();
        cleanup_report_worker(&master_service, &worker_id).await;
        cleanup(&master_service.state.scheduler, &task_id, &owner).await;

        assert!(matches!(denied, Err(status) if status.code() == tonic::Code::PermissionDenied));
        assert_eq!(
            worker_after_denied.status,
            hivemind_models::WorkerStatus::Active
        );
        assert!(allowed.success, "{}", allowed.status_message);
        assert_eq!(
            worker_after_allowed.status,
            hivemind_models::WorkerStatus::Busy
        );
    }

    async fn fake_worker_stop_server() -> Option<(SocketAddr, tokio::sync::mpsc::Receiver<String>)>
    {
        let addr = reserve_loopback_addr()?;
        let (stop_tx, stop_rx) = tokio::sync::mpsc::channel(1);
        let service = WorkerNodeServiceServer::new(FakeWorkerStopService { stop_tx });
        tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(service)
                .serve(addr)
                .await;
        });

        for _ in 0..30 {
            if hivemind_proto::worker_node_service_client::WorkerNodeServiceClient::connect(
                format!("http://{addr}"),
            )
            .await
            .is_ok()
            {
                return Some((addr, stop_rx));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }

    async fn register_report_worker(
        node_service: &GrpcNodeManagerService,
        owner: &str,
        worker_id: &str,
    ) {
        let registered = node_service
            .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                capability_report: None,
                benchmark_report: None,
                resource_observation: None,
                username: owner.to_string(),
                worker_id: worker_id.to_string(),
                ip: "10.77.99.10:50053".into(),
                resources: Some(ProtoResourceSpec {
                    cpu_cores: 4,
                    memory_mb: 16 * 1024,
                    gpu_count: 0,
                    gpu_name: String::new(),
                    vram_mb: 0,
                    cpu_score: 400,
                    gpu_score: 0,
                    storage_total_gb: 500,
                    storage_available_gb: 250,
                    score_suite: None,
                }),
                location: "local".into(),
                token: token_for(&node_service.state.auth, owner),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(registered.success, "{}", registered.status_message);
    }

    async fn cleanup_report_worker(master_service: &GrpcMasterNodeService, worker_id: &str) {
        sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
            .bind(worker_id)
            .execute(&master_service.state.scheduler.database().pool)
            .await
            .ok();
        sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
            .bind(worker_id)
            .execute(&master_service.state.scheduler.database().pool)
            .await
            .ok();
    }

    fn batch_complete_request(
        worker_id: &str,
        task_id: &str,
        token: String,
    ) -> CompleteBatchRequest {
        batch_complete_request_with_report(worker_id, task_id, token, "", "", None)
    }

    fn batch_complete_request_with_report(
        worker_id: &str,
        task_id: &str,
        token: String,
        stdout_artifact_ref: &str,
        stderr_artifact_ref: &str,
        metrics: Option<hivemind_proto::ExecutionMetrics>,
    ) -> CompleteBatchRequest {
        CompleteBatchRequest {
            worker_id: worker_id.to_string(),
            batch_id: "batch-auth-test".into(),
            tasks: vec![hivemind_proto::CompletedTask {
                task_id: task_id.to_string(),
                status: "COMPLETED".into(),
                stdout_artifact_ref: stdout_artifact_ref.to_string(),
                stderr_artifact_ref: stderr_artifact_ref.to_string(),
                result_artifact_refs: vec!["btih:batch-result".into()],
                metrics,
                retry_count: 0,
            }],
            token,
        }
    }

    fn reserve_loopback_addr() -> Option<SocketAddr> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        let addr = listener.local_addr().ok()?;
        drop(listener);
        Some(addr)
    }

    struct FakeWorkerStopService {
        stop_tx: tokio::sync::mpsc::Sender<String>,
    }

    #[tonic::async_trait]
    impl WorkerNodeService for FakeWorkerStopService {
        async fn execute_task(
            &self,
            _request: Request<ExecuteTaskRequest>,
        ) -> Result<Response<ExecuteTaskResponse>, Status> {
            Err(Status::unimplemented("fake worker does not execute tasks"))
        }

        async fn task_output_upload(
            &self,
            _request: Request<TaskOutputUploadRequest>,
        ) -> Result<Response<TaskOutputUploadResponse>, Status> {
            Err(Status::unimplemented("fake worker does not upload output"))
        }

        async fn task_result_upload(
            &self,
            _request: Request<TaskResultUploadRequest>,
        ) -> Result<Response<TaskResultUploadResponse>, Status> {
            Err(Status::unimplemented("fake worker does not upload results"))
        }

        async fn task_output(
            &self,
            _request: Request<TaskOutputRequest>,
        ) -> Result<Response<TaskOutputResponse>, Status> {
            Err(Status::unimplemented("fake worker has no output"))
        }

        async fn stop_task_execution(
            &self,
            request: Request<StopTaskExecutionRequest>,
        ) -> Result<Response<StopTaskExecutionResponse>, Status> {
            let task_id = request.into_inner().task_id;
            let _ = self.stop_tx.send(task_id).await;
            Ok(Response::new(StopTaskExecutionResponse {
                success: true,
                status_message: "Stop requested".into(),
            }))
        }

        async fn task_usage(
            &self,
            _request: Request<TaskUsageRequest>,
        ) -> Result<Response<TaskUsageResponse>, Status> {
            Err(Status::unimplemented("fake worker does not report usage"))
        }
    }

    fn token_for(auth: &AuthManager, username: &str) -> String {
        auth.jwt_service()
            .encode_claims(&Claims {
                sub: username.into(),
                user_id: uuid::Uuid::new_v4().to_string(),
                role: None,
                task_id: None,
                worker_id: None,
                exp: (Utc::now().timestamp() + 3600) as usize,
                iat: Utc::now().timestamp() as usize,
            })
            .unwrap()
    }

    async fn cleanup(scheduler: &TaskScheduler, task_id: &str, owner: &str) {
        let schema: Option<String> = sqlx::query_scalar("SELECT current_schema()")
            .fetch_optional(&scheduler.database().pool)
            .await
            .ok()
            .flatten();
        sqlx::query("DELETE FROM tasks WHERE task_id = $1")
            .bind(task_id)
            .execute(&scheduler.database().pool)
            .await
            .ok();
        sqlx::query("DELETE FROM users WHERE username = $1")
            .bind(owner)
            .execute(&scheduler.database().pool)
            .await
            .ok();
        if let Some(schema) = schema.filter(|name| name.starts_with("hm_test_")) {
            scheduler.database().pool.close().await;
            let config = HivemindConfig::for_test();
            if let Ok(admin_pool) = hivemind_database::postgres::create_pool(&config).await {
                let sql = format!("DROP SCHEMA IF EXISTS {schema} CASCADE");
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&admin_pool)
                    .await
                    .ok();
                admin_pool.close().await;
            }
        }
    }

    fn make_task(task_id: &str, owner: &str) -> Task {
        Task {
            id: uuid::Uuid::new_v4(),
            task_id: task_id.into(),
            owner: owner.into(),
            worker_id: None,
            worker_ip: None,
            status: TaskStatus::Pending,
            status_message: Some("queued".into()),
            output: Some("private log".into()),
            result_torrent: Some("private-result".into()),
            torrent_source: Some("input".into()),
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
            req_memory_gb: 1,
            req_gpu_memory_gb: 0,
            req_storage_gb: 1,
            host_count: 1,
            max_cpt: 10,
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
