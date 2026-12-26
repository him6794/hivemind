use anyhow::Result;
use axum::{
    extract::{rejection::QueryRejection, Query, State},
    http::{header, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use hivemind_client_runtime::{self as client_runtime, ClientRole};
use hivemind_config::{HivemindConfig, WorkerAdmissionMode};
use hivemind_models::observations::HardwareBenchmarkReport;
use hivemind_models::ResourceSpec;
use serde::{Deserialize, Serialize};
use std::time::Instant;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::ServeDir;

use crate::grpc_server::{GrpcWorkerNodeService, WorkerIdentityHandle};
use crate::nodepool_client::{
    self, capability_report_to_proto, login_to_nodepool, register_once_with_capability_report,
};
use crate::{ResourceSample, WorkerExecutor};
use client_runtime::web_auth_slot::{
    self as web_auth, CallbackDecision, WebAuthSlot, WebAuthStatus,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerProfile {
    pub worker_id: String,
    pub ip: String,
    pub location: String,
    pub cpu_cores: i32,
    pub memory_gb: i64,
    pub cpu_score: i32,
    pub gpu_score: i32,
    pub gpu_memory_gb: i64,
    pub gpu_count: i32,
    pub storage_total_gb: i64,
    pub storage_available_gb: i64,
    pub gpu_name: String,
}

impl WorkerProfile {
    pub fn from_resource_spec(
        worker_id: String,
        ip: String,
        location: String,
        spec: ResourceSpec,
    ) -> Self {
        Self {
            worker_id,
            ip,
            location,
            cpu_cores: spec.cpu_cores,
            memory_gb: spec.memory_mb / 1024,
            cpu_score: spec.cpu_score,
            gpu_score: spec.gpu_score,
            gpu_memory_gb: spec.vram_mb / 1024,
            gpu_count: spec.gpu_count,
            storage_total_gb: spec.storage_total_gb,
            storage_available_gb: spec.storage_available_gb,
            gpu_name: spec.gpu_name,
        }
    }

    fn to_resource_spec(&self) -> ResourceSpec {
        ResourceSpec {
            cpu_cores: self.cpu_cores,
            memory_mb: self.memory_gb * 1024,
            // The count comes from the local GPU inventory, not from whether a
            // score, VRAM figure, or name was reported: a present-but-unscored
            // GPU still counts, and a reported score never implies a card.
            gpu_count: self.gpu_count,
            gpu_name: self.gpu_name.clone(),
            vram_mb: self.gpu_memory_gb * 1024,
            cpu_score: self.cpu_score,
            gpu_score: self.gpu_score,
            storage_total_gb: self.storage_total_gb,
            storage_available_gb: self.storage_available_gb,
        }
    }
}

#[derive(Clone)]
pub struct ControlApiState {
    pub profile: WorkerProfile,
    pub worker_addr: std::sync::Arc<std::sync::Mutex<String>>,
    pub nodepool_addr: std::sync::Arc<std::sync::Mutex<String>>,
    pub config: HivemindConfig,
    pub executor: std::sync::Arc<WorkerExecutor>,
    pub worker_service: Option<std::sync::Arc<GrpcWorkerNodeService>>,
    pub worker_identity: WorkerIdentityHandle,
    pub registration_shutdown:
        std::sync::Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    pub session_shutdown:
        std::sync::Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    /// The Worker's single browser sign-in attempt and its outcome.
    pub web_auth: std::sync::Arc<std::sync::Mutex<web_auth::WebAuthSlot>>,
    /// The identity the latest successful registration used. Model status reports read it.
    pub registered_identity: SharedRegisteredIdentity,
}

/// The Nodepool token, Worker ID and account that the latest successful registration used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredIdentity {
    pub worker_id: String,
    pub owner: String,
    pub token: String,
}

/// Shared by the registration handler and the model status reporter.
pub type SharedRegisteredIdentity = std::sync::Arc<std::sync::Mutex<Option<RegisteredIdentity>>>;

/// The message a refused registration carries. The Worker UI shows its own translation of this exact text.
pub const WORKER_BOUND_TO_OTHER_ACCOUNT_MESSAGE: &str = "This Worker is already connected to another account. Restart the Worker before signing in with a different account.";

/// Records the identity that a Nodepool registration has just used.
pub fn remember_registered_identity(
    slot: &SharedRegisteredIdentity,
    owner: &str,
    worker_id: &str,
    token: &str,
) {
    let mut guard = slot.lock().unwrap_or_else(|err| err.into_inner());
    *guard = Some(RegisteredIdentity {
        worker_id: worker_id.to_string(),
        owner: owner.to_string(),
        token: token.to_string(),
    });
}

/// A Worker process keeps the identity of its first successful registration until it restarts, because the
/// registration and session loops keep running with that identity. A registration for another account, or for
/// another Worker ID, would leave those loops and the dashboard on different identities, so it is refused.
pub fn registration_switches_identity(
    current: Option<&RegisteredIdentity>,
    owner: &str,
    worker_id: &str,
) -> bool {
    current.is_some_and(|identity| {
        identity.worker_id != worker_id || (!identity.owner.is_empty() && identity.owner != owner)
    })
}

/// The Worker ID an enrollment registers. A Worker its account already connected, for example with a configured
/// WORKER_ID, keeps that ID: signing in to its console must not turn it into a second Worker.
fn enrolled_worker_id(
    current: Option<&RegisteredIdentity>,
    owner: &str,
    enrolled: Option<String>,
) -> Option<String> {
    match current {
        Some(identity) if identity.owner == owner => Some(identity.worker_id.clone()),
        _ => enrolled,
    }
}

/// Returns `(token, worker_id)` of the latest registration, or `None` before the first one.
pub fn registered_identity_snapshot(slot: &SharedRegisteredIdentity) -> Option<(String, String)> {
    slot.lock()
        .unwrap_or_else(|err| err.into_inner())
        .as_ref()
        .map(|identity| (identity.token.clone(), identity.worker_id.clone()))
}

impl ControlApiState {
    fn web_auth_slot(&self) -> std::sync::MutexGuard<'_, WebAuthSlot> {
        self.web_auth.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn set_worker_addr(&self, addr: impl Into<String>) {
        let mut guard = self
            .worker_addr
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *guard = addr.into();
    }

    fn worker_addr_snapshot(&self) -> String {
        self.worker_addr
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn nodepool_addr(&self) -> String {
        self.nodepool_addr
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn set_nodepool_addr(&self, endpoint: impl Into<String>) {
        let endpoint = endpoint.into();
        let mut guard = self
            .nodepool_addr
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *guard = endpoint;
    }

    fn set_worker_identity(&self, worker_id: &str) {
        let mut identity = self
            .worker_identity
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *identity = Some(worker_id.to_string());
    }

    fn current_worker_identity(&self) -> Option<String> {
        self.worker_identity
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn ensure_registration_loop(&self, username: &str, worker_id: &str, token: &str) {
        let mut guard = self
            .registration_shutdown
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if guard.is_some() {
            return;
        }
        let shutdown = nodepool_client::start_registration_loop(
            self.executor.clone(),
            nodepool_client::RegistrationLoopConfig {
                nodepool_addr: self.nodepool_addr.clone(),
                worker_id: worker_id.to_string(),
                username: username.to_string(),
                worker_addr: self.worker_addr.clone(),
                worker_grpc_addr: self.config.server.worker_grpc_addr.clone(),
                location: self.profile.location.clone(),
                token: nodepool_client::LoopToken::registered(
                    self.registered_identity.clone(),
                    worker_id,
                    token,
                ),
                interval: std::time::Duration::from_secs(10),
                require_external_overlay: client_runtime::external_overlay_required(
                    &self.config,
                    ClientRole::Worker,
                ),
            },
        );
        *guard = Some(shutdown);
    }

    fn ensure_session_loop(&self, username: &str, worker_id: &str, token: &str) {
        let client_instance_id = match client_runtime::client_instance_id(ClientRole::Worker) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("Worker session identity is unavailable: {error}");
                return;
            }
        };
        let mut guard = self
            .session_shutdown
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        // A loop started at process startup is not in this slot, so the slot alone
        // cannot tell that the Worker is already connected. Count loops per Worker.
        if guard.as_ref().is_some_and(|shutdown| !shutdown.is_closed())
            || nodepool_client::has_live_session_loop(worker_id)
        {
            return;
        }
        let Some(worker_service) = self.worker_service.clone() else {
            tracing::warn!("Worker session service is unavailable");
            return;
        };
        tracing::info!(
            worker_id = %worker_id,
            "Starting Worker outbound session loop"
        );
        let shutdown = nodepool_client::start_session_loop(
            self.executor.clone(),
            nodepool_client::SessionLoopConfig {
                nodepool_addr: self.nodepool_addr.clone(),
                worker_id: worker_id.to_string(),
                username: username.to_string(),
                client_instance_id,
                token: nodepool_client::LoopToken::registered(
                    self.registered_identity.clone(),
                    worker_id,
                    token,
                ),
                interval: std::time::Duration::from_secs(10),
                service: worker_service,
                require_external_overlay: client_runtime::external_overlay_required(
                    &self.config,
                    ClientRole::Worker,
                ),
            },
        );
        *guard = Some(shutdown);
    }
}

#[derive(Debug, Clone, Serialize)]
struct WorkerInfoResponse {
    success: bool,
    profile: WorkerProfile,
}

#[derive(Debug, Clone, Serialize)]
struct WorkerDashboardHost {
    cpu_cores: Option<i32>,
    cpu_usage_percent: Option<f64>,
    memory_total_gb: Option<i32>,
    memory_available_gb: Option<i32>,
    memory_usage_percent: Option<f64>,
    gpu_count: Option<i32>,
    gpu_utilization_percent: Option<f64>,
    vram_total_mb: Option<i64>,
    vram_available_mb: Option<i64>,
    storage_total_gb: Option<i64>,
    storage_available_gb: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
struct WorkerDashboardAssignment {
    task_id: String,
    submitter: String,
    status: String,
    max_cpt: i64,
    reported_usage_cpt: Option<i64>,
    usage_basis: String,
    usage_updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct WorkerDashboardResponse {
    success: bool,
    worker_id: String,
    sampled_at: String,
    stale: bool,
    host: WorkerDashboardHost,
    assignments: Vec<WorkerDashboardAssignment>,
    settled_provider_credits_cpt: i64,
    currency: String,
}

#[derive(Debug, Deserialize)]
struct BenchmarkRerunBody {
    #[serde(default)]
    component: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct BenchmarkRerunResponse {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    started: bool,
}

#[derive(Debug, Clone, Serialize)]
struct BenchmarkStatusResponse {
    success: bool,
    busy: bool,
    threads: u32,
    /// Score derived from the raw CPU samples by the frozen suite formula.
    /// `None` while the CPU suite is not a fresh, ready measurement (never run,
    /// stale, or failed) — an unmeasured CPU is not a zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_score: Option<i32>,
    /// One entry per GPU in `report.gpus`, in the same order: the score derived
    /// from that GPU's samples, or `None` when that GPU has no ready
    /// measurement. Index-aligned with `report.gpus`.
    gpu_scores: Vec<Option<i32>>,
    report: HardwareBenchmarkReport,
}

#[derive(Debug, Deserialize)]
struct LoginBody {
    username: String,
    password: String,
}

#[derive(Debug, Serialize)]
struct LoginResponse {
    success: bool,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegisterWorkerBody {
    username: Option<String>,
    worker_id: Option<String>,
    /// Optional callback address. Workers that deliver results only through
    /// the outbound session may omit it; legacy direct callers keep sending
    /// a reachable host:port.
    ip: Option<String>,
    cpu_cores: i32,
    memory_gb: i64,
    cpu_score: i32,
    gpu_score: Option<i32>,
    gpu_memory_gb: Option<i64>,
    gpu_name: Option<String>,
    storage_total_gb: Option<i64>,
    storage_available_gb: Option<i64>,
    location: Option<String>,
}

#[derive(Debug, Serialize)]
struct VpnBootstrapResponse {
    success: bool,
    state: String,
    endpoint: Option<String>,
    overlay_ip: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Serialize)]
struct StatusResponse {
    success: bool,
    status_message: String,
}

pub fn router(profile: WorkerProfile) -> Router {
    let config = HivemindConfig::default();
    router_with_allowed_origins(
        ControlApiState {
            profile: profile.clone(),
            worker_addr: std::sync::Arc::new(std::sync::Mutex::new(profile.ip.clone())),
            nodepool_addr: std::sync::Arc::new(std::sync::Mutex::new(
                client_runtime::resolve_nodepool_grpc_endpoint(&config),
            )),
            config: config.clone(),
            executor: std::sync::Arc::new(WorkerExecutor::new(config.clone())),
            worker_service: None,
            worker_identity: std::sync::Arc::new(std::sync::Mutex::new(Some(
                profile.worker_id.clone(),
            ))),
            registration_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            session_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            web_auth: std::sync::Arc::new(std::sync::Mutex::new(WebAuthSlot::default())),
            registered_identity: Default::default(),
        },
        &config.server.worker_control_cors_allowed_origins,
    )
}

pub fn router_with_allowed_origins(state: ControlApiState, allowed_origins: &[String]) -> Router {
    router_with_ui_dir(state, allowed_origins, None)
}

// Backward-compatible helper used by older call sites/tests that only pass a profile.
pub fn router_with_profile_and_allowed_origins(
    profile: WorkerProfile,
    allowed_origins: &[String],
) -> Router {
    let config = HivemindConfig::default();
    router_with_allowed_origins(
        ControlApiState {
            profile: profile.clone(),
            worker_addr: std::sync::Arc::new(std::sync::Mutex::new(profile.ip.clone())),
            nodepool_addr: std::sync::Arc::new(std::sync::Mutex::new(
                client_runtime::resolve_nodepool_grpc_endpoint(&config),
            )),
            config: config.clone(),
            executor: std::sync::Arc::new(WorkerExecutor::new(config.clone())),
            worker_service: None,
            worker_identity: std::sync::Arc::new(std::sync::Mutex::new(Some(
                profile.worker_id.clone(),
            ))),
            registration_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            session_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            web_auth: std::sync::Arc::new(std::sync::Mutex::new(WebAuthSlot::default())),
            registered_identity: Default::default(),
        },
        allowed_origins,
    )
}

pub fn router_with_ui_dir(
    state: ControlApiState,
    allowed_origins: &[String],
    ui_dir: Option<&str>,
) -> Router {
    let cors = build_cors_layer(allowed_origins);

    let app = Router::new()
        .route("/api/worker-info", get(worker_info))
        .route("/api/worker-dashboard", get(worker_dashboard))
        .route("/api/benchmark", get(benchmark_status))
        .route("/api/benchmark/rerun", post(benchmark_rerun))
        .route("/api/sharing", get(sharing_status).post(update_sharing))
        .route(
            "/api/resource-settings",
            get(resource_settings_status).post(update_resource_settings),
        )
        .route("/api/vpn/bootstrap", post(bootstrap_vpn))
        .route("/api/vpn/status", get(vpn_status))
        .route("/api/login", post(login))
        .route("/api/register-worker", post(register_worker))
        .route("/api/auth/start", post(web_auth_start))
        .route("/api/auth/callback", get(web_auth_callback))
        .route("/api/auth/status", get(web_auth_status))
        .with_state(state)
        .layer(cors);
    match ui_dir.filter(|dir| std::path::Path::new(dir).is_dir()) {
        Some(dir) => {
            app.fallback_service(ServeDir::new(dir).append_index_html_on_directories(true))
        }
        None => app,
    }
}

fn build_cors_layer(allowed_origins: &[String]) -> CorsLayer {
    let origins = allowed_origins
        .iter()
        .filter_map(|origin| origin.parse::<HeaderValue>().ok())
        .collect::<Vec<_>>();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
}

pub async fn serve(addr: &str, profile: WorkerProfile) -> Result<()> {
    let config = HivemindConfig::default();
    serve_with_allowed_origins(
        addr,
        ControlApiState {
            profile: profile.clone(),
            worker_addr: std::sync::Arc::new(std::sync::Mutex::new(profile.ip.clone())),
            nodepool_addr: std::sync::Arc::new(std::sync::Mutex::new(
                client_runtime::resolve_nodepool_grpc_endpoint(&config),
            )),
            config: config.clone(),
            executor: std::sync::Arc::new(WorkerExecutor::new(config.clone())),
            worker_service: None,
            worker_identity: std::sync::Arc::new(std::sync::Mutex::new(Some(
                profile.worker_id.clone(),
            ))),
            registration_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            session_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            web_auth: std::sync::Arc::new(std::sync::Mutex::new(WebAuthSlot::default())),
            registered_identity: Default::default(),
        },
        &config.server.worker_control_cors_allowed_origins,
        Some(&config.server.worker_ui_dir),
    )
    .await
}

pub async fn serve_with_allowed_origins(
    addr: &str,
    state: ControlApiState,
    allowed_origins: &[String],
    ui_dir: Option<&str>,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let listen_addr = listener.local_addr()?;
    let ui_available = ui_dir
        .map(|dir| std::path::Path::new(dir).join("index.html").is_file())
        .unwrap_or(false);
    tokio::spawn(async move {
        client_runtime::open_worker_ui_when_ready(listen_addr, ui_available).await;
    });
    axum::serve(listener, router_with_ui_dir(state, allowed_origins, ui_dir)).await?;
    Ok(())
}

async fn worker_info(
    State(state): State<ControlApiState>,
) -> std::result::Result<Json<WorkerInfoResponse>, (StatusCode, Json<StatusResponse>)> {
    let mut profile = state.profile.clone();
    if let Some(worker_id) = state.current_worker_identity() {
        profile.worker_id = worker_id;
    }
    if let Some(session) = client_runtime::current_vpn_session(ClientRole::Worker).await {
        if let Some(ip) = session.overlay_ip.as_deref() {
            profile.ip = worker_info_overlay_addr(
                &profile.ip,
                &state.config.server.worker_grpc_addr,
                ip,
            )
            .map_err(|error| {
                tracing::warn!(error = %error, "Worker VPN callback address is unavailable");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(StatusResponse {
                        success: false,
                        status_message: "Worker VPN callback address is unavailable".into(),
                    }),
                )
            })?;
        }
    }
    state.set_worker_addr(profile.ip.clone());
    Ok(Json(WorkerInfoResponse {
        success: true,
        profile,
    }))
}

const RESOURCE_SAMPLE_STALE_AFTER: chrono::Duration = chrono::Duration::seconds(30);

type SharingResponse =
    std::result::Result<Json<crate::sharing::SharingStatus>, (StatusCode, Json<StatusResponse>)>;

async fn authorize_sharing(
    state: &ControlApiState,
    headers: &axum::http::HeaderMap,
) -> std::result::Result<(), (StatusCode, Json<StatusResponse>)> {
    let error = |status, message: &str| {
        (
            status,
            Json(StatusResponse {
                success: false,
                status_message: message.into(),
            }),
        )
    };
    let token = bearer_token(headers)
        .ok_or_else(|| error(StatusCode::UNAUTHORIZED, "Bearer token is required"))?;
    let worker_id = state.current_worker_identity().ok_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Worker is not registered with Nodepool",
        )
    })?;
    match nodepool_client::verify_worker_ownership(&state.nodepool_addr(), &token, &worker_id).await
    {
        nodepool_client::OwnershipCheck::Owned => Ok(()),
        nodepool_client::OwnershipCheck::Unauthorized => Err(error(
            StatusCode::UNAUTHORIZED,
            "Bearer token was rejected by Nodepool",
        )),
        nodepool_client::OwnershipCheck::NotOwned => Err(error(
            StatusCode::FORBIDDEN,
            "Worker is not owned by the authenticated account",
        )),
        nodepool_client::OwnershipCheck::Unavailable => Err(error(
            StatusCode::BAD_GATEWAY,
            "Nodepool ownership verification is unavailable",
        )),
    }
}

async fn sharing_status(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
) -> SharingResponse {
    authorize_sharing(&state, &headers).await?;
    Ok(Json(state.executor.sharing_status()))
}

async fn update_sharing(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
    Json(settings): Json<hivemind_config::WorkerSharingConfig>,
) -> SharingResponse {
    authorize_sharing(&state, &headers).await?;
    settings.validate().map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(StatusResponse {
                success: false,
                status_message: error.to_string(),
            }),
        )
    })?;
    state
        .executor
        .sharing
        .configure(settings)
        .map_err(|error| {
            tracing::warn!(error = %error, "Worker sharing settings could not be saved");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(StatusResponse {
                    success: false,
                    status_message: "Worker sharing settings could not be saved".into(),
                }),
            )
        })?;
    Ok(Json(state.executor.sharing_status()))
}

type ResourceSettingsResponse = std::result::Result<
    Json<crate::resource_settings::ResourceSettingsView>,
    (StatusCode, Json<StatusResponse>),
>;

async fn resource_settings_status(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
) -> ResourceSettingsResponse {
    authorize_sharing(&state, &headers).await?;
    Ok(Json(state.executor.resource_settings_view()))
}

async fn update_resource_settings(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
    Json(settings): Json<crate::resource_settings::ResourceSettings>,
) -> ResourceSettingsResponse {
    use crate::resource_settings::ResourceSettingsError;
    authorize_sharing(&state, &headers).await?;
    state
        .executor
        .apply_resource_settings(settings)
        .await
        .map_err(|error| {
            let (status, message) = match &error {
                ResourceSettingsError::Invalid(_) => (StatusCode::BAD_REQUEST, error.to_string()),
                ResourceSettingsError::Save(_) => {
                    tracing::warn!(error = %error, "Worker resource settings could not be saved");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Worker resource settings could not be saved".to_owned(),
                    )
                }
                ResourceSettingsError::Models(_) => {
                    tracing::warn!(error = %error, "hosted models could not be changed");
                    (StatusCode::SERVICE_UNAVAILABLE, error.to_string())
                }
            };
            (
                status,
                Json(StatusResponse {
                    success: false,
                    status_message: message,
                }),
            )
        })?;
    Ok(Json(state.executor.resource_settings_view()))
}

async fn worker_dashboard(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
) -> std::result::Result<Json<WorkerDashboardResponse>, (StatusCode, Json<StatusResponse>)> {
    let token = bearer_token(&headers).ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(StatusResponse {
                success: false,
                status_message: "Bearer token is required".into(),
            }),
        )
    })?;
    let worker_id = state.current_worker_identity().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(StatusResponse {
                success: false,
                status_message: "Worker is not registered with Nodepool".into(),
            }),
        )
    })?;
    let sample = state.executor.latest_resource_sample().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(StatusResponse {
                success: false,
                status_message: "Worker resource sample is not yet available".into(),
            }),
        )
    })?;
    let sampled_at = sample.sampled_at;
    let stale = resource_sample_is_stale(sampled_at, chrono::Utc::now());

    let (assignments, earnings) = nodepool_client::get_provider_worker_dashboard_once(
        &state.nodepool_addr(),
        &token,
        &worker_id,
    )
    .await
    .map_err(|error| {
        tracing::warn!(worker_id = %worker_id, error = %error, "Worker dashboard Nodepool request failed");
        let status = nodepool_dashboard_http_status(&error);
        (
            status,
            Json(StatusResponse {
                success: false,
                status_message: match status {
                    StatusCode::UNAUTHORIZED => "Bearer token was rejected by Nodepool",
                    StatusCode::FORBIDDEN => "Worker is not owned by the authenticated account",
                    _ => "Nodepool dashboard data is unavailable",
                }
                .into(),
            }),
        )
    })?;

    if !assignments.success || assignments.worker_id != worker_id {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(StatusResponse {
                success: false,
                status_message: "Nodepool returned an invalid Worker assignment response".into(),
            }),
        ));
    }
    if !earnings.success {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(StatusResponse {
                success: false,
                status_message: "Nodepool provider earnings data is unavailable".into(),
            }),
        ));
    }

    Ok(Json(WorkerDashboardResponse {
        success: true,
        worker_id,
        sampled_at: sampled_at.to_rfc3339(),
        stale,
        host: worker_dashboard_host(&sample),
        assignments: assignments
            .assignments
            .into_iter()
            .map(|assignment| WorkerDashboardAssignment {
                task_id: assignment.task_id,
                submitter: assignment.submitter,
                status: assignment.status,
                max_cpt: assignment.max_cpt,
                reported_usage_cpt: assignment.reported_usage_cpt,
                usage_basis: assignment.usage_basis,
                usage_updated_at: assignment.usage_updated_at,
            })
            .collect(),
        settled_provider_credits_cpt: earnings.total_earned_cpt,
        currency: earnings.currency,
    }))
}

fn resource_sample_is_stale(
    sampled_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    sampled_at > now || now.signed_duration_since(sampled_at) > RESOURCE_SAMPLE_STALE_AFTER
}

/// Read the last measured hardware benchmark report. This is local, cached
/// state: when Nodepool is reachable the token must be one Nodepool issued
/// and the worker must belong to the presenting account (the same ownership
/// proof the rerun endpoint enforces), so a bare bearer string on another
/// account cannot read this worker; when Nodepool is unreachable the read
/// fails open so the most recent measurement stays visible offline.
async fn benchmark_status(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
) -> std::result::Result<Json<BenchmarkStatusResponse>, (StatusCode, Json<StatusResponse>)> {
    let token = bearer_token(&headers).ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            Json(StatusResponse {
                success: false,
                status_message: "Bearer token is required".into(),
            }),
        )
    })?;
    let worker_id = state.current_worker_identity().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(StatusResponse {
                success: false,
                status_message: "Worker is not registered with Nodepool".into(),
            }),
        )
    })?;
    // Ownership is enforced against Nodepool when it is reachable. An
    // Unavailable Nodepool fails open (the report is local, cached state and
    // stays readable offline); a token Nodepool rejects, or one that does not
    // own this worker, fails closed exactly as the rerun endpoint does.
    match nodepool_client::verify_worker_ownership(&state.nodepool_addr(), &token, &worker_id).await
    {
        nodepool_client::OwnershipCheck::Owned | nodepool_client::OwnershipCheck::Unavailable => {}
        nodepool_client::OwnershipCheck::Unauthorized => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(StatusResponse {
                    success: false,
                    status_message: "Bearer token was rejected by Nodepool".into(),
                }),
            ))
        }
        nodepool_client::OwnershipCheck::NotOwned => {
            return Err((
                StatusCode::FORBIDDEN,
                Json(StatusResponse {
                    success: false,
                    status_message: "Worker is not owned by the authenticated account".into(),
                }),
            ))
        }
    }

    let coordinator = &state.executor.benchmark;
    let report = coordinator.snapshot();
    // Derive the suite scores server-side from the raw samples so the UI
    // never re-implements the frozen formula. An unmeasured (not-run / stale /
    // failed) component yields `None`, not a fabricated zero.
    let cpu_score = report.cpu.score(false).ok().flatten();
    let gpu_scores = report
        .gpus
        .iter()
        .map(|gpu| gpu.measurement.score(true).ok().flatten())
        .collect();
    Ok(Json(BenchmarkStatusResponse {
        success: true,
        busy: coordinator.busy(),
        threads: coordinator.threads(),
        cpu_score,
        gpu_scores,
        report,
    }))
}

/// Trigger an authenticated benchmark rerun. Triggering a CPU/GPU workload is a
/// privileged local action, so beyond the bearer + identity gate the request
/// is verified against Nodepool before any work starts: the token must be one
/// Nodepool issued, and the worker must belong to the account that presented
/// it. A bare bearer string or a permissive CORS origin is not enough.
async fn benchmark_rerun(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<BenchmarkRerunBody>,
) -> (StatusCode, Json<BenchmarkRerunResponse>) {
    let token = match bearer_token(&headers) {
        Some(token) => token,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(BenchmarkRerunResponse {
                    success: false,
                    message: Some("Bearer token is required".into()),
                    started: false,
                }),
            )
        }
    };
    let worker_id = match state.current_worker_identity() {
        Some(worker_id) => worker_id,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(BenchmarkRerunResponse {
                    success: false,
                    message: Some("Worker is not registered with Nodepool".into()),
                    started: false,
                }),
            )
        }
    };

    // Validate the selector before spending a Nodepool round trip on it: a
    // malformed component is a client error and should fail fast, regardless of
    // whether Nodepool is reachable.
    let component = body
        .component
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "all".to_string());
    if !matches!(component.as_str(), "all" | "cpu" | "gpu") {
        return (
            StatusCode::BAD_REQUEST,
            Json(BenchmarkRerunResponse {
                success: false,
                message: Some("component must be one of: all, cpu, gpu".into()),
                started: false,
            }),
        );
    }

    match nodepool_client::verify_worker_ownership(&state.nodepool_addr(), &token, &worker_id).await
    {
        nodepool_client::OwnershipCheck::Owned => {}
        nodepool_client::OwnershipCheck::Unauthorized => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(BenchmarkRerunResponse {
                    success: false,
                    message: Some("Bearer token was rejected by Nodepool".into()),
                    started: false,
                }),
            )
        }
        nodepool_client::OwnershipCheck::NotOwned => {
            return (
                StatusCode::FORBIDDEN,
                Json(BenchmarkRerunResponse {
                    success: false,
                    message: Some("Worker is not owned by the authenticated account".into()),
                    started: false,
                }),
            )
        }
        nodepool_client::OwnershipCheck::Unavailable => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(BenchmarkRerunResponse {
                    success: false,
                    message: Some("Nodepool is unavailable; rerun deferred".into()),
                    started: false,
                }),
            )
        }
    }

    match state.executor.benchmark.start(&component) {
        Ok(started) => (
            StatusCode::ACCEPTED,
            Json(BenchmarkRerunResponse {
                success: true,
                // A false `started` means a run is already in flight; the
                // request was coalesced rather than rejected.
                message: (!started)
                    .then_some("Benchmark already running; request coalesced".into()),
                started,
            }),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(BenchmarkRerunResponse {
                success: false,
                message: Some(format!("Benchmark rerun failed to start: {error}")),
                started: false,
            }),
        ),
    }
}

fn worker_dashboard_host(sample: &ResourceSample) -> WorkerDashboardHost {
    let resources = &sample.resources;
    let has_gpu = resources.gpu_count > 0;
    let vram_total = resources
        .gpu_infos
        .iter()
        .map(|gpu| gpu.vram_total_mb.max(0))
        .sum::<i64>();
    let vram_available = resources
        .gpu_infos
        .iter()
        .map(|gpu| gpu.vram_available_mb.max(0))
        .sum::<i64>();
    let memory_supported = resources.memory_supported
        && resources.total_memory_gb > 0
        && resources.available_memory_gb >= 0
        && resources.available_memory_gb <= resources.total_memory_gb
        && resources.memory_usage_percent.is_finite()
        && (0.0..=100.0).contains(&resources.memory_usage_percent);
    let storage_supported = resources.storage_supported
        && resources.storage_total_gb > 0
        && resources.storage_available_gb >= 0
        && resources.storage_available_gb <= resources.storage_total_gb;

    WorkerDashboardHost {
        cpu_cores: (resources.cpu_cores > 0).then_some(resources.cpu_cores),
        cpu_usage_percent: (resources.cpu_usage_supported
            && resources.cpu_usage_percent.is_finite()
            && (0.0..=100.0).contains(&resources.cpu_usage_percent))
        .then_some(resources.cpu_usage_percent),
        memory_total_gb: memory_supported.then_some(resources.total_memory_gb),
        memory_available_gb: memory_supported.then_some(resources.available_memory_gb),
        memory_usage_percent: memory_supported.then_some(resources.memory_usage_percent),
        gpu_count: resources
            .gpu_inventory_supported
            .then_some(resources.gpu_count),
        gpu_utilization_percent: (resources.gpu_utilization_supported && has_gpu).then(|| {
            resources
                .gpu_infos
                .iter()
                .map(|gpu| gpu.gpu_utilization_percent)
                .fold(0.0_f64, f64::max)
        }),
        vram_total_mb: (resources.vram_total_supported && has_gpu && vram_total > 0)
            .then_some(vram_total),
        vram_available_mb: (resources.vram_available_supported
            && has_gpu
            && vram_total > 0
            && vram_available <= vram_total)
            .then_some(vram_available),
        storage_total_gb: storage_supported.then_some(resources.storage_total_gb),
        storage_available_gb: storage_supported.then_some(resources.storage_available_gb),
    }
}

fn nodepool_dashboard_http_status(error: &anyhow::Error) -> StatusCode {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<tonic::Status>())
        .find_map(|status| match status.code() {
            tonic::Code::Unauthenticated => Some(StatusCode::UNAUTHORIZED),
            tonic::Code::PermissionDenied => Some(StatusCode::FORBIDDEN),
            _ => None,
        })
        .unwrap_or(StatusCode::BAD_GATEWAY)
}

fn worker_info_overlay_addr(
    profile_ip: &str,
    worker_grpc_addr: &str,
    overlay_ip: &str,
) -> Result<String> {
    nodepool_client::forwarded_overlay_advertise_addr(worker_grpc_addr, profile_ip, overlay_ip)
}

async fn bootstrap_vpn(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
) -> (StatusCode, Json<VpnBootstrapResponse>) {
    let Some(token) = bearer_token(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(vpn_bootstrap_response(
                &state.config,
                ClientRole::Worker,
                client_runtime::current_vpn_status(ClientRole::Worker),
                Some("missing bearer token".into()),
            )),
        );
    };

    match client_runtime::ensure_user_vpn_for_token(&state.config, ClientRole::Worker, &token).await
    {
        Ok(Some(endpoint)) => {
            state.set_nodepool_addr(endpoint);
            let status = client_runtime::current_vpn_status(ClientRole::Worker);
            let http_status =
                vpn_bootstrap_http_status_for(&state.config, ClientRole::Worker, &status);
            (
                http_status,
                Json(vpn_bootstrap_response(
                    &state.config,
                    ClientRole::Worker,
                    status,
                    None,
                )),
            )
        }
        Ok(None) => {
            let status = client_runtime::current_vpn_status(ClientRole::Worker);
            let http_status =
                vpn_bootstrap_http_status_for(&state.config, ClientRole::Worker, &status);
            (
                http_status,
                Json(vpn_bootstrap_response(
                    &state.config,
                    ClientRole::Worker,
                    status,
                    None,
                )),
            )
        }
        Err(err) => {
            tracing::warn!("Worker VPN bootstrap failed: {err}");
            let status = client_runtime::current_vpn_status(ClientRole::Worker);
            let http_status =
                vpn_bootstrap_http_status_for(&state.config, ClientRole::Worker, &status);
            (
                http_status,
                Json(vpn_bootstrap_response(
                    &state.config,
                    ClientRole::Worker,
                    status,
                    Some("VPN/Nodepool bootstrap failed".into()),
                )),
            )
        }
    }
}

async fn vpn_status(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
) -> (StatusCode, Json<VpnBootstrapResponse>) {
    if bearer_token(&headers).is_none() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(vpn_bootstrap_response(
                &state.config,
                ClientRole::Worker,
                client_runtime::current_vpn_status(ClientRole::Worker),
                Some("missing bearer token".into()),
            )),
        );
    }
    let status = client_runtime::current_vpn_status(ClientRole::Worker);
    let http_status = vpn_bootstrap_http_status_for(&state.config, ClientRole::Worker, &status);
    (
        http_status,
        Json(vpn_bootstrap_response(
            &state.config,
            ClientRole::Worker,
            status,
            None,
        )),
    )
}

fn vpn_bootstrap_response(
    config: &HivemindConfig,
    role: ClientRole,
    status: client_runtime::VpnBootstrapStatus,
    fallback_message: Option<String>,
) -> VpnBootstrapResponse {
    let success = client_runtime::vpn_bootstrap_status_success(config, role, &status);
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
    role: ClientRole,
    status: &client_runtime::VpnBootstrapStatus,
) -> StatusCode {
    if client_runtime::vpn_bootstrap_status_success(config, role, status) {
        StatusCode::OK
    } else {
        vpn_bootstrap_http_status(status.state)
    }
}

fn vpn_bootstrap_http_status(state: client_runtime::VpnBootstrapState) -> StatusCode {
    match state {
        client_runtime::VpnBootstrapState::ReauthenticationRequired => StatusCode::UNAUTHORIZED,
        client_runtime::VpnBootstrapState::RetryableFailure => StatusCode::BAD_GATEWAY,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

const WEB_AUTH_SUCCESS_TEXT: &str = "授權完成。可以回到 Worker 視窗，並關閉此頁面。";
const WEB_AUTH_NOT_FOUND_MESSAGE: &str =
    "This sign-in link is invalid or was already used. Return to the Worker window and start again.";

#[derive(Serialize)]
struct WebAuthStartResponse {
    success: bool,
    message: String,
    authorize_url: String,
    /// Sent back as the bearer token of `/api/auth/status`.
    status_key: String,
}

#[derive(Serialize)]
struct WebAuthErrorResponse {
    success: bool,
    message: String,
    /// A stable code the Worker UI can act on. Omitted for errors the UI only shows as text.
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
}

/// Tells the Worker UI that this Worker is not connected to the website, so it can say so
/// instead of asking the user to open the Worker app, which is already open.
const WEBSITE_SIGN_IN_DISABLED_CODE: &str = "website_sign_in_disabled";

#[derive(Serialize)]
struct WebAuthStatusResponse {
    success: bool,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl WebAuthStatusResponse {
    fn new(state: &'static str) -> Self {
        Self {
            success: true,
            state,
            username: None,
            token: None,
            message: None,
        }
    }
}

#[derive(Deserialize)]
struct WebAuthCallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Starts a browser sign-in and returns the website page the user opens.
async fn web_auth_start(State(state): State<ControlApiState>) -> Response {
    let Some(website_base) = client_runtime::website_api_base(&state.config, ClientRole::Worker)
    else {
        return web_auth_disabled_response();
    };
    let Some(port) = web_auth::control_callback_port(&state.config.server.worker_control_http_addr)
    else {
        return web_auth_json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The Worker control port is not valid for website sign-in.",
        );
    };
    let attempt_state = client_runtime::web_auth_random_token(24);
    let code_verifier = client_runtime::web_auth_random_token(32);
    let code_challenge = client_runtime::web_auth_code_challenge(&code_verifier);
    let authorize_url = web_auth::authorize_url(
        &website_base,
        web_auth::AUTHORIZE_WORKER_PAGE,
        &web_auth::loopback_redirect_uri(port),
        &attempt_state,
        &code_challenge,
    );
    let status_key = {
        let mut slot = state.web_auth_slot();
        slot.begin(Instant::now(), attempt_state, code_verifier);
        slot.status_key().to_owned()
    };
    Json(WebAuthStartResponse {
        success: true,
        message: "Continue the sign-in in your browser.".into(),
        authorize_url,
        status_key,
    })
    .into_response()
}

/// Receives the browser redirect from the website. The response is HTML because
/// the browser navigates here directly.
async fn web_auth_callback(
    State(state): State<ControlApiState>,
    query: Result<Query<WebAuthCallbackQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return web_auth_html(StatusCode::BAD_REQUEST, WEB_AUTH_NOT_FOUND_MESSAGE);
    };
    let decision = state.web_auth_slot().accept_callback(
        Instant::now(),
        query.state.as_deref().unwrap_or_default(),
        query.code.as_deref(),
        query.error.is_some(),
    );
    let exchange = match decision {
        CallbackDecision::NoMatch => {
            return web_auth_html(StatusCode::BAD_REQUEST, WEB_AUTH_NOT_FOUND_MESSAGE);
        }
        CallbackDecision::Failed { message } => {
            return web_auth_html(StatusCode::BAD_REQUEST, message);
        }
        CallbackDecision::Exchange(exchange) => exchange,
    };
    // The lock is released before the network exchange starts.
    let authorization = match client_runtime::website_api_base(&state.config, ClientRole::Worker) {
        Some(base) => match client_runtime::website_exchange_worker_code(
            &base,
            &exchange.code,
            &exchange.code_verifier,
        )
        .await
        {
            Ok(authorization) => Some(authorization),
            Err(err) => {
                tracing::warn!("Worker browser sign-in code exchange failed: {err}");
                None
            }
        },
        None => None,
    };
    let succeeded = authorization.is_some();
    let applied = state
        .web_auth_slot()
        .finish_exchange(exchange.attempt_id, authorization);
    match (applied, succeeded) {
        (false, _) => web_auth_html(StatusCode::BAD_REQUEST, WEB_AUTH_NOT_FOUND_MESSAGE),
        (true, true) => web_auth_html(StatusCode::OK, WEB_AUTH_SUCCESS_TEXT),
        (true, false) => web_auth_html(StatusCode::BAD_GATEWAY, web_auth::WEB_AUTH_FAILED_MESSAGE),
    }
}

/// Reports the sign-in state to the Worker UI. An authorized token is returned
/// once; the next read reports the slot as idle.
///
/// Only the page that started the sign-in has the key. Anyone else sees an idle slot.
async fn web_auth_status(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
) -> Json<WebAuthStatusResponse> {
    let key = bearer_token(&headers).unwrap_or_default();
    let status = state.web_auth_slot().poll_status(Instant::now(), &key);
    Json(match status {
        WebAuthStatus::Idle => WebAuthStatusResponse::new("idle"),
        WebAuthStatus::Pending => WebAuthStatusResponse::new("pending"),
        WebAuthStatus::Authorized { token, username } => WebAuthStatusResponse {
            username: Some(username),
            token: Some(token),
            ..WebAuthStatusResponse::new("authorized")
        },
        WebAuthStatus::Failed { message } => WebAuthStatusResponse {
            message: Some(message),
            ..WebAuthStatusResponse::new("failed")
        },
    })
}

fn web_auth_json_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(WebAuthErrorResponse {
            success: false,
            message: message.to_owned(),
            code: None,
        }),
    )
        .into_response()
}

fn web_auth_disabled_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(WebAuthErrorResponse {
            success: false,
            message: "Website sign-in is disabled.".to_owned(),
            code: Some(WEBSITE_SIGN_IN_DISABLED_CODE),
        }),
    )
        .into_response()
}

fn web_auth_html(status: StatusCode, message: &str) -> Response {
    let body = web_auth::callback_page_html("Hivemind Worker", message);
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
        ],
        body,
    )
        .into_response()
}

async fn login(
    State(state): State<ControlApiState>,
    Json(body): Json<LoginBody>,
) -> (StatusCode, Json<LoginResponse>) {
    let require_external_overlay =
        client_runtime::external_overlay_required(&state.config, ClientRole::Worker);
    // Strict mode reaches Nodepool only through the enrolled overlay.
    let vpn_state = client_runtime::current_vpn_status(ClientRole::Worker).state;
    if require_external_overlay && vpn_state != client_runtime::VpnBootstrapState::Ready {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(LoginResponse {
                success: false,
                message: "External overlay enrollment is required before Worker login".into(),
                token: None,
            }),
        );
    }

    // The password is checked with Nodepool only; the website never receives it.
    let nodepool_addr = state.nodepool_addr();
    let token = match login_to_nodepool(&nodepool_addr, &body.username, &body.password).await {
        Ok(token) => token,
        Err(err) => {
            let message = err.to_string();
            let status = if message.contains("invalid credentials")
                || message.contains("nodepool login failed")
            {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::BAD_GATEWAY
            };
            return (
                status,
                Json(LoginResponse {
                    success: false,
                    message,
                    token: None,
                }),
            );
        }
    };

    // The issued token enrolls the VPN, as registration does. A reachable Nodepool needs none.
    match client_runtime::ensure_user_vpn_for_token(&state.config, ClientRole::Worker, &token).await
    {
        Ok(Some(endpoint)) => state.set_nodepool_addr(endpoint),
        Ok(None) if require_external_overlay => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(LoginResponse {
                    success: false,
                    message: "External overlay enrollment was lost after Worker login".into(),
                    token: None,
                }),
            );
        }
        Ok(None) => {}
        Err(err) if require_external_overlay => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(LoginResponse {
                    success: false,
                    message: format!("VPN/nodepool bootstrap failed after login: {err}"),
                    token: None,
                }),
            );
        }
        Err(err) => {
            tracing::warn!("Worker VPN bootstrap after login failed: {}", err);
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

async fn register_worker(
    State(state): State<ControlApiState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<RegisterWorkerBody>,
) -> (StatusCode, Json<StatusResponse>) {
    let token = bearer_token(&headers).unwrap_or_default();
    let require_external_overlay =
        client_runtime::external_overlay_required(&state.config, ClientRole::Worker);
    if token.is_empty() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(StatusResponse {
                success: false,
                status_message: "missing bearer token".into(),
            }),
        );
    }

    match client_runtime::ensure_user_vpn_for_token(&state.config, ClientRole::Worker, &token).await
    {
        Ok(Some(endpoint)) => state.set_nodepool_addr(endpoint),
        Ok(None) if require_external_overlay => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(StatusResponse {
                    success: false,
                    status_message:
                        "External overlay enrollment is required before Worker registration".into(),
                }),
            );
        }
        Ok(None) => {}
        Err(err) => {
            let vpn_status = client_runtime::current_vpn_status(ClientRole::Worker);
            tracing::warn!(
                "Worker registration VPN readiness gate failed (state={}): {}",
                vpn_status.state.as_str(),
                err
            );
            return (
                vpn_bootstrap_http_status(vpn_status.state),
                Json(StatusResponse {
                    success: false,
                    status_message: vpn_status
                        .message
                        .unwrap_or_else(|| "VPN/Nodepool bootstrap failed".into()),
                }),
            );
        }
    }

    let mut server_enrollment = None;
    if state.config.general_compute.admission_mode == WorkerAdmissionMode::PublicDynamic {
        match client_runtime::ensure_client_enrollment(&state.config, ClientRole::Worker, &token)
            .await
        {
            Ok(enrollment) => server_enrollment = Some(enrollment),
            // A deployment without a reachable Website API (private/local mode
            // sets HIVEMIND_DISABLE_WEBSITE_VPN=1) still supports direct
            // owner registration against the Nodepool. Only fall through when
            // website-api is disabled; real enrollment failures stay fatal so
            // public onboarding keeps failing closed.
            Err(error)
                if !require_external_overlay
                    && error.to_string().contains("enrollment is disabled") =>
            {
                tracing::info!(
                    "website-api enrollment disabled; registering directly with Nodepool as {}",
                    body.username.as_deref().unwrap_or_default()
                );
            }
            Err(error) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(StatusResponse {
                        success: false,
                        status_message: format!("automatic Worker enrollment failed: {error}"),
                    }),
                )
            }
        }
    }

    // Nodepool dials this address for model inference, so every registration needs one. A request that
    // names none uses the address this Worker already advertises.
    let requested_ip = body
        .ip
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            fallback_registration_addr(
                state.config.server.worker_advertise_addr.as_deref(),
                &state.worker_addr_snapshot(),
            )
        });
    let Some(requested_ip) = requested_ip else {
        return (
            StatusCode::BAD_REQUEST,
            Json(StatusResponse {
                success: false,
                status_message: "ip is required: set WORKER_ADVERTISE_ADDR to the address Nodepool can reach this Worker on".into(),
            }),
        );
    };
    let endpoint = match effective_worker_advertise_addr(&state, &requested_ip).await {
        Ok(endpoint) => endpoint,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(StatusResponse {
                    success: false,
                    status_message: err.to_string(),
                }),
            )
        }
    };

    let owner = if let Some(enrollment) = server_enrollment.as_ref() {
        enrollment.owner.clone()
    } else {
        body.username
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_default()
            .to_string()
    };
    if owner.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(StatusResponse {
                success: false,
                status_message: "username is required".into(),
            }),
        );
    }

    let current_identity = state
        .registered_identity
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    let worker_id = if let Some(enrollment) = server_enrollment.as_ref() {
        match enrolled_worker_id(
            current_identity.as_ref(),
            &owner,
            enrollment.worker_id.clone(),
        ) {
            Some(worker_id) => worker_id,
            None => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(StatusResponse {
                        success: false,
                        status_message: "automatic enrollment did not return a worker identity"
                            .into(),
                    }),
                )
            }
        }
    } else {
        let machine_identity = state
            .current_worker_identity()
            .unwrap_or_else(|| state.profile.worker_id.clone());
        registration_worker_id(body.worker_id.as_deref(), &machine_identity)
    };
    if !is_safe_worker_id(&worker_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(StatusResponse {
                success: false,
                status_message: "Invalid worker_id".into(),
            }),
        );
    }

    // Refused before Nodepool is called, so a refused account never gets a Worker row.
    if registration_switches_identity(current_identity.as_ref(), &owner, &worker_id) {
        return (
            StatusCode::CONFLICT,
            Json(StatusResponse {
                success: false,
                status_message: WORKER_BOUND_TO_OTHER_ACCOUNT_MESSAGE.into(),
            }),
        );
    }

    if body.cpu_cores < 0
        || body.memory_gb < 0
        || body.cpu_score < 0
        || body.gpu_score.unwrap_or(0) < 0
        || body.gpu_memory_gb.unwrap_or(0) < 0
        || body.storage_total_gb.unwrap_or(0) < 0
        || body.storage_available_gb.unwrap_or(0) < 0
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(StatusResponse {
                success: false,
                status_message: "capacity values must be non-negative".into(),
            }),
        );
    }
    let storage_total = body
        .storage_total_gb
        .unwrap_or(state.profile.storage_total_gb);
    let storage_available = body
        .storage_available_gb
        .unwrap_or(state.profile.storage_available_gb);
    if storage_available > storage_total {
        return (
            StatusCode::BAD_REQUEST,
            Json(StatusResponse {
                success: false,
                status_message: "storage_available_gb cannot exceed storage_total_gb".into(),
            }),
        );
    }

    let profile = WorkerProfile {
        worker_id: worker_id.to_string(),
        // The callback address Nodepool dials for model inference.
        ip: endpoint,
        location: body
            .location
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&state.profile.location)
            .to_string(),
        cpu_cores: body.cpu_cores,
        memory_gb: body.memory_gb,
        cpu_score: body.cpu_score,
        gpu_score: body.gpu_score.unwrap_or(0),
        gpu_memory_gb: body.gpu_memory_gb.unwrap_or(0),
        // The card count cannot come from the registration body: the UI reports
        // a score and a name, but only the local OS enumeration knows how many
        // discrete GPUs are present. Reuse the startup inventory reading rather
        // than re-probing hardware inside this handler.
        gpu_count: state.profile.gpu_count,
        storage_total_gb: storage_total,
        storage_available_gb: storage_available,
        gpu_name: body
            .gpu_name
            .unwrap_or_else(|| state.profile.gpu_name.clone()),
    };

    let capability_report =
        match capability_report_to_proto(&state.executor.dynamic_capability_report()) {
            Ok(report) => Some(report),
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(StatusResponse {
                        success: false,
                        status_message: error.to_string(),
                    }),
                );
            }
        };
    let benchmark_report = crate::nodepool_client::benchmark_report_to_proto(
        &profile.worker_id,
        &state.executor.benchmark.snapshot(),
    );
    let resource_observation = crate::nodepool_client::resource_observation_to_proto(
        &profile.worker_id,
        state.executor.resource_observation().as_ref(),
    );
    match register_once_with_capability_report(
        &state.nodepool_addr(),
        &profile.worker_id,
        &owner,
        &profile.ip,
        profile.to_resource_spec(),
        &profile.location,
        &token,
        capability_report,
        benchmark_report,
        resource_observation,
    )
    .await
    {
        Ok(()) => {
            state.set_worker_identity(&profile.worker_id);
            remember_registered_identity(
                &state.registered_identity,
                &owner,
                &profile.worker_id,
                &token,
            );
            if !profile.ip.is_empty() {
                state.set_worker_addr(profile.ip.clone());
            }
            // UI-authenticated workers do not start the pre-provisioned
            // registration loop during process startup. Start it after the
            // first successful registration so the node remains online and
            // the dispatcher can continue seeing it after 30 seconds.
            state.ensure_registration_loop(&owner, &profile.worker_id, &token);
            state.ensure_session_loop(&owner, &profile.worker_id, &token);
            (
                StatusCode::OK,
                Json(StatusResponse {
                    success: true,
                    status_message: "OK".into(),
                }),
            )
        }
        Err(err) => {
            // An expired or rejected Nodepool token must surface as 401 so
            // the browser UI logs the user out instead of showing a raw
            // gRPC status behind a generic bad gateway.
            let status = if nodepool_client::is_nodepool_authentication_error(&err) {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::BAD_GATEWAY
            };
            (
                status,
                Json(StatusResponse {
                    success: false,
                    status_message: err.to_string(),
                }),
            )
        }
    }
}

/// The address a registration uses when its request names none: the configured advertise address, else the
/// address this Worker already uses. `None` when neither is set.
fn fallback_registration_addr(configured: Option<&str>, current: &str) -> Option<String> {
    [configured.unwrap_or_default(), current]
        .into_iter()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

async fn effective_worker_advertise_addr(
    state: &ControlApiState,
    requested: &str,
) -> Result<String> {
    let requested = requested.trim();
    if requested.is_empty() {
        anyhow::bail!("ip is required");
    }

    let require_external_overlay =
        client_runtime::external_overlay_required(&state.config, ClientRole::Worker);
    if require_external_overlay {
        let session = client_runtime::current_vpn_session(ClientRole::Worker)
            .await
            .ok_or_else(|| anyhow::anyhow!("authenticated overlay session is not ready"))?;
        if session.transport != client_runtime::VpnTransport::Tailscale {
            anyhow::bail!("strict external overlay requires the embedded libtailscale transport");
        }
        let overlay_ip = session
            .overlay_ip
            .as_deref()
            .map(str::trim)
            .filter(|ip| !ip.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("authenticated overlay session has no assigned overlay address")
            })?;
        let port_source = state
            .config
            .server
            .worker_advertise_addr
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(requested);
        return nodepool_client::forwarded_overlay_advertise_addr(
            &state.config.server.worker_grpc_addr,
            port_source,
            overlay_ip,
        );
    }

    if let Some(configured) = state
        .config
        .server
        .worker_advertise_addr
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return nodepool_client::validate_advertise_addr(configured);
    }

    let Some(overlay_ip) = client_runtime::current_vpn_session(ClientRole::Worker)
        .await
        .and_then(|session| session.overlay_ip.clone())
    else {
        return Ok(requested.to_string());
    };

    let port = requested
        .rsplit_once(':')
        .map(|(_, port)| port.trim_matches(']'))
        .filter(|port| !port.is_empty())
        .ok_or_else(|| anyhow::anyhow!("worker endpoint must include a port"))?;
    let host = if overlay_ip.contains(':') && !overlay_ip.starts_with('[') {
        format!("[{overlay_ip}]")
    } else {
        overlay_ip
    };
    nodepool_client::validate_advertise_addr(&format!("{host}:{port}"))
}

fn bearer_token(headers: &axum::http::HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn is_safe_worker_id(worker_id: &str) -> bool {
    let worker_id = worker_id.trim();
    !worker_id.is_empty()
        && worker_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !worker_id.contains("..")
}

/// The worker_id a registration uses: the id the caller sent, else this Worker's machine identity
/// (the id its profile reports and the UI sends). Never the owner's account name: Nodepool keys
/// `worker_nodes` by worker_id alone, so an account's second machine would overwrite the first.
fn registration_worker_id(requested: Option<&str>, machine_identity: &str) -> String {
    requested
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(machine_identity)
        .to_string()
}

#[cfg(test)]
mod tests {
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use hivemind_client_runtime::web_auth_slot::WebAuthSlot;
    use hivemind_config::HivemindConfig;
    use hivemind_models::ResourceSpec;
    use serde_json::Value;
    use std::fs;
    use tempfile::tempdir;
    use tower::ServiceExt;

    fn sample_profile() -> super::WorkerProfile {
        super::WorkerProfile {
            worker_id: "worker-1".into(),
            ip: "127.0.0.1:50053".into(),
            location: "local".into(),
            cpu_cores: 1,
            memory_gb: 1,
            cpu_score: 1,
            gpu_score: 0,
            gpu_memory_gb: 0,
            gpu_count: 0,
            storage_total_gb: 1,
            storage_available_gb: 1,
            gpu_name: String::new(),
        }
    }

    fn sample_state() -> super::ControlApiState {
        super::ControlApiState {
            profile: sample_profile(),
            worker_addr: std::sync::Arc::new(std::sync::Mutex::new("127.0.0.1:50053".into())),
            nodepool_addr: std::sync::Arc::new(std::sync::Mutex::new("127.0.0.1:1".into())),
            config: HivemindConfig::default(),
            executor: std::sync::Arc::new(super::WorkerExecutor::new(HivemindConfig::default())),
            worker_service: None,
            worker_identity: std::sync::Arc::new(std::sync::Mutex::new(Some("worker-1".into()))),
            registration_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            session_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            web_auth: std::sync::Arc::new(std::sync::Mutex::new(WebAuthSlot::default())),
            registered_identity: Default::default(),
        }
    }

    #[tokio::test]
    async fn web_auth_start_returns_authorize_url_and_marks_attempt_pending() {
        let mut state = sample_state();
        state.config.server.worker_control_http_addr = "0.0.0.0:19081".into();
        let slot = state.web_auth.clone();
        let app = super::router_with_allowed_origins(state, &[]);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/start")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["success"], true);
        let url = body["authorize_url"].as_str().unwrap();
        // The callback host is always 127.0.0.1, even when the control API binds 0.0.0.0.
        assert!(url.contains(
            "/authorize-worker?redirect_uri=http%3A%2F%2F127.0.0.1%3A19081%2Fapi%2Fauth%2Fcallback&state="
        ));
        assert!(url.contains("&code_challenge="));
        let status = {
            let mut slot = slot.lock().unwrap();
            let key = slot.status_key().to_owned();
            slot.poll_status(std::time::Instant::now(), &key)
        };
        assert_eq!(status, super::WebAuthStatus::Pending);
    }

    #[tokio::test]
    async fn web_auth_start_rejects_an_unusable_control_port() {
        let mut state = sample_state();
        state.config.server.worker_control_http_addr = "not-a-port".into();
        let app = super::router_with_allowed_origins(state, &[]);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/start")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn web_auth_disabled_answer_carries_the_code_the_ui_reads() {
        let response = super::web_auth_disabled_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["success"], false);
        assert_eq!(body["message"], "Website sign-in is disabled.");
        assert_eq!(body["code"], "website_sign_in_disabled");
    }

    #[tokio::test]
    async fn web_auth_callback_with_unknown_state_returns_html_and_keeps_attempt() {
        let state = sample_state();
        let slot = state.web_auth.clone();
        slot.lock().unwrap().begin(
            std::time::Instant::now(),
            "expected-state".into(),
            "verifier-value".into(),
        );
        let app = super::router_with_allowed_origins(state, &[]);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/auth/callback?code=code-secret&state=forged-state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let headers = response.headers();
        assert_eq!(
            headers[axum::http::header::CONTENT_TYPE].to_str().unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            headers[axum::http::header::CACHE_CONTROL].to_str().unwrap(),
            "no-store"
        );
        assert_eq!(
            headers[axum::http::header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap(),
            "default-src 'none'"
        );
        let body = String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("<html"));
        for secret in [
            "code-secret",
            "forged-state",
            "expected-state",
            "verifier-value",
        ] {
            assert!(!body.contains(secret));
        }
        let status = {
            let mut slot = slot.lock().unwrap();
            let key = slot.status_key().to_owned();
            slot.poll_status(std::time::Instant::now(), &key)
        };
        assert_eq!(status, super::WebAuthStatus::Pending);
    }

    #[tokio::test]
    async fn web_auth_status_hands_over_the_authorized_token_once() {
        let state = sample_state();
        let slot = state.web_auth.clone();
        {
            let mut guard = slot.lock().unwrap();
            guard.begin(
                std::time::Instant::now(),
                "expected-state".into(),
                "verifier-value".into(),
            );
            assert!(guard.finish_exchange(
                1,
                Some(hivemind_client_runtime::WebAuthorization {
                    token: "account-token-value".into(),
                    username: "alice".into(),
                }),
            ));
        }
        let key = format!("Bearer {}", slot.lock().unwrap().status_key());
        let app = super::router_with_allowed_origins(state, &[]);
        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/auth/status")
                    .header(axum::http::header::AUTHORIZATION, &key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let first: Value =
            serde_json::from_slice(&to_bytes(first.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(first["state"], "authorized");
        assert_eq!(first["token"], "account-token-value");
        assert_eq!(first["username"], "alice");

        let second = app
            .oneshot(
                Request::builder()
                    .uri("/api/auth/status")
                    .header(axum::http::header::AUTHORIZATION, &key)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let second: Value =
            serde_json::from_slice(&to_bytes(second.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(second["state"], "idle");
        assert!(second.get("token").is_none());
    }

    #[tokio::test]
    async fn worker_dashboard_requires_bearer_auth_and_registered_identity() {
        let state = sample_state();
        let app = super::router_with_allowed_origins(state, &[]);
        let missing_bearer = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/worker-dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_bearer.status(), StatusCode::UNAUTHORIZED);

        let mut state = sample_state();
        state.worker_identity = std::sync::Arc::new(std::sync::Mutex::new(None));
        let app = super::router_with_allowed_origins(state, &[]);
        let unregistered = app
            .oneshot(
                Request::builder()
                    .uri("/api/worker-dashboard")
                    .header(axum::http::header::AUTHORIZATION, "Bearer account-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unregistered.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn worker_dashboard_does_not_probe_resources_when_cache_is_empty() {
        let state = sample_state();
        let executor = state.executor.clone();
        let app = super::router_with_allowed_origins(state, &[]);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/worker-dashboard")
                    .header(axum::http::header::AUTHORIZATION, "Bearer account-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(executor.latest_resource_sample().is_none());
    }

    #[test]
    fn dashboard_keeps_individually_unsupported_gpu_metrics_unknown() {
        let sample = super::ResourceSample {
            resources: crate::SystemResources {
                cpu_cores: 8,
                total_memory_gb: 16,
                available_memory_gb: 4,
                cpu_usage_percent: 25.0,
                cpu_usage_supported: false,
                memory_usage_percent: 75.0,
                memory_supported: false,
                gpu_count: 1,
                gpu_infos: vec![crate::GpuInfo {
                    index: 0,
                    name: "NVIDIA Example".into(),
                    vram_total_mb: 0,
                    vram_used_mb: 0,
                    vram_available_mb: 0,
                    gpu_utilization_percent: 0.0,
                    temperature_c: None,
                }],
                gpu_inventory_supported: true,
                gpu_utilization_supported: false,
                vram_total_supported: false,
                vram_available_supported: false,
                storage_supported: false,
                storage_total_gb: 0,
                storage_available_gb: 0,
            },
            sampled_at: chrono::Utc::now(),
        };

        let host = super::worker_dashboard_host(&sample);
        assert_eq!(host.cpu_usage_percent, None);
        assert_eq!(host.memory_total_gb, None);
        assert_eq!(host.memory_available_gb, None);
        assert_eq!(host.memory_usage_percent, None);
        assert_eq!(host.gpu_count, Some(1));
        assert_eq!(host.gpu_utilization_percent, None);
        assert_eq!(host.vram_total_mb, None);
        assert_eq!(host.vram_available_mb, None);
    }

    #[test]
    fn dashboard_marks_unsupported_telemetry_unknown_and_samples_stale() {
        let now = chrono::Utc::now();
        let sample = super::ResourceSample {
            resources: crate::SystemResources {
                cpu_cores: 8,
                total_memory_gb: 16,
                available_memory_gb: 4,
                cpu_usage_percent: 25.0,
                cpu_usage_supported: true,
                memory_usage_percent: 75.0,
                memory_supported: true,
                gpu_count: 0,
                gpu_infos: Vec::new(),
                gpu_inventory_supported: false,
                gpu_utilization_supported: false,
                vram_total_supported: false,
                vram_available_supported: false,
                storage_supported: false,
                storage_total_gb: 0,
                storage_available_gb: 0,
            },
            sampled_at: now - chrono::Duration::seconds(31),
        };

        let host = super::worker_dashboard_host(&sample);
        assert_eq!(host.cpu_cores, Some(8));
        assert_eq!(host.cpu_usage_percent, Some(25.0));
        assert_eq!(host.memory_total_gb, Some(16));
        assert_eq!(host.memory_available_gb, Some(4));
        assert_eq!(host.memory_usage_percent, Some(75.0));
        assert_eq!(host.gpu_count, None);
        assert_eq!(host.gpu_utilization_percent, None);
        assert_eq!(host.vram_total_mb, None);
        assert_eq!(host.vram_available_mb, None);
        assert_eq!(host.storage_total_gb, None);
        assert_eq!(host.storage_available_gb, None);
        assert!(super::resource_sample_is_stale(sample.sampled_at, now));
        assert!(!super::resource_sample_is_stale(
            now - chrono::Duration::seconds(30),
            now
        ));
        assert!(!super::resource_sample_is_stale(
            now - chrono::Duration::seconds(10),
            now
        ));
        assert!(super::resource_sample_is_stale(
            now + chrono::Duration::seconds(1),
            now
        ));

        let response = super::WorkerDashboardResponse {
            success: true,
            worker_id: "worker-1".into(),
            sampled_at: sample.sampled_at.to_rfc3339(),
            stale: true,
            host,
            assignments: vec![super::WorkerDashboardAssignment {
                task_id: "task-1".into(),
                submitter: "alice".into(),
                status: "active".into(),
                max_cpt: 100,
                reported_usage_cpt: Some(7),
                usage_basis: "worker_reported_managed_usage".into(),
                usage_updated_at: Some(now.to_rfc3339()),
            }],
            settled_provider_credits_cpt: 0,
            currency: "CPT".into(),
        };
        let json = serde_json::to_value(response).unwrap();
        assert!(json["host"]["gpu_count"].is_null());
        assert!(json["host"]["storage_total_gb"].is_null());
        assert_eq!(json["assignments"][0]["reported_usage_cpt"], 7);
        assert_eq!(
            json["assignments"][0]["usage_basis"],
            "worker_reported_managed_usage"
        );
        assert!(json["assignments"][0].get("task_source").is_none());
        assert!(json["assignments"][0].get("result").is_none());
        assert!(json["assignments"][0].get("logs").is_none());
    }

    #[tokio::test]
    async fn worker_ui_fallback_serves_index_without_shadowing_api() {
        let directory = tempdir().unwrap();
        fs::write(directory.path().join("index.html"), "worker-ui").unwrap();
        let app = super::router_with_ui_dir(
            sample_state(),
            &["http://localhost:3000".into()],
            directory.path().to_str(),
        );

        let response = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"worker-ui");
    }

    #[test]
    fn worker_profile_converts_resource_spec_to_worker_ui_shape() {
        let spec = ResourceSpec {
            cpu_cores: 12,
            memory_mb: 32 * 1024,
            gpu_count: 1,
            gpu_name: "RTX 4090".into(),
            vram_mb: 24 * 1024,
            cpu_score: 1200,
            gpu_score: 2400,
            storage_total_gb: 2000,
            storage_available_gb: 1500,
        };

        let profile = super::WorkerProfile::from_resource_spec(
            "worker-1".to_string(),
            "127.0.0.1:50053".to_string(),
            "local".to_string(),
            spec,
        );

        assert_eq!(profile.worker_id, "worker-1");
        assert_eq!(profile.ip, "127.0.0.1:50053");
        assert_eq!(profile.location, "local");
        assert_eq!(profile.cpu_cores, 12);
        assert_eq!(profile.memory_gb, 32);
        assert_eq!(profile.gpu_memory_gb, 24);
        assert_eq!(profile.cpu_score, 1200);
        assert_eq!(profile.gpu_score, 2400);
        assert_eq!(profile.gpu_count, 1);
        assert_eq!(profile.gpu_name, "RTX 4090");
        assert_eq!(profile.storage_total_gb, 2000);
        assert_eq!(profile.storage_available_gb, 1500);
    }

    #[test]
    fn worker_profile_carries_inventory_gpu_count_independent_of_score() {
        // A discrete GPU that is present but not yet scored must still report
        // a card count of one; the count comes from the inventory, not from a
        // nonzero score, so this case is the one the old heuristic got wrong.
        let spec = ResourceSpec {
            cpu_cores: 8,
            memory_mb: 16 * 1024,
            gpu_count: 1,
            gpu_name: String::new(),
            vram_mb: 0,
            cpu_score: 400,
            gpu_score: 0,
            storage_total_gb: 256,
            storage_available_gb: 128,
        };
        let profile = super::WorkerProfile::from_resource_spec(
            "worker-1".into(),
            "127.0.0.1:50053".into(),
            "local".into(),
            spec,
        );
        assert_eq!(profile.gpu_count, 1);
        let registered = profile.to_resource_spec();
        assert_eq!(registered.gpu_count, 1);

        // And a machine with no GPU reports zero even when a name or score is
        // carried for another reason — no card is implied by reported fields.
        let no_gpu = ResourceSpec {
            cpu_cores: 8,
            memory_mb: 16 * 1024,
            gpu_count: 0,
            gpu_name: "NVIDIA RTX 4090".into(),
            vram_mb: 24 * 1024,
            cpu_score: 400,
            gpu_score: 2400,
            storage_total_gb: 256,
            storage_available_gb: 128,
        };
        let profile = super::WorkerProfile::from_resource_spec(
            "worker-2".into(),
            "127.0.0.1:50053".into(),
            "local".into(),
            no_gpu,
        );
        assert_eq!(profile.to_resource_spec().gpu_count, 0);
    }

    #[tokio::test]
    async fn sharing_settings_require_login_and_verified_ownership() {
        for method in ["GET", "POST"] {
            let app = super::router_with_allowed_origins(sample_state(), &[]);
            let response = app
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/api/sharing")
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            r#"{"mode":"idle","idle_seconds":300,"cpu_percent_threshold":20.0}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let app = super::router_with_allowed_origins(sample_state(), &[]);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/sharing")
                    .header(axum::http::header::AUTHORIZATION, "Bearer arbitrary-string")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn benchmark_status_requires_bearer_and_registered_identity() {
        let app = super::router_with_allowed_origins(sample_state(), &[]);
        let missing_bearer = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/benchmark")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_bearer.status(), StatusCode::UNAUTHORIZED);

        let mut state = sample_state();
        state.worker_identity = std::sync::Arc::new(std::sync::Mutex::new(None));
        let app = super::router_with_allowed_origins(state, &[]);
        let unregistered = app
            .oneshot(
                Request::builder()
                    .uri("/api/benchmark")
                    .header(axum::http::header::AUTHORIZATION, "Bearer account-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unregistered.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn sharing_settings_validate_ownership_and_apply_mode_without_stopping_work() {
        for (owner, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some("another-worker"), StatusCode::FORBIDDEN),
            (Some("worker-1"), StatusCode::OK),
        ] {
            let addr = ownership_master_node(owner.map(|id| {
                hivemind_proto::GetProviderWorkerAssignmentsResponse {
                    success: true,
                    status_message: "OK".into(),
                    worker_id: id.into(),
                    assignments: vec![],
                }
            }))
            .await
            .expect("test Nodepool starts");
            let state = sample_state();
            state.set_nodepool_addr(addr.to_string());
            let executor = state.executor.clone();
            let app = super::router_with_allowed_origins(state, &[]);
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/sharing")
                        .header(axum::http::header::AUTHORIZATION, "Bearer account-token")
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            r#"{"mode":"idle","idle_seconds":86400,"cpu_percent_threshold":10.0}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            assert_eq!(
                executor.sharing_status().settings.mode == hivemind_config::WorkerSharingMode::Idle,
                expected == StatusCode::OK
            );
            if expected == StatusCode::OK {
                let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let value: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(value["settings"]["idle_seconds"], 86400);
                let invalid = app
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/api/sharing")
                            .header(axum::http::header::AUTHORIZATION, "Bearer account-token")
                            .header(axum::http::header::CONTENT_TYPE, "application/json")
                            .body(Body::from(r#"{"mode":"always","idle_seconds":0}"#))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
                assert_eq!(
                    executor.sharing_status().settings.mode,
                    hivemind_config::WorkerSharingMode::Idle
                );
            }
        }
    }

    #[tokio::test]
    async fn benchmark_status_returns_the_cached_report_shape() {
        let app = super::router_with_allowed_origins(sample_state(), &[]);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/benchmark")
                    .header(axum::http::header::AUTHORIZATION, "Bearer account-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["success"], true);
        assert!(json["busy"].is_boolean());
        assert!(json["threads"].is_number());
        // A freshly-started coordinator reports a not-yet-run measurement rather
        // than inventing a zero score: the report is present, the derived score
        // fields are absent, and there are no GPUs to score.
        let cpu = &json["report"]["cpu"];
        assert_eq!(cpu["state"], "not-run");
        assert!(cpu.get("score").is_none() || cpu["score"].is_null());
        assert!(json.get("cpu_score").is_none());
        assert_eq!(json["gpu_scores"], Value::Array(vec![]));
    }

    #[tokio::test]
    async fn benchmark_rerun_requires_bearer_and_defers_when_nodepool_is_unreachable() {
        // sample_state points the nodepool at 127.0.0.1:50051 with nothing
        // listening, so the ownership gate fails closed and the rerun is
        // deferred rather than started — a bare bearer token is not enough.
        let app = super::router_with_allowed_origins(sample_state(), &[]);
        let missing_bearer = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/benchmark/rerun")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"component":"cpu"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_bearer.status(), StatusCode::UNAUTHORIZED);

        let deferred = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/benchmark/rerun")
                    .header(axum::http::header::AUTHORIZATION, "Bearer account-token")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"component":"cpu"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deferred.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(deferred.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["success"], false);
        assert_eq!(json["started"], false);
    }

    #[tokio::test]
    async fn benchmark_rerun_rejects_an_unknown_component_before_touching_nodepool() {
        // The selector is validated before the ownership round trip, so an
        // unknown component is a bad request even when Nodepool is unreachable.
        let app = super::router_with_allowed_origins(sample_state(), &[]);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/benchmark/rerun")
                    .header(axum::http::header::AUTHORIZATION, "Bearer account-token")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"component":"disk"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["success"], false);
        assert_eq!(json["started"], false);
    }

    #[test]
    fn worker_info_advertises_forwarded_overlay_callback_after_join() {
        assert_eq!(
            super::worker_info_overlay_addr("", "0.0.0.0:15054", "100.64.0.16").unwrap(),
            "100.64.0.16:15054"
        );
        assert_eq!(
            super::worker_info_overlay_addr("0.0.0.0:15054", "0.0.0.0:15054", "100.64.0.16")
                .unwrap(),
            "100.64.0.16:15054"
        );
        assert!(
            super::worker_info_overlay_addr("0.0.0.0:50053", "0.0.0.0:15054", "100.64.0.16")
                .is_err()
        );
        assert_eq!(
            super::worker_info_overlay_addr("", "[::]:15055", "fd7a:115c:a1e0::1").unwrap(),
            "[fd7a:115c:a1e0::1]:15055"
        );
        assert!(super::worker_info_overlay_addr("", "127.0.0.1:18080", "not-an-ip").is_err());
    }

    #[tokio::test]
    async fn worker_info_route_returns_success_and_profile_json() {
        let spec = ResourceSpec {
            cpu_cores: 8,
            memory_mb: 16 * 1024,
            gpu_count: 0,
            gpu_name: String::new(),
            vram_mb: 0,
            cpu_score: 800,
            gpu_score: 0,
            storage_total_gb: 512,
            storage_available_gb: 256,
        };
        let profile = super::WorkerProfile::from_resource_spec(
            "worker-1".into(),
            "127.0.0.1:50053".into(),
            "local".into(),
            spec,
        );
        let app = super::router(profile);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/worker-info")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["success"], true);
        assert_eq!(json["profile"]["worker_id"], "worker-1");
        assert_eq!(json["profile"]["ip"], "127.0.0.1:50053");
        assert_eq!(json["profile"]["location"], "local");
        assert_eq!(json["profile"]["cpu_cores"], 8);
        assert_eq!(json["profile"]["memory_gb"], 16);
        assert_eq!(json["profile"]["gpu_memory_gb"], 0);
        assert_eq!(json["profile"]["storage_available_gb"], 256);
    }

    #[tokio::test]
    async fn worker_info_cors_allows_only_configured_origins_without_wildcard() {
        let app = super::router_with_allowed_origins(
            sample_state(),
            &["http://localhost:5174".to_string()],
        );

        let allowed = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/worker-info")
                    .header(axum::http::header::ORIGIN, "http://localhost:5174")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            allowed
                .headers()
                .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&"http://localhost:5174".parse().unwrap())
        );

        let rejected = app
            .oneshot(
                Request::builder()
                    .uri("/api/worker-info")
                    .header(axum::http::header::ORIGIN, "http://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(rejected
            .headers()
            .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
    }

    #[tokio::test]
    async fn vpn_routes_require_bearer_and_return_no_secret_fields() {
        let app = super::router_with_allowed_origins(sample_state(), &[]);
        for (method, path) in [("POST", "/api/vpn/bootstrap"), ("GET", "/api/vpn/status")] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let json: Value = serde_json::from_slice(&body).unwrap();
            assert!(json.get("auth_key").is_none());
            assert!(!json.to_string().contains("tskey-auth"));
            assert!(!json.to_string().contains("HEADSCALE_API_KEY"));
        }
    }
    #[tokio::test]
    async fn register_worker_requires_bearer_token() {
        let app = super::router_with_allowed_origins(sample_state(), &[]);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/register-worker")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"username":"alice","ip":"127.0.0.1:50053","cpu_cores":1,"memory_gb":1,"cpu_score":1}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn registration_without_an_address_uses_the_configured_then_current_address() {
        assert_eq!(
            super::fallback_registration_addr(Some(" 172.16.100.148:18253 "), "10.0.0.2:18253")
                .as_deref(),
            Some("172.16.100.148:18253")
        );
        assert_eq!(
            super::fallback_registration_addr(Some("  "), "10.0.0.2:18253").as_deref(),
            Some("10.0.0.2:18253")
        );
        assert_eq!(super::fallback_registration_addr(None, ""), None);
    }

    #[test]
    fn registration_without_a_worker_id_uses_the_machine_identity() {
        assert_eq!(
            super::registration_worker_id(None, "DESKTOP-A"),
            "DESKTOP-A"
        );
        assert_eq!(
            super::registration_worker_id(Some("  "), "DESKTOP-A"),
            "DESKTOP-A"
        );
        assert_eq!(
            super::registration_worker_id(Some(" custom-1 "), "DESKTOP-A"),
            "custom-1"
        );
    }

    #[test]
    fn model_reports_use_the_identity_of_the_latest_registration() {
        let slot: super::SharedRegisteredIdentity = Default::default();
        assert_eq!(super::registered_identity_snapshot(&slot), None);

        super::remember_registered_identity(&slot, "smoke-owner", "worker-0", "token-a");
        super::remember_registered_identity(&slot, "smoke-owner", "worker-1", "token-b");

        assert_eq!(
            super::registered_identity_snapshot(&slot),
            Some(("token-b".to_string(), "worker-1".to_string()))
        );
    }

    #[test]
    fn a_registration_for_another_account_or_worker_id_is_refused_until_restart() {
        let slot: super::SharedRegisteredIdentity = Default::default();
        assert!(!super::registration_switches_identity(
            None,
            "smoke-owner",
            "worker-1"
        ));

        super::remember_registered_identity(&slot, "smoke-owner", "worker-1", "token-a");
        let current = slot.lock().unwrap().clone();

        // The same account and Worker ID may register again, for example with a refreshed token.
        assert!(!super::registration_switches_identity(
            current.as_ref(),
            "smoke-owner",
            "worker-1"
        ));
        // Another account, or the same account with another Worker ID, would split the loops from the dashboard.
        assert!(super::registration_switches_identity(
            current.as_ref(),
            "test",
            "worker-1"
        ));
        assert!(super::registration_switches_identity(
            current.as_ref(),
            "smoke-owner",
            "worker-2"
        ));
    }

    #[test]
    fn signing_in_keeps_the_worker_id_the_same_account_already_uses() {
        let slot: super::SharedRegisteredIdentity = Default::default();
        let enrolled = || Some("enrolled-id".to_string());
        assert_eq!(
            super::enrolled_worker_id(None, "alice", enrolled()),
            enrolled()
        );

        super::remember_registered_identity(&slot, "alice", "configured-id", "token");
        let current = slot.lock().unwrap().clone();
        let own = super::enrolled_worker_id(current.as_ref(), "alice", enrolled()).unwrap();
        assert_eq!(own, "configured-id");
        assert!(!super::registration_switches_identity(
            current.as_ref(),
            "alice",
            &own
        ));

        let other = super::enrolled_worker_id(current.as_ref(), "bob", enrolled()).unwrap();
        assert!(super::registration_switches_identity(
            current.as_ref(),
            "bob",
            &other
        ));
    }

    #[test]
    fn register_worker_body_accepts_a_session_only_registration_without_ip() {
        let body: super::RegisterWorkerBody = serde_json::from_str(
            r#"{"username":"alice","cpu_cores":1,"memory_gb":1,"cpu_score":1}"#,
        )
        .expect("session-only registration omits the callback address");
        assert!(body.ip.is_none());

        let body: super::RegisterWorkerBody = serde_json::from_str(
            r#"{"username":"alice","ip":"","cpu_cores":1,"memory_gb":1,"cpu_score":1}"#,
        )
        .expect("a blank ip is treated the same as an omitted one");
        assert_eq!(body.ip.as_deref().unwrap_or_default(), "");
    }

    #[test]
    fn control_addr_defaults_and_reads_env() {
        let config = HivemindConfig::default();
        assert_eq!(config.server.worker_control_http_addr, "127.0.0.1:18080");

        let old_config_path = std::env::var_os("HIVEMIND_CONFIG");
        let old_control_addr = std::env::var_os("WORKER_CONTROL_HTTP_ADDR");
        std::env::remove_var("HIVEMIND_CONFIG");
        std::env::set_var("WORKER_CONTROL_HTTP_ADDR", "127.0.0.1:19090");
        let loaded = HivemindConfig::load().unwrap();
        match old_control_addr {
            Some(value) => std::env::set_var("WORKER_CONTROL_HTTP_ADDR", value),
            None => std::env::remove_var("WORKER_CONTROL_HTTP_ADDR"),
        }
        match old_config_path {
            Some(value) => std::env::set_var("HIVEMIND_CONFIG", value),
            None => std::env::remove_var("HIVEMIND_CONFIG"),
        }

        assert_eq!(loaded.server.worker_control_http_addr, "127.0.0.1:19090");
    }

    // --- Ownership-gate coverage for GET /api/benchmark -------------------
    // The read endpoint verifies ownership against Nodepool when it is
    // reachable (Owned and Unavailable fail open, Unauthorized/NotOwned fail
    // closed). A small MasterNodeService mock stands in for Nodepool so the
    // reachable path can be exercised deterministically.
    fn reserve_loopback_addr() -> Option<std::net::SocketAddr> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        let addr = listener.local_addr().ok()?;
        drop(listener);
        Some(addr)
    }

    /// Stands in for Nodepool's assignments endpoint. `None` answers with an
    /// `unauthenticated` gRPC status (a token Nodepool rejects); `Some`
    /// returns the given assignment mapping (owned by this worker or another).
    struct OwnershipMockService {
        response: Option<hivemind_proto::GetProviderWorkerAssignmentsResponse>,
    }

    #[tonic::async_trait]
    impl hivemind_proto::MasterNodeService for OwnershipMockService {
        async fn get_provider_worker_assignments(
            &self,
            _request: tonic::Request<hivemind_proto::GetProviderWorkerAssignmentsRequest>,
        ) -> Result<
            tonic::Response<hivemind_proto::GetProviderWorkerAssignmentsResponse>,
            tonic::Status,
        > {
            match self.response.clone() {
                Some(response) => Ok(tonic::Response::new(response)),
                None => Err(tonic::Status::unauthenticated("Invalid token")),
            }
        }
        async fn upload_task(
            &self,
            _request: tonic::Request<hivemind_proto::UploadTaskRequest>,
        ) -> Result<tonic::Response<hivemind_proto::UploadTaskResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_task_result(
            &self,
            _request: tonic::Request<hivemind_proto::GetTaskResultRequest>,
        ) -> Result<tonic::Response<hivemind_proto::GetTaskResultResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_all_user_tasks(
            &self,
            _request: tonic::Request<hivemind_proto::GetAllUserTasksRequest>,
        ) -> Result<tonic::Response<hivemind_proto::GetAllUserTasksResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn stop_task(
            &self,
            _request: tonic::Request<hivemind_proto::StopTaskRequest>,
        ) -> Result<tonic::Response<hivemind_proto::StopTaskResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_tasklog(
            &self,
            _request: tonic::Request<hivemind_proto::TasklogRequest>,
        ) -> Result<tonic::Response<hivemind_proto::TasklogResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn download_task_artifact(
            &self,
            _request: tonic::Request<hivemind_proto::DownloadTaskArtifactRequest>,
        ) -> Result<tonic::Response<hivemind_proto::DownloadTaskArtifactResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn quote_task(
            &self,
            _request: tonic::Request<hivemind_proto::QuoteTaskRequest>,
        ) -> Result<tonic::Response<hivemind_proto::QuoteTaskResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_provider_earnings(
            &self,
            _request: tonic::Request<hivemind_proto::GetProviderEarningsRequest>,
        ) -> Result<tonic::Response<hivemind_proto::GetProviderEarningsResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_provider_worker_settings(
            &self,
            _request: tonic::Request<hivemind_proto::GetProviderWorkerSettingsRequest>,
        ) -> Result<tonic::Response<hivemind_proto::GetProviderWorkerSettingsResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn update_provider_worker_settings(
            &self,
            _request: tonic::Request<hivemind_proto::UpdateProviderWorkerSettingsRequest>,
        ) -> Result<
            tonic::Response<hivemind_proto::UpdateProviderWorkerSettingsResponse>,
            tonic::Status,
        > {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_admin_billing_overview(
            &self,
            _request: tonic::Request<hivemind_proto::GetAdminBillingOverviewRequest>,
        ) -> Result<tonic::Response<hivemind_proto::GetAdminBillingOverviewResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_admin_artifact_overview(
            &self,
            _request: tonic::Request<hivemind_proto::GetAdminArtifactOverviewRequest>,
        ) -> Result<tonic::Response<hivemind_proto::GetAdminArtifactOverviewResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn cleanup_admin_artifacts(
            &self,
            _request: tonic::Request<hivemind_proto::CleanupAdminArtifactsRequest>,
        ) -> Result<tonic::Response<hivemind_proto::CleanupAdminArtifactsResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_admin_scheduling_cache_metrics(
            &self,
            _request: tonic::Request<hivemind_proto::GetAdminSchedulingCacheMetricsRequest>,
        ) -> Result<
            tonic::Response<hivemind_proto::GetAdminSchedulingCacheMetricsResponse>,
            tonic::Status,
        > {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_admin_scheduling_cache_alert(
            &self,
            _request: tonic::Request<hivemind_proto::GetAdminSchedulingCacheAlertRequest>,
        ) -> Result<
            tonic::Response<hivemind_proto::GetAdminSchedulingCacheAlertResponse>,
            tonic::Status,
        > {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn list_admin_scheduling_cache_anomalies(
            &self,
            _request: tonic::Request<hivemind_proto::ListAdminSchedulingCacheAnomaliesRequest>,
        ) -> Result<
            tonic::Response<hivemind_proto::ListAdminSchedulingCacheAnomaliesResponse>,
            tonic::Status,
        > {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_worker_trust_profile(
            &self,
            _request: tonic::Request<hivemind_proto::GetWorkerTrustProfileRequest>,
        ) -> Result<tonic::Response<hivemind_proto::GetWorkerTrustProfileResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn update_worker_trust_control(
            &self,
            _request: tonic::Request<hivemind_proto::UpdateWorkerTrustControlRequest>,
        ) -> Result<tonic::Response<hivemind_proto::UpdateWorkerTrustControlResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn list_admin_worker_trust(
            &self,
            _request: tonic::Request<hivemind_proto::ListAdminWorkerTrustRequest>,
        ) -> Result<tonic::Response<hivemind_proto::ListAdminWorkerTrustResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn list_admin_audit_logs(
            &self,
            _request: tonic::Request<hivemind_proto::ListAdminAuditLogsRequest>,
        ) -> Result<tonic::Response<hivemind_proto::ListAdminAuditLogsResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
    }

    async fn ownership_master_node(
        response: Option<hivemind_proto::GetProviderWorkerAssignmentsResponse>,
    ) -> Option<std::net::SocketAddr> {
        let addr = reserve_loopback_addr()?;
        let service =
            hivemind_proto::MasterNodeServiceServer::new(OwnershipMockService { response });
        tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(service)
                .serve(addr)
                .await;
        });
        for _ in 0..30 {
            if tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
                .unwrap()
                .connect()
                .await
                .is_ok()
            {
                return Some(addr);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        None
    }

    async fn benchmark_status_for_ownership(
        response: Option<hivemind_proto::GetProviderWorkerAssignmentsResponse>,
    ) -> Option<StatusCode> {
        let addr = ownership_master_node(response).await?;
        let state = sample_state();
        state.set_nodepool_addr(addr.to_string());
        let app = super::router_with_allowed_origins(state, &[]);
        let http = app
            .oneshot(
                Request::builder()
                    .uri("/api/benchmark")
                    .header(axum::http::header::AUTHORIZATION, "Bearer account-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        Some(http.status())
    }

    #[tokio::test]
    async fn benchmark_status_defers_ownership_to_nodepool_when_reachable() {
        // Nodepool maps the presented token to a different worker: the read is
        // a cross-account claim and fails closed with 403, even though the
        // report is available locally.
        let not_owned = benchmark_status_for_ownership(Some(
            hivemind_proto::GetProviderWorkerAssignmentsResponse {
                success: true,
                status_message: "OK".into(),
                worker_id: "another-worker".into(),
                assignments: vec![],
            },
        ))
        .await;
        assert_eq!(not_owned, Some(StatusCode::FORBIDDEN));

        // The same token owned by this worker reads the cached report.
        let owned = benchmark_status_for_ownership(Some(
            hivemind_proto::GetProviderWorkerAssignmentsResponse {
                success: true,
                status_message: "OK".into(),
                worker_id: "worker-1".into(),
                assignments: vec![],
            },
        ))
        .await;
        assert_eq!(owned, Some(StatusCode::OK));
    }

    #[tokio::test]
    async fn benchmark_status_fails_closed_when_nodepool_rejects_the_token() {
        // Nodepool answers the assignments RPC with an `unauthenticated` gRPC
        // status (a token it does not recognize): the read is 401, distinct
        // from the 403 a recognized-but-foreign token receives.
        let unauthorized = benchmark_status_for_ownership(None).await;
        assert_eq!(unauthorized, Some(StatusCode::UNAUTHORIZED));
    }
}
