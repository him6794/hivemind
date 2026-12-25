#![allow(clippy::result_large_err)]

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use hivemind_models::{
    ResourceSpec, ResourceUsage, WorkerCapabilityReport as ModelWorkerCapabilityReport,
};
use hivemind_proto::{
    master_node_service_client::MasterNodeServiceClient,
    node_manager_service_client::NodeManagerServiceClient, user_service_client::UserServiceClient,
    worker_node_service_server::WorkerNodeService, worker_session_client_frame,
    worker_session_server_frame, worker_session_service_client::WorkerSessionServiceClient,
    ExecuteTaskRequest, ExecuteTaskResponse, GetProviderEarningsRequest,
    GetProviderEarningsResponse, GetProviderWorkerAssignmentsResponse,
    HardwareBenchmarkReport as ProtoHardwareBenchmarkReport, LoginRequest,
    RegisterWorkerNodeRequest, ResourceObservation as ProtoResourceObservation,
    ResourceSpec as ProtoResourceSpec, ResourceUsage as ProtoResourceUsage, RunningStatusRequest,
    TaskOutputUploadRequest, TaskResultUploadRequest, TaskUsageRequest,
    ValidateGeneralComputeTransferLeaseRequest,
    WorkerCapabilityReport as ProtoWorkerCapabilityReport, WorkerSessionAck,
    WorkerSessionCancelAck, WorkerSessionClientFrame, WorkerSessionClose, WorkerSessionHeartbeat,
    WorkerSessionHello, WorkerSessionResult,
};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint};
use tracing::{info, warn};

use crate::grpc_server::GrpcWorkerNodeService;
use crate::WorkerExecutor;

pub fn nodepool_endpoint(addr: &str) -> String {
    let addr = addr.trim();
    if addr.starts_with("http://") || addr.starts_with("https://") {
        addr.to_string()
    } else {
        format!("http://{}", replace_unspecified_host_for_local_client(addr))
    }
}

const TRANSFER_LEASE_AUTHORITY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransferLeaseAuthorityError {
    #[error("Nodepool denied the general-compute transfer lease: {0}")]
    Denied(String),
    #[error("Nodepool transfer-lease authority is unavailable: {0}")]
    Unavailable(String),
}

#[tonic::async_trait]
pub trait TransferLeaseAuthority: Send + Sync {
    async fn validate(
        &self,
        request: ValidateGeneralComputeTransferLeaseRequest,
    ) -> Result<(), TransferLeaseAuthorityError>;
}

#[derive(Debug, Clone)]
pub struct NodepoolTransferLeaseAuthority {
    endpoint: String,
    timeout: Duration,
}

impl NodepoolTransferLeaseAuthority {
    #[must_use]
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            timeout: TRANSFER_LEASE_AUTHORITY_TIMEOUT,
        }
    }
}

#[tonic::async_trait]
impl TransferLeaseAuthority for NodepoolTransferLeaseAuthority {
    async fn validate(
        &self,
        request: ValidateGeneralComputeTransferLeaseRequest,
    ) -> Result<(), TransferLeaseAuthorityError> {
        hivemind_proto::validate_general_compute_transfer_lease_request(&request)
            .map_err(|message| TransferLeaseAuthorityError::Denied(message.into()))?;
        let endpoint = Endpoint::from_shared(nodepool_endpoint(&self.endpoint))
            .map_err(|error| TransferLeaseAuthorityError::Unavailable(error.to_string()))?
            .connect_timeout(self.timeout);
        let response = tokio::time::timeout(self.timeout, async move {
            let channel = endpoint
                .connect()
                .await
                .map_err(|error| error.to_string())?;
            NodeManagerServiceClient::new(channel)
                .validate_general_compute_transfer_lease(request)
                .await
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|_| {
            TransferLeaseAuthorityError::Unavailable(
                "validation timed out before Nodepool responded".into(),
            )
        })?
        .map_err(TransferLeaseAuthorityError::Unavailable)?
        .into_inner();
        if response.success {
            Ok(())
        } else {
            Err(TransferLeaseAuthorityError::Denied(
                if response.status_message.trim().is_empty() {
                    "transfer lease is inactive".into()
                } else {
                    response.status_message
                },
            ))
        }
    }
}

pub fn advertise_addr(listen_addr: &str, configured: Option<String>) -> anyhow::Result<String> {
    advertise_addr_for_vpn(listen_addr, configured, None)
}

pub fn validate_advertise_addr(addr: &str) -> anyhow::Result<String> {
    let addr = addr.trim();
    if addr.is_empty() {
        anyhow::bail!("Worker advertise address must not be blank");
    }
    if addr.contains("://") {
        anyhow::bail!("Worker advertise address must be host:port, not a URL");
    }

    let (host, port) = if let Some(rest) = addr.strip_prefix('[') {
        let (host, port) = rest
            .split_once(']')
            .ok_or_else(|| anyhow::anyhow!("invalid Worker advertise address: {addr}"))?;
        let port = port
            .strip_prefix(':')
            .ok_or_else(|| anyhow::anyhow!("invalid Worker advertise address: {addr}"))?;
        (host, port)
    } else {
        addr.rsplit_once(':').ok_or_else(|| {
            anyhow::anyhow!("Worker advertise address must include a port: {addr}")
        })?
    };
    if host.trim().is_empty() {
        anyhow::bail!("Worker advertise address must include a host");
    }
    let port = port
        .parse::<u16>()
        .map_err(|_| anyhow::anyhow!("invalid Worker advertise port in {addr}"))?;
    if port == 0 {
        anyhow::bail!("Worker advertise port must be non-zero");
    }
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        anyhow::bail!("Worker advertise address must not use localhost");
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if ip.is_loopback() || ip.is_unspecified() {
            anyhow::bail!("Worker advertise address must be reachable from Nodepool, not {host}");
        }
    }
    Ok(addr.to_string())
}

/// Resolve the address the Nodepool should use to call the Worker.
///
/// A keyed Headscale worker commonly binds `0.0.0.0` locally. In that mode the
/// overlay address is the only safe implicit advertisement; never register the
/// process-local worker id as if it were network-reachable.
pub fn advertise_addr_for_vpn(
    listen_addr: &str,
    configured: Option<String>,
    overlay_ip: Option<&str>,
) -> anyhow::Result<String> {
    if let Some(addr) = configured.filter(|addr| !addr.trim().is_empty()) {
        return validate_advertise_addr(&addr);
    }

    if has_unspecified_host(listen_addr) {
        if let Some(ip) = overlay_ip.map(str::trim).filter(|ip| !ip.is_empty()) {
            let port = listen_addr
                .rsplit_once(':')
                .map(|(_, port)| port)
                .filter(|port| !port.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "WORKER_GRPC_ADDR must include a port when deriving the Headscale advertise address ({listen_addr})"
                    )
                })?;
            let host = if ip.contains(':') && !ip.starts_with('[') {
                format!("[{ip}]")
            } else {
                ip.to_string()
            };
            return Ok(format!("{host}:{port}"));
        }
        anyhow::bail!(
            "WORKER_ADVERTISE_ADDR or a connected Headscale overlay IP is required when WORKER_GRPC_ADDR listens on an unspecified host ({listen_addr})"
        );
    }

    Ok(listen_addr.to_string())
}

/// Build a Worker callback address from the authenticated overlay address.
///
/// Strict external enrollment never trusts a configured callback host. It only
/// reuses the locally bound port and the address assigned by the active
/// libtailscale session.
pub fn advertise_addr_from_overlay(listen_addr: &str, overlay_ip: &str) -> anyhow::Result<String> {
    let listen_addr = listen_addr.trim();
    let overlay_ip = overlay_ip.trim();
    if overlay_ip.is_empty() {
        anyhow::bail!("authenticated overlay address must not be blank");
    }
    if overlay_ip.parse::<IpAddr>().is_err() {
        anyhow::bail!("authenticated overlay address is not a valid IP address");
    }
    let port = if let Some(rest) = listen_addr.strip_prefix('[') {
        rest.split_once(']')
            .and_then(|(_, suffix)| suffix.strip_prefix(':'))
    } else {
        listen_addr.rsplit_once(':').map(|(_, port)| port)
    }
    .map(str::trim)
    .filter(|port| !port.is_empty())
    .ok_or_else(|| anyhow::anyhow!("Worker listen address must include a port: {listen_addr}"))?;
    let host = if overlay_ip.contains(':') && !overlay_ip.starts_with('[') {
        format!("[{overlay_ip}]")
    } else {
        overlay_ip.to_string()
    };
    validate_advertise_addr(&format!("{host}:{port}"))
}

/// The embedded VPN forwards the Worker gRPC listen port, not an arbitrary
/// advertised port. Reject conflicting operator or UI callback settings.
pub fn forwarded_overlay_advertise_addr(
    worker_grpc_addr: &str,
    requested_addr: &str,
    overlay_ip: &str,
) -> anyhow::Result<String> {
    let forwarded_addr = advertise_addr_from_overlay(worker_grpc_addr, overlay_ip)?;
    if !requested_addr.trim().is_empty() {
        let requested_addr = advertise_addr_from_overlay(requested_addr, overlay_ip)?;
        if requested_addr != forwarded_addr {
            anyhow::bail!("Worker callback port does not match the VPN-forwarded gRPC listen port");
        }
    }
    Ok(forwarded_addr)
}

pub async fn login_to_nodepool(
    nodepool_addr: &str,
    username: &str,
    password: &str,
) -> anyhow::Result<String> {
    let username = username.trim();
    if username.is_empty() {
        anyhow::bail!("nodepool login username is required");
    }
    if password.is_empty() {
        anyhow::bail!("nodepool login password is required");
    }
    let endpoint = Endpoint::from_shared(nodepool_endpoint(nodepool_addr))?
        .connect_timeout(Duration::from_secs(5));
    let channel = endpoint.connect().await?;
    let mut client = UserServiceClient::new(channel);
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        client.login(LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("nodepool login timed out after 10 seconds"))??
    .into_inner();
    if !response.success || response.token.trim().is_empty() {
        anyhow::bail!(
            "nodepool login failed: {}",
            if response.status_message.is_empty() {
                "invalid credentials"
            } else {
                response.status_message.as_str()
            }
        );
    }
    Ok(response.token)
}

pub async fn get_provider_worker_dashboard_once(
    endpoint: &str,
    token: &str,
    worker_id: &str,
) -> anyhow::Result<(
    GetProviderWorkerAssignmentsResponse,
    GetProviderEarningsResponse,
)> {
    let endpoint =
        Endpoint::from_shared(nodepool_endpoint(endpoint))?.connect_timeout(Duration::from_secs(5));
    let channel = tokio::time::timeout(Duration::from_secs(10), endpoint.connect())
        .await
        .map_err(|_| anyhow::anyhow!("Nodepool dashboard connection timed out"))??;
    let mut client = MasterNodeServiceClient::new(channel);

    let assignments = tokio::time::timeout(
        Duration::from_secs(10),
        client.get_provider_worker_assignments(
            hivemind_proto::GetProviderWorkerAssignmentsRequest {
                token: token.to_string(),
                worker_id: worker_id.to_string(),
            },
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("Nodepool Worker assignments request timed out"))??
    .into_inner();

    let earnings = tokio::time::timeout(
        Duration::from_secs(10),
        client.get_provider_earnings(GetProviderEarningsRequest {
            token: token.to_string(),
            limit: 100,
        }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("Nodepool provider earnings request timed out"))??
    .into_inner();

    Ok((assignments, earnings))
}

/// Verify that the Nodepool token is valid and that the worker belongs to the
/// account it was issued to. This is the same ownership gate the provider
/// dashboard uses, reduced to a single RPC so local control actions (for
/// example a benchmark rerun) can be authorised without fetching the whole
/// dashboard payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipCheck {
    Owned,
    Unauthorized,
    NotOwned,
    Unavailable,
}

pub async fn verify_worker_ownership(
    endpoint: &str,
    token: &str,
    worker_id: &str,
) -> OwnershipCheck {
    let endpoint = match Endpoint::from_shared(nodepool_endpoint(endpoint)) {
        Ok(endpoint) => endpoint,
        Err(_) => return OwnershipCheck::Unavailable,
    };
    let channel = match tokio::time::timeout(
        Duration::from_secs(10),
        endpoint.connect_timeout(Duration::from_secs(5)).connect(),
    )
    .await
    {
        Ok(Ok(channel)) => channel,
        _ => return OwnershipCheck::Unavailable,
    };
    let mut client = MasterNodeServiceClient::new(channel);
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        client.get_provider_worker_assignments(
            hivemind_proto::GetProviderWorkerAssignmentsRequest {
                token: token.to_string(),
                worker_id: worker_id.to_string(),
            },
        ),
    )
    .await;
    match result {
        Ok(Ok(response)) => {
            let inner = response.into_inner();
            if inner.success && inner.worker_id == worker_id {
                OwnershipCheck::Owned
            } else {
                OwnershipCheck::NotOwned
            }
        }
        Ok(Err(status)) => match status.code() {
            tonic::Code::Unauthenticated => OwnershipCheck::Unauthorized,
            tonic::Code::PermissionDenied => OwnershipCheck::NotOwned,
            _ => OwnershipCheck::Unavailable,
        },
        Err(_) => OwnershipCheck::Unavailable,
    }
}

pub async fn resolve_nodepool_token(
    nodepool_addr: &str,
    worker_id: &str,
    configured_token: Option<&str>,
    login_username: Option<&str>,
    login_password: Option<&str>,
) -> anyhow::Result<String> {
    if let Some(token) = configured_token.map(str::trim).filter(|t| !t.is_empty()) {
        return Ok(token.to_string());
    }
    let username = login_username
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            let id = worker_id.trim();
            if id.is_empty() {
                None
            } else {
                Some(id.to_string())
            }
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "set WORKER_NODEPOOL_TOKEN or WORKER_NODEPOOL_USERNAME/WORKER_NODEPOOL_PASSWORD (or WORKER_USERNAME/WORKER_PASSWORD)"
            )
        })?;
    let password = login_password
        .ok_or_else(|| anyhow::anyhow!("WORKER_NODEPOOL_PASSWORD (or WORKER_PASSWORD) is required when WORKER_NODEPOOL_TOKEN is not set"))?;
    login_to_nodepool(nodepool_addr, &username, password).await
}

pub fn capability_report_to_proto(
    report: &ModelWorkerCapabilityReport,
) -> anyhow::Result<ProtoWorkerCapabilityReport> {
    let (capabilities_json, newer_capabilities_json) = report
        .split_capabilities_json()
        .map_err(|error| anyhow::anyhow!(error))?;
    Ok(ProtoWorkerCapabilityReport {
        protocol_version: report.protocol_version,
        capabilities_json,
        newer_capabilities_json,
        ready: report.ready,
        readiness_reason: report.readiness_reason.clone(),
    })
}

/// Serializes the worker's measured hardware benchmark report into the
/// Nodepool-bound envelope. The report (including its per-component states) is
/// always sent: Nodepool validates it from the raw samples and stores it only
/// when it passes, so an all-not-run report is a legitimate "nothing measured
/// yet" claim rather than a fabricated zero.
///
/// The report is a real, populated value at every call site, so `None` here can
/// only mean serialization failed; that failure is logged with the worker's
/// identity rather than collapsed into an indistinguishable absence.
pub fn benchmark_report_to_proto(
    worker_id: &str,
    report: &hivemind_models::observations::HardwareBenchmarkReport,
) -> Option<ProtoHardwareBenchmarkReport> {
    let payload = match serde_json::to_string(report) {
        Ok(payload) => payload,
        Err(error) => {
            warn!(worker_id = %worker_id, error = %error, "failed to serialize the benchmark report");
            return None;
        }
    };
    Some(ProtoHardwareBenchmarkReport {
        protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
        report_json: payload,
    })
}

/// Serializes a presence-aware resource observation into the Nodepool-bound
/// envelope. `None` means the worker has no usable sample right now, so the
/// field stays absent (a distinct state from an all-absent observation); a
/// serialization failure is logged with the worker's identity rather than
/// collapsed into that absence.
pub fn resource_observation_to_proto(
    worker_id: &str,
    observation: Option<&hivemind_models::observations::ResourceObservation>,
) -> Option<ProtoResourceObservation> {
    let observation = observation?;
    let payload = match serde_json::to_string(observation) {
        Ok(payload) => payload,
        Err(error) => {
            warn!(worker_id = %worker_id, error = %error, "failed to serialize the resource observation");
            return None;
        }
    };
    Some(ProtoResourceObservation {
        protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
        observation_json: payload,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_register_request_with_capability_report(
    worker_id: &str,
    username: &str,
    worker_addr: &str,
    resources: ResourceSpec,
    location: &str,
    token: &str,
    capability_report: Option<ProtoWorkerCapabilityReport>,
    benchmark_report: Option<ProtoHardwareBenchmarkReport>,
    resource_observation: Option<ProtoResourceObservation>,
) -> RegisterWorkerNodeRequest {
    RegisterWorkerNodeRequest {
        username: username.to_string(),
        worker_id: worker_id.to_string(),
        ip: worker_addr.to_string(),
        resources: Some(resource_spec_to_proto(resources)),
        location: location.to_string(),
        token: token.to_string(),
        capability_report,
        benchmark_report,
        resource_observation,
    }
}

pub fn build_register_request(
    worker_id: &str,
    username: &str,
    worker_addr: &str,
    resources: ResourceSpec,
    location: &str,
    token: &str,
    benchmark_report: Option<ProtoHardwareBenchmarkReport>,
) -> RegisterWorkerNodeRequest {
    build_register_request_with_capability_report(
        worker_id,
        username,
        worker_addr,
        resources,
        location,
        token,
        None,
        benchmark_report,
        None,
    )
}

pub fn build_status_request_with_capability_report(
    worker_id: &str,
    status: &str,
    usage: ResourceUsage,
    token: &str,
    capability_report: Option<ProtoWorkerCapabilityReport>,
    benchmark_report: Option<ProtoHardwareBenchmarkReport>,
    resource_observation: Option<ProtoResourceObservation>,
) -> RunningStatusRequest {
    RunningStatusRequest {
        username: worker_id.to_string(),
        worker_id: worker_id.to_string(),
        status: status.to_string(),
        usage: Some(resource_usage_to_proto(usage)),
        token: token.to_string(),
        capability_report,
        benchmark_report,
        resource_observation,
    }
}

pub fn build_status_request(
    worker_id: &str,
    status: &str,
    usage: ResourceUsage,
    token: &str,
) -> RunningStatusRequest {
    build_status_request_with_capability_report(worker_id, status, usage, token, None, None, None)
}

/// Resolves the worker's CPU benchmark thread budget from Nodepool's
/// performance contract. Nodepool is the scheduling authority, so its
/// `max_cpu_threads` bounds how many of the worker's threads a benchmark may
/// use; the worker's own `available_parallelism` caps that in turn. The
/// result is clamped to the contract's valid range so the coordinator never
/// receives a budget it would reject, and is `None` when either side is
/// absent — the coordinator then keeps its own default budget.
fn resolve_cpu_budget(contract_max_threads: Option<i32>, available_threads: u32) -> Option<u32> {
    let contract_max = contract_max_threads.filter(|value| *value > 0)? as u32;
    let max_threads = hivemind_models::observations::BENCHMARK_MAX_THREADS;
    let capped = contract_max.min(max_threads).min(available_threads);
    Some(capped.max(1))
}

/// Fetches Nodepool's performance contract once, authenticated by the worker's
/// token. Returns the contract on success, or `None` when Nodepool is
/// unreachable or reports the contract unsupported — the worker then falls
/// back to its own local budget rather than deferring registration.
pub async fn fetch_performance_contract(
    endpoint: &str,
    token: &str,
) -> Option<hivemind_proto::GetPerformanceContractResponse> {
    let channel = Endpoint::from_shared(nodepool_endpoint(endpoint))
        .ok()?
        .connect_timeout(Duration::from_secs(5))
        .connect()
        .await
        .ok()?;
    let mut client = NodeManagerServiceClient::new(channel);
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        client.get_performance_contract(hivemind_proto::GetPerformanceContractRequest {
            token: token.to_string(),
        }),
    )
    .await
    .ok()?;
    let response = response.ok()?.into_inner();
    response.success.then_some(response)
}

/// Applies Nodepool's performance contract to the benchmark coordinator. This
/// is the production caller of `GetPerformanceContract`: on (re)connect the
/// worker asks Nodepool for the contract and, when it supports the suite,
/// re-bounds the CPU benchmark thread budget to the contract's `max_cpu_threads`
/// (clamped by this host's parallelism). A changed budget invalidates and
/// re-runs the CPU measurement under the new budget; an unsupported or
/// unreachable contract leaves the current budget in place rather than
/// fabricating one.
pub async fn apply_performance_contract(
    executor: &WorkerExecutor,
    worker_id: &str,
    endpoint: &str,
    token: &str,
) {
    let Some(contract) = fetch_performance_contract(endpoint, token).await else {
        return;
    };
    if !contract.supported {
        return;
    }
    let available = crate::benchmark::available_threads();
    let Some(budget) = resolve_cpu_budget(Some(contract.max_cpu_threads), available) else {
        return;
    };
    if executor.benchmark.threads() != budget {
        match executor.benchmark.update_budget(budget) {
            Ok(()) => info!(
                worker_id = %worker_id,
                budget,
                "applied Nodepool CPU budget to the benchmark coordinator"
            ),
            Err(error) => warn!(
                worker_id = %worker_id,
                error = %error,
                "failed to apply the Nodepool CPU budget"
            ),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn register_once(
    endpoint: &str,
    worker_id: &str,
    username: &str,
    worker_addr: &str,
    resources: ResourceSpec,
    location: &str,
    token: &str,
    benchmark_report: Option<ProtoHardwareBenchmarkReport>,
) -> anyhow::Result<()> {
    register_once_with_capability_report(
        endpoint,
        worker_id,
        username,
        worker_addr,
        resources,
        location,
        token,
        None,
        benchmark_report,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn register_once_with_capability_report(
    endpoint: &str,
    worker_id: &str,
    username: &str,
    worker_addr: &str,
    resources: ResourceSpec,
    location: &str,
    token: &str,
    capability_report: Option<ProtoWorkerCapabilityReport>,
    benchmark_report: Option<ProtoHardwareBenchmarkReport>,
    resource_observation: Option<ProtoResourceObservation>,
) -> anyhow::Result<()> {
    let channel = Endpoint::from_shared(nodepool_endpoint(endpoint))?
        .connect_timeout(Duration::from_secs(5))
        .connect()
        .await?;
    let mut client = NodeManagerServiceClient::new(channel);
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        client.register_worker_node(build_register_request_with_capability_report(
            worker_id,
            username,
            worker_addr,
            resources,
            location,
            token,
            capability_report,
            benchmark_report,
            resource_observation,
        )),
    )
    .await
    .map_err(|_| anyhow::anyhow!("worker registration timed out after 10 seconds"))??
    .into_inner();
    if !response.success {
        anyhow::bail!(response.status_message);
    }
    Ok(())
}

/// Classify a Nodepool RPC failure for HTTP callers.
///
/// The Worker control API forwards registration failures to the browser UI,
/// which only redirects to login on HTTP 401. A rejected or expired bearer
/// token must therefore survive the `anyhow` boundary as an authentication
/// failure instead of collapsing into a generic bad gateway. Ownership and
/// authorization rejections arrive as `success=false` responses, not gRPC
/// errors, so they keep their distinct messages.
pub fn is_nodepool_authentication_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<tonic::Status>())
        .any(|status| status.code() == tonic::Code::Unauthenticated)
}

pub async fn report_task_output_once(
    endpoint: &str,
    worker_id: &str,
    token: &str,
    task_id: &str,
    retry_count: i32,
    output: &str,
) -> anyhow::Result<()> {
    if retry_count < 0 {
        anyhow::bail!("retry_count must not be negative");
    }
    let mut client = NodeManagerServiceClient::connect(nodepool_endpoint(endpoint)).await?;
    let response = client
        .task_output_upload(TaskOutputUploadRequest {
            task_id: task_id.to_string(),
            output: output.to_string(),
            token: token.to_string(),
            worker_id: worker_id.to_string(),
            retry_count,
        })
        .await?
        .into_inner();
    if !response.success {
        anyhow::bail!(response.status_message);
    }
    Ok(())
}

pub async fn report_task_result_once(
    endpoint: &str,
    worker_id: &str,
    token: &str,
    task_id: &str,
    retry_count: i32,
    result_torrent: &str,
) -> anyhow::Result<()> {
    if retry_count < 0 {
        anyhow::bail!("retry_count must not be negative");
    }
    let mut client = NodeManagerServiceClient::connect(nodepool_endpoint(endpoint)).await?;
    let response = client
        .task_result_upload(TaskResultUploadRequest {
            task_id: task_id.to_string(),
            result_torrent: result_torrent.to_string(),
            token: token.to_string(),
            worker_id: worker_id.to_string(),
            retry_count,
        })
        .await?
        .into_inner();
    if !response.success {
        anyhow::bail!(response.status_message);
    }
    Ok(())
}

pub async fn report_task_usage_once(
    endpoint: &str,
    worker_id: &str,
    token: &str,
    task_id: &str,
    retry_count: i32,
    usage: ResourceUsage,
) -> anyhow::Result<()> {
    if retry_count < 0 {
        anyhow::bail!("retry_count must not be negative");
    }
    let mut client = NodeManagerServiceClient::connect(nodepool_endpoint(endpoint)).await?;
    let response = client
        .task_usage(TaskUsageRequest {
            task_id: task_id.to_string(),
            usage: Some(resource_usage_to_proto(usage)),
            token: token.to_string(),
            worker_id: worker_id.to_string(),
            retry_count,
            execution_observation: None,
            resource_observation: None,
            usage_received: false,
        })
        .await?
        .into_inner();
    if !response.success {
        anyhow::bail!(response.status_message);
    }
    Ok(())
}

/// The Nodepool token that a Worker loop uses for each attempt.
///
/// A successful registration stores its token in the shared slot. A loop that reads the slot on each
/// attempt uses the token of a later registration, so a Worker whose first token has expired recovers
/// when it registers again, without restarting its loops.
#[derive(Clone)]
pub enum LoopToken {
    /// One token for the whole life of the loop.
    Fixed(String),
    /// The token of the latest registration of `worker_id`. `initial` is used until the slot holds one.
    Registered {
        slot: crate::control_api::SharedRegisteredIdentity,
        worker_id: String,
        initial: String,
    },
}

impl LoopToken {
    pub fn fixed(token: impl Into<String>) -> Self {
        Self::Fixed(token.into())
    }

    pub fn registered(
        slot: crate::control_api::SharedRegisteredIdentity,
        worker_id: &str,
        initial: &str,
    ) -> Self {
        Self::Registered {
            slot,
            worker_id: worker_id.to_string(),
            initial: initial.to_string(),
        }
    }

    /// The token for the next attempt.
    pub fn current(&self) -> String {
        match self {
            Self::Fixed(token) => token.clone(),
            Self::Registered {
                slot,
                worker_id,
                initial,
            } => match crate::control_api::registered_identity_snapshot(slot) {
                Some((token, registered_worker)) if registered_worker == *worker_id => token,
                _ => initial.clone(),
            },
        }
    }
}

pub struct RegistrationLoopConfig {
    pub nodepool_addr: Arc<std::sync::Mutex<String>>,
    pub worker_id: String,
    pub username: String,
    pub worker_addr: Arc<std::sync::Mutex<String>>,
    pub worker_grpc_addr: String,
    pub location: String,
    pub token: LoopToken,
    pub interval: Duration,
    pub require_external_overlay: bool,
}

async fn current_registration_worker_addr(
    registration: &RegistrationLoopConfig,
) -> anyhow::Result<String> {
    let cached_addr = registration
        .worker_addr
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    if !registration.require_external_overlay {
        return Ok(cached_addr);
    }

    let session =
        hivemind_client_runtime::current_vpn_session(hivemind_client_runtime::ClientRole::Worker)
            .await
            .ok_or_else(|| anyhow::anyhow!("authenticated Worker overlay session is not ready"))?;
    if session.transport != hivemind_client_runtime::VpnTransport::Tailscale {
        anyhow::bail!("strict Worker callback requires the embedded libtailscale transport");
    }
    let overlay_ip = session
        .overlay_ip
        .as_deref()
        .filter(|ip| !ip.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("authenticated Worker overlay has no assigned address"))?;
    let current_addr =
        forwarded_overlay_advertise_addr(&registration.worker_grpc_addr, &cached_addr, overlay_ip)?;
    *registration
        .worker_addr
        .lock()
        .unwrap_or_else(|err| err.into_inner()) = current_addr.clone();
    Ok(current_addr)
}

/// Tells Nodepool that this Worker is leaving, so no task is sent to it. Without this, Nodepool
/// finds out only when heartbeats stop.
async fn say_offline(
    client: &mut NodeManagerServiceClient<Channel>,
    executor: &WorkerExecutor,
    registration: &RegistrationLoopConfig,
) {
    let request = build_status_request_with_capability_report(
        &registration.worker_id,
        "OFFLINE",
        executor.get_resource_usage(),
        &registration.token.current(),
        capability_report_to_proto(&executor.dynamic_capability_report()).ok(),
        None,
        None,
    );
    match tokio::time::timeout(Duration::from_secs(2), client.report_status(request)).await {
        Ok(Ok(response)) if response.get_ref().success => {}
        other => warn!(?other, "Nodepool was not told that this Worker is leaving"),
    }
}

pub fn start_registration_loop(
    executor: Arc<WorkerExecutor>,
    registration: RegistrationLoopConfig,
) -> watch::Sender<bool> {
    let (tx, mut rx) = watch::channel(false);
    crate::output_agent::start_output_agent(
        registration.nodepool_addr.clone(),
        registration.worker_id.clone(),
        registration.token.clone(),
        tx.subscribe(),
    );
    tokio::spawn(async move {
        let mut endpoint = String::new();
        let mut client: Option<NodeManagerServiceClient<Channel>> = None;
        let mut registered_worker_addr: Option<String> = None;
        // Last benchmark payload Nodepool accepted. The beat re-sends the report
        // only when this changes, so a measurement that finishes on a live
        // connection is pushed without a re-registration while a stable report
        // is not rewritten every tick.
        let mut last_sent_benchmark: Option<String> = None;
        let mut tick = tokio::time::interval(registration.interval);

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let token = registration.token.current();
                    let configured_addr = registration
                        .nodepool_addr
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .clone();
                    let configured_addr = if registration.require_external_overlay {
                        match hivemind_client_runtime::external_overlay_endpoint(
                            hivemind_client_runtime::ClientRole::Worker,
                            &configured_addr,
                        )
                        .await
                        {
                            Ok(bridge) => {
                                let mut guard = registration
                                    .nodepool_addr
                                    .lock()
                                    .unwrap_or_else(|err| err.into_inner());
                                if *guard != bridge {
                                    *guard = bridge.clone();
                                    client = None;
                                }
                                bridge
                            }
                            Err(error) => {
                                client = None;
                                warn!(
                                    worker_id = %registration.worker_id,
                                    error = %error,
                                    "Strict external overlay is not ready; deferring Worker registration"
                                );
                                continue;
                            }
                        }
                    } else {
                        refresh_nodepool_bridge(&registration.nodepool_addr).await;
                        registration
                            .nodepool_addr
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .clone()
                    };
                    let current_endpoint = nodepool_endpoint(&configured_addr);
                    if endpoint != current_endpoint {
                        endpoint = current_endpoint.clone();
                        client = None;
                    }

                    let worker_addr = match current_registration_worker_addr(&registration).await {
                        Ok(addr) => addr,
                        Err(error) => {
                            client = None;
                            warn!(
                                worker_id = %registration.worker_id,
                                error = %error,
                                "Worker callback is unavailable; deferring registration"
                            );
                            continue;
                        }
                    };
                    let capability_report = match capability_report_to_proto(
                        &executor.dynamic_capability_report(),
                    ) {
                        Ok(report) => report,
                        Err(error) => {
                            warn!("Worker capability report is invalid: {error}");
                            continue;
                        }
                    };
                    if registered_worker_addr.as_deref() != Some(worker_addr.as_str()) {
                        // A changed callback address must be persisted through a fresh
                        // registration; a heartbeat alone leaves Nodepool's old address.
                        client = None;
                    }

                    if client.is_none() {
                        match tokio::time::timeout(
                            Duration::from_secs(10),
                            NodeManagerServiceClient::connect(current_endpoint.clone()),
                        )
                        .await
                        {
                            Ok(Ok(mut connected)) => {
                                let benchmark_report =
                                    benchmark_report_to_proto(
                                        &registration.worker_id,
                                        &executor.benchmark.snapshot(),
                                    );
                                let requested_payload = benchmark_report
                                    .as_ref()
                                    .map(|report| report.report_json.clone());
                                let request = build_register_request_with_capability_report(
                                    &registration.worker_id,
                                    &registration.username,
                                    &worker_addr,
                                    executor.get_resource_spec(),
                                    &registration.location,
                                    &token,
                                    Some(capability_report.clone()),
                                    benchmark_report,
                                    resource_observation_to_proto(
                                    &registration.worker_id,
                                    executor.resource_observation().as_ref(),
                                ),
                                );
                                match tokio::time::timeout(
                                    Duration::from_secs(10),
                                    connected.register_worker_node(request),
                                )
                                .await
                                {
                                    Ok(Ok(response)) if response.get_ref().success => {
                                        info!("Worker {} registered with nodepool {}", registration.worker_id, current_endpoint);
                                        registered_worker_addr = Some(worker_addr.clone());
                                        last_sent_benchmark = requested_payload;
                                        // On (re)connect, fetch Nodepool's performance contract
                                        // and apply its CPU thread budget to the benchmark
                                        // coordinator. Nodepool is the scheduling authority, so
                                        // its max_cpu_threads bounds how many of this worker's
                                        // threads a benchmark may use. Spawned so a slow or
                                        // unreachable Nodepool never delays the registration
                                        // loop's first heartbeat.
                                        let endpoint = current_endpoint.clone();
                                        let token = token.clone();
                                        let worker_id = registration.worker_id.clone();
                                        let executor = Arc::clone(&executor);
                                        tokio::spawn(async move {
                                            apply_performance_contract(
                                                &executor,
                                                &worker_id,
                                                &endpoint,
                                                &token,
                                            )
                                            .await;
                                        });
                                        client = Some(connected);
                                    }
                                    Ok(Ok(response)) => warn!("Worker registration rejected: {}", response.get_ref().status_message),
                                    Ok(Err(e)) => warn!("Worker registration failed: {}", e),
                                    Err(_) => warn!("Worker registration timed out after 10 seconds"),
                                }
                            }
                            Ok(Err(e)) => warn!("Nodepool connection failed: {}", e),
                            Err(_) => warn!("Nodepool connection timed out after 10 seconds"),
                        }
                    }

                    if let Some(connected) = client.as_mut() {
                        // Push a benchmark report on the periodic beat only when
                        // it has changed since Nodepool last accepted one, so a
                        // measurement finishing on a live connection is recorded
                        // without a re-registration.
                        let benchmark_snapshot =
                            benchmark_report_to_proto(
                                &registration.worker_id,
                                &executor.benchmark.snapshot(),
                            );
                        let current_payload =
                            benchmark_snapshot.as_ref().map(|report| report.report_json.clone());
                        let usage = executor.get_resource_usage();
                        let availability = executor.sharing_status();
                        let request = build_status_request_with_capability_report(
                            &registration.worker_id,
                            if availability.accepts_tasks { "IDLE" } else { "BUSY" },
                            usage,
                            &token,
                            Some(capability_report),
                            benchmark_snapshot.filter(|_| current_payload != last_sent_benchmark),
                            resource_observation_to_proto(
                                    &registration.worker_id,
                                    executor.resource_observation().as_ref(),
                                ),
                        );
                        match tokio::time::timeout(
                            Duration::from_secs(10),
                            connected.report_status(request),
                        )
                        .await
                        {
                            Ok(Ok(response)) if response.get_ref().success => {
                                last_sent_benchmark = current_payload;
                            }
                            Ok(Ok(response)) => {
                                warn!("Worker heartbeat rejected: {}", response.get_ref().status_message);
                                client = None;
                            }
                            Ok(Err(e)) => {
                                warn!("Worker heartbeat failed: {}", e);
                                client = None;
                            }
                            Err(_) => {
                                warn!("Worker heartbeat timed out after 10 seconds");
                                client = None;
                            }
                        }
                    }
                }
                _ = rx.changed() => {
                    if *rx.borrow() {
                        info!("Worker registration loop shutting down");
                        if let Some(connected) = client.as_mut() {
                            say_offline(connected, &executor, &registration).await;
                        }
                        break;
                    }
                }
            }
        }
    });
    tx
}

#[derive(Clone)]
pub struct SessionLoopConfig {
    pub nodepool_addr: Arc<std::sync::Mutex<String>>,
    pub worker_id: String,
    pub username: String,
    pub client_instance_id: String,
    pub token: LoopToken,
    pub interval: Duration,
    pub service: Arc<GrpcWorkerNodeService>,
    pub require_external_overlay: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionRunOutcome {
    Reconnect,
    Terminal,
    Shutdown,
    /// The hello carried no resume token and Nodepool refused it while a previous
    /// session's record for this identity is still live. Retry after a wait.
    ResumeWait,
}

/// Nodepool keeps a silent session's resume record for 240 s after its last
/// heartbeat (client-core `DEFAULT_RESUME_TTL_SECS`). worker-executor does not
/// depend on client-core, so that figure is restated here. The wait runs past it
/// so a refused hello is retried until the stale record has expired.
const TOKENLESS_RESUME_WAIT_WINDOW: Duration = Duration::from_secs(300);
const TOKENLESS_RESUME_WAIT_MAX_BACKOFF: Duration = Duration::from_secs(30);
/// The part of Nodepool's refusal text that names a resume token (client-core
/// `SessionError::InvalidResumeToken`). Authorization refusals do not contain it.
const SERVER_RESUME_REJECTION_MARKER: &str = "resume token";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenRejection {
    /// The hello carried no resume token and Nodepool still holds a live record
    /// for this session identity, so the Worker waits for that record to expire.
    ResumeWait,
    Terminal,
}

fn classify_session_open_rejection(
    code: tonic::Code,
    message: &str,
    sent_resume_token: bool,
) -> OpenRejection {
    if !sent_resume_token
        && code == tonic::Code::PermissionDenied
        && message.contains(SERVER_RESUME_REJECTION_MARKER)
    {
        OpenRejection::ResumeWait
    } else {
        OpenRejection::Terminal
    }
}

/// The next wait after a refused hello, or `None` once the resume window has closed.
fn resume_wait_after(elapsed: Duration, current: Duration) -> Option<Duration> {
    if elapsed >= TOKENLESS_RESUME_WAIT_WINDOW {
        None
    } else {
        Some((current * 2).min(TOKENLESS_RESUME_WAIT_MAX_BACKOFF))
    }
}

/// Session loops running in this process, counted per Worker id from the moment
/// they start until their task ends.
fn live_session_loops() -> &'static std::sync::Mutex<std::collections::HashMap<String, usize>> {
    static LIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, usize>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Counts one running session loop for a Worker until it is dropped.
struct LiveSessionLoop {
    worker_id: String,
}

fn register_live_session_loop(worker_id: &str) -> LiveSessionLoop {
    let mut loops = live_session_loops()
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    *loops.entry(worker_id.to_string()).or_insert(0) += 1;
    LiveSessionLoop {
        worker_id: worker_id.to_string(),
    }
}

impl Drop for LiveSessionLoop {
    fn drop(&mut self) {
        let mut loops = live_session_loops()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let remove = match loops.get_mut(&self.worker_id) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            None => false,
        };
        if remove {
            loops.remove(&self.worker_id);
        }
    }
}

/// Whether a session loop for this Worker is already running in this process.
pub(crate) fn has_live_session_loop(worker_id: &str) -> bool {
    live_session_loops()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .contains_key(worker_id)
}

pub fn start_session_loop(
    executor: Arc<WorkerExecutor>,
    config: SessionLoopConfig,
) -> watch::Sender<bool> {
    let (tx, mut shutdown) = watch::channel(false);
    // Counted before the task runs, so a registration that arrives right after this
    // call sees the loop instead of opening a second session for the same Worker.
    let live = register_live_session_loop(&config.worker_id);
    tokio::spawn(async move {
        let _live = live;
        let mut resume_token = None;
        let mut last_received_sequence = 0;
        let mut backoff = Duration::from_secs(1);
        let mut resume_wait_started: Option<std::time::Instant> = None;
        loop {
            let result = run_worker_session(
                executor.clone(),
                &config,
                &mut resume_token,
                &mut last_received_sequence,
                &mut resume_wait_started,
                &mut shutdown,
            )
            .await;
            let wait = match result {
                Ok(SessionRunOutcome::Shutdown) | Ok(SessionRunOutcome::Terminal) => break,
                Ok(SessionRunOutcome::Reconnect) => {
                    resume_wait_started = None;
                    backoff = Duration::from_secs(1);
                    backoff
                }
                Ok(SessionRunOutcome::ResumeWait) => {
                    let started = *resume_wait_started.get_or_insert_with(std::time::Instant::now);
                    let Some(next) = resume_wait_after(started.elapsed(), backoff) else {
                        warn!(
                            worker_id = %config.worker_id,
                            "Worker outbound session was still refused when its resume window closed; stopping until the next registration"
                        );
                        break;
                    };
                    backoff = next;
                    backoff
                }
                Err(error) => {
                    warn!(
                        worker_id = %config.worker_id,
                        error = %error,
                        "Worker outbound session attempt failed; retrying with backoff"
                    );
                    backoff = (backoff + backoff).min(Duration::from_secs(30));
                    backoff
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                changed = shutdown.changed() => {
                    if changed.is_ok() && *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
        info!(worker_id = %config.worker_id, "Worker outbound session loop stopped");
    });
    tx
}

async fn run_worker_session(
    executor: Arc<WorkerExecutor>,
    config: &SessionLoopConfig,
    resume_token: &mut Option<String>,
    last_received_sequence: &mut u64,
    resume_wait_started: &mut Option<std::time::Instant>,
    shutdown: &mut watch::Receiver<bool>,
) -> anyhow::Result<SessionRunOutcome> {
    let configured_addr = config
        .nodepool_addr
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let configured_addr = if config.require_external_overlay {
        let bridge = hivemind_client_runtime::external_overlay_endpoint(
            hivemind_client_runtime::ClientRole::Worker,
            &configured_addr,
        )
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
        let mut guard = config
            .nodepool_addr
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *guard = bridge.clone();
        bridge
    } else {
        refresh_nodepool_bridge(&config.nodepool_addr).await;
        config
            .nodepool_addr
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    };
    if configured_addr.trim().is_empty() {
        anyhow::bail!("Worker session Nodepool endpoint is unavailable");
    }
    let endpoint = nodepool_endpoint(&configured_addr);
    let endpoint_builder =
        Endpoint::from_shared(endpoint.clone())?.connect_timeout(Duration::from_secs(10));
    let channel =
        match tokio::time::timeout(Duration::from_secs(10), endpoint_builder.connect()).await {
            Ok(Ok(channel)) => channel,
            Ok(Err(error)) => anyhow::bail!("Worker session connection failed: {error}"),
            Err(_) => anyhow::bail!("Worker session connection timed out"),
        };
    let mut client = WorkerSessionServiceClient::new(channel)
        .max_decoding_message_size(hivemind_proto::WORKER_SESSION_FRAME_MAX_BYTES)
        .max_encoding_message_size(hivemind_proto::WORKER_SESSION_FRAME_MAX_BYTES);
    let (sender, receiver) = mpsc::channel(64);
    let capability_report = capability_report_to_proto(&executor.dynamic_capability_report())?;
    let sent_resume_token = resume_token.is_some();
    send_client_frame(
        &sender,
        WorkerSessionClientFrame {
            frame: Some(worker_session_client_frame::Frame::Hello(
                WorkerSessionHello {
                    protocol_version: hivemind_proto::WORKER_SESSION_PROTOCOL_VERSION,
                    token: config.token.current(),
                    worker_id: config.worker_id.clone(),
                    owner: config.username.clone(),
                    client_instance_id: config.client_instance_id.clone(),
                    capability_report: Some(capability_report),
                    resume_token: resume_token.clone().unwrap_or_default(),
                    last_received_sequence: *last_received_sequence,
                },
            )),
        },
    )
    .await?;
    let response = match tokio::time::timeout(
        Duration::from_secs(10),
        client.open_session(tonic::Request::new(ReceiverStream::new(receiver))),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(status)) => match classify_session_open_rejection(
            status.code(),
            status.message(),
            sent_resume_token,
        ) {
            OpenRejection::ResumeWait => {
                // Expected after a restart: the wait is designed, and each retry is only a progress note.
                info!(
                    worker_id = %config.worker_id,
                    reason = %sanitize_status_reason(status.message(), &config.token.current()),
                    "Worker outbound session was refused while Nodepool still holds its previous resume record; retrying after the window"
                );
                return Ok(SessionRunOutcome::ResumeWait);
            }
            OpenRejection::Terminal if is_terminal_session_status(&status) => {
                warn!(
                    worker_id = %config.worker_id,
                    code = ?status.code(),
                    reason = %sanitize_status_reason(status.message(), &config.token.current()),
                    "Worker outbound session was rejected by Nodepool; not retrying"
                );
                return Ok(SessionRunOutcome::Terminal);
            }
            OpenRejection::Terminal => anyhow::bail!("Worker session open failed: {status}"),
        },
        Err(_) => anyhow::bail!("Worker session open timed out"),
    };
    let mut inbound = response.into_inner();
    let welcome = tokio::time::timeout(Duration::from_secs(10), inbound.message())
        .await
        .map_err(|_| anyhow::anyhow!("Worker session welcome timed out"))??
        .ok_or_else(|| anyhow::anyhow!("Worker session closed before welcome"))?;
    hivemind_proto::validate_worker_session_server_frame(&welcome)
        .map_err(|message| anyhow::anyhow!(message))?;
    let Some(worker_session_server_frame::Frame::Welcome(welcome)) = welcome.frame else {
        anyhow::bail!("Worker session did not return a welcome frame");
    };
    if !welcome.success
        || welcome.worker_id != config.worker_id
        || welcome.owner != config.username
        || welcome.client_instance_id != config.client_instance_id
    {
        anyhow::bail!("Worker session welcome identity was rejected");
    }
    if welcome.resume_token.trim().is_empty() {
        anyhow::bail!("Worker session welcome did not include resume state");
    }
    *resume_token = Some(welcome.resume_token);
    // An opened session ends any earlier wait, so a later refusal gets a full window.
    *resume_wait_started = None;

    let mut heartbeat = tokio::time::interval(config.interval.max(Duration::from_secs(1)));
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    let _ = send_client_frame(
                        &sender,
                        WorkerSessionClientFrame {
                            frame: Some(worker_session_client_frame::Frame::Close(
                                WorkerSessionClose { reason: "shutdown".into() },
                            )),
                        },
                    ).await;
                    return Ok(SessionRunOutcome::Shutdown);
                }
            }
            message = inbound.message() => {
                let Some(frame) = message? else {
                    return Ok(SessionRunOutcome::Reconnect);
                };
                hivemind_proto::validate_worker_session_server_frame(&frame)
                    .map_err(|message| anyhow::anyhow!(message))?;
                match frame.frame {
                    Some(worker_session_server_frame::Frame::Task(task)) => {
                        let Some(request) = task.request else {
                            anyhow::bail!("Worker session task is missing its request");
                        };
                        *last_received_sequence = (*last_received_sequence).max(task.delivery_sequence);
                        let task_sender = sender.clone();
                        let service = config.service.clone();
                        tokio::spawn(async move {
                            process_session_task(service, task_sender, task.delivery_sequence, request).await;
                        });
                    }
                    Some(worker_session_server_frame::Frame::Cancel(cancel)) => {
                        let Some(request) = cancel.request else {
                            anyhow::bail!("Worker session cancellation is missing its request");
                        };
                        *last_received_sequence =
                            (*last_received_sequence).max(cancel.delivery_sequence);
                        let task_id = request.task_id.clone();
                        let attempt_id = request.attempt_id.clone();
                        let idempotency_key = request.idempotency_key.clone();
                        let task_sender = sender.clone();
                        let service = config.service.clone();
                        tokio::spawn(async move {
                            match WorkerNodeService::stop_task_execution(
                                service.as_ref(),
                                tonic::Request::new(request),
                            )
                            .await
                            {
                                Ok(_) => {
                                    let _ = send_client_frame(
                                        &task_sender,
                                        WorkerSessionClientFrame {
                                            frame: Some(
                                                worker_session_client_frame::Frame::CancelAck(
                                                    WorkerSessionCancelAck {
                                                        delivery_sequence: cancel.delivery_sequence,
                                                        task_id,
                                                        attempt_id,
                                                        idempotency_key,
                                                    },
                                                ),
                                            ),
                                        },
                                    )
                                    .await;
                                }
                                Err(status) => {
                                    warn!(
                                        task_id = %task_id,
                                        code = ?status.code(),
                                        "Worker session cancellation could not be applied"
                                    );
                                    let _ = send_client_frame(
                                        &task_sender,
                                        WorkerSessionClientFrame {
                                            frame: Some(worker_session_client_frame::Frame::Close(
                                                WorkerSessionClose {
                                                    reason: "cancellation request failed".into(),
                                                },
                                            )),
                                        },
                                    )
                                    .await;
                                }
                            }
                        });
                    }
                    Some(worker_session_server_frame::Frame::Heartbeat(heartbeat)) => {
                        *last_received_sequence = (*last_received_sequence).max(heartbeat.last_received_sequence);
                    }
                    Some(worker_session_server_frame::Frame::Error(error)) => {
                        if error.terminal {
                            return Ok(SessionRunOutcome::Terminal);
                        }
                    }
                    Some(worker_session_server_frame::Frame::Close(_)) => {
                        return Ok(SessionRunOutcome::Reconnect);
                    }
                    Some(worker_session_server_frame::Frame::Welcome(_)) => {
                        anyhow::bail!("Worker session returned a duplicate welcome frame");
                    }
                    None => anyhow::bail!("Worker session returned an empty frame"),
                }
            }
            _ = heartbeat.tick() => {
                let current_addr = if config.require_external_overlay {
                    let configured_addr = config
                        .nodepool_addr
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    match hivemind_client_runtime::external_overlay_endpoint(
                        hivemind_client_runtime::ClientRole::Worker,
                        &configured_addr,
                    )
                    .await
                    {
                        Ok(bridge) => {
                            let mut guard = config
                                .nodepool_addr
                                .lock()
                                .unwrap_or_else(|error| error.into_inner());
                            *guard = bridge.clone();
                            bridge
                        }
                        Err(error) => {
                            warn!(
                                worker_id = %config.worker_id,
                                error = %error,
                                "Strict external overlay is no longer ready; reconnecting Worker session"
                            );
                            return Ok(SessionRunOutcome::Reconnect);
                        }
                    }
                } else {
                    refresh_nodepool_bridge(&config.nodepool_addr).await;
                    config
                        .nodepool_addr
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone()
                };
                if current_addr.trim().is_empty()
                    || nodepool_endpoint(&current_addr) != endpoint
                {
                    return Ok(SessionRunOutcome::Reconnect);
                }
                send_client_frame(
                    &sender,
                    WorkerSessionClientFrame {
                        frame: Some(worker_session_client_frame::Frame::Heartbeat(
                            WorkerSessionHeartbeat {
                                last_received_sequence: *last_received_sequence,
                            },
                        )),
                    },
                )
                .await?;
            }
        }
    }
}

async fn process_session_task(
    service: Arc<GrpcWorkerNodeService>,
    sender: mpsc::Sender<WorkerSessionClientFrame>,
    delivery_sequence: u64,
    request: ExecuteTaskRequest,
) {
    if request.task_id.trim().is_empty()
        || request.execution_id.trim().is_empty()
        || request.attempt_id.trim().is_empty()
        || request.idempotency_key.trim().is_empty()
        || request.request_digest.trim().is_empty()
    {
        tracing::warn!(
            task_id = %request.task_id,
            "Worker session task has invalid execution identity"
        );
        if !request.task_id.trim().is_empty() {
            let _ = send_client_frame(
                &sender,
                WorkerSessionClientFrame {
                    frame: Some(worker_session_client_frame::Frame::Result(
                        WorkerSessionResult {
                            delivery_sequence,
                            task_id: request.task_id.clone(),
                            response: Some(failed_session_response(&request)),
                        },
                    )),
                },
            )
            .await;
        }
        return;
    }
    if send_client_frame(
        &sender,
        WorkerSessionClientFrame {
            frame: Some(worker_session_client_frame::Frame::Ack(WorkerSessionAck {
                delivery_sequence,
                task_id: request.task_id.clone(),
                attempt_id: request.attempt_id.clone(),
                idempotency_key: request.idempotency_key.clone(),
            })),
        },
    )
    .await
    .is_err()
    {
        return;
    }
    let response = match WorkerNodeService::execute_task(
        service.as_ref(),
        tonic::Request::new(request.clone()),
    )
    .await
    {
        Ok(response) => response.into_inner(),
        Err(status) => {
            tracing::warn!(
                task_id = %request.task_id,
                code = ?status.code(),
                "Worker session task execution was rejected"
            );
            failed_session_response(&request)
        }
    };
    let _ = send_client_frame(
        &sender,
        WorkerSessionClientFrame {
            frame: Some(worker_session_client_frame::Frame::Result(
                WorkerSessionResult {
                    delivery_sequence,
                    task_id: request.task_id,
                    response: Some(response),
                },
            )),
        },
    )
    .await;
}

fn failed_session_response(request: &ExecuteTaskRequest) -> ExecuteTaskResponse {
    ExecuteTaskResponse {
        success: false,
        status_message: "Worker execution failed".into(),
        execution_id: request.execution_id.clone(),
        attempt_id: request.attempt_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        request_digest: request.request_digest.clone(),
        ..ExecuteTaskResponse::default()
    }
}

async fn send_client_frame(
    sender: &mpsc::Sender<WorkerSessionClientFrame>,
    frame: WorkerSessionClientFrame,
) -> anyhow::Result<()> {
    hivemind_proto::validate_worker_session_client_frame(&frame)
        .map_err(|message| anyhow::anyhow!(message))?;
    sender
        .send(frame)
        .await
        .map_err(|_| anyhow::anyhow!("Worker session stream is closed"))
}

async fn refresh_nodepool_bridge(nodepool_addr: &Arc<std::sync::Mutex<String>>) {
    if let Some(session) =
        hivemind_client_runtime::current_vpn_session(hivemind_client_runtime::ClientRole::Worker)
            .await
    {
        if let Some(bridge) = session.bridge_endpoint() {
            let mut guard = nodepool_addr
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *guard = bridge;
        }
    }
}

const SESSION_REJECTION_REASON_MAX_CHARS: usize = 160;

/// Bounded, credential-free reason for a terminal session rejection.
///
/// The configured bearer token never appears in the result, control
/// characters and newlines are collapsed so log injectors cannot forge
/// lines, and the message is capped so Nodepool error text cannot flood
/// the Worker log. `Status` display/debug output and metadata are never
/// included; callers log the tonic code separately.
fn sanitize_status_reason(status_message: &str, token: &str) -> String {
    let collapsed = status_message
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let mut collapsed = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed_token = token.trim();
    if !trimmed_token.is_empty() && !collapsed.is_empty() {
        // Remove any accidental echo of the credential before bounding.
        collapsed = collapsed.replace(trimmed_token, "<redacted>");
    }
    let truncated: String = collapsed
        .chars()
        .take(SESSION_REJECTION_REASON_MAX_CHARS)
        .collect();
    let bounded = if truncated.chars().count() < collapsed.chars().count() {
        format!("{truncated}…")
    } else {
        truncated
    };
    if bounded.trim().is_empty() {
        "(no reason provided)".to_string()
    } else {
        bounded
    }
}

fn is_terminal_session_status(status: &tonic::Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::Unauthenticated
            | tonic::Code::PermissionDenied
            | tonic::Code::InvalidArgument
            | tonic::Code::Unimplemented
    )
}

fn replace_unspecified_host_for_local_client(addr: &str) -> String {
    addr.strip_prefix("0.0.0.0:")
        .map(|port| format!("127.0.0.1:{port}"))
        .unwrap_or_else(|| addr.to_string())
}

fn has_unspecified_host(addr: &str) -> bool {
    addr.strip_prefix("0.0.0.0:").is_some() || addr.strip_prefix("[::]:").is_some()
}

fn resource_spec_to_proto(spec: ResourceSpec) -> ProtoResourceSpec {
    ProtoResourceSpec {
        cpu_cores: spec.cpu_cores,
        memory_mb: spec.memory_mb,
        gpu_count: spec.gpu_count,
        gpu_name: spec.gpu_name,
        vram_mb: spec.vram_mb,
        cpu_score: spec.cpu_score,
        gpu_score: spec.gpu_score,
        storage_total_gb: spec.storage_total_gb,
        storage_available_gb: spec.storage_available_gb,
        score_suite: None,
    }
}

fn resource_usage_to_proto(usage: ResourceUsage) -> ProtoResourceUsage {
    ProtoResourceUsage {
        cpu_percent: usage.cpu_percent as f32,
        memory_percent: usage.memory_percent as f32,
        gpu_percent: usage.gpu_percent as f32,
        vram_percent: usage.vram_percent as f32,
        storage_percent: usage.storage_percent as f32,
    }
}

#[cfg(test)]
mod tests {
    use crate::WorkerExecutor;
    use hivemind_config::HivemindConfig;
    use hivemind_models::{ResourceSpec, ResourceUsage};
    use hivemind_proto::{
        node_manager_service_server::{NodeManagerService, NodeManagerServiceServer},
        GetPerformanceContractRequest, GetPerformanceContractResponse, ListWorkersRequest,
        ListWorkersResponse, RemoveWorkerRequest, RunningStatusResponse, StatusResponse,
        TaskOutputUploadRequest, TaskOutputUploadResponse, TaskResultUploadRequest,
        TaskResultUploadResponse, TaskUsageRequest, TaskUsageResponse,
        ValidateGeneralComputeTransferLeaseRequest,
    };
    use std::net::SocketAddr;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tonic::{Request, Response, Status};

    #[test]
    fn nodepool_endpoint_adds_http_scheme_and_replaces_unspecified_host() {
        assert_eq!(
            super::nodepool_endpoint("0.0.0.0:50051"),
            "http://127.0.0.1:50051"
        );
        assert_eq!(
            super::nodepool_endpoint("127.0.0.1:50051"),
            "http://127.0.0.1:50051"
        );
        assert_eq!(
            super::nodepool_endpoint("http://nodepool:50051"),
            "http://nodepool:50051"
        );
    }

    #[test]
    fn sanitize_status_reason_redacts_the_configured_token() {
        let reason = super::sanitize_status_reason(
            "Invalid Worker session token eyJabc.def.ghi was rejected",
            "eyJabc.def.ghi",
        );
        assert!(!reason.contains("eyJabc.def.ghi"));
        assert!(reason.contains("<redacted>"));
    }

    #[test]
    fn nodepool_authentication_errors_survive_the_anyhow_boundary() {
        let unauthenticated: anyhow::Error = tonic::Status::unauthenticated("Invalid token").into();
        let unavailable: anyhow::Error = tonic::Status::unavailable("nodepool is down").into();
        let plain = anyhow::anyhow!("worker registration timed out after 10 seconds");

        assert!(super::is_nodepool_authentication_error(&unauthenticated));
        // Transport and timeout failures must keep their generic mapping so
        // the UI does not log users out during a Nodepool outage.
        assert!(!super::is_nodepool_authentication_error(&unavailable));
        assert!(!super::is_nodepool_authentication_error(&plain));

        let wrapped = anyhow::Error::new(tonic::Status::unauthenticated("Invalid token"))
            .context("register_worker_node rpc failed");
        assert!(super::is_nodepool_authentication_error(&wrapped));
    }

    #[test]
    fn sanitize_status_reason_collapses_control_characters_and_newlines() {
        let reason = super::sanitize_status_reason("line one\r\nline two\u{0007}END", "");
        assert!(!reason.contains('\r'));
        assert!(!reason.contains('\n'));
        assert!(!reason.contains('\u{0007}'));
        assert_eq!(reason, "line one line two END");
    }

    #[test]
    fn sanitize_status_reason_bounds_long_messages() {
        let long = "x".repeat(super::SESSION_REJECTION_REASON_MAX_CHARS + 200);
        let reason = super::sanitize_status_reason(&long, "");
        assert_eq!(
            reason.chars().count(),
            super::SESSION_REJECTION_REASON_MAX_CHARS + 1
        );
        assert!(reason.ends_with('…'));
    }

    #[test]
    fn sanitize_status_reason_reports_placeholder_for_empty_input() {
        assert_eq!(
            super::sanitize_status_reason("", ""),
            "(no reason provided)"
        );
        assert_eq!(
            super::sanitize_status_reason("   \n\t ", ""),
            "(no reason provided)"
        );
    }

    #[test]
    fn advertise_addr_requires_reachable_address_for_unspecified_listener() {
        let error = super::advertise_addr("0.0.0.0:50053", None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("WORKER_ADVERTISE_ADDR"));
        assert_eq!(
            super::advertise_addr("192.0.2.10:50053", None).unwrap(),
            "192.0.2.10:50053"
        );
        assert_eq!(
            super::advertise_addr("0.0.0.0:50053", Some("worker.local:50053".to_string())).unwrap(),
            "worker.local:50053"
        );
    }

    #[test]
    fn overlay_advertise_address_uses_only_the_bound_port() {
        assert_eq!(
            super::advertise_addr_from_overlay("0.0.0.0:50053", "100.64.0.20").unwrap(),
            "100.64.0.20:50053"
        );
        assert_eq!(
            super::advertise_addr_from_overlay("[::]:50054", "fd7a:115c:a1e0::20").unwrap(),
            "[fd7a:115c:a1e0::20]:50054"
        );
        assert!(super::advertise_addr_from_overlay("0.0.0.0:50053", "").is_err());
    }

    #[test]
    fn forwarded_overlay_callback_refreshes_ip_but_rejects_wrong_port() {
        assert_eq!(
            super::forwarded_overlay_advertise_addr(
                "0.0.0.0:15054",
                "100.64.0.15:15054",
                "100.64.0.16",
            )
            .unwrap(),
            "100.64.0.16:15054"
        );
        assert!(super::forwarded_overlay_advertise_addr(
            "0.0.0.0:15054",
            "100.64.0.15:50053",
            "100.64.0.16",
        )
        .is_err());
        assert!(super::forwarded_overlay_advertise_addr("0.0.0.0:15054", "", "not-an-ip").is_err());
    }

    #[test]
    fn build_register_request_carries_resources() {
        let spec = ResourceSpec {
            cpu_cores: 8,
            memory_mb: 32768,
            gpu_count: 1,
            gpu_name: "RTX".into(),
            vram_mb: 12288,
            cpu_score: 800,
            gpu_score: 1200,
            storage_total_gb: 1000,
            storage_available_gb: 500,
        };

        let request = super::build_register_request(
            "worker-1",
            "worker-1",
            "127.0.0.1:50053",
            spec,
            "local",
            "token",
            None,
        );
        let resources = request.resources.unwrap();

        assert_eq!(request.worker_id, "worker-1");
        assert_eq!(request.username, "worker-1");
        assert_eq!(request.ip, "127.0.0.1:50053");
        assert_eq!(request.token, "token");
        assert_eq!(resources.cpu_cores, 8);
        assert_eq!(resources.memory_mb, 32768);
        assert_eq!(resources.vram_mb, 12288);
        assert!(request.benchmark_report.is_none());
    }

    #[test]
    fn build_status_request_carries_usage() {
        let usage = ResourceUsage {
            cpu_percent: 10.5,
            memory_percent: 30.0,
            gpu_percent: 40.0,
            vram_percent: 50.0,
            storage_percent: 60.0,
        };

        let request = super::build_status_request("worker-1", "IDLE", usage, "token");
        let usage = request.usage.unwrap();

        assert_eq!(request.username, "worker-1");
        assert_eq!(request.worker_id, "worker-1");
        assert_eq!(request.status, "IDLE");
        assert_eq!(request.token, "token");
        assert_eq!(usage.cpu_percent, 10.5);
        assert_eq!(usage.storage_percent, 60.0);
    }

    #[tokio::test]
    async fn report_task_output_once_sends_worker_scoped_rpc() {
        let (addr, mut reports) = match fake_node_manager_report_server().await {
            Some(parts) => parts,
            None => return,
        };

        super::report_task_output_once(
            &addr.to_string(),
            "worker-report-1",
            "worker-token-1",
            "task-report-1",
            0,
            "stdout payload",
        )
        .await
        .unwrap();

        let request = tokio::time::timeout(Duration::from_secs(2), reports.output_rx.recv())
            .await
            .expect("node manager should receive output report")
            .expect("report channel should stay open");
        assert_eq!(request.worker_id, "worker-report-1");
        assert_eq!(request.task_id, "task-report-1");
        assert_eq!(request.token, "worker-token-1");
        assert_eq!(request.retry_count, 0);
        assert_eq!(request.output, "stdout payload");
    }

    #[tokio::test]
    async fn report_task_result_once_sends_worker_scoped_rpc() {
        let (addr, mut reports) = match fake_node_manager_report_server().await {
            Some(parts) => parts,
            None => return,
        };

        super::report_task_result_once(
            &addr.to_string(),
            "worker-report-2",
            "worker-token-2",
            "task-report-2",
            0,
            "btih:result-ref",
        )
        .await
        .unwrap();

        let request = tokio::time::timeout(Duration::from_secs(2), reports.result_rx.recv())
            .await
            .expect("node manager should receive result report")
            .expect("report channel should stay open");
        assert_eq!(request.worker_id, "worker-report-2");
        assert_eq!(request.task_id, "task-report-2");
        assert_eq!(request.token, "worker-token-2");
        assert_eq!(request.retry_count, 0);
        assert_eq!(request.result_torrent, "btih:result-ref");
    }

    #[tokio::test]
    async fn report_task_usage_once_sends_worker_scoped_rpc() {
        let (addr, mut reports) = match fake_node_manager_report_server().await {
            Some(parts) => parts,
            None => return,
        };

        super::report_task_usage_once(
            &addr.to_string(),
            "worker-report-3",
            "worker-token-3",
            "task-report-3",
            0,
            ResourceUsage {
                cpu_percent: 11.0,
                memory_percent: 22.0,
                gpu_percent: 33.0,
                vram_percent: 44.0,
                storage_percent: 55.0,
            },
        )
        .await
        .unwrap();

        let request = tokio::time::timeout(Duration::from_secs(2), reports.usage_rx.recv())
            .await
            .expect("node manager should receive usage report")
            .expect("report channel should stay open");
        let usage = request.usage.unwrap();
        assert_eq!(request.worker_id, "worker-report-3");
        assert_eq!(request.task_id, "task-report-3");
        assert_eq!(request.token, "worker-token-3");
        assert_eq!(request.retry_count, 0);
        assert_eq!(usage.cpu_percent, 11.0);
        assert_eq!(usage.vram_percent, 44.0);
    }

    fn transfer_authority_request() -> ValidateGeneralComputeTransferLeaseRequest {
        ValidateGeneralComputeTransferLeaseRequest {
            token: "signed-worker-execution-token".into(),
            task_id: "task-transfer-1".into(),
            worker_id: "worker-transfer-1".into(),
            execution_id: "execution-transfer-1".into(),
            attempt_id: "attempt-transfer-1".into(),
            transfer_generation: 17,
            idempotency_key: "idempotency-transfer-1".into(),
            request_digest: format!("sha256:{}", "a".repeat(64)),
        }
    }

    #[tokio::test]
    async fn nodepool_transfer_lease_authority_forwards_the_complete_request() {
        let (addr, mut reports) = match fake_node_manager_server(AuthorityBehavior::Active).await {
            Some(parts) => parts,
            None => return,
        };
        let authority = super::NodepoolTransferLeaseAuthority::new(addr.to_string());
        let expected = transfer_authority_request();

        super::TransferLeaseAuthority::validate(&authority, expected.clone())
            .await
            .expect("active Nodepool lease should authorize transfer");

        let captured = tokio::time::timeout(Duration::from_secs(2), reports.authority_rx.recv())
            .await
            .expect("Nodepool should receive the authority request")
            .expect("authority request channel should remain open");
        assert_eq!(captured, expected);
    }

    #[tokio::test]
    async fn nodepool_transfer_lease_authority_maps_rejection_to_denied() {
        let (addr, _reports) = match fake_node_manager_server(AuthorityBehavior::Denied).await {
            Some(parts) => parts,
            None => return,
        };
        let authority = super::NodepoolTransferLeaseAuthority::new(addr.to_string());

        let error =
            super::TransferLeaseAuthority::validate(&authority, transfer_authority_request())
                .await
                .expect_err("inactive Nodepool lease must be denied");

        assert_eq!(
            error,
            super::TransferLeaseAuthorityError::Denied("lease revoked".into())
        );
    }

    #[tokio::test]
    async fn nodepool_transfer_lease_authority_maps_connect_rpc_and_timeout_to_unavailable() {
        let unused_addr = reserve_loopback_addr().expect("loopback address should be available");
        let connect_authority = super::NodepoolTransferLeaseAuthority {
            endpoint: unused_addr.to_string(),
            timeout: Duration::from_millis(100),
        };
        let connect_error = super::TransferLeaseAuthority::validate(
            &connect_authority,
            transfer_authority_request(),
        )
        .await
        .expect_err("connection failure must fail closed");
        assert!(matches!(
            connect_error,
            super::TransferLeaseAuthorityError::Unavailable(_)
        ));

        let (rpc_addr, _reports) =
            match fake_node_manager_server(AuthorityBehavior::RpcFailure).await {
                Some(parts) => parts,
                None => return,
            };
        let rpc_authority = super::NodepoolTransferLeaseAuthority {
            endpoint: rpc_addr.to_string(),
            timeout: Duration::from_millis(100),
        };
        let rpc_error =
            super::TransferLeaseAuthority::validate(&rpc_authority, transfer_authority_request())
                .await
                .expect_err("RPC failure must fail closed");
        assert!(matches!(
            rpc_error,
            super::TransferLeaseAuthorityError::Unavailable(_)
        ));

        let (slow_addr, _reports) = match fake_node_manager_server(AuthorityBehavior::Delayed).await
        {
            Some(parts) => parts,
            None => return,
        };
        let slow_authority = super::NodepoolTransferLeaseAuthority {
            endpoint: slow_addr.to_string(),
            timeout: Duration::from_millis(20),
        };
        let timeout_error =
            super::TransferLeaseAuthority::validate(&slow_authority, transfer_authority_request())
                .await
                .expect_err("authority timeout must fail closed");
        assert!(matches!(
            timeout_error,
            super::TransferLeaseAuthorityError::Unavailable(_)
        ));
    }

    #[tokio::test]
    async fn sharing_heartbeat_reports_idle_busy_and_resumes_on_user_idle() {
        use crate::idle::IdleObservation;
        use hivemind_config::{WorkerSharingConfig, WorkerSharingMode};
        use std::sync::{Arc, Mutex};
        let (addr, mut reports) = fake_node_manager_report_server()
            .await
            .expect("test Nodepool starts");
        let executor = Arc::new(WorkerExecutor::new(HivemindConfig::default()));
        *executor.sharing.observation_override.lock().unwrap() =
            Some(IdleObservation::LastInput(Some(Duration::ZERO)));
        let shutdown = super::start_registration_loop(
            executor.clone(),
            super::RegistrationLoopConfig {
                nodepool_addr: Arc::new(Mutex::new(addr.to_string())),
                worker_id: "idle-worker".into(),
                username: "owner".into(),
                worker_addr: Arc::new(Mutex::new("127.0.0.1:50053".into())),
                worker_grpc_addr: "127.0.0.1:50053".into(),
                location: "test".into(),
                token: super::LoopToken::fixed("issued-token"),
                interval: Duration::from_millis(100),
                require_external_overlay: false,
            },
        );
        for (mode, idle, expected) in [
            (WorkerSharingMode::Always, 0, "IDLE"),
            (WorkerSharingMode::Idle, 0, "BUSY"),
            (WorkerSharingMode::Idle, 60, "IDLE"),
            (WorkerSharingMode::Idle, 0, "BUSY"),
            (WorkerSharingMode::Always, 0, "IDLE"),
        ] {
            executor
                .sharing
                .configure(WorkerSharingConfig {
                    mode,
                    idle_seconds: 60,
                    ..WorkerSharingConfig::default()
                })
                .unwrap();
            *executor.sharing.observation_override.lock().unwrap() =
                Some(IdleObservation::LastInput(Some(Duration::from_secs(idle))));
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let request = reports.status_rx.recv().await.expect("heartbeat received");
                    assert_eq!(request.worker_id, "idle-worker");
                    assert_eq!(request.token, "issued-token");
                    if request.status == expected {
                        break;
                    }
                }
            })
            .await
            .expect("heartbeat follows sharing mode");
        }
        shutdown.send(true).unwrap();
    }

    async fn fake_node_manager_report_server() -> Option<(SocketAddr, CapturedReports)> {
        fake_node_manager_server(AuthorityBehavior::Active).await
    }

    async fn fake_node_manager_server(
        authority_behavior: AuthorityBehavior,
    ) -> Option<(SocketAddr, CapturedReports)> {
        let addr = reserve_loopback_addr()?;
        let (output_tx, output_rx) = mpsc::channel(1);
        let (result_tx, result_rx) = mpsc::channel(1);
        let (usage_tx, usage_rx) = mpsc::channel(1);
        let (authority_tx, authority_rx) = mpsc::channel(1);
        let (status_tx, status_rx) = mpsc::channel(16);
        let service = NodeManagerServiceServer::new(FakeNodeManagerReportService {
            output_tx,
            result_tx,
            usage_tx,
            authority_tx,
            authority_behavior,
            status_tx,
        });
        tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(service)
                .serve(addr)
                .await;
        });

        for _ in 0..30 {
            if hivemind_proto::node_manager_service_client::NodeManagerServiceClient::connect(
                format!("http://{addr}"),
            )
            .await
            .is_ok()
            {
                return Some((
                    addr,
                    CapturedReports {
                        output_rx,
                        result_rx,
                        usage_rx,
                        authority_rx,
                        status_rx,
                    },
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }

    fn reserve_loopback_addr() -> Option<SocketAddr> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        let addr = listener.local_addr().ok()?;
        drop(listener);
        Some(addr)
    }

    struct CapturedReports {
        output_rx: mpsc::Receiver<TaskOutputUploadRequest>,
        result_rx: mpsc::Receiver<TaskResultUploadRequest>,
        usage_rx: mpsc::Receiver<TaskUsageRequest>,
        authority_rx: mpsc::Receiver<ValidateGeneralComputeTransferLeaseRequest>,
        status_rx: mpsc::Receiver<hivemind_proto::RunningStatusRequest>,
    }

    #[derive(Clone, Copy)]
    enum AuthorityBehavior {
        Active,
        Denied,
        RpcFailure,
        Delayed,
    }

    struct FakeNodeManagerReportService {
        output_tx: mpsc::Sender<TaskOutputUploadRequest>,
        result_tx: mpsc::Sender<TaskResultUploadRequest>,
        usage_tx: mpsc::Sender<TaskUsageRequest>,
        authority_tx: mpsc::Sender<ValidateGeneralComputeTransferLeaseRequest>,
        authority_behavior: AuthorityBehavior,
        status_tx: mpsc::Sender<hivemind_proto::RunningStatusRequest>,
    }

    #[tonic::async_trait]
    impl NodeManagerService for FakeNodeManagerReportService {
        async fn register_worker_node(
            &self,
            _request: Request<hivemind_proto::RegisterWorkerNodeRequest>,
        ) -> Result<Response<StatusResponse>, Status> {
            Ok(Response::new(StatusResponse {
                success: true,
                status_message: "OK".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }))
        }

        async fn report_status(
            &self,
            request: Request<hivemind_proto::RunningStatusRequest>,
        ) -> Result<Response<RunningStatusResponse>, Status> {
            let _ = self.status_tx.try_send(request.into_inner());
            Ok(Response::new(RunningStatusResponse {
                success: true,
                status_message: "OK".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }))
        }

        async fn validate_general_compute_transfer_lease(
            &self,
            request: Request<hivemind_proto::ValidateGeneralComputeTransferLeaseRequest>,
        ) -> Result<Response<hivemind_proto::ValidateGeneralComputeTransferLeaseResponse>, Status>
        {
            self.authority_tx
                .send(request.into_inner())
                .await
                .map_err(|_| Status::internal("authority receiver dropped"))?;
            match self.authority_behavior {
                AuthorityBehavior::Active => Ok(Response::new(
                    hivemind_proto::ValidateGeneralComputeTransferLeaseResponse {
                        success: true,
                        status_message: "active".into(),
                    },
                )),
                AuthorityBehavior::Denied => Ok(Response::new(
                    hivemind_proto::ValidateGeneralComputeTransferLeaseResponse {
                        success: false,
                        status_message: "lease revoked".into(),
                    },
                )),
                AuthorityBehavior::RpcFailure => Err(Status::internal("authority backend failed")),
                AuthorityBehavior::Delayed => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Ok(Response::new(
                        hivemind_proto::ValidateGeneralComputeTransferLeaseResponse {
                            success: true,
                            status_message: "active".into(),
                        },
                    ))
                }
            }
        }

        async fn task_output_upload(
            &self,
            request: Request<TaskOutputUploadRequest>,
        ) -> Result<Response<TaskOutputUploadResponse>, Status> {
            self.output_tx
                .send(request.into_inner())
                .await
                .map_err(|_| Status::internal("report receiver dropped"))?;
            Ok(Response::new(TaskOutputUploadResponse {
                success: true,
                status_message: "OK".into(),
            }))
        }

        async fn task_result_upload(
            &self,
            request: Request<TaskResultUploadRequest>,
        ) -> Result<Response<TaskResultUploadResponse>, Status> {
            self.result_tx
                .send(request.into_inner())
                .await
                .map_err(|_| Status::internal("report receiver dropped"))?;
            Ok(Response::new(TaskResultUploadResponse {
                success: true,
                status_message: "OK".into(),
            }))
        }

        async fn task_usage(
            &self,
            request: Request<TaskUsageRequest>,
        ) -> Result<Response<TaskUsageResponse>, Status> {
            self.usage_tx
                .send(request.into_inner())
                .await
                .map_err(|_| Status::internal("report receiver dropped"))?;
            Ok(Response::new(TaskUsageResponse {
                success: true,
                status_message: "OK".into(),
            }))
        }

        async fn list_workers(
            &self,
            _request: Request<ListWorkersRequest>,
        ) -> Result<Response<ListWorkersResponse>, Status> {
            Ok(Response::new(ListWorkersResponse {
                success: true,
                status_message: "OK".into(),
                workers: vec![],
            }))
        }

        async fn remove_worker(
            &self,
            _request: Request<RemoveWorkerRequest>,
        ) -> Result<Response<StatusResponse>, Status> {
            Ok(Response::new(StatusResponse {
                success: true,
                status_message: "OK".into(),
                effective_cpu_threads: None,
                worker_policy_generation: 0,
            }))
        }

        async fn get_performance_contract(
            &self,
            _request: Request<hivemind_proto::GetPerformanceContractRequest>,
        ) -> Result<Response<hivemind_proto::GetPerformanceContractResponse>, Status> {
            Ok(Response::new(
                hivemind_proto::GetPerformanceContractResponse {
                    success: true,
                    status_message: "OK".into(),
                    supported: true,
                    protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
                    score_suite: hivemind_models::observations::HARDWARE_SUITE.to_string(),
                    max_cpu_threads: 32,
                    benchmark_ttl_seconds: 86400,
                    resource_ttl_seconds: 30,
                },
            ))
        }
    }

    #[test]
    fn advertise_addr_uses_overlay_ip_before_unspecified_listener_fallback() {
        assert_eq!(
            super::advertise_addr_for_vpn("0.0.0.0:50053", None, Some("100.64.0.42")).unwrap(),
            "100.64.0.42:50053"
        );
        assert_eq!(
            super::advertise_addr_for_vpn(
                "0.0.0.0:50053",
                Some("worker.example:50053".to_string()),
                Some("100.64.0.42"),
            )
            .unwrap(),
            "worker.example:50053"
        );
    }

    #[test]
    fn resolve_cpu_budget_clamps_to_nodepool_and_local_capacity() {
        // The contract caps the worker's own thread capacity.
        assert_eq!(super::resolve_cpu_budget(Some(32), 8), Some(8));
        // A smaller Nodepool budget is applied as-is.
        assert_eq!(super::resolve_cpu_budget(Some(4), 8), Some(4));
        // A contract above the suite cap is folded to the cap, then the host.
        assert_eq!(super::resolve_cpu_budget(Some(64), 8), Some(8));
        // A host with more than the cap is folded to the cap.
        assert_eq!(super::resolve_cpu_budget(Some(64), 64), Some(32));
        // A host with no usable parallelism still gets a minimum of one thread.
        assert_eq!(super::resolve_cpu_budget(Some(8), 0), Some(1));
        // An absent, zero, or negative Nodepool budget means "keep the
        // worker's own default" rather than a fabricated budget.
        assert_eq!(super::resolve_cpu_budget(None, 8), None);
        assert_eq!(super::resolve_cpu_budget(Some(0), 8), None);
        assert_eq!(super::resolve_cpu_budget(Some(-1), 8), None);
    }

    /// A Nodepool mock that returns a configurable performance contract and
    /// records the authenticated request, so a test can prove the worker
    /// actually issued `GetPerformanceContract`.
    struct ContractServer {
        addr: SocketAddr,
        request_rx: mpsc::Receiver<GetPerformanceContractRequest>,
    }

    struct ContractMockService {
        request_tx: mpsc::Sender<GetPerformanceContractRequest>,
        max_cpu_threads: i32,
    }

    #[tonic::async_trait]
    impl NodeManagerService for ContractMockService {
        async fn get_performance_contract(
            &self,
            request: Request<GetPerformanceContractRequest>,
        ) -> Result<Response<GetPerformanceContractResponse>, Status> {
            self.request_tx
                .send(request.into_inner())
                .await
                .map_err(|_| Status::internal("contract receiver dropped"))?;
            Ok(Response::new(GetPerformanceContractResponse {
                success: true,
                status_message: "OK".into(),
                supported: true,
                protocol_version: hivemind_proto::OBSERVATION_PROTOCOL_VERSION,
                score_suite: hivemind_models::observations::HARDWARE_SUITE.to_string(),
                max_cpu_threads: self.max_cpu_threads,
                benchmark_ttl_seconds: hivemind_models::observations::BENCHMARK_TTL_SECONDS,
                resource_ttl_seconds: hivemind_models::observations::RESOURCE_TTL_SECONDS,
            }))
        }

        async fn register_worker_node(
            &self,
            _request: Request<hivemind_proto::RegisterWorkerNodeRequest>,
        ) -> Result<Response<StatusResponse>, Status> {
            Err(Status::unimplemented("not used by this test"))
        }

        async fn report_status(
            &self,
            _request: Request<hivemind_proto::RunningStatusRequest>,
        ) -> Result<Response<RunningStatusResponse>, Status> {
            Err(Status::unimplemented("not used by this test"))
        }

        async fn validate_general_compute_transfer_lease(
            &self,
            _request: Request<ValidateGeneralComputeTransferLeaseRequest>,
        ) -> Result<Response<hivemind_proto::ValidateGeneralComputeTransferLeaseResponse>, Status>
        {
            Err(Status::unimplemented("not used by this test"))
        }

        async fn task_output_upload(
            &self,
            _request: Request<TaskOutputUploadRequest>,
        ) -> Result<Response<TaskOutputUploadResponse>, Status> {
            Err(Status::unimplemented("not used by this test"))
        }

        async fn task_result_upload(
            &self,
            _request: Request<TaskResultUploadRequest>,
        ) -> Result<Response<TaskResultUploadResponse>, Status> {
            Err(Status::unimplemented("not used by this test"))
        }

        async fn task_usage(
            &self,
            _request: Request<TaskUsageRequest>,
        ) -> Result<Response<TaskUsageResponse>, Status> {
            Err(Status::unimplemented("not used by this test"))
        }

        async fn list_workers(
            &self,
            _request: Request<ListWorkersRequest>,
        ) -> Result<Response<ListWorkersResponse>, Status> {
            Err(Status::unimplemented("not used by this test"))
        }

        async fn remove_worker(
            &self,
            _request: Request<RemoveWorkerRequest>,
        ) -> Result<Response<StatusResponse>, Status> {
            Err(Status::unimplemented("not used by this test"))
        }
    }

    async fn contract_node_manager(max_cpu_threads: i32) -> Option<ContractServer> {
        let addr = reserve_loopback_addr()?;
        let (request_tx, request_rx) = mpsc::channel(1);
        let service = NodeManagerServiceServer::new(ContractMockService {
            request_tx,
            max_cpu_threads,
        });
        tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(service)
                .serve(addr)
                .await;
        });
        for _ in 0..30 {
            if hivemind_proto::node_manager_service_client::NodeManagerServiceClient::connect(
                format!("http://{addr}"),
            )
            .await
            .is_ok()
            {
                return Some(ContractServer { addr, request_rx });
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }

    #[tokio::test]
    async fn worker_applies_the_nodepool_performance_contract_budget_on_connect() {
        let executor = WorkerExecutor::new(HivemindConfig::default());
        let current = executor.benchmark.threads();
        let available = crate::benchmark::available_threads();
        assert!(current > 0);
        // A contract whose max equals this host's available parallelism
        // resolves to the coordinator's existing budget, so no re-run is
        // triggered.
        let mut server = contract_node_manager(available as i32)
            .await
            .expect("contract server should bind");
        super::apply_performance_contract(
            &executor,
            "worker-contract",
            &server.addr.to_string(),
            "contract-token",
        )
        .await;
        let request = tokio::time::timeout(Duration::from_secs(2), server.request_rx.recv())
            .await
            .expect("worker should issue the contract request")
            .expect("contract request should arrive");
        assert_eq!(request.token, "contract-token");
        assert_eq!(
            executor.benchmark.threads(),
            current,
            "matching budget leaves the coordinator unchanged"
        );
    }

    #[tokio::test]
    async fn worker_clamps_the_benchmark_budget_to_the_nodepool_contract() {
        let executor = WorkerExecutor::new(HivemindConfig::default());
        let available = crate::benchmark::available_threads();
        // A contract smaller than the host's parallelism is applied as-is;
        // the coordinator re-bounds its CPU suite to the contracted threads.
        let server = contract_node_manager(1)
            .await
            .expect("contract server should bind");
        super::apply_performance_contract(
            &executor,
            "worker-contract-2",
            &server.addr.to_string(),
            "contract-token",
        )
        .await;
        assert_eq!(
            executor.benchmark.threads(),
            1.min(available),
            "the coordinator adopts the contracted budget"
        );
    }
}

#[cfg(test)]
mod resume_wait_tests {
    use super::*;
    use crate::grpc_server::WorkerGrpcState;
    use hivemind_config::HivemindConfig;
    use hivemind_proto::{
        WorkerSessionServerFrame, WorkerSessionWelcome, WORKER_SESSION_PROTOCOL_VERSION,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    // The text Nodepool returns when a hello without a resume token meets a live
    // resume record: client-core `SessionError::InvalidResumeToken`
    // (crates/client-core/src/lib.rs), mapped to PermissionDenied by
    // node-manager/src/outbound_session.rs `session_error_status`.
    const SERVER_RESUME_REJECTION: &str = "session resume token is invalid or expired";

    #[test]
    fn a_tokenless_resume_refusal_waits_and_every_other_refusal_stays_terminal() {
        assert_eq!(
            classify_session_open_rejection(
                tonic::Code::PermissionDenied,
                SERVER_RESUME_REJECTION,
                false
            ),
            OpenRejection::ResumeWait
        );
        // A worker that sent its own token and was refused has been taken over by
        // another client; retrying with the same token cannot succeed.
        assert_eq!(
            classify_session_open_rejection(
                tonic::Code::PermissionDenied,
                SERVER_RESUME_REJECTION,
                true
            ),
            OpenRejection::Terminal
        );
        // Authorization refusals from the same handshake are not resume refusals.
        assert_eq!(
            classify_session_open_rejection(
                tonic::Code::PermissionDenied,
                "Worker session owner does not match token",
                false
            ),
            OpenRejection::Terminal
        );
        assert_eq!(
            classify_session_open_rejection(
                tonic::Code::Unauthenticated,
                SERVER_RESUME_REJECTION,
                false
            ),
            OpenRejection::Terminal
        );
    }

    #[test]
    fn the_resume_wait_doubles_up_to_thirty_seconds_then_gives_up_at_the_window() {
        let window = TOKENLESS_RESUME_WAIT_WINDOW;
        assert_eq!(
            resume_wait_after(Duration::ZERO, Duration::from_secs(1)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            resume_wait_after(Duration::ZERO, Duration::from_secs(16)),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            resume_wait_after(Duration::ZERO, Duration::from_secs(30)),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            resume_wait_after(window - Duration::from_secs(1), Duration::from_secs(30)),
            Some(Duration::from_secs(30))
        );
        assert_eq!(resume_wait_after(window, Duration::from_secs(30)), None);
        assert_eq!(
            resume_wait_after(window + Duration::from_secs(1), Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn the_wait_outlasts_the_servers_resume_window_and_stops_within_five_minutes() {
        // Nodepool keeps a silent session's resume record for 240 s after its last
        // heartbeat (client-core DEFAULT_RESUME_TTL_SECS). The wait must cover that
        // and then stop, so a worker that never reconnects does not retry forever.
        let mut elapsed = Duration::ZERO;
        let mut backoff = Duration::from_secs(1);
        let mut attempts = 0_u32;
        while let Some(next) = resume_wait_after(elapsed, backoff) {
            elapsed += next;
            backoff = next;
            attempts += 1;
        }
        assert!(
            elapsed >= Duration::from_secs(240),
            "waited {elapsed:?}, shorter than the server's resume window"
        );
        assert!(
            elapsed < Duration::from_secs(330),
            "waited {elapsed:?}, longer than the five-minute cap"
        );
        assert!(attempts <= 20, "too many retries: {attempts}");
    }

    #[test]
    fn a_live_session_loop_is_visible_per_worker_until_its_last_guard_drops() {
        let worker = "b4-registry-worker-a";
        let other = "b4-registry-worker-b";
        assert!(!has_live_session_loop(worker));
        let first = register_live_session_loop(worker);
        let second = register_live_session_loop(worker);
        assert!(has_live_session_loop(worker));
        assert!(!has_live_session_loop(other));
        drop(first);
        assert!(has_live_session_loop(worker));
        drop(second);
        assert!(!has_live_session_loop(worker));
    }

    /// A Nodepool stand-in for `OpenSession`. While `refusals_left` lasts it refuses
    /// each tokenless hello with the text Nodepool uses for a live resume record, then
    /// accepts the next hello with a valid welcome.
    #[derive(Clone)]
    struct ResumeRecordStandIn {
        refusals_left: Arc<AtomicUsize>,
        tokenless_hellos: Arc<AtomicUsize>,
        accepted: Arc<AtomicUsize>,
    }

    #[tonic::async_trait]
    impl hivemind_proto::WorkerSessionService for ResumeRecordStandIn {
        type OpenSessionStream = std::pin::Pin<
            Box<
                dyn tokio_stream::Stream<Item = Result<WorkerSessionServerFrame, tonic::Status>>
                    + Send,
            >,
        >;

        async fn open_session(
            &self,
            request: tonic::Request<tonic::Streaming<WorkerSessionClientFrame>>,
        ) -> Result<tonic::Response<Self::OpenSessionStream>, tonic::Status> {
            let mut inbound = request.into_inner();
            let first = inbound.message().await?.and_then(|frame| frame.frame);
            let Some(worker_session_client_frame::Frame::Hello(hello)) = first else {
                return Err(tonic::Status::invalid_argument("a hello frame comes first"));
            };
            if hello.resume_token.is_empty() {
                self.tokenless_hellos.fetch_add(1, Ordering::SeqCst);
                let refused = self
                    .refusals_left
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok();
                if refused {
                    return Err(tonic::Status::permission_denied(SERVER_RESUME_REJECTION));
                }
            }
            let (tx, rx) =
                tokio::sync::mpsc::channel::<Result<WorkerSessionServerFrame, tonic::Status>>(4);
            let welcome = WorkerSessionServerFrame {
                frame: Some(worker_session_server_frame::Frame::Welcome(
                    WorkerSessionWelcome {
                        success: true,
                        status_message: String::new(),
                        protocol_version: WORKER_SESSION_PROTOCOL_VERSION,
                        session_id: "b4-session".into(),
                        worker_id: hello.worker_id,
                        owner: hello.owner,
                        client_instance_id: hello.client_instance_id,
                        resume_token: "b4-resume-token".into(),
                        next_delivery_sequence: 1,
                        resume_after_sequence: 0,
                    },
                )),
            };
            tx.send(Ok(welcome))
                .await
                .map_err(|_| tonic::Status::internal("the welcome could not be queued"))?;
            self.accepted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                // Keep the session open until the Worker closes its side.
                while let Ok(Some(_)) = inbound.message().await {}
                drop(tx);
            });
            let stream: Self::OpenSessionStream = Box::pin(ReceiverStream::new(rx));
            Ok(tonic::Response::new(stream))
        }
    }

    fn reserve_local_addr() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port is free");
        listener
            .local_addr()
            .expect("the reserved port has an address")
    }

    async fn wait_until_listening(addr: std::net::SocketAddr) {
        for _ in 0..200 {
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(50)).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the stand-in Nodepool never started listening on {addr}");
    }

    async fn wait_for(mut condition: impl FnMut() -> bool, limit: Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        while !condition() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the condition was not reached within {limit:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_refused_tokenless_hello_waits_for_the_record_to_expire_and_then_connects() {
        let worker_id = "b4-wiring-worker";
        let addr = reserve_local_addr();
        let standin = ResumeRecordStandIn {
            refusals_left: Arc::new(AtomicUsize::new(1)),
            tokenless_hellos: Arc::new(AtomicUsize::new(0)),
            accepted: Arc::new(AtomicUsize::new(0)),
        };
        let server = standin.clone();
        tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(hivemind_proto::WorkerSessionServiceServer::new(server))
                .serve(addr)
                .await;
        });
        wait_until_listening(addr).await;

        let executor = Arc::new(WorkerExecutor::new(HivemindConfig::default()));
        let state = Arc::new(WorkerGrpcState::new(
            HivemindConfig::default(),
            executor.clone(),
            worker_id.to_string(),
        ));
        let stop = start_session_loop(
            executor,
            SessionLoopConfig {
                nodepool_addr: Arc::new(std::sync::Mutex::new(format!("http://{addr}"))),
                worker_id: worker_id.to_string(),
                username: "owner".to_string(),
                client_instance_id: "b4-client".to_string(),
                token: super::LoopToken::fixed("issued-token"),
                interval: Duration::from_millis(50),
                service: Arc::new(GrpcWorkerNodeService::new(state)),
                require_external_overlay: false,
            },
        );
        assert!(has_live_session_loop(worker_id));

        let accepted = standin.accepted.clone();
        wait_for(
            || accepted.load(Ordering::SeqCst) == 1,
            Duration::from_secs(20),
        )
        .await;
        assert_eq!(
            standin.tokenless_hellos.load(Ordering::SeqCst),
            2,
            "one refused tokenless hello, then one accepted"
        );
        assert!(
            has_live_session_loop(worker_id),
            "a connected loop stays counted"
        );

        stop.send(true)
            .expect("the session loop is still listening for shutdown");
        wait_for(
            || !has_live_session_loop(worker_id),
            Duration::from_secs(10),
        )
        .await;
    }

    #[test]
    fn loop_token_follows_the_latest_registration_of_its_worker() {
        let slot: crate::control_api::SharedRegisteredIdentity = Default::default();
        crate::control_api::remember_registered_identity(
            &slot,
            "smoke-owner",
            "worker-1",
            "token-a",
        );
        let token = super::LoopToken::registered(slot.clone(), "worker-1", "token-a");
        assert_eq!(token.current(), "token-a");

        // A later registration of the same Worker is the token from the next attempt on.
        crate::control_api::remember_registered_identity(
            &slot,
            "smoke-owner",
            "worker-1",
            "token-b",
        );
        assert_eq!(token.current(), "token-b");

        // Another Worker's registration never hands this loop its token.
        crate::control_api::remember_registered_identity(
            &slot,
            "smoke-owner",
            "worker-2",
            "token-c",
        );
        assert_ne!(token.current(), "token-c");

        assert_eq!(
            super::LoopToken::fixed("fixed-token").current(),
            "fixed-token"
        );
    }
}
