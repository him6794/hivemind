#[cfg(feature = "worker")]
use anyhow::Context;
use anyhow::Result;
use hivemind_client_runtime as client_runtime;
use hivemind_config::{DotenvLoadingPolicy, HivemindConfig};
use tokio::sync::watch;
#[cfg(feature = "worker")]
use tokio_stream::{wrappers::TcpListenerStream, StreamExt};
use tracing::{info, warn};

#[cfg(feature = "cli")]
mod cli;
#[cfg(any(feature = "master", feature = "worker"))]
mod local_requests;
#[cfg(any(feature = "master", feature = "worker"))]
mod local_ui_server;
#[cfg(feature = "worker")]
mod peer_port;

#[cfg(feature = "nodepool")]
mod metrics;
#[cfg(feature = "nodepool")]
use hivemind_auth::AuthManager;
#[cfg(feature = "nodepool")]
use hivemind_database::DatabaseManager;
#[cfg(feature = "master")]
use hivemind_master_api::MasterApiServer;
#[cfg(feature = "nodepool")]
use hivemind_node_manager::grpc::{
    GrpcBatchRuntimeService, GrpcGeneralComputeArtifactService, GrpcMasterNodeService,
    GrpcNodeManagerService, GrpcUserService, NodepoolState,
};
#[cfg(feature = "nodepool")]
use hivemind_node_manager::outbound_session::GrpcWorkerSessionService;
#[cfg(feature = "nodepool")]
use hivemind_node_manager::{heartbeat::HeartbeatHandler, NodeManager};
#[cfg(any(feature = "nodepool", feature = "worker"))]
use hivemind_proto::GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES;
#[cfg(feature = "nodepool")]
use hivemind_proto::{
    batch_runtime_service_server::BatchRuntimeServiceServer,
    general_compute_artifact_service_server::GeneralComputeArtifactServiceServer,
    job_service_server::JobServiceServer, master_node_service_server::MasterNodeServiceServer,
    node_manager_service_server::NodeManagerServiceServer, user_service_server::UserServiceServer,
    vpn_service_server::VpnServiceServer,
    worker_session_service_server::WorkerSessionServiceServer,
};
#[cfg(feature = "worker")]
use hivemind_proto::{
    general_compute_chunk_service_server::GeneralComputeChunkServiceServer,
    worker_node_service_server::WorkerNodeServiceServer, WORKER_RPC_MESSAGE_MAX_BYTES,
};
#[cfg(feature = "nodepool")]
use hivemind_task_scheduler::{dispatcher::Dispatcher, TaskScheduler};
#[cfg(feature = "nodepool")]
use hivemind_vpn_service::grpc_server::GrpcVpnService;
#[cfg(feature = "nodepool")]
use hivemind_vpn_service::VpnService;
#[cfg(feature = "website")]
use hivemind_website_api::WebsiteApiServer;
#[cfg(feature = "worker")]
use hivemind_worker_executor::control_api::WorkerProfile;
#[cfg(feature = "worker")]
use hivemind_worker_executor::grpc_server::{
    GrpcGeneralComputeChunkService, GrpcWorkerNodeService, WorkerGrpcState,
};
#[cfg(feature = "worker")]
use hivemind_worker_executor::nodepool_client;
#[cfg(feature = "worker")]
use hivemind_worker_executor::WorkerExecutor;
#[cfg(any(feature = "nodepool", feature = "worker"))]
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceRole {
    Master,
    Nodepool,
    Worker,
    Website,
    All,
}

impl ServiceRole {
    pub fn includes_master(self) -> bool {
        matches!(self, ServiceRole::Master | ServiceRole::All)
    }

    pub fn includes_website(self) -> bool {
        matches!(self, ServiceRole::Website | ServiceRole::All)
    }

    pub fn includes_nodepool(self) -> bool {
        matches!(self, ServiceRole::Nodepool | ServiceRole::All)
    }

    pub fn includes_worker(self) -> bool {
        matches!(self, ServiceRole::Worker | ServiceRole::All)
    }
}

fn standalone_service_dotenv_policy(role: ServiceRole, is_windows: bool) -> DotenvLoadingPolicy {
    if is_windows && matches!(role, ServiceRole::Master | ServiceRole::Worker) {
        DotenvLoadingPolicy::ExecutableDirectoryOnly
    } else {
        DotenvLoadingPolicy::SearchParents
    }
}

/// Intercept the fixed, versioned hardware-benchmark helper mode before
/// tracing, service configuration, or GUI initialization. Returns `Some` when
/// the helper was invoked and its outcome handled; the caller exits the
/// process with the reported result. Returns `None` when the helper flag is
/// absent so normal startup continues.
#[cfg(feature = "worker")]
pub fn try_benchmark_helper(args: &[String]) -> Option<bool> {
    let result = hivemind_worker_executor::benchmark::dispatch_helper(args)?;
    match result {
        Ok(()) => Some(true),
        Err(error) => {
            eprintln!("hivemind hardware benchmark: {error:#}");
            Some(false)
        }
    }
}

pub async fn run_service(role: ServiceRole) -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(feature = "worker")]
    if let Some(done) = try_benchmark_helper(&args) {
        std::process::exit(i32::from(!done));
    }
    if let Some(descriptor) = client_runtime::update::activation_request_path(&args)? {
        hivemind_common::init_tracing("hivemind-update");
        client_runtime::update::run_activation_helper(descriptor).await?;
        return Ok(());
    }
    hivemind_common::init_tracing("hivemind");
    ensure_role_supported(role)?;
    run_service_inner(
        role,
        args.into_iter().skip(1).collect(),
        standalone_service_dotenv_policy(role, cfg!(target_os = "windows")),
    )
    .await
}

#[cfg(feature = "cli")]
pub async fn run_from_cli(args: Vec<String>) -> Result<()> {
    #[cfg(feature = "worker")]
    if let Some(done) = try_benchmark_helper(&args) {
        std::process::exit(i32::from(!done));
    }
    if let Some(descriptor) = client_runtime::update::activation_request_path(&args)? {
        hivemind_common::init_tracing("hivemind-update");
        client_runtime::update::run_activation_helper(descriptor).await?;
        return Ok(());
    }
    hivemind_common::init_tracing("hivemind");
    let command = cli::parse_cli_args(&args)?;
    if let cli::CliCommand::Submit(submit) = command {
        return cli::run_submit(submit).await;
    }
    if let cli::CliCommand::Status(status) = command {
        return cli::run_status(status).await;
    }
    if let cli::CliCommand::Result(result) = command {
        return cli::run_result(result).await;
    }
    if let cli::CliCommand::Batch(batch) = command {
        return cli::run_batch(batch).await;
    }
    if let cli::CliCommand::Check(check) = command {
        return cli::run_check(check).await;
    }
    if let cli::CliCommand::SpotCheck(spot_check) = command {
        return cli::run_spot_check(spot_check).await;
    }
    if let cli::CliCommand::Pipeline(pipeline) = command {
        return match pipeline {
            cli::PipelineCommand::Check(options) => cli::run_pipeline_check(&options).await,
            cli::PipelineCommand::Run(run) => cli::run_pipeline(&run).await,
        };
    }
    if let cli::CliCommand::Model(model) = command {
        return cli::model::run_model(model).await;
    }
    if let cli::CliCommand::Output(output) = command {
        return cli::output::run_output(output).await;
    }
    let service = match command {
        cli::CliCommand::Service(service) => service,
        _ => unreachable!(),
    };
    let role = match service.as_str() {
        "master" => ServiceRole::Master,
        "nodepool" => ServiceRole::Nodepool,
        "worker" => ServiceRole::Worker,
        "website" => ServiceRole::Website,
        "all" => ServiceRole::All,
        _ => {
            eprintln!("Usage: hivemind-bin [master|nodepool|worker|website|all]");
            std::process::exit(1);
        }
    };
    ensure_role_supported(role)?;
    run_service_inner(
        role,
        args.into_iter().skip(1).collect(),
        DotenvLoadingPolicy::SearchParents,
    )
    .await
}

fn ensure_role_supported(role: ServiceRole) -> Result<()> {
    if role.includes_master() && !cfg!(feature = "master") {
        anyhow::bail!("this binary was built without master support");
    }
    if role.includes_website() && !cfg!(feature = "website") {
        anyhow::bail!("this binary was built without website support");
    }
    if role.includes_nodepool() && !cfg!(feature = "nodepool") {
        anyhow::bail!("this binary was built without nodepool support");
    }
    if role.includes_worker() && !cfg!(feature = "worker") {
        anyhow::bail!("this binary was built without worker support");
    }
    Ok(())
}

#[cfg(any(feature = "nodepool", test))]
fn should_seed_default_user(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim),
        Some(value) if value.eq_ignore_ascii_case("true")
            || value == "1"
            || value.eq_ignore_ascii_case("yes")
    )
}

#[cfg(any(feature = "master", feature = "worker", test))]
async fn initialize_or_shutdown<F, S>(initialization: F, shutdown: S) -> Option<F::Output>
where
    F: std::future::Future,
    S: std::future::Future<Output = ()>,
{
    tokio::select! {
        biased;
        _ = shutdown => None,
        result = initialization => Some(result),
    }
}

fn validate_service_config(config: &HivemindConfig, role: ServiceRole) -> Result<()> {
    // Strict overlay mode must name a usable overlay network before any Worker is dialed.
    if config.vpn.external_overlay_mode == hivemind_config::ExternalOverlayMode::Strict {
        hivemind_models::worker_address::WorkerAddressPolicy::strict_from_settings(
            &config.vpn.vpn_network,
        )
        .map_err(|reason| {
            anyhow::anyhow!(
                "HIVEMIND_EXTERNAL_OVERLAY_MODE=strict needs a valid vpn_network: {reason}"
            )
        })?;
    }
    // User-deployed masters must not require the platform JWT signing secret.
    // Nodepool remains the signing authority; website-api is platform-side.
    if role.includes_nodepool() || role.includes_website() {
        config.auth.validate_jwt_secret()?;
    }
    if role.includes_nodepool() {
        config.auth.validate_worker_execution_private_key()?;
        validate_account_mail()?;
    }
    if role.includes_worker() {
        config.auth.validate_worker_execution_public_key()?;
    }
    Ok(())
}

/// Refuses to start Nodepool with incomplete account mail settings. A missing Resend key then
/// shows up at startup, not as mail that is silently never delivered. An unset `MAIL_TRANSPORT`
/// still starts, because dev and test stacks run without mail, but it is logged loudly: nobody
/// can verify an email or receive the welcome credit until mail is configured.
#[cfg(feature = "nodepool")]
fn validate_account_mail() -> Result<()> {
    hivemind_node_manager::account::AccountSettings::load_from_env()?;
    if std::env::var("MAIL_TRANSPORT").map_or(true, |value| value.trim().is_empty()) {
        tracing::warn!(
            "MAIL_TRANSPORT is not set, so verification email is off: new accounts cannot verify \
             their email or receive the welcome credit. Set MAIL_TRANSPORT=disabled to acknowledge \
             this, or set file or resend to send mail."
        );
    }
    Ok(())
}

#[cfg(not(feature = "nodepool"))]
fn validate_account_mail() -> Result<()> {
    Ok(())
}

#[cfg(any(feature = "master", feature = "worker", feature = "website"))]
fn nodepool_client_addr(config: &HivemindConfig, run_nodepool: bool) -> Result<String> {
    if let Some(endpoint) = config
        .server
        .nodepool_grpc_endpoint
        .as_ref()
        .filter(|endpoint| !endpoint.trim().is_empty())
    {
        return Ok(endpoint.clone());
    }

    let addr = config.server.nodepool_grpc_addr.trim();
    if !addr.is_empty() && !addr.starts_with("0.0.0.0:") && !addr.starts_with("[::]:") {
        return Ok(addr.to_string());
    }

    // Downloaded master/worker clients default to the platform nodepool hostname
    // on the VPN overlay. Website-api still requires an explicit endpoint when it
    // is not colocated with nodepool.
    #[cfg(any(feature = "master", feature = "worker"))]
    if !run_nodepool {
        return Ok(client_runtime::resolve_nodepool_grpc_endpoint(config));
    }

    if run_nodepool {
        if let Some(port) = addr.strip_prefix("0.0.0.0:") {
            return Ok(format!("127.0.0.1:{port}"));
        }
        if let Some(port) = addr.strip_prefix("[::]:") {
            return Ok(format!("[::1]:{port}"));
        }
    }

    if !run_nodepool && (addr.starts_with("0.0.0.0:") || addr.starts_with("[::]:")) {
        anyhow::bail!(
            "NODEPOOL_GRPC_ENDPOINT must be set when this process does not run nodepool and NODEPOOL_GRPC_ADDR is a bind address ({})",
            config.server.nodepool_grpc_addr
        );
    }

    Ok(config.server.nodepool_grpc_addr.clone())
}

/// Reads the catalog verification key from `LLM_CATALOG_PUBLIC_KEY_FILE`. Without it
/// Nodepool refuses to publish model catalogs.
#[cfg(feature = "nodepool")]
fn llm_catalog_public_key_hex() -> Result<Option<String>> {
    // The file-level `Context` import exists only for worker builds.
    use anyhow::Context as _;
    let Some(path) = std::env::var_os("LLM_CATALOG_PUBLIC_KEY_FILE") else {
        return Ok(None);
    };
    let display = std::path::PathBuf::from(&path);
    let text = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "could not read the LLM catalog key at {}",
            display.display()
        )
    })?;
    Ok(Some(text.trim().to_owned()))
}

/// Lets the Worker page reach the LLM host: the catalog, the backend, the running thread count, and the hosted set.
#[cfg(feature = "worker")]
struct LlmHostControl(Arc<hivemind_llm_host::LlmHost>);

#[cfg(feature = "worker")]
impl hivemind_worker_executor::resource_settings::ModelHostControl for LlmHostControl {
    fn catalog(&self) -> Vec<hivemind_worker_executor::resource_settings::CatalogModel> {
        self.0
            .catalog_summary()
            .into_iter()
            .map(
                |model| hivemind_worker_executor::resource_settings::CatalogModel {
                    model_id: model.model_id,
                    family: model.family,
                    display_name: model.display_name,
                    quantization: model.quantization,
                    artifact_format: model.artifact_format,
                    context_length: model.context_length,
                    size_mb: model.size_mb,
                    ram_mb: model.ram_mb,
                    recent_demand: model.recent_demand,
                    max_output_tokens: model.max_output_tokens,
                    context_size: model.context_size,
                    available: model.available,
                    hosted: model.hosted,
                    state: model.state,
                    state_detail: model.state_detail,
                },
            )
            .collect()
    }

    fn backend(&self) -> Option<hivemind_worker_executor::resource_settings::BackendView> {
        self.0.backend_summary().map(|backend| {
            hivemind_worker_executor::resource_settings::BackendView {
                backend_id: backend.backend_id,
                display_name: backend.display_name,
                engine: backend.engine,
                engine_version: backend.engine_version,
                device_class: backend.device_class,
            }
        })
    }

    fn threads(&self) -> u32 {
        self.0.threads()
    }

    fn uses_gpu(&self) -> bool {
        self.0.uses_accelerator()
    }

    fn apply(
        &self,
        desired: Vec<String>,
        threads: u32,
        limits: hivemind_worker_executor::resource_settings::HostLimits,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'static>>
    {
        let host = self.0.clone();
        let limits = hivemind_llm_host::HostLimits {
            disk_budget_bytes: limits.disk_budget_bytes,
            vram_cap_percent: limits.vram_cap_percent,
            upload_bytes_per_sec: limits.upload_bytes_per_sec,
            download_bytes_per_sec: limits.download_bytes_per_sec,
        };
        Box::pin(async move {
            host.refresh_inventory(detect_hardware_inventory());
            host.reconcile(&desired, threads, limits)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

/// What this computer has, for choosing an LLM backend: the platform, the cores, the memory, and the NVIDIA
/// cards with the memory they report. Only NVIDIA cards are listed as accelerators, because the CUDA backend is
/// the only accelerator backend built so far; other devices are listed when a backend for them exists.
#[cfg(feature = "worker")]
fn detect_hardware_inventory() -> hivemind_llm_host::HardwareInventory {
    const MIB: u64 = 1024 * 1024;
    let resources = hivemind_worker_executor::resource_monitor::collect_resources();
    let hardware =
        hivemind_worker_executor::hardware_probe::probe_local_hardware(Vec::new(), Vec::new());
    let mut accelerators: Vec<hivemind_llm_host::Accelerator> = resources
        .gpu_infos
        .iter()
        .filter_map(|gpu| nvidia_accelerator(&gpu.name, gpu.vram_total_mb, gpu.vram_available_mb))
        .collect();
    accelerators.extend(intel_integrated_accelerator_from_sysfs(
        hardware.total_ram_mb.saturating_mul(MIB),
        hardware.available_ram_mb.saturating_mul(MIB),
    ));
    hivemind_llm_host::HardwareInventory {
        platform: hivemind_llm_host::HardwareInventory::current_platform().to_owned(),
        cpu_cores: std::thread::available_parallelism()
            .map(|cores| u32::try_from(cores.get()).unwrap_or(u32::MAX))
            .unwrap_or(1),
        ram_total_bytes: hardware.total_ram_mb.saturating_mul(MIB),
        ram_available_bytes: hardware.available_ram_mb.saturating_mul(MIB),
        accelerators,
    }
}

/// The accelerator for one GPU, when it is an NVIDIA card that reports its memory (in MiB).
#[cfg(feature = "worker")]
fn nvidia_accelerator(
    name: &str,
    vram_total_mb: i64,
    vram_available_mb: i64,
) -> Option<hivemind_llm_host::Accelerator> {
    const MIB: u64 = 1024 * 1024;
    if !name.to_ascii_lowercase().contains("nvidia") {
        return None;
    }
    let memory_total_bytes = u64::try_from(vram_total_mb)
        .ok()
        .filter(|mb| *mb > 0)?
        .saturating_mul(MIB);
    let memory_free_bytes = u64::try_from(vram_available_mb)
        .unwrap_or(0)
        .saturating_mul(MIB)
        .min(memory_total_bytes);
    Some(hivemind_llm_host::Accelerator {
        device_class: hivemind_llm_host::DeviceClass::NvidiaGpu,
        name: name.to_owned(),
        memory_total_bytes,
        memory_free_bytes,
    })
}

/// The Intel integrated GPU on Linux, read from sysfs. Integrated graphics sit at PCI address `0000:00:02.0` and
/// share the system's memory, so the memory it may use is the system's. A discrete Intel card sits elsewhere
/// and is not listed, because its own memory is not read yet.
#[cfg(all(feature = "worker", target_os = "linux"))]
fn intel_integrated_accelerator_from_sysfs(
    ram_total_bytes: u64,
    ram_available_bytes: u64,
) -> Option<hivemind_llm_host::Accelerator> {
    const DEVICE_DIR: &str = "/sys/bus/pci/devices/0000:00:02.0";
    let vendor = std::fs::read_to_string(format!("{DEVICE_DIR}/vendor")).ok()?;
    let class = std::fs::read_to_string(format!("{DEVICE_DIR}/class")).ok()?;
    intel_integrated_accelerator(
        "0000:00:02.0",
        &vendor,
        &class,
        ram_total_bytes,
        ram_available_bytes,
    )
}

#[cfg(all(feature = "worker", not(target_os = "linux")))]
fn intel_integrated_accelerator_from_sysfs(
    _ram_total_bytes: u64,
    _ram_available_bytes: u64,
) -> Option<hivemind_llm_host::Accelerator> {
    None
}

/// The accelerator for an Intel display device at the integrated address, from its PCI vendor and class.
#[cfg(all(feature = "worker", any(target_os = "linux", test)))]
fn intel_integrated_accelerator(
    pci_address: &str,
    vendor: &str,
    class: &str,
    ram_total_bytes: u64,
    ram_available_bytes: u64,
) -> Option<hivemind_llm_host::Accelerator> {
    if pci_address != "0000:00:02.0"
        || vendor.trim() != "0x8086"
        || !class.trim().starts_with("0x03")
    {
        return None;
    }
    if ram_total_bytes == 0 {
        return None;
    }
    Some(hivemind_llm_host::Accelerator {
        device_class: hivemind_llm_host::DeviceClass::IntelGpu,
        name: "Intel integrated graphics".to_owned(),
        memory_total_bytes: ram_total_bytes,
        memory_free_bytes: ram_available_bytes.min(ram_total_bytes),
    })
}

#[cfg(all(test, feature = "worker"))]
mod accelerator_tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn an_nvidia_card_with_reported_memory_is_listed_as_an_nvidia_gpu() {
        let gpu = nvidia_accelerator("NVIDIA GeForce RTX 4090", 24 * 1024, 20 * 1024)
            .expect("an NVIDIA card is listed");
        assert_eq!(gpu.device_class, hivemind_llm_host::DeviceClass::NvidiaGpu);
        assert_eq!(gpu.memory_total_bytes, 24 * GIB);
        assert_eq!(gpu.memory_free_bytes, 20 * GIB);
    }

    #[test]
    fn the_intel_integrated_display_is_listed_with_the_system_memory() {
        let gpu = intel_integrated_accelerator(
            "0000:00:02.0",
            "0x8086\n",
            "0x030000\n",
            16 * GIB,
            9 * GIB,
        )
        .expect("the integrated Intel display is listed");
        assert_eq!(gpu.device_class, hivemind_llm_host::DeviceClass::IntelGpu);
        assert_eq!(gpu.memory_total_bytes, 16 * GIB);
        assert_eq!(gpu.memory_free_bytes, 9 * GIB);
    }

    #[test]
    fn other_intel_devices_and_discrete_cards_are_not_the_integrated_gpu() {
        // A discrete Intel card at another address, a non-display Intel device, and an NVIDIA display.
        assert!(
            intel_integrated_accelerator("0000:03:00.0", "0x8086", "0x030000", GIB, GIB).is_none()
        );
        assert!(
            intel_integrated_accelerator("0000:00:02.0", "0x8086", "0x040100", GIB, GIB).is_none()
        );
        assert!(
            intel_integrated_accelerator("0000:00:02.0", "0x10de", "0x030000", GIB, GIB).is_none()
        );
        assert!(intel_integrated_accelerator("0000:00:02.0", "0x8086", "0x030000", 0, 0).is_none());
    }

    #[test]
    fn other_gpus_and_cards_without_memory_are_not_listed() {
        assert!(nvidia_accelerator("Intel(R) UHD Graphics", 1024, 512).is_none());
        assert!(nvidia_accelerator("NVIDIA GeForce GTX 1050", 0, 0).is_none());
        assert!(nvidia_accelerator("NVIDIA GeForce GTX 1050", -1, 0).is_none());
    }

    #[test]
    fn free_memory_never_exceeds_the_total() {
        let gpu = nvidia_accelerator("NVIDIA T4", 16 * 1024, 40 * 1024).expect("listed");
        assert_eq!(gpu.memory_free_bytes, 16 * GIB);
    }
}

/// Settings for the LLM host from the environment, or `None` when hosting is off or its settings are wrong.
/// A wrong setting is logged, and the Worker keeps running without serving LLM requests.
#[cfg(feature = "worker")]
fn llm_host_config() -> Option<hivemind_llm_host::HostConfig> {
    match hivemind_llm_host::HostConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            warn!(%error, "LLM hosting is misconfigured; this Worker will not serve LLM requests");
            None
        }
    }
}

/// How often the host retries what is not ready yet: a backend or model no peer serves yet, or a Worker that
/// has not registered.
#[cfg(feature = "worker")]
const LLM_HOST_RETRY: std::time::Duration = std::time::Duration::from_secs(20);

/// How often automatic hosting is ranked again by the network's recent demand.
#[cfg(feature = "worker")]
const LLM_RERANK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// The overlay port of the layer service, as deploy/headscale/policy.hujson allows it between clients.
#[cfg(feature = "worker")]
const LAYER_SERVICE_PORT: u16 = 50055;

/// Connections that send each message at once. Generated tokens are small, and must not wait to be batched.
#[cfg(feature = "worker")]
fn without_delay(
    listener: tokio::net::TcpListener,
) -> impl tokio_stream::Stream<Item = std::io::Result<tokio::net::TcpStream>> {
    TcpListenerStream::new(listener).map(|stream| {
        stream.inspect(|stream| {
            let _ = stream.set_nodelay(true);
        })
    })
}

/// Serves the layers this Worker holds to the account's other Workers, on a port of its own so nothing else is
/// reachable there. The returned source gives the address to register. When the service cannot start it stays
/// empty: the Worker then shares no models but does everything else.
#[cfg(feature = "worker")]
async fn start_layer_service(
    config: &HivemindConfig,
    slot: hivemind_llm_host::LayerSlot,
    dialer: hivemind_llm_host::LayerDialer,
    executor: Arc<WorkerExecutor>,
    identity: hivemind_worker_executor::control_api::SharedRegisteredIdentity,
    worker_addr: Arc<std::sync::Mutex<String>>,
) -> hivemind_llm_host::LayerEndpoint {
    let service = match hivemind_llm_host::LayerGrpcService::from_public_key_pem(
        slot,
        &config.auth.worker_execution_public_key_pem,
        Arc::new(move || {
            hivemind_worker_executor::control_api::registered_identity_snapshot(&identity)
                .map(|(_token, worker_id)| worker_id)
        }),
        Arc::new(move || executor.sharing_status().accepts_tasks),
        dialer,
    ) {
        Ok(service) => service,
        Err(error) => {
            warn!(%error, "models are not shared: the worker execution public key is unusable");
            return Arc::new(|| None);
        }
    };
    // The same interface as the Worker's own service. Another program may hold the usual port; peers learn the
    // address from Nodepool, so any free one works.
    let host = config
        .server
        .worker_grpc_addr
        .rsplit_once(':')
        .map_or("0.0.0.0", |(host, _)| host);
    let bound = match tokio::net::TcpListener::bind(format!("{host}:{LAYER_SERVICE_PORT}")).await {
        Ok(listener) => Ok(listener),
        Err(_) => tokio::net::TcpListener::bind(format!("{host}:0")).await,
    };
    let (listener, local_port) = match bound.and_then(|l| l.local_addr().map(|a| (l, a.port()))) {
        Ok(bound) => bound,
        Err(error) => {
            warn!(%error, "models are not shared: the layer service has no port");
            return Arc::new(|| None);
        }
    };
    let service = hivemind_proto::llm_layer_service_server::LlmLayerServiceServer::new(service)
        .max_decoding_message_size(hivemind_llm_host::MAX_LAYER_MESSAGE_BYTES)
        .max_encoding_message_size(hivemind_llm_host::MAX_LAYER_MESSAGE_BYTES);
    tokio::spawn(async move {
        let incoming = without_delay(listener);
        // A Worker that vanished must not keep its place in the layers until TCP gives up on it.
        let keep_alive = Some(std::time::Duration::from_secs(10));
        if let Err(error) = tonic::transport::Server::builder()
            .http2_keepalive_interval(keep_alive)
            .http2_keepalive_timeout(keep_alive)
            .add_service(service)
            .serve_with_incoming(incoming)
            .await
        {
            tracing::error!(%error, "the layer service stopped");
        }
    });
    let port = peer_port::PeerPort::open(LAYER_SERVICE_PORT, local_port, worker_addr);
    Arc::new(move || port.address().map(|address| address.to_string()))
}

/// Starts the LLM host in the background and keeps it hosting what is wanted. The Worker serves its other roles
/// while the host fetches its backend and models from peers, which can take minutes. Until the host is ready the
/// LLM surface answers unavailable, so Nodepool routes requests elsewhere.
#[cfg(feature = "worker")]
async fn run_llm_host(
    mut config: hivemind_llm_host::HostConfig,
    slot: hivemind_llm_host::HostSlot,
    executor: Arc<WorkerExecutor>,
    link: hivemind_llm_host::NodepoolLink,
    layers: (
        hivemind_llm_host::LayerSlot,
        hivemind_llm_host::LayerEndpoint,
    ),
) {
    config.inventory = detect_hardware_inventory();
    let host = loop {
        match hivemind_llm_host::LlmHost::start(&config, Some(link.clone())).await {
            Ok(host) => break Arc::new(host),
            Err(error) => {
                warn!(%error, "LLM hosting is not ready yet; retrying");
                tokio::time::sleep(LLM_HOST_RETRY).await;
            }
        }
    };
    let _ = slot.set(Arc::clone(&host));
    executor.set_model_host(Arc::new(LlmHostControl(Arc::clone(&host))));
    if let Err(error) = executor.apply_saved_resource_settings().await {
        warn!(%error, "the saved hosted-model choice could not be applied at startup");
    }
    info!(models = ?host.model_ids(), "LLM host is running on this Worker");

    // A chosen model that does not fit here is shared with the account's other Workers.
    let (layer_slot, layer_endpoint) = layers;
    hivemind_llm_host::spawn_layer_sharing(
        Arc::clone(&host),
        layer_slot,
        link.clone(),
        layer_endpoint,
    );

    // The reporter stops when its sender is dropped, so this task keeps the sender for as long as it runs.
    let identity = Arc::clone(&link.identity);
    // Other accounts are served only while the Worker user shares with them and the Worker takes new work at all.
    let sharing = Arc::clone(&executor);
    let accepts_public = move || {
        let status = sharing.sharing_status();
        status.accepts_tasks && status.settings.share_public_llm
    };
    let _reporter = hivemind_llm_host::spawn_status_reporter(
        Arc::clone(&host),
        Arc::clone(&link.endpoint),
        move || identity(),
        accepts_public,
    );
    let mut ranked_at: Option<std::time::Instant> = None;
    loop {
        tokio::time::sleep(LLM_HOST_RETRY).await;
        // Demand arrives with the status reports. Re-rank at most hourly, so models are not swapped on every change.
        if host.has_demand() && ranked_at.is_none_or(|at| at.elapsed() >= LLM_RERANK_INTERVAL) {
            ranked_at = Some(std::time::Instant::now());
            if let Err(error) = executor.apply_saved_resource_settings().await {
                warn!(%error, "the hosted-model choice could not be refreshed");
            }
        }
        let desired = host.desired();
        if desired
            .iter()
            .any(|id| !host.model_ids().contains(id) && !host.is_shared(id))
        {
            // A model that was not ready is tried again. Its outcome is in the model's state on the Worker page.
            host.refresh_inventory(detect_hardware_inventory());
            let _ = host
                .reconcile(&desired, host.threads(), host.limits())
                .await;
        }
    }
}

/// Joins the overlay with a provisioned `WORKER_NODEPOOL_TOKEN`, as a website sign-in does, so a
/// Worker without a screen needs nothing else. `None` means no overlay session was started:
/// there is no token, or Nodepool is reachable directly.
///
/// The machine may start before its network does, so failures are retried for a while. A refused
/// token is not retried. A password cannot be used here: only Nodepool may see it, and Nodepool
/// is not reachable before the overlay is up.
#[cfg(feature = "worker")]
async fn join_with_provisioned_token(
    config: &HivemindConfig,
    require_external_overlay: bool,
) -> Result<Option<String>> {
    const ATTEMPTS: u32 = 6;
    let role = client_runtime::ClientRole::Worker;
    let Some(token) = config
        .server
        .worker_nodepool_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    else {
        return Ok(None);
    };
    let mut delay = std::time::Duration::from_secs(2);
    for attempt in 1..=ATTEMPTS {
        match client_runtime::ensure_user_vpn_for_token(config, role, token).await {
            Ok(Some(endpoint)) => {
                let on_overlay = client_runtime::current_vpn_session(role).await.is_some();
                return Ok(on_overlay.then_some(endpoint));
            }
            Ok(None) => return Ok(None),
            Err(error) => {
                let refused = client_runtime::current_vpn_status(role).state
                    == client_runtime::VpnBootstrapState::ReauthenticationRequired;
                if refused || attempt == ATTEMPTS {
                    // Without a required overlay the registration loop keeps trying the
                    // configured address, as it did before this step existed.
                    if require_external_overlay || refused {
                        return Err(error.context("the Worker token could not join the overlay"));
                    }
                    tracing::warn!(%error, "Worker continues without the overlay");
                    return Ok(None);
                }
                tracing::warn!(%error, attempt, "joining the overlay failed; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(30));
            }
        }
    }
    Ok(None)
}

#[cfg(feature = "worker")]
async fn worker_nodepool_token(
    config: &HivemindConfig,
    nodepool_addr: &str,
    worker_id: &str,
) -> Result<String> {
    hivemind_worker_executor::nodepool_client::resolve_nodepool_token(
        nodepool_addr,
        worker_id,
        config.server.worker_nodepool_token.as_deref(),
        config.server.worker_nodepool_username.as_deref(),
        config.server.worker_nodepool_password.as_deref(),
    )
    .await
}

/// Resolve the owner identity used for both registration and the outbound
/// session loop.
///
/// Nodepool binds a Worker to its owning account, and the outbound session
/// must present the same owner as the JWT subject. An explicit
/// `WORKER_NODEPOOL_USERNAME`/`WORKER_USERNAME` always wins (trimmed). A
/// pre-provisioned token without an explicit username fails safely instead
/// of silently claiming `worker_id` as the owner — that mismatch is exactly
/// what Nodepool rejects with "owner does not match token". The Worker-ID
/// fallback remains only for the password-based compatibility path, where
/// login itself proves the Worker ID is the account name.
#[cfg(feature = "worker")]
fn resolve_worker_owner(config: &HivemindConfig, worker_id: &str) -> Result<String> {
    let explicit = config
        .server
        .worker_nodepool_username
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(owner) = explicit {
        return Ok(owner.to_string());
    }
    let has_token = config
        .server
        .worker_nodepool_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some();
    if has_token {
        anyhow::bail!(
            "WORKER_NODEPOOL_TOKEN requires an explicit WORKER_NODEPOOL_USERNAME (or WORKER_USERNAME): \
             Nodepool validates the session owner against the token subject"
        );
    }
    Ok(worker_id.trim().to_string())
}

#[cfg(all(test, feature = "worker"))]
mod worker_owner_tests {
    use super::*;
    use hivemind_config::HivemindConfig;

    fn worker_config(
        token: Option<&str>,
        username: Option<&str>,
        password: Option<&str>,
    ) -> HivemindConfig {
        let mut config = HivemindConfig::for_test();
        config.server.worker_nodepool_token = token.map(str::to_string);
        config.server.worker_nodepool_username = username.map(str::to_string);
        config.server.worker_nodepool_password = password.map(str::to_string);
        config
    }

    #[test]
    fn explicit_username_wins_and_is_trimmed_with_a_token() {
        let config = worker_config(Some("jwt-token"), Some("  alice  "), None);

        assert_eq!(resolve_worker_owner(&config, "worker-1").unwrap(), "alice");
    }

    #[test]
    fn token_without_explicit_owner_fails_safely() {
        let config = worker_config(Some("jwt-token"), None, None);

        let error = resolve_worker_owner(&config, "worker-1")
            .unwrap_err()
            .to_string();
        assert!(error.contains("WORKER_NODEPOOL_USERNAME"));
        // The failure must not echo credential material or leak it via the id.
        assert!(!error.contains("jwt-token"));
    }

    #[test]
    fn blank_username_with_a_token_fails_like_a_missing_username() {
        let config = worker_config(Some("jwt-token"), Some("   "), None);

        assert!(resolve_worker_owner(&config, "worker-1").is_err());
    }

    #[test]
    fn password_path_falls_back_to_the_worker_id() {
        let config = worker_config(None, None, Some("password"));

        assert_eq!(
            resolve_worker_owner(&config, "worker-test").unwrap(),
            "worker-test"
        );
    }

    #[test]
    fn no_credentials_still_defaults_to_worker_id_for_ui_login_flow() {
        let config = worker_config(None, None, None);

        assert_eq!(
            resolve_worker_owner(&config, "worker-1").unwrap(),
            "worker-1"
        );
    }
}

async fn run_service_inner(
    role: ServiceRole,
    service_arguments: Vec<String>,
    dotenv_policy: DotenvLoadingPolicy,
) -> Result<()> {
    #[cfg(not(any(feature = "master", feature = "worker")))]
    let _ = &service_arguments;

    let config = HivemindConfig::load_with_dotenv_policy(dotenv_policy)?;
    #[cfg(feature = "worker")]
    let mut config = config;
    #[cfg(feature = "worker")]
    if role.includes_worker() && std::env::var_os("HIVEMIND_CONFIG").is_none() {
        // Downloaded workers must be runnable with only website credentials.
        // Keep the release egress gate enabled with the platform-safe defaults;
        // explicit operator environment variables still override these values.
        apply_worker_egress_defaults(&mut config);
    }

    let run_master = role.includes_master();
    let run_website = role.includes_website();
    let run_nodepool = role.includes_nodepool();
    let run_worker = role.includes_worker();

    #[cfg(not(feature = "master"))]
    let _ = run_master;
    #[cfg(not(feature = "website"))]
    let _ = run_website;
    #[cfg(not(feature = "nodepool"))]
    let _ = run_nodepool;
    #[cfg(not(feature = "worker"))]
    let _ = run_worker;

    #[cfg(target_os = "windows")]
    let _local_instance = {
        let client = match role {
            ServiceRole::Master => Some((
                client_runtime::ClientRole::Master,
                &config.server.master_http_addr,
            )),
            ServiceRole::Worker => Some((
                client_runtime::ClientRole::Worker,
                &config.server.worker_control_http_addr,
            )),
            _ => None,
        };
        if let Some((client_role, listen_addr)) = client {
            match client_runtime::local_instance::acquire_or_activate(client_role, listen_addr)
                .await?
            {
                client_runtime::local_instance::InstanceLaunch::Primary(guard) => Some(guard),
                client_runtime::local_instance::InstanceLaunch::Activated => {
                    info!("Activated existing {} client", client_role.as_str());
                    return Ok(());
                }
            }
        } else {
            None
        }
    };

    validate_service_config(&config, role)?;

    if cfg!(target_os = "windows") {
        for (enabled, client_role) in [
            (run_master, client_runtime::ClientRole::Master),
            (run_worker, client_runtime::ClientRole::Worker),
        ] {
            if !enabled {
                continue;
            }
            match client_runtime::update_loop::cleanup_activation_helpers_for_role(
                &config,
                client_role,
            ) {
                Ok(removed) if removed > 0 => info!(
                    role = client_role.as_str(),
                    removed, "Cleaned completed signed-update helper copies"
                ),
                Ok(_) => {}
                Err(error) => warn!(
                    role = client_role.as_str(),
                    error = %error,
                    "Could not clean completed signed-update helper copies; retrying later"
                ),
            }
        }
    }

    #[cfg(any(feature = "master", feature = "nodepool", feature = "worker"))]
    let mut shutdown_handles: Vec<watch::Sender<bool>> = Vec::new();
    #[cfg(all(
        not(feature = "master"),
        not(feature = "nodepool"),
        not(feature = "worker")
    ))]
    let shutdown_handles: Vec<watch::Sender<bool>> = Vec::new();

    let (activation_tx, mut activation_rx) = watch::channel(false);
    #[cfg(not(any(feature = "master", feature = "worker")))]
    let _ = &activation_tx;

    #[cfg(feature = "nodepool")]
    if run_nodepool {
        let db = DatabaseManager::new(&config).await?;
        db.run_migrations().await?;
        let seed_default_user = std::env::var("HIVEMIND_SEED_DEFAULT_USER").ok();
        if should_seed_default_user(seed_default_user.as_deref()) {
            hivemind_database::postgres::seed_default_user(&db.pool).await?;
        }
        let auth = AuthManager::new(&db, &config.auth.jwt_secret, config.auth.token_expiry_hours);
        let scheduler = TaskScheduler::new(db.clone(), auth.clone());

        let node_mgr = Arc::new(NodeManager::new(&config, db.clone()));
        let vpn = Arc::new(VpnService::new(config.clone(), db.clone())?);

        // Background loops
        let hb_handler = Arc::new(HeartbeatHandler::new(node_mgr.clone(), 30));
        let hb_shutdown = hb_handler.start_cleanup_loop(std::time::Duration::from_secs(10));
        shutdown_handles.push(hb_shutdown);

        let task_timeout = 30u64;
        let max_redispatch = 2i32;
        let session_registry = hivemind_client_core::SessionRegistry::shared(Default::default());
        let dispatcher = Arc::new(
            Dispatcher::new(db.clone(), task_timeout, max_redispatch)
                .with_worker_address_policy(
                    hivemind_node_manager::worker_address_policy_from_config(&config),
                )
                .with_worker_execution_private_key(
                    config.auth.worker_execution_private_key_pem.clone(),
                )
                .with_managed_consensus_config(&config.managed_consensus)
                .with_session_registry(session_registry.clone()),
        );
        let retired_v0 = dispatcher.retire_managed_function_v0_tasks().await?;
        if retired_v0 > 0 {
            info!(
                "Retired {} unfinished managed-function-v0 tasks",
                retired_v0
            );
        }

        let disp_shutdown = dispatcher
            .clone()
            .start_registered_dispatch_loop(std::time::Duration::from_secs(5));
        shutdown_handles.push(disp_shutdown);

        let timeout_shutdown = dispatcher
            .clone()
            .start_timeout_loop(std::time::Duration::from_secs(10));
        shutdown_handles.push(timeout_shutdown);

        // Build gRPC servers
        let np_state = Arc::new(NodepoolState {
            auth: auth.clone(),
            worker_execution_private_key_pem: config.auth.worker_execution_private_key_pem.clone(),
            worker_execution_public_key_pem: config.auth.worker_execution_public_key_pem.clone(),
            managed_consensus_rollout_mode: config.managed_consensus.rollout_mode,
            managed_consensus_replica_count: config.managed_consensus.replica_count,
            managed_consensus_quorum: config.managed_consensus.quorum,
            managed_consensus_max_replicas: config.managed_consensus.max_replicas,
            managed_consensus_timeout_secs: config.managed_consensus.timeout_secs,
            node_manager: node_mgr.clone(),
            session_registry: session_registry.clone(),
            dispatcher: Some(dispatcher.clone()),
            scheduler: scheduler.clone(),
            artifact_root: hivemind_node_manager::grpc::artifact_root_for_config(&config),
        });

        let user_svc = UserServiceServer::new(GrpcUserService::new(np_state.clone()));
        let node_svc = NodeManagerServiceServer::new(GrpcNodeManagerService::new(np_state.clone()));
        let master_svc = MasterNodeServiceServer::new(GrpcMasterNodeService::new(np_state.clone()));
        let output_svc =
            hivemind_proto::output_storage_service_server::OutputStorageServiceServer::new(
                hivemind_node_manager::grpc::GrpcOutputStorageService::new(np_state.clone()),
            )
            .max_decoding_message_size(hivemind_proto::OUTPUT_STORAGE_MESSAGE_MAX_BYTES)
            .max_encoding_message_size(hivemind_proto::OUTPUT_STORAGE_MESSAGE_MAX_BYTES);
        match hivemind_task_scheduler::spot_checks::SpotCheckSettings::from_env() {
            Ok(Some(settings)) => {
                let spot_state = np_state.clone();
                let key = config.auth.worker_execution_private_key_pem.clone();
                tokio::spawn(async move {
                    let repo = hivemind_task_scheduler::task_repository::TaskRepository::new(
                        spot_state.scheduler.database().pool.clone(),
                    );
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                    loop {
                        tick.tick().await;
                        if let Err(error) =
                            hivemind_task_scheduler::spot_checks::run_once(&repo, &settings, &key)
                                .await
                        {
                            tracing::warn!(error = %error, "spot check pass failed");
                        }
                    }
                });
            }
            Ok(None) => {}
            Err(error) => {
                warn!(error = %error, "spot checks are off: their settings are incomplete")
            }
        }
        let output_state = np_state.clone();
        tokio::spawn(async move {
            let repo = hivemind_task_scheduler::task_repository::TaskRepository::new(
                output_state.scheduler.database().pool.clone(),
            );
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
            loop {
                tick.tick().await;
                let storage = hivemind_node_manager::grpc::output_storage(&output_state);
                if let Err(error) = storage.place_certified(&repo).await {
                    tracing::warn!(error = %error, "output placement pass failed");
                }
                if let Err(error) = storage.maintain().await {
                    tracing::warn!(error = %error, "output maintenance pass failed");
                }
                if let Err(error) = repo.purge_staged_inputs().await {
                    tracing::warn!(error = %error, "staged input purge failed");
                }
            }
        });
        let artifact_svc = GeneralComputeArtifactServiceServer::new(
            GrpcGeneralComputeArtifactService::new(np_state.clone()),
        )
        .max_decoding_message_size(GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES)
        .max_encoding_message_size(GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES);
        let session_svc =
            WorkerSessionServiceServer::new(GrpcWorkerSessionService::new(np_state.clone()))
                .max_decoding_message_size(hivemind_proto::WORKER_SESSION_FRAME_MAX_BYTES)
                .max_encoding_message_size(hivemind_proto::WORKER_SESSION_FRAME_MAX_BYTES);
        let batch_svc =
            BatchRuntimeServiceServer::new(GrpcBatchRuntimeService::new(np_state.clone()));
        let source_svc = hivemind_proto::hcode_artifact_source_service_server::HcodeArtifactSourceServiceServer::new(
            hivemind_node_manager::hcode_sources::GrpcHcodeArtifactSourceService::new(
                db.pool.clone(), vpn.clone(),
            ),
        )
        .max_decoding_message_size(hivemind_node_manager::hcode_sources::HCODE_SOURCE_RPC_MAX_BYTES)
        .max_encoding_message_size(hivemind_node_manager::hcode_sources::HCODE_SOURCE_RPC_MAX_BYTES);
        let read_lease_svc = hivemind_proto::hcode_artifact_read_lease_service_server::HcodeArtifactReadLeaseServiceServer::new(
            hivemind_node_manager::hcode_reads::GrpcHcodeArtifactReadLeaseService::new(
                db.pool.clone(), &config.auth.worker_execution_private_key_pem,
                &config.auth.worker_execution_public_key_pem,
            )?,
        )
        .max_decoding_message_size(hivemind_node_manager::hcode_reads::HCODE_READ_LEASE_RPC_MAX_BYTES)
        .max_encoding_message_size(hivemind_node_manager::hcode_reads::HCODE_READ_LEASE_RPC_MAX_BYTES);
        let probe_svc = hivemind_proto::hcode_artifact_probe_service_server::HcodeArtifactProbeServiceServer::new(
            hivemind_node_manager::hcode_probes::GrpcHcodeArtifactProbeService::new(
                db.pool.clone(), vpn.clone(),
                &config.auth.worker_execution_private_key_pem,
                &config.auth.worker_execution_public_key_pem,
            )?,
        )
        .max_decoding_message_size(hivemind_node_manager::hcode_probes::HCODE_PROBE_RPC_MAX_BYTES)
        .max_encoding_message_size(hivemind_node_manager::hcode_probes::HCODE_PROBE_RPC_MAX_BYTES);
        let vpn_svc = VpnServiceServer::new(GrpcVpnService::new(vpn));
        // One swarm tracker serves both the tracker and the inference router, so a seed announce is seen by routing.
        let spot_check_svc = hivemind_proto::spot_check_service_server::SpotCheckServiceServer::new(
            hivemind_node_manager::spot_checks::GrpcSpotCheckService::new(np_state.clone()),
        );
        let swarm_tracker = hivemind_node_manager::llm_control::SwarmTracker::new();
        let answer_checks = hivemind_node_manager::llm_control::AnswerCheckSettings::from_env()
            .unwrap_or_else(|error| {
                warn!(error = %error, "answer checks are off: their settings are incomplete");
                None
            });
        let llm_svc = hivemind_proto::llm_inference_service_server::LlmInferenceServiceServer::new(
            hivemind_node_manager::llm_control::GrpcLlmInferenceService::new(
                np_state.clone(),
                db.pool.clone(),
            )
            .with_swarm_tracker(swarm_tracker.clone())
            .with_catalog_public_key_hex(llm_catalog_public_key_hex()?)
            .with_answer_checks(answer_checks),
        );
        let swarm_tracker_svc =
            hivemind_proto::model_swarm_tracker_service_server::ModelSwarmTrackerServiceServer::new(
                hivemind_node_manager::llm_control::GrpcModelSwarmTrackerService::new(
                    np_state.clone(),
                    db.pool.clone(),
                    swarm_tracker,
                ),
            );
        let job_svc = JobServiceServer::new(hivemind_node_manager::jobs::GrpcJobService::new(
            np_state.clone(),
        ))
        .max_decoding_message_size(hivemind_node_manager::jobs::JOB_RPC_MESSAGE_MAX_BYTES)
        .max_encoding_message_size(hivemind_node_manager::jobs::JOB_RPC_MESSAGE_MAX_BYTES);
        // Jobs are advanced by Nodepool itself, so the runner lives as long as the server.
        let _job_runner = hivemind_node_manager::jobs::spawn_job_runner(np_state.clone());
        // Returns the reservations of LLM admissions that never settled, for example after a crash.
        let _admission_reconciler =
            hivemind_node_manager::llm_control::spawn_admission_reconciler(db.pool.clone());
        hivemind_node_manager::expiry::spawn(db.pool.clone());

        // Operator metrics are served only when an address is configured.
        if let Some(value) = std::env::var("HIVEMIND_METRICS_ADDR")
            .ok()
            .filter(|value| !value.trim().is_empty())
        {
            let address = metrics::metrics_address(&value)?;
            let listener = tokio::net::TcpListener::bind(address).await?;
            tracing::info!(%address, "serving operator metrics");
            tokio::spawn(metrics::serve(listener, db.pool.clone()));
        }

        let np_addr = config.server.nodepool_grpc_addr.clone();
        tokio::spawn(async move {
            // A task request carries at most a manifest and what surrounds it. Anyone can send one, so it is read
            // only up to that size.
            let max_request = hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES + 1024 * 1024;
            let max_response = 128 * 1024 * 1024;
            // Connections of machines that vanished are closed instead of kept until TCP gives up.
            let keep_alive = Some(std::time::Duration::from_secs(30));
            if let Err(e) = tonic::transport::Server::builder()
                .http2_keepalive_interval(keep_alive)
                .http2_keepalive_timeout(keep_alive)
                .layer(hivemind_node_manager::public_errors::PublicErrors)
                .add_service(user_svc)
                .add_service(node_svc)
                .add_service(
                    master_svc
                        .max_decoding_message_size(max_request)
                        .max_encoding_message_size(max_response),
                )
                .add_service(artifact_svc)
                .add_service(output_svc)
                .add_service(source_svc)
                .add_service(read_lease_svc)
                .add_service(probe_svc)
                .add_service(batch_svc)
                .add_service(session_svc)
                .add_service(vpn_svc)
                .add_service(job_svc)
                .add_service(spot_check_svc)
                .add_service(llm_svc)
                .add_service(swarm_tracker_svc)
                .serve(np_addr.parse().unwrap())
                .await
            {
                tracing::error!("Nodepool gRPC server error: {}", e);
            }
        });
        info!(
            "Nodepool gRPC server started on {}",
            config.server.nodepool_grpc_addr
        );
    }

    #[cfg(any(feature = "master", feature = "worker"))]
    let mut local_ui_servers = Vec::new();

    #[cfg(feature = "master")]
    if run_master {
        let ui = local_ui_server::LocalUiServer::bind(
            &config.server.master_http_addr,
            &config.server.master_ui_dir,
            &config.server.master_cors_allowed_origins,
            client_runtime::ClientRole::Master,
        )
        .await?;
        ui.open_window(client_runtime::ClientRole::Master);
        ui.phase("connecting").await;
        let initialized = initialize_or_shutdown(
            async {
                let nodepool_grpc = nodepool_client_addr(&config, run_nodepool)?;
                let api = MasterApiServer::new(nodepool_grpc, config.clone()).await?;
                let app = api.into_router().fallback_service(
                    tower_http::services::ServeDir::new(&config.server.master_ui_dir)
                        .append_index_html_on_directories(true),
                );
                ui.publish(app).await;
                Ok::<(), anyhow::Error>(())
            },
            client_runtime::wait_for_local_ui_shutdown(),
        )
        .await;
        let cancelled = initialized.is_none();
        if let Some(Err(error)) = initialized {
            ui.fail("runtime_initialization_failed").await;
            tracing::error!(%error, "Master initialization failed; local UI remains available");
            if !ui.keep_failure_visible() {
                return Err(error);
            }
        }
        local_ui_servers.push(ui);
        if !cancelled {
            let update_shutdown = client_runtime::update_loop::start_update_loop(
                config.clone(),
                client_runtime::ClientRole::Master,
                service_arguments.clone(),
                activation_tx.clone(),
            );
            shutdown_handles.push(update_shutdown);
            info!(
                "Master HTTP API started on {}",
                config.server.master_http_addr
            );
        }
    }

    #[cfg(feature = "website")]
    if run_website {
        let nodepool_grpc = nodepool_client_addr(&config, run_nodepool)?;
        let jwt_secret = config.auth.jwt_secret.clone();
        let token_expiry = config.auth.token_expiry_hours;
        let api =
            WebsiteApiServer::new(jwt_secret, token_expiry, nodepool_grpc, config.clone()).await?;
        let addr = config.server.website_http_addr.clone();
        tokio::spawn(async move {
            if let Err(e) = api.serve(&addr).await {
                tracing::error!("Website API error: {}", e);
            }
        });
        info!(
            "Website HTTP API started on {}",
            config.server.website_http_addr
        );
    }

    #[cfg(feature = "worker")]
    if run_worker {
        let ui = local_ui_server::LocalUiServer::bind(
            &config.server.worker_control_http_addr,
            &config.server.worker_ui_dir,
            &config.server.worker_control_cors_allowed_origins,
            client_runtime::ClientRole::Worker,
        )
        .await?;
        ui.open_window(client_runtime::ClientRole::Worker);
        let shutdown_start = shutdown_handles.len();
        let mut worker_server = None;
        let initialized = initialize_or_shutdown(async {
        ui.phase("connecting").await;
        let configured_nodepool_addr = nodepool_client_addr(&config, run_nodepool)?;
        let require_external_overlay =
            client_runtime::external_overlay_required(&config, client_runtime::ClientRole::Worker);
        // An explicit role-scoped Headscale key makes VPN and Nodepool readiness
        // part of startup. Without one, preserve deferred UI-login enrollment.
        let vpn_endpoint = client_runtime::ensure_env_vpn_for_endpoint(
            &config,
            client_runtime::ClientRole::Worker,
            &configured_nodepool_addr,
        )
        .await?;
        let vpn_endpoint = match vpn_endpoint {
            Some(endpoint) => Some(endpoint),
            None => join_with_provisioned_token(&config, require_external_overlay).await?,
        };
        let nodepool_addr = match (require_external_overlay, vpn_endpoint.clone()) {
            (true, Some(endpoint)) => endpoint,
            (true, None) => String::new(),
            (false, Some(endpoint)) => endpoint,
            (false, None) => configured_nodepool_addr.clone(),
        };
        let nodepool_addr_state = std::sync::Arc::new(std::sync::Mutex::new(nodepool_addr.clone()));

        ui.phase("resources").await;
        let worker_id = std::env::var("WORKER_ID")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| format!("worker-{}", uuid::Uuid::new_v4()));
        let executor_config = config.clone();
        let executor = tokio::task::spawn_blocking(move || {
            let executor = Arc::new(WorkerExecutor::try_new(executor_config)?);
            let resources = executor.get_system_resources();
            info!(
                "Worker executor: {} cores, {} GB RAM",
                resources.cpu_cores, resources.total_memory_gb
            );
            Ok::<_, anyhow::Error>(executor)
        })
        .await
        .context("Worker runtime initialization task failed")??;

        ui.phase("services").await;
        let wk_addr = config.server.worker_grpc_addr.clone();
        // Bind before resolving credentials or scheduling registration. A worker
        // must never advertise/register before its control plane can accept RPCs.
        let wk_listener = tokio::net::TcpListener::bind(&wk_addr).await?;
        let overlay_ip = if vpn_endpoint.is_some() {
            client_runtime::current_vpn_session(client_runtime::ClientRole::Worker)
                .await
                .and_then(|session| session.overlay_ip.clone())
        } else {
            None
        };
        let worker_advertise_addr = if require_external_overlay {
            match overlay_ip.as_deref() {
                Some(overlay_ip) => nodepool_client::forwarded_overlay_advertise_addr(
                    &wk_addr,
                    config
                        .server
                        .worker_advertise_addr
                        .as_deref()
                        .unwrap_or_default(),
                    overlay_ip,
                )
                .context("strict external overlay requires a VPN-forwarded Worker callback")?,
                None => {
                    tracing::info!(
                        "Worker advertise address deferred until external overlay enrollment"
                    );
                    String::new()
                }
            }
        } else {
            match nodepool_client::advertise_addr_for_vpn(
                &wk_addr,
                config.server.worker_advertise_addr.clone(),
                overlay_ip.as_deref(),
            ) {
                Ok(addr) => addr,
                Err(err) if vpn_endpoint.is_some() => {
                    return Err(err.context(
                        "keyed Worker startup cannot determine a Headscale-reachable advertise address",
                    ));
                }
                Err(err) => {
                    // Local/UI deployments may defer the callback address until login.
                    tracing::info!(
                        error = %err,
                        "Worker advertise address deferred until local login"
                    );
                    String::new()
                }
            }
        };
        let worker_advertise_addr = if vpn_endpoint.is_some() {
            nodepool_client::validate_advertise_addr(&worker_advertise_addr).context(
                "keyed Worker startup requires a Nodepool-reachable WORKER_ADVERTISE_ADDR",
            )?
        } else {
            worker_advertise_addr
        };
        let wk_state = Arc::new(WorkerGrpcState::new_with_transfer_lease_authority(
            config.clone(),
            executor.clone(),
            worker_id.clone(),
            hivemind_worker_executor::grpc_server::NodepoolTransferLeaseAuthority::new_shared_with_mode(
                nodepool_addr_state.clone(),
                require_external_overlay,
            ),
        ));
        let runtime_admission = executor.runtime_admission();
        let wk_chunk_svc = GeneralComputeChunkServiceServer::new(
            GrpcGeneralComputeChunkService::new(wk_state.clone(), runtime_admission.clone()),
        )
        .max_decoding_message_size(GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES)
        .max_encoding_message_size(GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES);
        let worker_identity = wk_state.worker_identity_handle();
        let worker_node_service =
            GrpcWorkerNodeService::new(wk_state).with_runtime_admission(runtime_admission);
        let session_worker_service = Arc::new(worker_node_service.clone());
        let wk_svc = WorkerNodeServiceServer::new(worker_node_service)
            .max_decoding_message_size(WORKER_RPC_MESSAGE_MAX_BYTES)
            .max_encoding_message_size(WORKER_RPC_MESSAGE_MAX_BYTES);

        // The LLM host starts in the background (see `run_llm_host`, spawned once the Worker has an identity). The
        // LLM service is registered now and answers unavailable until the host is ready.
        let llm_config = llm_host_config();
        let llm_slot: Option<hivemind_llm_host::HostSlot> = llm_config
            .as_ref()
            .map(|_| Arc::new(std::sync::OnceLock::new()));
        let layer_slot = hivemind_llm_host::LayerSlot::default();
        let overlay_dialer: hivemind_llm_host::LayerDialer = Arc::new(|target| {
            Box::pin(async move {
                client_runtime::userspace_tcp_bridge(client_runtime::ClientRole::Worker, &target)
                    .await
            })
        });
        let admission_executor = executor.clone();
        let llm_service = match llm_slot.clone() {
            Some(slot) => match hivemind_llm_host::WorkerLlmGrpcService::from_public_key_pem(
                slot,
                &config.auth.worker_execution_public_key_pem,
                worker_id.clone(),
            )
            .map(|service| {
                // Tokens and responses name the ID this Worker registered under, as the task path does.
                let registered_identity = worker_identity.clone();
                service
                    .with_admission(Arc::new(move || {
                        admission_executor.sharing_status().accepts_tasks
                    }))
                    .with_layers(layer_slot.clone(), Arc::clone(&overlay_dialer))
                    .with_identity_source(Arc::new(move || {
                        registered_identity
                            .lock()
                            .ok()
                            .and_then(|identity| identity.clone())
                    }))
            }) {
                Ok(service) => Some(
                    hivemind_proto::worker_llm_service_server::WorkerLlmServiceServer::new(service),
                ),
                Err(error) => {
                    warn!(%error, "LLM serving is disabled: the worker execution public key is unusable");
                    None
                }
            },
            None => None,
        };
        let wk_incoming = without_delay(wk_listener);
        worker_server = Some(tokio::spawn(async move {
            let mut router = tonic::transport::Server::builder()
                .add_service(wk_svc)
                .add_service(wk_chunk_svc);
            if let Some(llm_service) = llm_service {
                router = router.add_service(llm_service);
            }
            if let Err(e) = router.serve_with_incoming(wk_incoming).await {
                tracing::error!("Worker gRPC server error: {}", e);
            }
        }));
        info!("Worker gRPC server started on {}", wk_addr);

        let worker_addr_state =
            std::sync::Arc::new(std::sync::Mutex::new(worker_advertise_addr.clone()));
        let control_profile = WorkerProfile::from_resource_spec(
            worker_id.clone(),
            worker_advertise_addr.clone(),
            std::env::var("WORKER_LOCATION").unwrap_or_else(|_| "local".into()),
            executor.get_resource_spec(),
        );
        let registered_identity: hivemind_worker_executor::control_api::SharedRegisteredIdentity =
            Default::default();
        let control_state = hivemind_worker_executor::control_api::ControlApiState {
            profile: control_profile,
            worker_addr: worker_addr_state.clone(),
            nodepool_addr: nodepool_addr_state.clone(),
            config: config.clone(),
            executor: executor.clone(),
            worker_service: Some(session_worker_service.clone()),
            worker_identity,
            registration_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            session_shutdown: std::sync::Arc::new(std::sync::Mutex::new(None)),
            web_auth: std::sync::Arc::new(std::sync::Mutex::new(
                hivemind_client_runtime::web_auth_slot::WebAuthSlot::default(),
            )),
            registered_identity: registered_identity.clone(),
        };
        let registration_slot = control_state.registration_shutdown.clone();
        let control_router = hivemind_worker_executor::control_api::router_with_ui_dir(
            control_state,
            &config.server.worker_control_cors_allowed_origins,
            Some(&config.server.worker_ui_dir),
        );
        info!(
            "Worker control HTTP API started on {}",
            config.server.worker_control_http_addr
        );
        // The LLM host and its model status reports use the identity of the latest registration, whichever path
        // made it: the pre-provisioned token or the local UI login. Before any registration the host waits and
        // the reporter skips its round.
        if let (Some(llm_settings), Some(slot)) = (llm_config, llm_slot) {
            let report_identity = registered_identity.clone();
            let layer_endpoint = start_layer_service(
                &config,
                layer_slot.clone(),
                Arc::clone(&overlay_dialer),
                executor.clone(),
                registered_identity.clone(),
                worker_addr_state.clone(),
            )
            .await;
            // Peers fetch model files from this port. On the overlay it must be forwarded like any other.
            let seed_address = llm_settings.seed.as_ref().map(|seed| {
                let overlay_port = seed.advertise.map_or(seed.listen.port(), |a| a.port());
                let port = peer_port::PeerPort::open(
                    overlay_port,
                    seed.listen.port(),
                    worker_addr_state.clone(),
                );
                Arc::new(move || port.address()) as hivemind_llm_host::SeedAddress
            });
            let link = hivemind_llm_host::NodepoolLink {
                seed_address,
                dialer: Some(Arc::clone(&overlay_dialer)),
                endpoint: nodepool_addr_state.clone(),
                identity: Arc::new(move || {
                    hivemind_worker_executor::control_api::registered_identity_snapshot(
                        &report_identity,
                    )
                }),
            };
            tokio::spawn(run_llm_host(
                llm_settings,
                slot,
                executor.clone(),
                link,
                (layer_slot, layer_endpoint),
            ));
        }
        let update_shutdown = client_runtime::update_loop::start_update_loop(
            config.clone(),
            client_runtime::ClientRole::Worker,
            service_arguments.clone(),
            activation_tx.clone(),
        );
        shutdown_handles.push(update_shutdown);

        // Only start the automatic registration loop when credentials/token are
        // already provisioned. Downloaded workers authenticate through the local
        // UI after VPN bootstrap and register from there.
        let has_preprovisioned_auth = config
            .server
            .worker_nodepool_token
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .is_some()
            || (config
                .server
                .worker_nodepool_username
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .is_some()
                && config
                    .server
                    .worker_nodepool_password
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .is_some());

        let preprovisioned_overlay_ready = !require_external_overlay || vpn_endpoint.is_some();
        if has_preprovisioned_auth && preprovisioned_overlay_ready {
            let worker_nodepool_token =
                worker_nodepool_token(&config, &nodepool_addr, &worker_id).await?;
            let worker_username = resolve_worker_owner(&config, &worker_id)?;
            hivemind_worker_executor::control_api::remember_registered_identity(
                &registered_identity,
                &worker_username,
                &worker_id,
                &worker_nodepool_token,
            );
            info!(
                worker_id = %worker_id,
                owner_set = !worker_username.is_empty(),
                "Worker registration and session owner resolved"
            );
            let client_instance_id =
                client_runtime::client_instance_id(client_runtime::ClientRole::Worker)?;
            let reg_shutdown = nodepool_client::start_registration_loop(
                executor.clone(),
                nodepool_client::RegistrationLoopConfig {
                    nodepool_addr: nodepool_addr_state.clone(),
                    worker_id: worker_id.clone(),
                    username: worker_username.clone(),
                    worker_addr: worker_addr_state.clone(),
                    worker_grpc_addr: wk_addr.clone(),
                    location: std::env::var("WORKER_LOCATION").unwrap_or_else(|_| "local".into()),
                    token: nodepool_client::LoopToken::registered(
                        registered_identity.clone(),
                        &worker_id,
                        &worker_nodepool_token,
                    ),
                    interval: std::time::Duration::from_secs(10),
                    require_external_overlay,
                },
            );
            // A later UI registration must see this loop instead of starting a second one.
            *registration_slot
                .lock()
                .unwrap_or_else(|err| err.into_inner()) = Some(reg_shutdown.clone());
            shutdown_handles.push(reg_shutdown);
            let session_shutdown = nodepool_client::start_session_loop(
                executor.clone(),
                nodepool_client::SessionLoopConfig {
                    nodepool_addr: nodepool_addr_state.clone(),
                    worker_id: worker_id.clone(),
                    username: worker_username,
                    client_instance_id,
                    token: nodepool_client::LoopToken::registered(
                        registered_identity.clone(),
                        &worker_id,
                        &worker_nodepool_token,
                    ),
                    interval: std::time::Duration::from_secs(10),
                    service: session_worker_service.clone(),
                    require_external_overlay,
                },
            );
            shutdown_handles.push(session_shutdown);
        } else if require_external_overlay && has_preprovisioned_auth {
            info!("Worker registration loop deferred until external overlay enrollment");
        } else {
            info!(
                "Worker registration loop deferred until UI login (no WORKER_NODEPOOL_TOKEN/USERNAME/PASSWORD)"
            );
        }
        ui.publish(control_router).await;
        Ok::<(), anyhow::Error>(())
        }, client_runtime::wait_for_local_ui_shutdown())
        .await;
        if !matches!(&initialized, Some(Ok(()))) {
            if let Some(server) = worker_server.take() {
                server.abort();
            }
            for handle in shutdown_handles.drain(shutdown_start..) {
                let _ = handle.send(true);
            }
        }
        if let Some(Err(error)) = initialized {
            ui.fail("runtime_initialization_failed").await;
            tracing::error!(%error, "Worker initialization failed; local UI remains available");
            if !ui.keep_failure_visible() {
                return Err(error);
            }
        }
        local_ui_servers.push(ui);
    }

    info!("Hivemind running. Press Ctrl+C to stop.");
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result?;
            info!("Shutdown requested");
        }
        changed = activation_rx.changed() => {
            if changed.is_ok() && *activation_rx.borrow() {
                info!("Verified client update activation requested; shutting down for restart");
            }
        }
        _ = client_runtime::wait_for_local_ui_shutdown() => {
            info!("Local UI quit confirmed; shutting down client services");
        }
    }

    for handle in shutdown_handles {
        let _ = handle.send(true);
    }
    info!("Shutting down...");
    Ok(())
}

#[cfg(feature = "worker")]
fn apply_worker_egress_defaults(config: &mut HivemindConfig) {
    if std::env::var_os("EXECUTOR_NETWORK_EGRESS_ENABLED").is_none() {
        config.executor.network_egress_enabled = true;
    }
    if std::env::var_os("EXECUTOR_NETWORK_EGRESS_MODE").is_none() {
        config.executor.network_egress_mode = "allowlist".into();
    }
    if std::env::var_os("EXECUTOR_NETWORK_EGRESS_TARGETS").is_none() {
        config.executor.network_egress_targets = ["8.8.8.8", "1.1.1.1", "100.64.0.0/10"]
            .into_iter()
            .map(str::to_owned)
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn startup_completion_preserves_its_result() {
        let result =
            initialize_or_shutdown(async { Ok::<_, anyhow::Error>(42) }, std::future::pending())
                .await;
        assert_eq!(result.unwrap().unwrap(), 42);
    }

    #[tokio::test]
    async fn confirmed_quit_does_not_wait_for_stalled_initialization() {
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            initialize_or_shutdown(std::future::pending::<Result<()>>(), async {}),
        )
        .await
        .expect("Quit must interrupt a stalled startup");
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn confirmed_quit_drops_in_flight_startup_resources() {
        struct StartupResource(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for StartupResource {
            fn drop(&mut self) {
                if let Some(released) = self.0.take() {
                    let _ = released.send(());
                }
            }
        }
        let (entered, started) = tokio::sync::oneshot::channel();
        let (quit, shutdown) = tokio::sync::oneshot::channel();
        let (released, release) = tokio::sync::oneshot::channel();
        let startup = tokio::spawn(initialize_or_shutdown(
            async move {
                let _resource = StartupResource(Some(released));
                let _ = entered.send(());
                std::future::pending::<Result<()>>().await
            },
            async move {
                let _ = shutdown.await;
            },
        ));
        started.await.unwrap();
        quit.send(()).unwrap();
        assert!(startup.await.unwrap().is_none());
        release
            .await
            .expect("cancelled startup must release its resources");
    }

    #[test]
    fn windows_standalone_clients_are_isolated_without_changing_all_mode() {
        assert_eq!(
            standalone_service_dotenv_policy(ServiceRole::Master, true),
            DotenvLoadingPolicy::ExecutableDirectoryOnly
        );
        assert_eq!(
            standalone_service_dotenv_policy(ServiceRole::Worker, true),
            DotenvLoadingPolicy::ExecutableDirectoryOnly
        );
        assert_eq!(
            standalone_service_dotenv_policy(ServiceRole::All, true),
            DotenvLoadingPolicy::SearchParents
        );
        assert_eq!(
            standalone_service_dotenv_policy(ServiceRole::Master, false),
            DotenvLoadingPolicy::SearchParents
        );
    }

    #[test]
    fn default_user_seed_requires_explicit_truthy_env_value() {
        assert!(!should_seed_default_user(None));
        assert!(!should_seed_default_user(Some("")));
        assert!(!should_seed_default_user(Some("false")));
        assert!(!should_seed_default_user(Some("0")));
        assert!(should_seed_default_user(Some("true")));
        assert!(should_seed_default_user(Some("1")));
        assert!(should_seed_default_user(Some("yes")));
    }

    #[test]
    fn master_startup_does_not_require_platform_jwt_secret() {
        // Given: a default control-plane secret (not distributed to masters).
        let mut config = HivemindConfig::default();
        config.auth.jwt_secret = "CHANGE_ME_IN_PRODUCTION".into();

        // When/Then: user-deployed master startup no longer requires JWT_SECRET.
        validate_service_config(&config, ServiceRole::Master).unwrap();
    }

    #[test]
    fn worker_startup_uses_public_key_and_not_control_plane_secret() {
        // Given: the embedded platform public key while JWT_SECRET remains default.
        let mut config = HivemindConfig::default();
        config.auth.jwt_secret = "CHANGE_ME_IN_PRODUCTION".into();

        // When/Then: worker-only startup succeeds without control-plane trust or private key.
        validate_service_config(&config, ServiceRole::Worker).unwrap();

        // Given: an invalid public key override.
        config.auth.worker_execution_public_key_pem = "not-a-key".into();

        // When: worker-only startup validates the verification key.
        let error = validate_service_config(&config, ServiceRole::Worker)
            .unwrap_err()
            .to_string();

        // Then: it reports the public-key boundary, not JWT_SECRET.
        assert!(error.contains("WORKER_EXECUTION_PUBLIC_KEY_PEM"));
        assert!(!error.contains("JWT_SECRET"));
    }

    #[test]
    fn nodepool_startup_requires_jwt_secret_and_execution_private_key() {
        // Given: valid control-plane auth but a missing worker-execution private key.
        let mut config = HivemindConfig::default();
        config.auth.jwt_secret = "unit-test-control-plane-secret-at-least-32-bytes".into();

        // When: nodepool startup validates both trust domains.
        let error = validate_service_config(&config, ServiceRole::Nodepool)
            .unwrap_err()
            .to_string();

        // Then: worker-execution signing material is independently required.
        assert!(error.contains("WORKER_EXECUTION_PRIVATE_KEY_PEM"));

        // Given: both trust domains are configured.
        let (private_key, _) = hivemind_config::generate_worker_execution_test_key_pair();
        config.auth.worker_execution_private_key_pem = private_key;

        // When/Then: nodepool startup accepts the complete trust contract.
        validate_service_config(&config, ServiceRole::Nodepool).unwrap();
    }

    #[cfg(any(feature = "master", feature = "worker"))]
    #[test]
    fn remote_master_or_worker_defaults_nodepool_endpoint_for_bind_addr() {
        let mut config = HivemindConfig::default();
        config.server.nodepool_grpc_addr = "0.0.0.0:50051".into();
        config.server.nodepool_grpc_endpoint = None;

        // Downloaded clients fall back to the platform VPN MagicDNS endpoint.
        assert_eq!(
            nodepool_client_addr(&config, false).unwrap(),
            client_runtime::DEFAULT_NODEPOOL_GRPC_ENDPOINT
        );

        config.server.nodepool_grpc_endpoint = Some("nodepool.internal:50051".into());
        assert_eq!(
            nodepool_client_addr(&config, false).unwrap(),
            "nodepool.internal:50051"
        );
    }

    #[cfg(any(feature = "master", feature = "worker", feature = "website"))]
    #[test]
    fn colocated_all_mode_normalizes_nodepool_bind_addr() {
        let mut config = HivemindConfig::default();
        config.server.nodepool_grpc_addr = "0.0.0.0:50051".into();
        config.server.nodepool_grpc_endpoint = None;

        assert_eq!(
            nodepool_client_addr(&config, true).unwrap(),
            "127.0.0.1:50051"
        );

        config.server.nodepool_grpc_addr = "[::]:50052".into();
        assert_eq!(nodepool_client_addr(&config, true).unwrap(), "[::1]:50052");
    }

    #[cfg(feature = "worker")]
    #[tokio::test]
    async fn worker_uses_configured_nodepool_token_without_login() {
        let mut config = HivemindConfig::default();
        config.server.worker_nodepool_token = Some(" worker-token ".into());
        let token = worker_nodepool_token(&config, "127.0.0.1:50051", "worker-1")
            .await
            .unwrap();
        assert_eq!(token, "worker-token");
    }

    #[cfg(all(feature = "nodepool", feature = "worker"))]
    mod outbound_session_integration {
        use super::*;
        use chrono::Utc;
        use hivemind_client_core::SessionRegistry;
        use hivemind_database::{
            postgres::{create_isolated_test_pool, run_migrations},
            DatabaseManager,
        };
        use hivemind_models::{Task, TaskStatus, WorkerNode, WorkerStatus};
        use hivemind_node_manager::outbound_session::GrpcWorkerSessionService;
        use hivemind_proto::{
            user_service_client::UserServiceClient, user_service_server::UserServiceServer,
            worker_session_service_server::WorkerSessionServiceServer, LoginRequest,
            RegisterUserRequest,
        };
        use hivemind_task_scheduler::{dispatcher::Dispatcher, TaskScheduler};
        use hivemind_worker_executor::{
            grpc_server::{
                GrpcWorkerNodeService, TransferLeaseAuthority, TransferLeaseAuthorityError,
                WorkerGrpcState,
            },
            nodepool_client::{start_session_loop, SessionLoopConfig},
            WorkerExecutor,
        };
        use std::{
            net::TcpListener,
            sync::{Arc, Mutex},
            time::Duration,
        };
        use tonic::transport::Server;
        use uuid::Uuid;

        #[derive(Clone)]
        struct AllowTransferLease;

        #[tonic::async_trait]
        impl TransferLeaseAuthority for AllowTransferLease {
            async fn validate(
                &self,
                _token: &str,
                _worker_id: &str,
                _task_id: &str,
                _execution_id: &str,
                _attempt_id: &str,
                _transfer_generation: i64,
                _idempotency_key: &str,
                _request_digest: &str,
            ) -> Result<(), TransferLeaseAuthorityError> {
                Ok(())
            }
        }

        #[tokio::test]
        async fn outbound_session_delivers_ack_and_failure_through_dispatcher() {
            let config = HivemindConfig::for_test();
            let fixture = match create_isolated_test_pool("hivemind_bin_session_fixture").await {
                Ok(fixture) => fixture,
                Err(_) => return,
            };
            run_migrations(&fixture.pool).await.unwrap();
            let db = DatabaseManager {
                pool: fixture.pool.clone(),
            };
            let auth = hivemind_auth::AuthManager::new(
                &db,
                &config.auth.jwt_secret,
                config.auth.token_expiry_hours,
            );
            let scheduler = TaskScheduler::new(db.clone(), auth.clone());
            let node_manager =
                Arc::new(hivemind_node_manager::NodeManager::new(&config, db.clone()));
            let session_registry = SessionRegistry::shared(Default::default());
            let dispatcher = Arc::new(
                Dispatcher::new(db.clone(), 300, 3)
                    .with_worker_address_policy(
                        hivemind_node_manager::worker_address_policy_from_config(&config),
                    )
                    .with_worker_execution_private_key(
                        config.auth.worker_execution_private_key_pem.clone(),
                    )
                    .with_session_registry(session_registry.clone()),
            );
            let state = Arc::new(hivemind_node_manager::grpc::NodepoolState {
                auth,
                worker_execution_private_key_pem: config
                    .auth
                    .worker_execution_private_key_pem
                    .clone(),
                worker_execution_public_key_pem: config
                    .auth
                    .worker_execution_public_key_pem
                    .clone(),
                managed_consensus_rollout_mode: config.managed_consensus.rollout_mode,
                managed_consensus_replica_count: config.managed_consensus.replica_count,
                managed_consensus_quorum: config.managed_consensus.quorum,
                managed_consensus_max_replicas: config.managed_consensus.max_replicas,
                managed_consensus_timeout_secs: config.managed_consensus.timeout_secs,
                node_manager: node_manager.clone(),
                session_registry: session_registry.clone(),
                dispatcher: Some(dispatcher.clone()),
                scheduler: scheduler.clone(),
                artifact_root: hivemind_node_manager::grpc::artifact_root_for_config(&config),
            });

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            drop(listener);
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let user_service = UserServiceServer::new(
                hivemind_node_manager::grpc::GrpcUserService::new(state.clone()),
            );
            let session_service =
                WorkerSessionServiceServer::new(GrpcWorkerSessionService::new(state));
            let server = tokio::spawn(async move {
                Server::builder()
                    .add_service(user_service)
                    .add_service(session_service)
                    .serve_with_shutdown(addr, async move {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .unwrap();
            });

            let endpoint = format!("http://{addr}");
            let mut user_client = loop {
                match UserServiceClient::connect(endpoint.clone()).await {
                    Ok(client) => break client,
                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                }
            };
            let username = format!("session-user-{}", Uuid::new_v4());
            let password = "session-test-password";
            let registration = user_client
                .register_user(RegisterUserRequest {
                    username: username.clone(),
                    password: password.into(),
                    email: format!("{username}@example.com"),
                })
                .await
                .unwrap()
                .into_inner();
            assert!(registration.success, "{}", registration.status_message);
            let token = user_client
                .login(LoginRequest {
                    username: username.clone(),
                    password: password.into(),
                })
                .await
                .unwrap()
                .into_inner()
                .token;

            let worker_id = format!("session-worker-{}", Uuid::new_v4());
            node_manager
                .register_worker(&WorkerNode {
                    id: Uuid::new_v4(),
                    worker_id: worker_id.clone(),
                    username: username.clone(),
                    ip: "127.0.0.1:1".into(),
                    virtual_ip: None,
                    hostname: Some("session-test-worker".into()),
                    cpu_cores: 4,
                    memory_gb: 16,
                    cpu_score: 400,
                    gpu_score: 0,
                    gpu_memory_gb: 0,
                    gpu_name: None,
                    vram_mb: 0,
                    storage_total_gb: 100,
                    storage_available_gb: 100,
                    provider_enabled: true,
                    cpu_cores_limit: 4,
                    memory_gb_limit: 16,
                    gpu_memory_gb_limit: 0,
                    storage_gb_limit: 100,
                    min_cpt_per_hour: 0,
                    location: "test".into(),
                    status: WorkerStatus::Active,
                    cpu_usage: 0.0,
                    memory_usage: 0.0,
                    gpu_usage: 0.0,
                    gpu_memory_usage: 0.0,
                    available_memory_gb: 16,
                    queue_capacity: 4,
                    general_compute_capabilities_json: None,
                    managed_dsl_capabilities_json: Some(
                        r#"[{"backend_id":"session-test-managed-dsl","runtime_version":"managed-function-v0","semantics_manifest_sha256":"sha256:d61a8134f665100855402d7455cfcf3b3e701a79ad43e0039f4ad6c5f05bafef","max_usage_units":1000,"max_output_bytes":1048576}]"#.into(),
                    ),
                    admission_mode: config.general_compute.admission_mode.to_string(),
                    dynamic_capabilities_json: None,
                    dynamic_capabilities_digest: None,
                    dynamic_admission_ready: false,
                    dynamic_readiness_reason: None,
                    dynamic_observed_at: None,
                    benchmark_report_json: Some(
                        serde_json::to_string(
                            &hivemind_models::observations::HardwareBenchmarkReport::ready_cpu_report(
                                4,
                            ),
                        )
                        .unwrap(),
                    ),
                    resource_observation_json: None,
                    last_heartbeat: Utc::now(),
                    registered_at: Utc::now(),
                    updated_at: Utc::now(),
                })
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO worker_reputation
                    (worker_id, successful_tasks, failed_tasks, score, banned)
                 VALUES ($1, 0, 0, 100, false)",
            )
            .bind(&worker_id)
            .execute(&db.pool)
            .await
            .unwrap();

            let task_id = format!("session-task-{}", Uuid::new_v4());
            scheduler
                .create_task(&Task {
                    id: Uuid::new_v4(),
                    task_id: task_id.clone(),
                    owner: username.clone(),
                    worker_id: None,
                    worker_ip: None,
                    status: TaskStatus::Pending,
                    status_message: None,
                    output: None,
                    result_torrent: None,
                    torrent_source: Some("null".into()),
                    runtime: None,
                    task_source: Some("return 1;".into()),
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
                    max_cpt: 100,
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
                })
                .await
                .unwrap();

            let executor = Arc::new(WorkerExecutor::new(config.clone()));
            // The session test checks delivery, not host policy: take the machine's own readings
            // (GPU load, fullscreen, battery) out of the admission check.
            executor.set_resource_telemetry_for_test(WorkerExecutor::calm_host_readings());
            let worker_state = Arc::new(WorkerGrpcState::new_with_transfer_lease_authority(
                config.clone(),
                executor.clone(),
                worker_id.clone(),
                Arc::new(AllowTransferLease),
            ));
            let session_shutdown = start_session_loop(
                executor,
                SessionLoopConfig {
                    nodepool_addr: Arc::new(Mutex::new(endpoint)),
                    worker_id: worker_id.clone(),
                    username: username.clone(),
                    client_instance_id: "session-test-client".into(),
                    token: hivemind_worker_executor::nodepool_client::LoopToken::fixed(token),
                    interval: Duration::from_millis(50),
                    service: Arc::new(GrpcWorkerNodeService::new(worker_state)),
                    require_external_overlay: false,
                },
            );
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if session_registry
                        .lock()
                        .unwrap()
                        .active_identity_for_worker(&worker_id)
                        .is_some()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("Worker session connects");

            assert_eq!(
                dispatcher
                    .dispatch_pending_from_registered_workers_and_execute()
                    .await
                    .unwrap(),
                1
            );
            let completed = tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    let task = scheduler.get_task(&task_id).await.unwrap().unwrap();
                    if matches!(
                        task.status,
                        TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Observed
                    ) {
                        break task;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("session result reaches the dispatcher");
            assert_eq!(completed.status, TaskStatus::Failed);
            assert_eq!(
                completed.status_message.as_deref(),
                Some("Task execution failed")
            );

            let _ = session_shutdown.send(true);
            let _ = shutdown_tx.send(());
            let _ = server.await;
            fixture.cleanup().await.unwrap();
        }
    }
}
