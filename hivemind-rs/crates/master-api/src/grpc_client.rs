#![allow(clippy::result_large_err)]

use hivemind_proto::job_service_client::JobServiceClient;
use hivemind_proto::llm_inference_service_client::LlmInferenceServiceClient;
use hivemind_proto::output_storage_service_client::OutputStorageServiceClient;
use hivemind_proto::{
    general_compute_artifact_service_client::GeneralComputeArtifactServiceClient,
    master_node_service_client::MasterNodeServiceClient,
    node_manager_service_client::NodeManagerServiceClient, user_service_client::UserServiceClient,
    CancelJobRequest, CancelJobResponse, CleanupAdminArtifactsRequest,
    CleanupAdminArtifactsResponse, CreateApiTokenRequest, CreateApiTokenResponse, CreateJobRequest,
    CreateJobResponse, DownloadTaskArtifactRequest, DownloadTaskArtifactResponse,
    GeneralComputeArtifactChunkUpload, GeneralComputeArtifactChunkUploadResponse,
    GetAdminArtifactOverviewRequest, GetAdminArtifactOverviewResponse,
    GetAdminBillingOverviewRequest, GetAdminBillingOverviewResponse,
    GetAdminSchedulingCacheAlertRequest, GetAdminSchedulingCacheAlertResponse,
    GetAdminSchedulingCacheMetricsRequest, GetAdminSchedulingCacheMetricsResponse,
    GetAllUserTasksRequest, GetAllUserTasksResponse, GetBalanceRequest, GetBalanceResponse,
    GetJobRequest, GetJobResponse, GetProviderEarningsRequest, GetProviderEarningsResponse,
    GetProviderWorkerSettingsRequest, GetProviderWorkerSettingsResponse, GetTaskResultRequest,
    GetTaskResultResponse, GetWorkerTrustProfileRequest, GetWorkerTrustProfileResponse,
    ListAdminAuditLogsRequest, ListAdminAuditLogsResponse,
    ListAdminSchedulingCacheAnomaliesRequest, ListAdminSchedulingCacheAnomaliesResponse,
    ListAdminWorkerTrustRequest, ListAdminWorkerTrustResponse, ListApiTokensRequest,
    ListApiTokensResponse, ListJobItemsRequest, ListJobItemsResponse, ListJobsRequest,
    ListJobsResponse, ListWorkersRequest, ListWorkersResponse, LoginRequest, LoginResponse,
    LogoutRequest, LogoutResponse, QuoteTaskRequest, QuoteTaskResponse, RegisterUserRequest,
    RegisterUserResponse, RegisterWorkerNodeRequest, RemoveWorkerRequest,
    ResourceSpec as ProtoResourceSpec, RevokeApiTokenRequest, RevokeApiTokenResponse,
    StatusResponse, StopTaskRequest, StopTaskResponse, TasklogRequest, TasklogResponse,
    UpdateProviderWorkerSettingsRequest, UpdateProviderWorkerSettingsResponse,
    UpdateWorkerTrustControlRequest, UpdateWorkerTrustControlResponse, UploadTaskRequest,
    UploadTaskResponse,
};
use hivemind_proto::{ClaimDailyAllowanceRequest, ClaimDailyAllowanceResponse};
use hivemind_proto::{VerifyEmailRequest, VerifyEmailResponse};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration};
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

#[derive(Clone)]
struct ConnectedClients {
    user: UserServiceClient<Channel>,
    master: MasterNodeServiceClient<Channel>,
    node_mgr: NodeManagerServiceClient<Channel>,
    artifact: GeneralComputeArtifactServiceClient<Channel>,
    job: JobServiceClient<Channel>,
    output: OutputStorageServiceClient<Channel>,
    llm: LlmInferenceServiceClient<Channel>,
}

/// The resource and budget fields of a job, as the client sends them.
#[derive(Debug, Clone, Default)]
pub struct JobSpec {
    pub per_item_max_cpt: i64,
    pub job_max_cpt: i64,
    pub replica_count: u32,
    pub cpu_score: i32,
    pub gpu_score: i32,
    pub memory_gb: i64,
    pub gpu_memory_gb: i64,
    pub storage_gb: i64,
    pub host_count: i32,
    /// Empty for a job without a reduce step.
    pub reduce_source: String,
    pub nodes: Vec<hivemind_proto::JobNode>,
}

/// Lazy nodepool gRPC client for user-deployed masters.
///
/// Master UI can start before the VPN overlay is up. Handlers call any RPC helper,
/// which connects on demand via [`GrpcClient::ensure_connected`].
#[derive(Clone)]
pub struct GrpcClient {
    endpoint: Arc<Mutex<String>>,
    inner: Arc<Mutex<Option<ConnectedClients>>>,
}

impl GrpcClient {
    /// Create a client that will connect lazily to `addr`.
    pub fn new(addr: impl Into<String>) -> Self {
        Self {
            endpoint: Arc::new(Mutex::new(addr.into())),
            inner: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn connect(addr: &str) -> Result<Self, tonic::transport::Error> {
        let client = Self::new(addr);
        client.ensure_connected().await?;
        Ok(client)
    }

    pub async fn connect_with_retry(
        addr: &str,
        attempts: usize,
        delay: Duration,
    ) -> Result<Self, tonic::transport::Error> {
        let mut last_err = None;
        for _ in 0..attempts.max(1) {
            match Self::connect(addr).await {
                Ok(client) => return Ok(client),
                Err(err) => {
                    last_err = Some(err);
                    sleep(delay).await;
                }
            }
        }
        Err(last_err.expect("attempts.max(1) ensures at least one error"))
    }

    /// Connect if needed. Safe to call repeatedly after VPN bootstrap.
    pub async fn ensure_connected(&self) -> Result<(), tonic::transport::Error> {
        self.refresh_endpoint_from_vpn().await;
        let mut guard = self.inner.lock().await;
        if guard.is_some() {
            return Ok(());
        }
        let endpoint = self.endpoint.lock().await.clone();
        let endpoint = hivemind_client_runtime::normalize_nodepool_endpoint(&endpoint);
        let endpoint = Endpoint::from_shared(format!("http://{endpoint}"))?
            .connect_timeout(Duration::from_secs(5))
            // A request in progress notices when the way to Nodepool is gone.
            .http2_keep_alive_interval(Duration::from_secs(20))
            .keep_alive_timeout(Duration::from_secs(10))
            .http2_adaptive_window(true);
        let channel = endpoint.connect().await?;
        // Task package uploads can be large; raise client decode/encode limits.
        let max_msg = 128 * 1024 * 1024;
        *guard = Some(ConnectedClients {
            user: UserServiceClient::new(channel.clone()),
            master: MasterNodeServiceClient::new(channel.clone())
                .max_decoding_message_size(max_msg)
                .max_encoding_message_size(max_msg),
            node_mgr: NodeManagerServiceClient::new(channel.clone()),
            output: OutputStorageServiceClient::new(channel.clone())
                .max_decoding_message_size(max_msg),
            job: JobServiceClient::new(channel.clone())
                .max_decoding_message_size(max_msg)
                .max_encoding_message_size(max_msg),
            llm: LlmInferenceServiceClient::new(channel.clone()),
            artifact: GeneralComputeArtifactServiceClient::new(channel)
                .max_decoding_message_size(
                    hivemind_proto::GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES,
                )
                .max_encoding_message_size(
                    hivemind_proto::GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES,
                ),
        });
        Ok(())
    }

    /// Drop a stale connection so the next RPC reconnects (e.g. after VPN join).
    pub async fn reset(&self) {
        let mut guard = self.inner.lock().await;
        *guard = None;
    }

    /// Use this endpoint from now on, and keep the connection when it already goes there.
    pub async fn use_endpoint(&self, endpoint: String) {
        if *self.endpoint.lock().await != endpoint {
            self.set_endpoint(endpoint).await;
        }
    }

    /// Update the nodepool endpoint discovered after VPN join and drop any stale channel.
    pub async fn set_endpoint(&self, endpoint: impl Into<String>) {
        let endpoint = endpoint.into();
        {
            let mut guard = self.endpoint.lock().await;
            if *guard == endpoint {
                // Still reset below so a previous failed channel is not reused.
            } else {
                *guard = endpoint;
            }
        }
        self.reset().await;
    }

    async fn refresh_endpoint_from_vpn(&self) {
        let Some(session) = hivemind_client_runtime::current_vpn_session(
            hivemind_client_runtime::ClientRole::Master,
        )
        .await
        else {
            return;
        };
        let Some(endpoint) = session.bridge_endpoint() else {
            return;
        };
        let mut endpoint_guard = self.endpoint.lock().await;
        if *endpoint_guard == endpoint {
            return;
        }
        *endpoint_guard = endpoint;
        drop(endpoint_guard);
        self.reset().await;
    }

    pub async fn endpoint(&self) -> String {
        self.endpoint.lock().await.clone()
    }

    async fn with_clients<T, F, Fut>(&self, f: F) -> Result<T, Status>
    where
        F: FnOnce(ConnectedClients) -> Fut,
        Fut: std::future::Future<Output = Result<T, Status>>,
    {
        if let Err(err) = self.ensure_connected().await {
            hivemind_client_runtime::distrust_endpoint(hivemind_client_runtime::ClientRole::Master);
            let endpoint = self.endpoint.lock().await.clone();
            return Err(Status::new(
                Code::Unavailable,
                format!("nodepool gRPC unavailable at {}: {}", endpoint, err),
            ));
        }
        let clients = {
            let guard = self.inner.lock().await;
            guard
                .clone()
                .expect("ensure_connected populates the client")
        };
        let result = f(clients).await;
        if matches!(&result, Err(status) if status.code() == Code::Unavailable) {
            hivemind_client_runtime::distrust_endpoint(hivemind_client_runtime::ClientRole::Master);
            self.reset().await;
        }
        result
    }

    // ---- UserService ----
    pub async fn register_user(
        &mut self,
        username: &str,
        password: &str,
        email: &str,
    ) -> Result<RegisterUserResponse, tonic::Status> {
        let username = username.to_string();
        let password = password.to_string();
        let email = email.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .user
                .register_user(Request::new(RegisterUserRequest {
                    username,
                    password,
                    email,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn login(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<LoginResponse, tonic::Status> {
        let username = username.to_string();
        let password = password.to_string();
        self.with_clients(|mut clients| async move {
            tokio::time::timeout(
                Duration::from_secs(10),
                clients
                    .user
                    .login(Request::new(LoginRequest { username, password })),
            )
            .await
            .map_err(|_| Status::deadline_exceeded("nodepool login timed out after 10 seconds"))?
            .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn verify_email(
        &mut self,
        verification_token: &str,
    ) -> Result<VerifyEmailResponse, tonic::Status> {
        let verification_token = verification_token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .user
                .verify_email(Request::new(VerifyEmailRequest { verification_token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn create_job(
        &mut self,
        token: &str,
        name: &str,
        source: &str,
        inputs: Vec<String>,
        spec: JobSpec,
    ) -> Result<CreateJobResponse, tonic::Status> {
        let token = token.to_string();
        let name = name.to_string();
        let source = source.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .job
                .create_job(Request::new(CreateJobRequest {
                    token,
                    name,
                    source,
                    inputs,
                    per_item_max_cpt: spec.per_item_max_cpt,
                    job_max_cpt: spec.job_max_cpt,
                    replica_count: spec.replica_count,
                    cpu_score: spec.cpu_score,
                    gpu_score: spec.gpu_score,
                    memory_gb: spec.memory_gb,
                    gpu_memory_gb: spec.gpu_memory_gb,
                    storage_gb: spec.storage_gb,
                    host_count: spec.host_count,
                    reduce_source: spec.reduce_source,
                    nodes: spec.nodes,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_job(
        &mut self,
        token: &str,
        job_id: &str,
    ) -> Result<GetJobResponse, tonic::Status> {
        let token = token.to_string();
        let job_id = job_id.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .job
                .get_job(Request::new(GetJobRequest { token, job_id }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn fetch_output(
        &mut self,
        task_id: &str,
        name: &str,
        shard_index: Option<u32>,
        token: &str,
    ) -> Result<hivemind_proto::FetchOutputResponse, tonic::Status> {
        let request = hivemind_proto::FetchOutputRequest {
            token: token.to_string(),
            task_id: task_id.to_string(),
            name: name.to_string(),
            shard_index,
        };
        self.with_clients(|mut clients| async move {
            clients
                .output
                .fetch_output(Request::new(request))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn list_task_outputs(
        &mut self,
        task_id: &str,
        token: &str,
    ) -> Result<hivemind_proto::ListTaskOutputsResponse, tonic::Status> {
        let request = hivemind_proto::ListTaskOutputsRequest {
            token: token.to_string(),
            task_id: task_id.to_string(),
        };
        self.with_clients(|mut clients| async move {
            clients
                .artifact
                .list_task_outputs(Request::new(request))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn list_jobs(&mut self, token: &str) -> Result<ListJobsResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .job
                .list_jobs(Request::new(ListJobsRequest { token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn list_job_items(
        &mut self,
        token: &str,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<ListJobItemsResponse, tonic::Status> {
        let token = token.to_string();
        let job_id = job_id.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .job
                .list_job_items(Request::new(ListJobItemsRequest {
                    token,
                    job_id,
                    offset,
                    limit,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn cancel_job(
        &mut self,
        token: &str,
        job_id: &str,
    ) -> Result<CancelJobResponse, tonic::Status> {
        let token = token.to_string();
        let job_id = job_id.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .job
                .cancel_job(Request::new(CancelJobRequest { token, job_id }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn claim_daily_allowance(
        &mut self,
        token: &str,
    ) -> Result<ClaimDailyAllowanceResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .user
                .claim_daily_allowance(Request::new(ClaimDailyAllowanceRequest { token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn create_api_token(
        &mut self,
        token: &str,
        name: &str,
        expires_in_days: i64,
    ) -> Result<CreateApiTokenResponse, tonic::Status> {
        let token = token.to_string();
        let name = name.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .user
                .create_api_token(Request::new(CreateApiTokenRequest {
                    token,
                    name,
                    expires_in_days,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    /// Ends the sign-in session of this token everywhere.
    pub async fn logout(&mut self, token: &str) -> Result<LogoutResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .user
                .logout(Request::new(LogoutRequest { token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn list_api_tokens(
        &mut self,
        token: &str,
    ) -> Result<ListApiTokensResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .user
                .list_api_tokens(Request::new(ListApiTokensRequest { token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn revoke_api_token(
        &mut self,
        token: &str,
        token_id: &str,
    ) -> Result<RevokeApiTokenResponse, tonic::Status> {
        let token = token.to_string();
        let token_id = token_id.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .user
                .revoke_api_token(Request::new(RevokeApiTokenRequest { token, token_id }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_balance(
        &mut self,
        username: &str,
        token: &str,
    ) -> Result<GetBalanceResponse, tonic::Status> {
        let username = username.to_string();
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .user
                .get_balance(Request::new(GetBalanceRequest { username, token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    // ---- MasterNodeService ----
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_task(
        &mut self,
        task_id: &str,
        torrent: &str,
        requirements: ProtoResourceSpec,
        location: &str,
        host_count: i32,
        token: &str,
        max_cpt: i64,
        runtime: &str,
        task_source: &str,
        general_compute_manifest_json: &[u8],
        managed_dsl_backend_id: &str,
        managed_dsl_semantics_manifest_sha256: &str,
        managed_gpu_manifest_json: &[u8],
        managed_consensus_version: u32,
        managed_replica_count: u32,
        managed_quorum: u32,
        p2p_artifacts: bool,
        output_storage: (Vec<u8>, Vec<u8>, i64),
    ) -> Result<UploadTaskResponse, tonic::Status> {
        let task_id = task_id.to_string();
        let torrent = torrent.to_string();
        let location = location.to_string();
        let token = token.to_string();
        let runtime = runtime.to_string();
        let task_source = task_source.to_string();
        let general_compute_manifest_json = general_compute_manifest_json.to_vec();
        let managed_dsl_backend_id = managed_dsl_backend_id.to_string();
        let managed_dsl_semantics_manifest_sha256 =
            managed_dsl_semantics_manifest_sha256.to_string();
        let managed_gpu_manifest_json = managed_gpu_manifest_json.to_vec();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .upload_task(Request::new(UploadTaskRequest {
                    output_recipient_key: output_storage.0,
                    output_salt: output_storage.1,
                    output_retention_secs: output_storage.2,
                    task_id,
                    torrent,
                    requirements: Some(requirements),
                    location,
                    host_count,
                    token,
                    max_cpt,
                    runtime,
                    task_source,
                    package_data: Vec::new(),
                    package_filename: String::new(),
                    general_compute_manifest_json,
                    managed_dsl_backend_id,
                    managed_dsl_semantics_manifest_sha256,
                    managed_gpu_manifest_json,
                    managed_consensus_version,
                    managed_replica_count,
                    managed_quorum,
                    p2p_artifacts,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn upload_general_compute_artifact_chunk(
        &mut self,
        token: &str,
        task_id: &str,
        artifact_id: &str,
        offset: i64,
        size_bytes: i64,
        sha256: &str,
        bytes: Vec<u8>,
    ) -> Result<GeneralComputeArtifactChunkUploadResponse, tonic::Status> {
        let token = token.to_string();
        let task_id = task_id.to_string();
        let artifact_id = artifact_id.to_string();
        let sha256 = sha256.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .artifact
                .upload_chunk(Request::new(GeneralComputeArtifactChunkUpload {
                    token,
                    task_id,
                    artifact_id,
                    offset,
                    size_bytes,
                    sha256,
                    bytes,
                }))
                .await
                .map(|response| response.into_inner())
        })
        .await
    }

    pub async fn get_all_user_tasks(
        &mut self,
        token: &str,
        task_ids: Vec<String>,
    ) -> Result<GetAllUserTasksResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_all_user_tasks(Request::new(GetAllUserTasksRequest { token, task_ids }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_task_result(
        &mut self,
        task_id: &str,
        token: &str,
    ) -> Result<GetTaskResultResponse, tonic::Status> {
        let task_id = task_id.to_string();
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_task_result(Request::new(GetTaskResultRequest { task_id, token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn stop_task(
        &mut self,
        task_id: &str,
        token: &str,
    ) -> Result<StopTaskResponse, tonic::Status> {
        let task_id = task_id.to_string();
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .stop_task(Request::new(StopTaskRequest { task_id, token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_tasklog(
        &mut self,
        task_id: &str,
        token: &str,
    ) -> Result<TasklogResponse, tonic::Status> {
        let task_id = task_id.to_string();
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_tasklog(Request::new(TasklogRequest { task_id, token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn download_task_artifact(
        &mut self,
        task_id: &str,
        token: &str,
        artifact_key: Option<&str>,
    ) -> Result<DownloadTaskArtifactResponse, tonic::Status> {
        let task_id = task_id.to_string();
        let token = token.to_string();
        let artifact_key = artifact_key.unwrap_or_default().to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .download_task_artifact(Request::new(DownloadTaskArtifactRequest {
                    task_id,
                    token,
                    artifact_key,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn quote_task(
        &mut self,
        token: &str,
        cpu_score: i32,
        gpu_score: i32,
        memory_gb: i32,
        gpu_memory_gb: i32,
        storage_gb: i64,
        host_count: i32,
    ) -> Result<QuoteTaskResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .quote_task(Request::new(QuoteTaskRequest {
                    token,
                    cpu_score,
                    gpu_score,
                    memory_gb,
                    gpu_memory_gb,
                    storage_gb,
                    host_count,
                    score_suite: String::new(),
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_provider_earnings(
        &mut self,
        token: &str,
        limit: i64,
    ) -> Result<GetProviderEarningsResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_provider_earnings(Request::new(GetProviderEarningsRequest { token, limit }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_provider_worker_settings(
        &mut self,
        token: &str,
        worker_id: &str,
    ) -> Result<GetProviderWorkerSettingsResponse, tonic::Status> {
        let token = token.to_string();
        let worker_id = worker_id.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_provider_worker_settings(Request::new(GetProviderWorkerSettingsRequest {
                    token,
                    worker_id,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_provider_worker_settings(
        &mut self,
        token: &str,
        worker_id: &str,
        enabled: bool,
        cpu_cores_limit: i32,
        memory_gb_limit: i32,
        gpu_memory_gb_limit: i32,
        storage_gb_limit: i64,
        min_cpt_per_hour: i64,
    ) -> Result<UpdateProviderWorkerSettingsResponse, tonic::Status> {
        let token = token.to_string();
        let worker_id = worker_id.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .update_provider_worker_settings(Request::new(
                    UpdateProviderWorkerSettingsRequest {
                        token,
                        worker_id,
                        settings: Some(hivemind_proto::ProviderWorkerSettings {
                            enabled,
                            cpu_cores_limit,
                            memory_gb_limit,
                            gpu_memory_gb_limit,
                            storage_gb_limit,
                            min_cpt_per_hour,
                        }),
                    },
                ))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    // ---- Admin RPCs ----
    pub async fn get_admin_billing_overview(
        &mut self,
        token: &str,
    ) -> Result<GetAdminBillingOverviewResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_admin_billing_overview(Request::new(GetAdminBillingOverviewRequest { token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_admin_artifact_overview(
        &mut self,
        token: &str,
    ) -> Result<GetAdminArtifactOverviewResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_admin_artifact_overview(Request::new(GetAdminArtifactOverviewRequest {
                    token,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn cleanup_admin_artifacts(
        &mut self,
        token: &str,
        dry_run: bool,
    ) -> Result<CleanupAdminArtifactsResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .cleanup_admin_artifacts(Request::new(CleanupAdminArtifactsRequest {
                    token,
                    dry_run,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_admin_scheduling_cache_metrics(
        &mut self,
        token: &str,
    ) -> Result<GetAdminSchedulingCacheMetricsResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_admin_scheduling_cache_metrics(Request::new(
                    GetAdminSchedulingCacheMetricsRequest { token },
                ))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_admin_scheduling_cache_alert(
        &mut self,
        token: &str,
        low_threshold: f64,
        high_threshold: f64,
    ) -> Result<GetAdminSchedulingCacheAlertResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_admin_scheduling_cache_alert(Request::new(
                    GetAdminSchedulingCacheAlertRequest {
                        token,
                        low_threshold,
                        high_threshold,
                    },
                ))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn list_admin_scheduling_cache_anomalies(
        &mut self,
        token: &str,
        limit: i64,
    ) -> Result<ListAdminSchedulingCacheAnomaliesResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .list_admin_scheduling_cache_anomalies(Request::new(
                    ListAdminSchedulingCacheAnomaliesRequest { token, limit },
                ))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_worker_trust_profile(
        &mut self,
        token: &str,
        worker_id: &str,
    ) -> Result<GetWorkerTrustProfileResponse, tonic::Status> {
        let token = token.to_string();
        let worker_id = worker_id.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .get_worker_trust_profile(Request::new(GetWorkerTrustProfileRequest {
                    token,
                    worker_id,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn update_worker_trust_control(
        &mut self,
        token: &str,
        worker_id: &str,
        banned: bool,
        score: i32,
    ) -> Result<UpdateWorkerTrustControlResponse, tonic::Status> {
        let token = token.to_string();
        let worker_id = worker_id.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .update_worker_trust_control(Request::new(UpdateWorkerTrustControlRequest {
                    token,
                    worker_id,
                    banned,
                    score,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn list_admin_worker_trust(
        &mut self,
        token: &str,
    ) -> Result<ListAdminWorkerTrustResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .list_admin_worker_trust(Request::new(ListAdminWorkerTrustRequest { token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn list_admin_audit_logs(
        &mut self,
        token: &str,
        limit: i64,
    ) -> Result<ListAdminAuditLogsResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .master
                .list_admin_audit_logs(Request::new(ListAdminAuditLogsRequest { token, limit }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    // ---- NodeManagerService ----
    pub async fn list_workers(
        &mut self,
        include_offline: bool,
        token: &str,
    ) -> Result<ListWorkersResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .node_mgr
                .list_workers(Request::new(ListWorkersRequest {
                    include_offline,
                    token,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn register_worker_node(
        &mut self,
        username: &str,
        worker_id: &str,
        ip: &str,
        resources: ProtoResourceSpec,
        location: &str,
        token: &str,
    ) -> Result<StatusResponse, tonic::Status> {
        let username = username.to_string();
        let worker_id = worker_id.to_string();
        let ip = ip.to_string();
        let location = location.to_string();
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .node_mgr
                .register_worker_node(Request::new(RegisterWorkerNodeRequest {
                    username,
                    worker_id,
                    ip,
                    resources: Some(resources),
                    location,
                    token,
                    capability_report: None,
                    benchmark_report: None,
                    resource_observation: None,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn remove_worker(
        &mut self,
        worker_id: &str,
        token: &str,
    ) -> Result<StatusResponse, tonic::Status> {
        let worker_id = worker_id.to_string();
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .node_mgr
                .remove_worker(Request::new(RemoveWorkerRequest { worker_id, token }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn list_online_models(
        &mut self,
        token: &str,
        own_devices_only: bool,
    ) -> Result<hivemind_proto::ListOnlineModelsResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .llm
                .list_online_models(Request::new(hivemind_proto::ListOnlineModelsRequest {
                    token,
                    own_devices_only,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn llm_infer(
        &mut self,
        req: hivemind_proto::LlmInferRequest,
    ) -> Result<hivemind_proto::LlmInferResponse, tonic::Status> {
        self.with_clients(|mut clients| async move {
            clients
                .llm
                .llm_infer(Request::new(req))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn llm_infer_stream(
        &mut self,
        req: hivemind_proto::LlmInferRequest,
    ) -> Result<tonic::Streaming<hivemind_proto::LlmInferChunk>, tonic::Status> {
        self.with_clients(|mut clients| async move {
            clients
                .llm
                .llm_infer_stream(Request::new(req))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn list_account_devices(
        &mut self,
        token: &str,
    ) -> Result<hivemind_proto::ListAccountDevicesResponse, tonic::Status> {
        let token = token.to_string();
        self.with_clients(|mut clients| async move {
            clients
                .llm
                .list_account_devices(Request::new(hivemind_proto::ListAccountDevicesRequest {
                    token,
                }))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn update_device_metadata(
        &mut self,
        req: hivemind_proto::UpdateDeviceMetadataRequest,
    ) -> Result<hivemind_proto::UpdateDeviceMetadataResponse, tonic::Status> {
        self.with_clients(|mut clients| async move {
            clients
                .llm
                .update_device_metadata(Request::new(req))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }

    pub async fn get_public_network_status(
        &mut self,
    ) -> Result<hivemind_proto::GetPublicNetworkStatusResponse, tonic::Status> {
        self.with_clients(|mut clients| async move {
            clients
                .llm
                .get_public_network_status(Request::new(
                    hivemind_proto::GetPublicNetworkStatusRequest {},
                ))
                .await
                .map(|r| r.into_inner())
        })
        .await
    }
}
