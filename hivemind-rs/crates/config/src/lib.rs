use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::str::FromStr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HivemindConfig {
    pub database: DatabaseConfig,
    pub redis: RedisConfig,
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub torrent: TorrentConfig,
    pub vpn: VpnConfig,
    pub executor: ExecutorConfig,
    #[serde(default)]
    pub general_compute: GeneralComputeConfig,
    #[serde(default)]
    pub managed_consensus: ManagedConsensusConfig,
    #[serde(default)]
    pub client_updates: ClientUpdateConfig,
    #[serde(default)]
    pub worker_sharing: WorkerSharingConfig,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerSharingMode {
    #[default]
    Always,
    Idle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerSharingConfig {
    pub mode: WorkerSharingMode,
    pub idle_seconds: u64,
    /// Linux has no session input sensor; require sustained low host CPU use.
    pub cpu_percent_threshold: f64,
    /// Whether this computer serves LLM requests from other accounts. Off until the Worker user turns it on; the
    /// owner's own devices are served either way.
    pub share_public_llm: bool,
}

impl Default for WorkerSharingConfig {
    fn default() -> Self {
        Self {
            mode: WorkerSharingMode::Always,
            idle_seconds: 300,
            cpu_percent_threshold: 20.0,
            share_public_llm: false,
        }
    }
}

impl WorkerSharingConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (1..=86400).contains(&self.idle_seconds),
            "worker idle_seconds must be between 1 and 86400"
        );
        anyhow::ensure!(
            self.cpu_percent_threshold.is_finite()
                && (0.0..=100.0).contains(&self.cpu_percent_threshold),
            "worker cpu_percent_threshold must be between 0 and 100"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerAdmissionMode {
    #[default]
    PublicDynamic,
    PrivateStatic,
}

impl std::fmt::Display for WorkerAdmissionMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::PublicDynamic => "public_dynamic",
            Self::PrivateStatic => "private_static",
        })
    }
}

impl FromStr for WorkerAdmissionMode {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "public_dynamic" | "public" => Ok(Self::PublicDynamic),
            "private_static" | "private" => Ok(Self::PrivateStatic),
            _ => Err("expected public_dynamic or private_static"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralComputeConfig {
    /// Public enrollment accepts bounded Worker capability/readiness reports;
    /// private mode retains the operator-owned worker-id maps below.
    #[serde(default)]
    pub admission_mode: WorkerAdmissionMode,
    /// Nodepool operator-approved registrations keyed by immutable worker id.
    /// Workers cannot populate this map through their registration RPC.
    #[serde(default)]
    pub trusted_worker_capabilities: BTreeMap<String, TrustedGeneralComputeWorkerRegistration>,
    /// Nodepool operator-approved closed-DSL registrations keyed by immutable worker id.
    /// This is deliberately separate from OCI capability snapshots.
    #[serde(default)]
    pub trusted_managed_dsl_worker_capabilities:
        BTreeMap<String, TrustedManagedDslWorkerRegistration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedGeneralComputeWorkerRegistration {
    /// Worker owner authorized to activate this exact capability registration.
    pub owner: String,
    #[serde(flatten)]
    pub registration: general_compute_runtime::TrustedWorkerCapabilityRegistration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedManagedDslWorkerRegistration {
    /// Worker owner authorized to activate this exact DSL registration.
    pub owner: String,
    pub registrations: Vec<general_compute_runtime::production::ManagedDslBackendRegistration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedConsensusConfig {
    #[serde(default)]
    pub rollout_mode: ManagedConsensusRolloutMode,
    #[serde(default = "default_consensus_replica_count")]
    pub replica_count: u16,
    /// Replicas dispatched when an enforce-mode hcode attempt is created. Unset dispatches
    /// all `replica_count` replicas at once. A smaller value dispatches that many and
    /// adds the rest only when the dispatched replicas cannot reach quorum or the
    /// deadline passes without a certificate.
    #[serde(default)]
    pub initial_replicas: Option<u16>,
    /// Seconds after dispatch before a lazily dispatched attempt adds its spare replica as a
    /// hedge. The deadline does not move, so the spare answers inside the window the attempt
    /// already has. Unset keeps the spare for the quorum-unreachable and deadline cases, as
    /// before. Must be at least 1 and below `timeout_secs`.
    #[serde(default)]
    pub hedge_after_secs: Option<u64>,
    /// Seconds to wait after quorum for in-flight replicas to return their receipts before the
    /// certificate is recorded. Receipts that arrive later are not billed. Must not exceed
    /// `timeout_secs`.
    #[serde(default = "default_consensus_drain_secs")]
    pub drain_secs: u64,
    #[serde(default = "default_consensus_quorum")]
    pub quorum: u16,
    #[serde(default = "default_consensus_max_replicas")]
    pub max_replicas: u16,
    #[serde(default = "default_consensus_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_consensus_max_result_bytes")]
    pub max_result_bytes: usize,
    /// Replicas of one managed task must belong to distinct owners. Disable only
    /// for local smoke and E2E runs in which one account operates several Workers.
    #[serde(default = "default_consensus_require_distinct_owners")]
    pub require_distinct_owners: bool,
}

fn default_consensus_replica_count() -> u16 {
    3
}

fn default_consensus_quorum() -> u16 {
    2
}

fn default_consensus_max_replicas() -> u16 {
    7
}

fn default_consensus_drain_secs() -> u64 {
    5
}

fn default_consensus_timeout_secs() -> u64 {
    120
}

fn default_consensus_max_result_bytes() -> usize {
    256 * 1024
}

fn default_consensus_require_distinct_owners() -> bool {
    true
}

fn default_client_updates_enabled() -> bool {
    true
}

fn default_client_update_channel() -> String {
    "stable".into()
}

fn default_client_update_check_interval_secs() -> u64 {
    6 * 60 * 60
}

fn default_client_update_max_package_bytes() -> u64 {
    8 * 1024 * 1024 * 1024
}

impl Default for ManagedConsensusConfig {
    fn default() -> Self {
        Self {
            rollout_mode: ManagedConsensusRolloutMode::default(),
            replica_count: default_consensus_replica_count(),
            initial_replicas: None,
            hedge_after_secs: None,
            drain_secs: default_consensus_drain_secs(),
            quorum: default_consensus_quorum(),
            max_replicas: default_consensus_max_replicas(),
            timeout_secs: default_consensus_timeout_secs(),
            max_result_bytes: default_consensus_max_result_bytes(),
            require_distinct_owners: default_consensus_require_distinct_owners(),
        }
    }
}

impl ManagedConsensusConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(2..=self.max_replicas).contains(&self.replica_count) {
            return Err(format!(
                "managed consensus replica count must be between 2 and {}, got {}",
                self.max_replicas, self.replica_count
            ));
        }
        if self.quorum <= self.replica_count / 2 || self.quorum > self.replica_count {
            return Err(format!(
                "managed consensus quorum must be a strict majority of {}, got {}",
                self.replica_count, self.quorum
            ));
        }
        if let Some(initial) = self.initial_replicas {
            if !(self.quorum..=self.replica_count).contains(&initial) {
                return Err(format!(
                    "managed consensus initial replicas must be between quorum {} and replica count {}, got {}",
                    self.quorum, self.replica_count, initial
                ));
            }
        }
        if let Some(hedge_after) = self.hedge_after_secs {
            if hedge_after == 0 || hedge_after >= self.timeout_secs {
                return Err(format!(
                    "managed consensus hedge must be at least 1 second and below the timeout {}, got {}",
                    self.timeout_secs, hedge_after
                ));
            }
        }
        if self.max_replicas > hivemind_managed_consensus::MAX_REPLICAS {
            return Err(format!(
                "managed consensus max replicas cannot exceed {}",
                hivemind_managed_consensus::MAX_REPLICAS
            ));
        }
        if self.drain_secs > self.timeout_secs {
            return Err(format!(
                "managed consensus drain must not exceed the timeout {}, got {}",
                self.timeout_secs, self.drain_secs
            ));
        }
        if self.timeout_secs == 0 || self.max_result_bytes == 0 {
            return Err("managed consensus timeout and result limit must be positive".into());
        }
        if self.timeout_secs > i64::MAX as u64 {
            return Err("managed consensus timeout exceeds the supported range".into());
        }
        Ok(())
    }
}

/// Runtime configuration for the signed update loop.
///
/// Empty endpoint/allow-list values deliberately leave updates deferred. They
/// are not replaced with an unsigned or unpinned source at runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientUpdateConfig {
    #[serde(default = "default_client_updates_enabled")]
    pub enabled: bool,
    /// Optional product override; the runtime derives the role-specific default.
    #[serde(default)]
    pub product: Option<String>,
    #[serde(default = "default_client_update_channel")]
    pub channel: String,
    #[serde(default)]
    pub keyset_url: Option<String>,
    #[serde(default)]
    pub manifest_url: Option<String>,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub install_root: Option<String>,
    #[serde(default)]
    pub staging_root: Option<String>,
    #[serde(default = "default_client_update_check_interval_secs")]
    pub check_interval_secs: u64,
    #[serde(default = "default_client_update_max_package_bytes")]
    pub max_package_bytes: u64,
}

impl Default for ClientUpdateConfig {
    fn default() -> Self {
        Self {
            enabled: default_client_updates_enabled(),
            product: None,
            channel: default_client_update_channel(),
            keyset_url: None,
            manifest_url: None,
            allowed_hosts: Vec::new(),
            install_root: None,
            staging_root: None,
            check_interval_secs: default_client_update_check_interval_secs(),
            max_package_bytes: default_client_update_max_package_bytes(),
        }
    }
}

impl ClientUpdateConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.check_interval_secs == 0 {
            return Err("client update check interval must be positive".into());
        }
        if self.check_interval_secs > 7 * 24 * 60 * 60 {
            return Err("client update check interval cannot exceed seven days".into());
        }
        if self.max_package_bytes == 0 || self.max_package_bytes > 8 * 1024 * 1024 * 1024 {
            return Err("client update package limit is outside the supported range".into());
        }
        if self
            .product
            .as_deref()
            .is_some_and(|product| product.trim().is_empty())
        {
            return Err("client update product must not be blank".into());
        }
        if self.channel.trim().is_empty() {
            return Err("client update channel must not be blank".into());
        }
        if self
            .install_root
            .as_deref()
            .is_some_and(|root| root.trim().is_empty())
            || self
                .staging_root
                .as_deref()
                .is_some_and(|root| root.trim().is_empty())
        {
            return Err("client update storage roots must not be blank".into());
        }
        if self.allowed_hosts.iter().any(|host| {
            let host = host.trim();
            host.is_empty()
                || host.contains('/')
                || host.contains('\\')
                || host.contains('@')
                || host.chars().any(|character| character.is_control())
        }) {
            return Err("client update approved hosts contain an invalid value".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManagedConsensusRolloutMode {
    Disabled,
    Observe,
    #[default]
    Enforce,
}

impl ManagedConsensusRolloutMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Observe => "observe",
            Self::Enforce => "enforce",
        }
    }
}

impl std::fmt::Display for ManagedConsensusRolloutMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ManagedConsensusRolloutMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "disabled" | "off" => Ok(Self::Disabled),
            "observe" => Ok(Self::Observe),
            "enforce" => Ok(Self::Enforce),
            other => Err(format!(
                "unsupported managed consensus rollout mode `{other}` (expected disabled, observe, or enforce)"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    pub url: String,
    pub max_connections: u32,
    pub min_connections: u32,
    pub idle_timeout_secs: u64,
    pub connect_timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedisConfig {
    pub url: String,
    pub pool_size: usize,
    pub connect_timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub nodepool_grpc_addr: String,
    #[serde(default)]
    pub nodepool_grpc_endpoint: Option<String>,
    pub master_http_addr: String,
    #[serde(default = "default_website_http_addr")]
    pub website_http_addr: String,
    pub worker_grpc_addr: String,
    pub worker_grpc_port: u16,
    #[serde(default = "default_worker_control_http_addr")]
    pub worker_control_http_addr: String,
    #[serde(default = "default_master_ui_dir")]
    pub master_ui_dir: String,
    #[serde(default = "default_worker_ui_dir")]
    pub worker_ui_dir: String,
    #[serde(default)]
    pub worker_advertise_addr: Option<String>,
    #[serde(default)]
    pub worker_nodepool_token: Option<String>,
    #[serde(default)]
    pub worker_nodepool_username: Option<String>,
    #[serde(default)]
    pub worker_nodepool_password: Option<String>,
    #[serde(default = "default_master_cors_allowed_origins")]
    pub master_cors_allowed_origins: Vec<String>,
    #[serde(default = "default_website_cors_allowed_origins")]
    pub website_cors_allowed_origins: Vec<String>,
    #[serde(default = "default_worker_control_cors_allowed_origins")]
    pub worker_control_cors_allowed_origins: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    pub jwt_secret: String,
    /// Platform Ed25519 private key PEM used by nodepool to sign worker-execution tokens.
    #[serde(default)]
    pub worker_execution_private_key_pem: String,
    /// Platform Ed25519 public key PEM used by workers to verify execution tokens.
    /// Official workers embed a default; self-hosted platforms can override this.
    #[serde(default = "default_worker_execution_public_key_pem")]
    pub worker_execution_public_key_pem: String,
    pub token_expiry_hours: i64,
    pub refresh_expiry_hours: i64,
    pub bcrypt_cost: u32,
}

impl AuthConfig {
    pub fn validate_jwt_secret(&self) -> anyhow::Result<()> {
        validate_secret(
            &self.jwt_secret,
            "JWT_SECRET",
            &["CHANGE_ME_IN_PRODUCTION", "change-me-in-production"],
        )
    }

    pub fn validate_worker_execution_private_key(&self) -> anyhow::Result<()> {
        let pem = self.worker_execution_private_key_pem.trim();
        if pem.is_empty() {
            anyhow::bail!("WORKER_EXECUTION_PRIVATE_KEY_PEM must be set to a non-default value");
        }
        let pem = pem.replace("\\n", "\n");
        jsonwebtoken::EncodingKey::from_ed_pem(pem.as_bytes()).map_err(|error| {
            anyhow::anyhow!(
                "WORKER_EXECUTION_PRIVATE_KEY_PEM is not a valid Ed25519 private key PEM: {error}"
            )
        })?;
        Ok(())
    }

    pub fn validate_worker_execution_public_key(&self) -> anyhow::Result<()> {
        let pem = self.worker_execution_public_key_pem.trim();
        if pem.is_empty() {
            anyhow::bail!("WORKER_EXECUTION_PUBLIC_KEY_PEM must be set to a non-default value");
        }
        let pem = pem.replace("\\n", "\n");
        jsonwebtoken::DecodingKey::from_ed_pem(pem.as_bytes()).map_err(|error| {
            anyhow::anyhow!(
                "WORKER_EXECUTION_PUBLIC_KEY_PEM is not a valid Ed25519 public key PEM: {error}"
            )
        })?;
        Ok(())
    }
}

fn validate_secret(secret: &str, name: &str, placeholders: &[&str]) -> anyhow::Result<()> {
    let secret = secret.trim();
    if secret.is_empty()
        || placeholders
            .iter()
            .any(|placeholder| secret.eq_ignore_ascii_case(placeholder))
    {
        anyhow::bail!("{name} must be set to a non-default value");
    }
    if secret.len() < 32 {
        anyhow::bail!("{name} must contain at least 32 bytes");
    }

    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentConfig {
    pub api_dir: String,
    pub bt_dir: String,
    #[serde(default = "default_torrent_announce_url")]
    pub announce_url: String,
    #[serde(default = "default_torrent_tracker_listen_addr")]
    pub tracker_listen_addr: String,
    #[serde(default = "default_torrent_seed_listen_addr")]
    pub seed_listen_addr: String,
    #[serde(default)]
    pub seed_advertise_host: Option<String>,
    #[serde(default)]
    pub allow_local_task_artifacts: bool,
    #[serde(default)]
    pub task_artifact_base_url: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalOverlayMode {
    /// Local/compose deployments may use a directly reachable Nodepool endpoint.
    #[default]
    Local,
    /// Client operations require an active authenticated overlay session.
    Strict,
}

impl std::fmt::Display for ExternalOverlayMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Local => "local",
            Self::Strict => "strict",
        })
    }
}

impl FromStr for ExternalOverlayMode {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local" => Ok(Self::Local),
            "strict" | "external" => Ok(Self::Strict),
            _ => Err("expected local or strict"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VpnConfig {
    pub headscale_url: String,
    /// Public login server advertised to clients. Falls back to headscale_url.
    #[serde(default)]
    pub headscale_login_server: String,
    pub headscale_api_key: String,
    pub base_virtual_ip: String,
    pub vpn_network: String,
    /// Platform WireGuard public key (hex-encoded, 32 bytes) for embedded client connections.
    /// This is the nodepool's WireGuard public key that clients will connect to.
    #[serde(default)]
    pub wireguard_platform_public_key: String,
    /// Platform WireGuard endpoint (host:port) for embedded client connections.
    /// This is the nodepool's WireGuard listen address.
    #[serde(default)]
    pub wireguard_platform_endpoint: String,
    /// External mode rejects direct host-to-Nodepool readiness as a substitute for
    /// an authenticated Headscale/libtailscale session. Local remains the compose default.
    #[serde(default)]
    pub external_overlay_mode: ExternalOverlayMode,
    /// Maximum time a keyed client startup may wait for the VPN/Nodepool path.
    #[serde(default = "default_vpn_startup_timeout_secs")]
    pub startup_timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutorConfig {
    pub sandbox_dir: String,
    pub max_cpu_percent: f64,
    pub max_memory_mb: u64,
    pub task_timeout_secs: u64,
    pub max_concurrent_tasks: usize,
    #[serde(default = "default_sandbox_mode")]
    pub sandbox_mode: String,
    #[serde(default = "default_network_egress_enabled")]
    pub network_egress_enabled: bool,
    #[serde(default = "default_network_egress_mode")]
    pub network_egress_mode: String,
    #[serde(default)]
    pub network_egress_targets: Vec<String>,
}

impl Default for HivemindConfig {
    fn default() -> Self {
        Self {
            database: DatabaseConfig {
                url: "postgres://hivemind:replace-with-a-strong-password@localhost:5432/hivemind"
                    .into(),
                max_connections: 20,
                min_connections: 2,
                idle_timeout_secs: 300,
                connect_timeout_secs: 10,
            },
            redis: RedisConfig {
                url: "redis://localhost:6379".into(),
                pool_size: 16,
                connect_timeout_secs: 5,
            },
            server: ServerConfig {
                nodepool_grpc_addr: "0.0.0.0:50051".into(),
                nodepool_grpc_endpoint: None,
                master_http_addr: "0.0.0.0:8082".into(),
                website_http_addr: default_website_http_addr(),
                worker_grpc_addr: "0.0.0.0:50053".into(),
                worker_grpc_port: 50053,
                worker_control_http_addr: default_worker_control_http_addr(),
                master_ui_dir: default_master_ui_dir(),
                worker_ui_dir: default_worker_ui_dir(),
                worker_advertise_addr: None,
                worker_nodepool_token: None,
                worker_nodepool_username: None,
                worker_nodepool_password: None,
                master_cors_allowed_origins: default_master_cors_allowed_origins(),
                website_cors_allowed_origins: default_website_cors_allowed_origins(),
                worker_control_cors_allowed_origins: default_worker_control_cors_allowed_origins(),
            },
            auth: AuthConfig {
                jwt_secret: "CHANGE_ME_IN_PRODUCTION".into(),
                worker_execution_private_key_pem: String::new(),
                worker_execution_public_key_pem: default_worker_execution_public_key_pem(),
                token_expiry_hours: 24,
                refresh_expiry_hours: 168,
                bcrypt_cost: 12,
            },
            torrent: TorrentConfig {
                api_dir: "./api/torrents".into(),
                bt_dir: "./bt_torrents".into(),
                announce_url: "http://localhost:6969/announce".into(),
                tracker_listen_addr: default_torrent_tracker_listen_addr(),
                seed_listen_addr: default_torrent_seed_listen_addr(),
                seed_advertise_host: None,
                allow_local_task_artifacts: false,
                task_artifact_base_url: None,
            },
            vpn: VpnConfig {
                headscale_url: "https://Headscale.justin0711.com".into(),
                headscale_login_server: "https://Headscale.justin0711.com".into(),
                headscale_api_key: "".into(),
                base_virtual_ip: "100.64.0.0".into(),
                wireguard_platform_public_key: String::new(),
                wireguard_platform_endpoint: String::new(),
                external_overlay_mode: ExternalOverlayMode::default(),
                startup_timeout_secs: default_vpn_startup_timeout_secs(),
                vpn_network: "100.64.0.0/10".into(),
            },
            executor: ExecutorConfig {
                sandbox_dir: "./sandbox".into(),
                max_cpu_percent: 80.0,
                max_memory_mb: 4096,
                task_timeout_secs: 3600,
                max_concurrent_tasks: 4,
                sandbox_mode: default_sandbox_mode(),
                network_egress_enabled: default_network_egress_enabled(),
                network_egress_mode: default_network_egress_mode(),
                network_egress_targets: vec![],
            },
            general_compute: GeneralComputeConfig::default(),
            managed_consensus: ManagedConsensusConfig::default(),
            client_updates: ClientUpdateConfig::default(),
            worker_sharing: WorkerSharingConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DotenvLoadingPolicy {
    /// Search the current directory and its parents for `.env` (legacy behavior).
    SearchParents,
    /// Load `.env` only from the current working directory.
    CurrentDirectoryOnly,
    /// Load `.env` beside the executable, independent of its working directory.
    ExecutableDirectoryOnly,
}

fn load_dotenv(policy: DotenvLoadingPolicy, executable: Option<&std::path::Path>) {
    match policy {
        DotenvLoadingPolicy::SearchParents => {
            dotenvy::dotenv().ok();
        }
        DotenvLoadingPolicy::CurrentDirectoryOnly => {
            dotenvy::from_path(".env").ok();
        }
        DotenvLoadingPolicy::ExecutableDirectoryOnly => {
            if let Some(directory) = executable.and_then(std::path::Path::parent) {
                dotenvy::from_path(directory.join(".env")).ok();
            }
        }
    }
}

impl HivemindConfig {
    pub fn for_test() -> Self {
        let mut config = Self::default();
        config.general_compute.admission_mode = WorkerAdmissionMode::PrivateStatic;
        let (private_key, public_key) = generate_worker_execution_test_key_pair();
        config.torrent.allow_local_task_artifacts = true;
        config.auth.worker_execution_private_key_pem = private_key;
        config.auth.worker_execution_public_key_pem = public_key;
        config.database.url = std::env::var("HIVEMIND_TEST_DATABASE_URL").unwrap_or_else(|_| {
            "postgres://hivemind:replace-with-a-test-password@localhost:5432/hivemind_test".into()
        });
        config
    }

    /// Loads configuration using the legacy parent-searching `.env` behavior.
    pub fn load() -> anyhow::Result<Self> {
        Self::load_with_dotenv_policy(DotenvLoadingPolicy::SearchParents)
    }

    /// Loads JSON/default configuration first, then applies environment overrides.
    ///
    /// Packaged clients use `ExecutableDirectoryOnly` so their `.env` cannot be
    /// inherited from a workspace even when launched from a different directory.
    pub fn load_with_dotenv_policy(policy: DotenvLoadingPolicy) -> anyhow::Result<Self> {
        let executable = if policy == DotenvLoadingPolicy::ExecutableDirectoryOnly {
            std::env::current_exe().ok()
        } else {
            None
        };
        load_dotenv(policy, executable.as_deref());

        let mut config = match std::env::var("HIVEMIND_CONFIG") {
            Ok(path) => {
                let contents = std::fs::read_to_string(&path)?;
                serde_json::from_str(&contents)?
            }
            Err(_) => {
                let mut config = Self::default();
                config.executor.sandbox_mode = "production".into();
                config
            }
        };
        config.apply_env_overrides()?;
        config.resolve_packaged_ui_dirs();
        Ok(config)
    }

    #[cfg(test)]
    fn load_from_env() -> Self {
        let mut config = Self::default();
        config.executor.sandbox_mode = "production".into();
        config
            .apply_env_overrides()
            .expect("test environment overrides must be valid");
        config
    }

    fn apply_env_overrides(&mut self) -> anyhow::Result<()> {
        if let Ok(value) = std::env::var("WORKER_SHARING_MODE") {
            self.worker_sharing.mode = match value.trim() {
                "always" => WorkerSharingMode::Always,
                "idle" => WorkerSharingMode::Idle,
                _ => anyhow::bail!("WORKER_SHARING_MODE must be always or idle"),
            };
        }
        if let Ok(value) = std::env::var("WORKER_IDLE_SECONDS") {
            self.worker_sharing.idle_seconds = parse_env("WORKER_IDLE_SECONDS", &value)?;
        }
        if let Ok(value) = std::env::var("WORKER_IDLE_CPU_PERCENT") {
            self.worker_sharing.cpu_percent_threshold =
                parse_env("WORKER_IDLE_CPU_PERCENT", &value)?;
        }
        self.worker_sharing.validate()?;
        if let Ok(url) = std::env::var("DATABASE_URL") {
            self.database.url = url;
        }
        if let Ok(url) = std::env::var("REDIS_URL") {
            self.redis.url = url;
        }
        if let Ok(addr) = std::env::var("NODEPOOL_GRPC_ADDR") {
            if !addr.trim().is_empty() {
                self.server.nodepool_grpc_addr = addr;
            }
        }
        if let Ok(endpoint) = std::env::var("NODEPOOL_GRPC_ENDPOINT") {
            if !endpoint.trim().is_empty() {
                self.server.nodepool_grpc_endpoint = Some(endpoint);
            }
        }
        if let Ok(addr) = std::env::var("MASTER_HTTP_ADDR") {
            self.server.master_http_addr = addr;
        }
        if let Ok(addr) = std::env::var("WEBSITE_HTTP_ADDR") {
            self.server.website_http_addr = addr;
        }
        if let Ok(dir) = std::env::var("MASTER_UI_DIR") {
            self.server.master_ui_dir = dir;
        }
        if let Ok(addr) = std::env::var("WORKER_GRPC_ADDR") {
            self.server.worker_grpc_addr = addr;
        }
        if let Ok(dir) = std::env::var("WORKER_UI_DIR") {
            self.server.worker_ui_dir = dir;
        }
        if let Ok(addr) = std::env::var("WORKER_CONTROL_HTTP_ADDR") {
            self.server.worker_control_http_addr = addr;
        }
        if let Ok(addr) = std::env::var("WORKER_ADVERTISE_ADDR") {
            if !addr.trim().is_empty() {
                self.server.worker_advertise_addr = Some(addr);
            }
        }
        if let Ok(token) = std::env::var("WORKER_NODEPOOL_TOKEN") {
            self.server.worker_nodepool_token = Some(token);
        }
        if let Ok(username) = std::env::var("WORKER_NODEPOOL_USERNAME") {
            self.server.worker_nodepool_username = Some(username);
        }
        if let Ok(password) = std::env::var("WORKER_NODEPOOL_PASSWORD") {
            self.server.worker_nodepool_password = Some(password);
        }
        if self.server.worker_nodepool_username.is_none() {
            if let Ok(username) = std::env::var("WORKER_USERNAME") {
                self.server.worker_nodepool_username = Some(username);
            }
        }
        if self.server.worker_nodepool_password.is_none() {
            if let Ok(password) = std::env::var("WORKER_PASSWORD") {
                self.server.worker_nodepool_password = Some(password);
            }
        }
        if let Ok(origins) = std::env::var("MASTER_CORS_ALLOWED_ORIGINS") {
            self.server.master_cors_allowed_origins = parse_csv(&origins);
        }
        if let Ok(origins) = std::env::var("WEBSITE_CORS_ALLOWED_ORIGINS") {
            self.server.website_cors_allowed_origins = parse_csv(&origins);
        }
        if let Ok(origins) = std::env::var("WORKER_CONTROL_CORS_ALLOWED_ORIGINS") {
            self.server.worker_control_cors_allowed_origins = parse_csv(&origins);
        }
        if let Ok(secret) = std::env::var("JWT_SECRET") {
            self.auth.jwt_secret = secret;
        }
        if let Ok(private_key) = std::env::var("WORKER_EXECUTION_PRIVATE_KEY_PEM") {
            self.auth.worker_execution_private_key_pem = private_key;
        }
        if let Ok(public_key) = std::env::var("WORKER_EXECUTION_PUBLIC_KEY_PEM") {
            self.auth.worker_execution_public_key_pem = public_key;
        }
        if let Ok(mode) = std::env::var("MANAGED_CONSENSUS_ROLLOUT_MODE") {
            self.managed_consensus.rollout_mode =
                parse_env("MANAGED_CONSENSUS_ROLLOUT_MODE", &mode)?;
        }
        if let Ok(value) = std::env::var("MANAGED_CONSENSUS_REPLICA_COUNT") {
            self.managed_consensus.replica_count =
                parse_env("MANAGED_CONSENSUS_REPLICA_COUNT", &value)?;
        }
        if let Ok(value) = std::env::var("MANAGED_CONSENSUS_INITIAL_REPLICAS") {
            self.managed_consensus.initial_replicas =
                Some(parse_env("MANAGED_CONSENSUS_INITIAL_REPLICAS", &value)?);
        }
        if let Ok(value) = std::env::var("MANAGED_CONSENSUS_HEDGE_AFTER_SECS") {
            self.managed_consensus.hedge_after_secs =
                Some(parse_env("MANAGED_CONSENSUS_HEDGE_AFTER_SECS", &value)?);
        }
        if let Ok(value) = std::env::var("MANAGED_CONSENSUS_DRAIN_SECS") {
            self.managed_consensus.drain_secs = parse_env("MANAGED_CONSENSUS_DRAIN_SECS", &value)?;
        }
        if let Ok(value) = std::env::var("MANAGED_CONSENSUS_QUORUM") {
            self.managed_consensus.quorum = parse_env("MANAGED_CONSENSUS_QUORUM", &value)?;
        }
        if let Ok(value) = std::env::var("MANAGED_CONSENSUS_MAX_REPLICAS") {
            self.managed_consensus.max_replicas =
                parse_env("MANAGED_CONSENSUS_MAX_REPLICAS", &value)?;
        }
        if let Ok(value) = std::env::var("MANAGED_CONSENSUS_TIMEOUT_SECS") {
            self.managed_consensus.timeout_secs =
                parse_env("MANAGED_CONSENSUS_TIMEOUT_SECS", &value)?;
        }
        if let Ok(value) = std::env::var("MANAGED_CONSENSUS_MAX_RESULT_BYTES") {
            self.managed_consensus.max_result_bytes =
                parse_env("MANAGED_CONSENSUS_MAX_RESULT_BYTES", &value)?;
        }
        if let Ok(value) = std::env::var("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS") {
            self.managed_consensus.require_distinct_owners =
                parse_env("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS", &value)?;
        }
        self.managed_consensus
            .validate()
            .map_err(|error| anyhow::anyhow!("invalid managed consensus configuration: {error}"))?;
        if let Ok(enabled) = std::env::var("UPDATE_ENABLED") {
            self.client_updates.enabled = parse_env("UPDATE_ENABLED", &enabled)?;
        }
        if let Ok(product) = std::env::var("UPDATE_PRODUCT") {
            let product = product.trim().to_string();
            self.client_updates.product = if product.is_empty() {
                None
            } else {
                Some(product)
            };
        }
        if let Ok(channel) = std::env::var("UPDATE_CHANNEL") {
            self.client_updates.channel = channel.trim().to_string();
        }
        if let Ok(url) = std::env::var("UPDATE_KEYSET_URL") {
            let url = url.trim().to_string();
            self.client_updates.keyset_url = if url.is_empty() { None } else { Some(url) };
        }
        if let Ok(url) = std::env::var("UPDATE_MANIFEST_URL") {
            let url = url.trim().to_string();
            self.client_updates.manifest_url = if url.is_empty() { None } else { Some(url) };
        }
        if let Ok(hosts) = std::env::var("UPDATE_ALLOWED_HOSTS") {
            self.client_updates.allowed_hosts = parse_csv(&hosts);
        }
        if let Ok(root) = std::env::var("UPDATE_INSTALL_ROOT") {
            let root = root.trim().to_string();
            self.client_updates.install_root = if root.is_empty() { None } else { Some(root) };
        }
        if let Ok(root) = std::env::var("UPDATE_STAGING_ROOT") {
            let root = root.trim().to_string();
            self.client_updates.staging_root = if root.is_empty() { None } else { Some(root) };
        }
        if let Ok(value) = std::env::var("UPDATE_CHECK_INTERVAL_SECS") {
            self.client_updates.check_interval_secs =
                parse_env("UPDATE_CHECK_INTERVAL_SECS", &value)?;
        }
        if let Ok(value) = std::env::var("UPDATE_MAX_PACKAGE_BYTES") {
            self.client_updates.max_package_bytes = parse_env("UPDATE_MAX_PACKAGE_BYTES", &value)?;
        }
        self.client_updates
            .validate()
            .map_err(|error| anyhow::anyhow!("invalid client update configuration: {error}"))?;
        if let Ok(mode) = std::env::var("HIVEMIND_WORKER_ADMISSION_MODE") {
            self.general_compute.admission_mode =
                parse_env("HIVEMIND_WORKER_ADMISSION_MODE", &mode)?;
        }
        if let Ok(registrations) =
            std::env::var("HIVEMIND_GENERAL_COMPUTE_TRUSTED_WORKER_CAPABILITIES")
        {
            if !registrations.trim().is_empty() {
                self.general_compute.trusted_worker_capabilities =
                    serde_json::from_str(&registrations).map_err(|error| {
                        anyhow::anyhow!(
                            "invalid HIVEMIND_GENERAL_COMPUTE_TRUSTED_WORKER_CAPABILITIES: {error}"
                        )
                    })?;
            }
        }
        if let Ok(registrations) = std::env::var("HIVEMIND_MANAGED_DSL_TRUSTED_WORKER_CAPABILITIES")
        {
            if !registrations.trim().is_empty() {
                self.general_compute.trusted_managed_dsl_worker_capabilities =
                    serde_json::from_str(&registrations).map_err(|error| {
                        anyhow::anyhow!(
                            "invalid HIVEMIND_MANAGED_DSL_TRUSTED_WORKER_CAPABILITIES: {error}"
                        )
                    })?;
            }
        }
        if let Ok(dir) = std::env::var("EXECUTOR_SANDBOX_DIR") {
            self.executor.sandbox_dir = dir;
        }
        if let Ok(value) = std::env::var("EXECUTOR_MAX_CPU_PERCENT") {
            self.executor.max_cpu_percent = parse_env("EXECUTOR_MAX_CPU_PERCENT", &value)?;
        }
        if let Ok(value) = std::env::var("EXECUTOR_MAX_MEMORY_MB") {
            self.executor.max_memory_mb = parse_env("EXECUTOR_MAX_MEMORY_MB", &value)?;
        }
        if let Ok(value) = std::env::var("EXECUTOR_TASK_TIMEOUT_SECS") {
            self.executor.task_timeout_secs = parse_env("EXECUTOR_TASK_TIMEOUT_SECS", &value)?;
        }
        if let Ok(value) = std::env::var("EXECUTOR_MAX_CONCURRENT_TASKS") {
            self.executor.max_concurrent_tasks =
                parse_env("EXECUTOR_MAX_CONCURRENT_TASKS", &value)?;
        }
        if let Ok(mode) = std::env::var("EXECUTOR_SANDBOX_MODE") {
            self.executor.sandbox_mode = mode;
        }
        if let Ok(enabled) = std::env::var("EXECUTOR_NETWORK_EGRESS_ENABLED") {
            self.executor.network_egress_enabled =
                parse_env("EXECUTOR_NETWORK_EGRESS_ENABLED", &enabled)?;
        }
        if let Ok(mode) = std::env::var("EXECUTOR_NETWORK_EGRESS_MODE") {
            self.executor.network_egress_mode = mode;
        }
        if let Ok(targets) = std::env::var("EXECUTOR_NETWORK_EGRESS_TARGETS") {
            self.executor.network_egress_targets = targets
                .split(',')
                .map(|target| target.trim())
                .filter(|target| !target.is_empty())
                .map(ToString::to_string)
                .collect();
        }
        if let Ok(dir) = std::env::var("TORRENT_API_DIR") {
            self.torrent.api_dir = dir;
        }
        if let Ok(dir) = std::env::var("TORRENT_BT_DIR") {
            self.torrent.bt_dir = dir;
        }
        if let Ok(url) = std::env::var("TORRENT_ANNOUNCE_URL") {
            self.torrent.announce_url = url;
        }
        if let Ok(addr) = std::env::var("TORRENT_TRACKER_LISTEN_ADDR") {
            self.torrent.tracker_listen_addr = addr;
        }
        if let Ok(addr) = std::env::var("TORRENT_SEED_LISTEN_ADDR") {
            self.torrent.seed_listen_addr = addr;
        }
        if let Ok(host) = std::env::var("TORRENT_SEED_ADVERTISE_HOST") {
            let host = host.trim().to_string();
            if !host.is_empty() {
                self.torrent.seed_advertise_host = Some(host);
            }
        }
        if let Ok(enabled) = std::env::var("TORRENT_ALLOW_LOCAL_TASK_ARTIFACTS") {
            self.torrent.allow_local_task_artifacts =
                parse_env("TORRENT_ALLOW_LOCAL_TASK_ARTIFACTS", &enabled)?;
        }
        if let Ok(url) = std::env::var("TORRENT_TASK_ARTIFACT_BASE_URL") {
            let url = url.trim().trim_end_matches('/').to_string();
            if !url.is_empty() {
                self.torrent.task_artifact_base_url = Some(url);
            }
        }
        if let Ok(url) = std::env::var("HEADSCALE_URL") {
            self.vpn.headscale_url = url;
        }
        if let Ok(url) = std::env::var("HEADSCALE_LOGIN_SERVER") {
            self.vpn.headscale_login_server = url;
        }
        if let Ok(key) = std::env::var("HEADSCALE_API_KEY") {
            self.vpn.headscale_api_key = key;
        }
        if let Ok(ip) = std::env::var("VPN_BASE_VIRTUAL_IP") {
            self.vpn.base_virtual_ip = ip;
        }
        if let Ok(network) = std::env::var("VPN_NETWORK") {
            self.vpn.vpn_network = network;
        }
        if let Ok(mode) = std::env::var("HIVEMIND_EXTERNAL_OVERLAY_MODE") {
            self.vpn.external_overlay_mode = parse_env("HIVEMIND_EXTERNAL_OVERLAY_MODE", &mode)?;
        }
        if let Ok(value) = std::env::var("VPN_STARTUP_TIMEOUT_SECS") {
            self.vpn.startup_timeout_secs = parse_env("VPN_STARTUP_TIMEOUT_SECS", &value)?;
        }
        validate_vpn_startup_timeout(self.vpn.startup_timeout_secs)?;
        Ok(())
    }

    /// Prefer UI assets shipped next to the binary for downloaded clients.
    ///
    /// Packaged master/worker layouts use `./ui` beside the executable. Keep the
    /// repo-relative defaults when those directories are absent so local dev and
    /// compose still work unchanged.
    fn resolve_packaged_ui_dirs(&mut self) {
        let Some(exe_dir) = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(|parent| parent.to_path_buf()))
        else {
            return;
        };

        // A downloaded client must use the UI shipped beside its executable.
        // This prevents a stale MASTER_UI_DIR/HIVEMIND_CONFIG from making the
        // client serve an older UI from a previous installation.
        if let Some(dir) = first_existing_dir(&[
            exe_dir.join("ui"),
            exe_dir.join("master-ui"),
            exe_dir.join("frontend").join("master-ui").join("dist"),
        ]) {
            self.server.master_ui_dir = dir;
        }

        if let Some(dir) = first_existing_dir(&[
            exe_dir.join("ui"),
            exe_dir.join("worker-ui"),
            exe_dir.join("frontend").join("worker-ui").join("dist"),
        ]) {
            self.server.worker_ui_dir = dir;
        }
    }
}

fn first_existing_dir(candidates: &[std::path::PathBuf]) -> Option<String> {
    candidates.iter().find_map(|path| {
        if path.is_dir() {
            Some(path.to_string_lossy().into_owned())
        } else {
            None
        }
    })
}

#[cfg(test)]
mod test_config_tests {
    use super::*;

    #[test]
    fn test_config_uses_dedicated_test_database_url() {
        let config = HivemindConfig::for_test();
        assert!(
            config.database.url.ends_with("/hivemind_test"),
            "test database URL should not default to the production/dev database: {}",
            config.database.url
        );
    }

    #[test]
    fn client_update_defaults_are_deferred_without_signed_endpoints() {
        let config = ClientUpdateConfig::default();
        assert!(config.enabled);
        assert_eq!(config.channel, "stable");
        assert!(config.keyset_url.is_none());
        assert!(config.manifest_url.is_none());
        assert!(config.allowed_hosts.is_empty());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn client_update_validation_rejects_unsafe_values() {
        let config = ClientUpdateConfig {
            check_interval_secs: 0,
            ..ClientUpdateConfig::default()
        };
        assert!(config.validate().is_err());

        let config = ClientUpdateConfig {
            max_package_bytes: 0,
            ..ClientUpdateConfig::default()
        };
        assert!(config.validate().is_err());

        let config = ClientUpdateConfig {
            allowed_hosts: vec!["https://updates.example".into()],
            ..ClientUpdateConfig::default()
        };
        assert!(config.validate().is_err());

        let config = ClientUpdateConfig {
            allowed_hosts: vec!["updates.example".into()],
            install_root: Some("relative\\updates".into()),
            ..ClientUpdateConfig::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn client_update_schema_rejects_unknown_fields() {
        let error = serde_json::from_str::<ClientUpdateConfig>(
            r#"{"enabled":true,"channel":"stable","unknown":true}"#,
        )
        .expect_err("unknown update configuration fields must fail closed");
        assert!(error.to_string().contains("unknown field"));
    }
}

fn default_torrent_announce_url() -> String {
    "http://localhost:6969/announce".into()
}

fn default_vpn_startup_timeout_secs() -> u64 {
    // A first authenticated Headscale join may spend several seconds creating
    // the userspace session before the Nodepool gRPC probe can begin.
    120
}

fn validate_vpn_startup_timeout(value: u64) -> anyhow::Result<()> {
    if !(1..=300).contains(&value) {
        anyhow::bail!("VPN_STARTUP_TIMEOUT_SECS must be between 1 and 300 seconds (got {value})");
    }
    Ok(())
}

fn default_torrent_tracker_listen_addr() -> String {
    "0.0.0.0:6969".into()
}

fn default_torrent_seed_listen_addr() -> String {
    "0.0.0.0:6881".into()
}

fn default_sandbox_mode() -> String {
    "dev".into()
}

fn default_network_egress_enabled() -> bool {
    false
}

fn default_network_egress_mode() -> String {
    "denylist".into()
}

fn default_master_ui_dir() -> String {
    "./frontend/master-ui/dist".into()
}
fn default_website_http_addr() -> String {
    "0.0.0.0:8090".into()
}
fn default_worker_ui_dir() -> String {
    "./frontend/worker-ui/dist".into()
}

fn default_worker_control_http_addr() -> String {
    "127.0.0.1:18080".into()
}

fn default_worker_execution_public_key_pem() -> String {
    // Official/sample platform public key. Workers can start without operator input.
    "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAfG12U4EBcWCj7yKaZUhlUmPvRtLEAZshKvN2WyL7EPs=\n-----END PUBLIC KEY-----\n"
        .into()
}

/// Generate ephemeral Ed25519 trust material for tests and `HivemindConfig::for_test`.
///
/// The key pair is generated at runtime and is never persisted in source or config files.
pub fn generate_worker_execution_test_key_pair() -> (String, String) {
    use ed25519_dalek::{
        pkcs8::{EncodePrivateKey, EncodePublicKey},
        SigningKey,
    };
    use pkcs8::LineEnding;
    use rand::rngs::OsRng;

    let signing_key = SigningKey::generate(&mut OsRng);
    let private_key = signing_key
        .to_pkcs8_pem(LineEnding::LF)
        .expect("generated Ed25519 private key should encode as PKCS#8 PEM")
        .to_string();
    let public_key = signing_key
        .verifying_key()
        .to_public_key_pem(LineEnding::LF)
        .expect("generated Ed25519 public key should encode as PEM");
    (private_key, public_key)
}

fn default_master_cors_allowed_origins() -> Vec<String> {
    local_ui_origins(&[5173, 3000, 3001])
}

fn default_website_cors_allowed_origins() -> Vec<String> {
    local_ui_origins(&[5173, 3080])
}

fn default_worker_control_cors_allowed_origins() -> Vec<String> {
    local_ui_origins(&[5173, 3000, 3001])
}

fn local_ui_origins(ports: &[u16]) -> Vec<String> {
    ports
        .iter()
        .flat_map(|port| {
            [
                format!("http://localhost:{port}"),
                format!("http://127.0.0.1:{port}"),
            ]
        })
        .collect()
}

fn parse_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn parse_env<T>(name: &str, value: &str) -> anyhow::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|error| anyhow::anyhow!("{name} must be valid: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    #[test]
    fn worker_sharing_defaults_to_always_with_explicit_idle_thresholds() {
        let value = serde_json::to_value(HivemindConfig::default()).unwrap();
        assert_eq!(value["worker_sharing"]["mode"], "always");
        assert_eq!(value["worker_sharing"]["idle_seconds"], 300);
        assert_eq!(value["worker_sharing"]["cpu_percent_threshold"], 20.0);
    }

    #[test]
    fn worker_sharing_is_backward_compatible_and_rejects_invalid_settings() {
        let mut old = serde_json::to_value(HivemindConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("worker_sharing");
        assert_eq!(
            serde_json::from_value::<HivemindConfig>(old)
                .unwrap()
                .worker_sharing,
            WorkerSharingConfig::default()
        );
        assert!(serde_json::from_str::<WorkerSharingConfig>(r#"{"mode":"never"}"#).is_err());
        for idle_seconds in [0, 86401] {
            assert!(WorkerSharingConfig {
                idle_seconds,
                ..WorkerSharingConfig::default()
            }
            .validate()
            .is_err());
        }
        for cpu_percent_threshold in [f64::NAN, f64::INFINITY, -1.0, 101.0] {
            assert!(WorkerSharingConfig {
                cpu_percent_threshold,
                ..WorkerSharingConfig::default()
            }
            .validate()
            .is_err());
        }
    }

    #[test]
    fn worker_sharing_environment_settings_are_loaded_and_validated() {
        let _environment_lock = lock_environment();
        let names = [
            "WORKER_SHARING_MODE",
            "WORKER_IDLE_SECONDS",
            "WORKER_IDLE_CPU_PERCENT",
        ];
        let original = names.map(std::env::var_os);
        for (name, value) in names.into_iter().zip(["idle", "120", "15.5"]) {
            std::env::set_var(name, value);
        }
        let mut config = HivemindConfig::default();
        let loaded = config.apply_env_overrides();
        std::env::set_var("WORKER_IDLE_SECONDS", "0");
        let invalid = HivemindConfig::default().apply_env_overrides();
        for (name, value) in names.into_iter().zip(original) {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        loaded.unwrap();
        assert_eq!(
            config.worker_sharing,
            WorkerSharingConfig {
                mode: WorkerSharingMode::Idle,
                idle_seconds: 120,
                cpu_percent_threshold: 15.5,
                share_public_llm: false,
            }
        );
        assert!(invalid.is_err());
    }

    // These tests mutate process-wide environment and working-directory state.
    static ENVIRONMENT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn lock_environment() -> std::sync::MutexGuard<'static, ()> {
        ENVIRONMENT_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn worker_admission_defaults_to_public_dynamic() {
        assert_eq!(
            HivemindConfig::default().general_compute.admission_mode,
            WorkerAdmissionMode::PublicDynamic
        );
        assert_eq!(
            WorkerAdmissionMode::from_str("private"),
            Ok(WorkerAdmissionMode::PrivateStatic)
        );
    }

    #[test]
    fn external_overlay_defaults_to_local_and_parses_strict() {
        assert_eq!(ExternalOverlayMode::default(), ExternalOverlayMode::Local);
        assert_eq!(
            ExternalOverlayMode::from_str("strict"),
            Ok(ExternalOverlayMode::Strict)
        );
        assert!(ExternalOverlayMode::from_str("unsupported").is_err());
    }

    #[test]
    fn external_overlay_mode_loads_from_environment() {
        let _environment_lock = lock_environment();
        let old = std::env::var_os("HIVEMIND_EXTERNAL_OVERLAY_MODE");
        std::env::set_var("HIVEMIND_EXTERNAL_OVERLAY_MODE", "strict");

        let loaded = HivemindConfig::load_from_env();

        match old {
            Some(value) => std::env::set_var("HIVEMIND_EXTERNAL_OVERLAY_MODE", value),
            None => std::env::remove_var("HIVEMIND_EXTERNAL_OVERLAY_MODE"),
        }
        assert_eq!(
            loaded.vpn.external_overlay_mode,
            ExternalOverlayMode::Strict
        );
    }

    #[test]
    fn worker_admission_mode_loads_from_environment() {
        let _environment_lock = lock_environment();
        let old = std::env::var_os("HIVEMIND_WORKER_ADMISSION_MODE");
        std::env::set_var("HIVEMIND_WORKER_ADMISSION_MODE", "private");

        let loaded = HivemindConfig::load_from_env();

        match old {
            Some(value) => std::env::set_var("HIVEMIND_WORKER_ADMISSION_MODE", value),
            None => std::env::remove_var("HIVEMIND_WORKER_ADMISSION_MODE"),
        }
        assert_eq!(
            loaded.general_compute.admission_mode,
            WorkerAdmissionMode::PrivateStatic
        );
    }

    #[test]
    fn trusted_worker_capability_config_round_trips_and_rejects_unknown_fields() {
        let image = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let config: HivemindConfig = serde_json::from_value(serde_json::json!({
            "database": {"url":"postgres://example","max_connections":1,"min_connections":0,"idle_timeout_secs":30,"connect_timeout_secs":5},
            "redis": {"url":"redis://example","pool_size":1,"connect_timeout_secs":5},
            "server": {"nodepool_grpc_addr":"127.0.0.1:50051","master_http_addr":"127.0.0.1:8082","worker_grpc_addr":"127.0.0.1:50053","worker_grpc_port":50053},
            "auth": {"jwt_secret":"secret","token_expiry_hours":1,"refresh_expiry_hours":2,"bcrypt_cost":4},
            "torrent": {"api_dir":"./api","bt_dir":"./bt"},
            "vpn": {"headscale_url":"http://localhost:8080","headscale_api_key":"","base_virtual_ip":"100.64.0.0","vpn_network":"100.64.0.0/10"},
            "executor": {"sandbox_dir":"./sandbox","max_cpu_percent":80.0,"max_memory_mb":4096,"task_timeout_secs":3600,"max_concurrent_tasks":4},
            "general_compute": {"trusted_worker_capabilities": {"worker-alpha": {"owner":"alice","worker":{"guest_image_digests":[image],"capabilities":["cpu"],"max_threads":4,"gpu_available":false},"backends":[]}}}
        })).unwrap();

        let registration = &config.general_compute.trusted_worker_capabilities["worker-alpha"];
        assert_eq!(registration.owner, "alice");
        assert_eq!(registration.registration.worker.max_threads, 4);

        let mut json = serde_json::to_value(config).unwrap();
        json["general_compute"]["trusted_worker_capabilities"]["worker-alpha"]["unexpected"] =
            serde_json::json!(true);
        assert!(serde_json::from_value::<HivemindConfig>(json).is_err());

        let mut nested = serde_json::json!({
            "worker": {
                "guest_image_digests": [image],
                "capabilities": ["cpu"],
                "max_threads": 4,
                "gpu_available": false
            },
            "backends": []
        });
        nested["worker"]["unexpected"] = serde_json::json!(true);
        let mut wrapper = serde_json::json!({
            "owner": "alice",
            "worker": nested["worker"].clone(),
            "backends": []
        });
        wrapper["worker"]["unexpected"] = serde_json::json!(true);
        assert!(
            serde_json::from_value::<TrustedGeneralComputeWorkerRegistration>(wrapper).is_err()
        );
    }

    #[test]
    fn managed_consensus_timeout_matches_database_range() {
        let config = ManagedConsensusConfig {
            timeout_secs: i64::MAX as u64,
            ..ManagedConsensusConfig::default()
        };
        assert!(config.validate().is_ok());

        let config = ManagedConsensusConfig {
            timeout_secs: i64::MAX as u64 + 1,
            ..ManagedConsensusConfig::default()
        };
        let error = config.validate().unwrap_err();
        assert!(error.contains("supported range"));
    }

    #[test]
    fn managed_consensus_requires_distinct_owners_by_default() {
        assert!(ManagedConsensusConfig::default().require_distinct_owners);
        assert!(
            HivemindConfig::default()
                .managed_consensus
                .require_distinct_owners
        );
    }

    #[test]
    fn managed_consensus_distinct_owner_setting_is_backward_compatible_in_json() {
        // Configs written before the field existed keep the strict default.
        let legacy: ManagedConsensusConfig =
            serde_json::from_str(r#"{"replica_count":3,"quorum":2}"#).unwrap();
        assert!(legacy.require_distinct_owners);

        let opted_out: ManagedConsensusConfig =
            serde_json::from_str(r#"{"require_distinct_owners":false}"#).unwrap();
        assert!(!opted_out.require_distinct_owners);

        // deny_unknown_fields rejects a misspelled key instead of ignoring it.
        assert!(serde_json::from_str::<ManagedConsensusConfig>(
            r#"{"require_distinct_owner":false}"#
        )
        .is_err());
    }

    #[test]
    fn managed_consensus_distinct_owner_setting_loads_from_environment() {
        let _environment_lock = lock_environment();
        let old = std::env::var_os("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS");
        std::env::set_var("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS", "false");

        let loaded = HivemindConfig::load_from_env();

        match old {
            Some(value) => std::env::set_var("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS", value),
            None => std::env::remove_var("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS"),
        }
        assert!(!loaded.managed_consensus.require_distinct_owners);
    }

    #[test]
    fn managed_consensus_distinct_owner_setting_rejects_non_boolean_values() {
        let _environment_lock = lock_environment();
        let old = std::env::var_os("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS");
        std::env::set_var("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS", "sometimes");

        let result = HivemindConfig::default().apply_env_overrides();

        match old {
            Some(value) => std::env::set_var("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS", value),
            None => std::env::remove_var("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS"),
        }
        let error = result.unwrap_err().to_string();
        assert!(error.contains("MANAGED_CONSENSUS_REQUIRE_DISTINCT_OWNERS"));
    }

    #[test]
    fn managed_consensus_initial_replicas_defaults_to_the_full_set() {
        assert_eq!(ManagedConsensusConfig::default().initial_replicas, None);
        // Configs written before the field existed still dispatch every replica.
        let legacy: ManagedConsensusConfig =
            serde_json::from_str(r#"{"replica_count":3,"quorum":2}"#).unwrap();
        assert_eq!(legacy.initial_replicas, None);
        let lazy: ManagedConsensusConfig =
            serde_json::from_str(r#"{"initial_replicas":2}"#).unwrap();
        assert_eq!(lazy.initial_replicas, Some(2));
    }

    #[test]
    fn managed_consensus_initial_replicas_must_sit_between_quorum_and_replica_count() {
        let with_initial = |initial_replicas| ManagedConsensusConfig {
            initial_replicas,
            ..ManagedConsensusConfig::default()
        };
        assert!(with_initial(None).validate().is_ok());
        assert!(with_initial(Some(2)).validate().is_ok());
        assert!(with_initial(Some(3)).validate().is_ok());
        for invalid in [1, 4] {
            let error = with_initial(Some(invalid)).validate().unwrap_err();
            assert!(error.contains("initial replicas"));
        }
    }

    #[test]
    fn managed_consensus_initial_replicas_loads_from_environment() {
        let _environment_lock = lock_environment();
        let old = std::env::var_os("MANAGED_CONSENSUS_INITIAL_REPLICAS");
        std::env::set_var("MANAGED_CONSENSUS_INITIAL_REPLICAS", "2");

        let loaded = HivemindConfig::load_from_env();

        match old {
            Some(value) => std::env::set_var("MANAGED_CONSENSUS_INITIAL_REPLICAS", value),
            None => std::env::remove_var("MANAGED_CONSENSUS_INITIAL_REPLICAS"),
        }
        assert_eq!(loaded.managed_consensus.initial_replicas, Some(2));
    }

    #[test]
    fn managed_consensus_hedge_is_off_unless_configured() {
        assert_eq!(ManagedConsensusConfig::default().hedge_after_secs, None);
        let legacy: ManagedConsensusConfig =
            serde_json::from_str(r#"{"replica_count":3,"quorum":2}"#).unwrap();
        assert_eq!(legacy.hedge_after_secs, None);
        let hedged: ManagedConsensusConfig =
            serde_json::from_str(r#"{"hedge_after_secs":3}"#).unwrap();
        assert_eq!(hedged.hedge_after_secs, Some(3));
    }

    #[test]
    fn managed_consensus_hedge_must_fall_inside_the_timeout() {
        let with_hedge = |hedge_after_secs| ManagedConsensusConfig {
            hedge_after_secs,
            ..ManagedConsensusConfig::default()
        };
        assert!(with_hedge(None).validate().is_ok());
        assert!(with_hedge(Some(1)).validate().is_ok());
        for invalid in [0, ManagedConsensusConfig::default().timeout_secs] {
            let error = with_hedge(Some(invalid)).validate().unwrap_err();
            assert!(error.contains("hedge"));
        }
    }

    #[test]
    fn managed_consensus_hedge_loads_from_environment() {
        let _environment_lock = lock_environment();
        let old = std::env::var_os("MANAGED_CONSENSUS_HEDGE_AFTER_SECS");
        std::env::set_var("MANAGED_CONSENSUS_HEDGE_AFTER_SECS", "3");

        let loaded = HivemindConfig::load_from_env();

        match old {
            Some(value) => std::env::set_var("MANAGED_CONSENSUS_HEDGE_AFTER_SECS", value),
            None => std::env::remove_var("MANAGED_CONSENSUS_HEDGE_AFTER_SECS"),
        }
        assert_eq!(loaded.managed_consensus.hedge_after_secs, Some(3));
    }

    #[test]
    fn managed_consensus_drain_defaults_to_five_seconds_and_must_not_exceed_timeout() {
        assert_eq!(ManagedConsensusConfig::default().drain_secs, 5);
        let legacy: ManagedConsensusConfig =
            serde_json::from_str(r#"{"replica_count":3,"quorum":2}"#).unwrap();
        assert_eq!(legacy.drain_secs, 5);
        let with_drain = |drain_secs| ManagedConsensusConfig {
            drain_secs,
            ..ManagedConsensusConfig::default()
        };
        assert!(with_drain(0).validate().is_ok());
        let timeout = ManagedConsensusConfig::default().timeout_secs;
        assert!(with_drain(timeout).validate().is_ok());
        let error = with_drain(timeout + 1).validate().unwrap_err();
        assert!(error.contains("drain"));
    }

    #[test]
    fn managed_consensus_drain_loads_from_environment() {
        let _environment_lock = lock_environment();
        let old = std::env::var_os("MANAGED_CONSENSUS_DRAIN_SECS");
        std::env::set_var("MANAGED_CONSENSUS_DRAIN_SECS", "1");

        let loaded = HivemindConfig::load_from_env();

        match old {
            Some(value) => std::env::set_var("MANAGED_CONSENSUS_DRAIN_SECS", value),
            None => std::env::remove_var("MANAGED_CONSENSUS_DRAIN_SECS"),
        }
        assert_eq!(loaded.managed_consensus.drain_secs, 1);
    }

    #[test]
    fn trusted_worker_capabilities_load_from_environment() {
        let _environment_lock = lock_environment();
        let old = std::env::var_os("HIVEMIND_GENERAL_COMPUTE_TRUSTED_WORKER_CAPABILITIES");
        std::env::set_var(
            "HIVEMIND_GENERAL_COMPUTE_TRUSTED_WORKER_CAPABILITIES",
            r#"{"oci-e2e-worker":{"owner":"testuser","worker":{"guest_image_digests":["sha256:image"],"capabilities":["cpu"],"max_threads":1,"gpu_available":false},"backends":[]}}"#,
        );

        let loaded = HivemindConfig::load_from_env();

        match old {
            Some(value) => std::env::set_var(
                "HIVEMIND_GENERAL_COMPUTE_TRUSTED_WORKER_CAPABILITIES",
                value,
            ),
            None => std::env::remove_var("HIVEMIND_GENERAL_COMPUTE_TRUSTED_WORKER_CAPABILITIES"),
        }
        let registration = loaded
            .general_compute
            .trusted_worker_capabilities
            .get("oci-e2e-worker")
            .expect("trusted worker registration");
        assert_eq!(registration.owner, "testuser");
        assert_eq!(registration.registration.worker.max_threads, 1);
    }

    #[test]
    fn omitted_optional_fields_keep_sensible_defaults() {
        let config: HivemindConfig = serde_json::from_value(serde_json::json!({
            "database": {
                "url": "postgres://example",
                "max_connections": 10,
                "min_connections": 1,
                "idle_timeout_secs": 30,
                "connect_timeout_secs": 5
            },
            "redis": {
                "url": "redis://example",
                "pool_size": 4,
                "connect_timeout_secs": 5
            },
            "server": {
                "nodepool_grpc_addr": "0.0.0.0:50051",
                "nodepool_grpc_endpoint": "nodepool.example:50051",
                "master_http_addr": "0.0.0.0:8082",
                "worker_grpc_addr": "0.0.0.0:50053",
                "worker_grpc_port": 50053
            },
            "auth": {
                "jwt_secret": "secret",
                "token_expiry_hours": 24,
                "refresh_expiry_hours": 168,
                "bcrypt_cost": 12
            },
            "torrent": {
                "api_dir": "./api/torrents",
                "bt_dir": "./bt_torrents"
            },
            "vpn": {
                "headscale_url": "http://localhost:8080",
                "headscale_api_key": "",
                "base_virtual_ip": "100.64.0.0",
                "vpn_network": "100.64.0.0/10"
            },
            "executor": {
                "sandbox_dir": "./sandbox",
                "max_cpu_percent": 80.0,
                "max_memory_mb": 4096,
                "task_timeout_secs": 3600,
                "max_concurrent_tasks": 4
            }
        }))
        .unwrap();

        assert_eq!(config.server.worker_control_http_addr, "127.0.0.1:18080");
        assert!(config
            .server
            .master_cors_allowed_origins
            .contains(&"http://localhost:5173".to_string()));
        assert!(config
            .server
            .worker_control_cors_allowed_origins
            .contains(&"http://localhost:3001".to_string()));
        assert_eq!(
            config.torrent.announce_url,
            "http://localhost:6969/announce"
        );
        assert!(!config.torrent.allow_local_task_artifacts);
        assert_eq!(
            config.server.nodepool_grpc_endpoint.as_deref(),
            Some("nodepool.example:50051")
        );
        assert!(config.auth.worker_execution_private_key_pem.is_empty());
        assert!(config
            .auth
            .worker_execution_public_key_pem
            .contains("BEGIN PUBLIC KEY"));
    }

    #[test]
    fn auth_config_deserializes_worker_execution_keys() {
        // Given: a JSON auth boundary with distinct control-plane and worker-execution keys.
        let (private_key, public_key) = generate_worker_execution_test_key_pair();
        let auth: AuthConfig = serde_json::from_value(serde_json::json!({
            "jwt_secret": "control-plane-secret-at-least-32-bytes",
            "worker_execution_private_key_pem": private_key,
            "worker_execution_public_key_pem": public_key,
            "token_expiry_hours": 24,
            "refresh_expiry_hours": 168,
            "bcrypt_cost": 12
        }))
        .unwrap();

        // When/Then: deserialization preserves worker-execution trust material separately.
        assert!(auth
            .worker_execution_private_key_pem
            .contains("BEGIN PRIVATE KEY"));
        assert!(auth
            .worker_execution_public_key_pem
            .contains("BEGIN PUBLIC KEY"));
        assert_eq!(auth.jwt_secret, "control-plane-secret-at-least-32-bytes");
    }

    #[test]
    fn env_loading_keeps_defaults_for_unspecified_values() {
        let _environment_lock = lock_environment();
        let old_config = std::env::var_os("HIVEMIND_CONFIG");
        let old_database_url = std::env::var_os("DATABASE_URL");
        let old_redis_url = std::env::var_os("REDIS_URL");
        let old_jwt_secret = std::env::var_os("JWT_SECRET");
        let old_master_cors = std::env::var_os("MASTER_CORS_ALLOWED_ORIGINS");
        let old_nodepool_endpoint = std::env::var_os("NODEPOOL_GRPC_ENDPOINT");
        let old_local_artifacts = std::env::var_os("TORRENT_ALLOW_LOCAL_TASK_ARTIFACTS");
        std::env::remove_var("HIVEMIND_CONFIG");
        std::env::set_var("DATABASE_URL", "postgres://example");
        std::env::remove_var("REDIS_URL");
        std::env::remove_var("JWT_SECRET");
        std::env::set_var("NODEPOOL_GRPC_ENDPOINT", "nodepool.internal:50051");
        std::env::set_var("TORRENT_ALLOW_LOCAL_TASK_ARTIFACTS", "true");
        std::env::set_var(
            "MASTER_CORS_ALLOWED_ORIGINS",
            "http://app.example, http://admin.example",
        );

        let loaded = HivemindConfig::load_from_env();

        match old_database_url {
            Some(value) => std::env::set_var("DATABASE_URL", value),
            None => std::env::remove_var("DATABASE_URL"),
        }
        match old_redis_url {
            Some(value) => std::env::set_var("REDIS_URL", value),
            None => std::env::remove_var("REDIS_URL"),
        }
        match old_jwt_secret {
            Some(value) => std::env::set_var("JWT_SECRET", value),
            None => std::env::remove_var("JWT_SECRET"),
        }
        match old_master_cors {
            Some(value) => std::env::set_var("MASTER_CORS_ALLOWED_ORIGINS", value),
            None => std::env::remove_var("MASTER_CORS_ALLOWED_ORIGINS"),
        }
        match old_nodepool_endpoint {
            Some(value) => std::env::set_var("NODEPOOL_GRPC_ENDPOINT", value),
            None => std::env::remove_var("NODEPOOL_GRPC_ENDPOINT"),
        }
        match old_local_artifacts {
            Some(value) => std::env::set_var("TORRENT_ALLOW_LOCAL_TASK_ARTIFACTS", value),
            None => std::env::remove_var("TORRENT_ALLOW_LOCAL_TASK_ARTIFACTS"),
        }
        match old_config {
            Some(value) => std::env::set_var("HIVEMIND_CONFIG", value),
            None => std::env::remove_var("HIVEMIND_CONFIG"),
        }

        assert_eq!(loaded.database.url, "postgres://example");
        assert_eq!(loaded.redis.url, "redis://localhost:6379");
        assert_eq!(loaded.auth.jwt_secret, "CHANGE_ME_IN_PRODUCTION");
        assert_eq!(
            loaded.torrent.announce_url,
            "http://localhost:6969/announce"
        );
        assert!(loaded.torrent.allow_local_task_artifacts);
        assert_eq!(loaded.server.worker_control_http_addr, "127.0.0.1:18080");
        assert_eq!(
            loaded.server.nodepool_grpc_endpoint.as_deref(),
            Some("nodepool.internal:50051")
        );
        assert_eq!(
            loaded.server.master_cors_allowed_origins,
            vec![
                "http://app.example".to_string(),
                "http://admin.example".to_string()
            ]
        );
    }

    #[test]
    fn env_loading_applies_ui_directory_overrides_without_json_config() {
        let _environment_lock = lock_environment();
        let old_config = std::env::var_os("HIVEMIND_CONFIG");
        let old_master_ui_dir = std::env::var_os("MASTER_UI_DIR");
        let old_worker_ui_dir = std::env::var_os("WORKER_UI_DIR");
        std::env::remove_var("HIVEMIND_CONFIG");
        std::env::set_var("MASTER_UI_DIR", "./release/master-ui");
        std::env::set_var("WORKER_UI_DIR", "./release/worker-ui");

        let loaded = HivemindConfig::load_from_env();

        match old_config {
            Some(value) => std::env::set_var("HIVEMIND_CONFIG", value),
            None => std::env::remove_var("HIVEMIND_CONFIG"),
        }
        match old_master_ui_dir {
            Some(value) => std::env::set_var("MASTER_UI_DIR", value),
            None => std::env::remove_var("MASTER_UI_DIR"),
        }
        match old_worker_ui_dir {
            Some(value) => std::env::set_var("WORKER_UI_DIR", value),
            None => std::env::remove_var("WORKER_UI_DIR"),
        }

        assert_eq!(loaded.server.master_ui_dir, "./release/master-ui");
        assert_eq!(loaded.server.worker_ui_dir, "./release/worker-ui");
    }

    #[test]
    fn env_loading_reads_worker_execution_keys_without_json_config() {
        let _environment_lock = lock_environment();
        // Given: no JSON config and explicit worker-execution key material.
        let old_config = std::env::var_os("HIVEMIND_CONFIG");
        let old_private = std::env::var_os("WORKER_EXECUTION_PRIVATE_KEY_PEM");
        let old_public = std::env::var_os("WORKER_EXECUTION_PUBLIC_KEY_PEM");
        std::env::remove_var("HIVEMIND_CONFIG");
        let (private_key, public_key) = generate_worker_execution_test_key_pair();
        std::env::set_var("WORKER_EXECUTION_PRIVATE_KEY_PEM", private_key);
        std::env::set_var("WORKER_EXECUTION_PUBLIC_KEY_PEM", public_key);

        // When: configuration is loaded from the environment.
        let loaded = HivemindConfig::load_from_env();

        match old_private {
            Some(value) => std::env::set_var("WORKER_EXECUTION_PRIVATE_KEY_PEM", value),
            None => std::env::remove_var("WORKER_EXECUTION_PRIVATE_KEY_PEM"),
        }
        match old_public {
            Some(value) => std::env::set_var("WORKER_EXECUTION_PUBLIC_KEY_PEM", value),
            None => std::env::remove_var("WORKER_EXECUTION_PUBLIC_KEY_PEM"),
        }
        match old_config {
            Some(value) => std::env::set_var("HIVEMIND_CONFIG", value),
            None => std::env::remove_var("HIVEMIND_CONFIG"),
        }

        // Then: worker execution trust material is independent of JWT_SECRET.
        assert!(loaded
            .auth
            .worker_execution_private_key_pem
            .contains("BEGIN PRIVATE KEY"));
        assert!(loaded
            .auth
            .worker_execution_public_key_pem
            .contains("BEGIN PUBLIC KEY"));
    }

    #[test]
    fn json_config_applies_environment_overrides_after_file_defaults() {
        let _environment_lock = lock_environment();
        // Given: a JSON configuration with file defaults and distinct launcher overrides.
        let old_env = [
            ("HIVEMIND_CONFIG", std::env::var_os("HIVEMIND_CONFIG")),
            ("JWT_SECRET", std::env::var_os("JWT_SECRET")),
            (
                "WORKER_EXECUTION_PRIVATE_KEY_PEM",
                std::env::var_os("WORKER_EXECUTION_PRIVATE_KEY_PEM"),
            ),
            (
                "WORKER_EXECUTION_PUBLIC_KEY_PEM",
                std::env::var_os("WORKER_EXECUTION_PUBLIC_KEY_PEM"),
            ),
            (
                "NODEPOOL_GRPC_ENDPOINT",
                std::env::var_os("NODEPOOL_GRPC_ENDPOINT"),
            ),
            ("MASTER_HTTP_ADDR", std::env::var_os("MASTER_HTTP_ADDR")),
            ("MASTER_UI_DIR", std::env::var_os("MASTER_UI_DIR")),
            ("WORKER_UI_DIR", std::env::var_os("WORKER_UI_DIR")),
            (
                "WORKER_ADVERTISE_ADDR",
                std::env::var_os("WORKER_ADVERTISE_ADDR"),
            ),
            (
                "EXECUTOR_SANDBOX_MODE",
                std::env::var_os("EXECUTOR_SANDBOX_MODE"),
            ),
        ];
        let path = std::env::temp_dir().join(format!(
            "hivemind-config-json-overrides-{}.json",
            std::process::id()
        ));
        let mut file_config = HivemindConfig::default();
        file_config.auth.jwt_secret = "file-jwt-secret-at-least-32-bytes".into();
        file_config.auth.worker_execution_private_key_pem = "file-private-key-placeholder".into();
        file_config.auth.worker_execution_public_key_pem = "file-public-key-placeholder".into();
        file_config.server.nodepool_grpc_endpoint = Some("file-nodepool:50051".into());
        file_config.server.master_http_addr = "file-master:8082".into();
        file_config.server.master_ui_dir = "./file/master-ui".into();
        file_config.server.worker_ui_dir = "./file/worker-ui".into();
        file_config.server.worker_advertise_addr = Some("file-worker:50053".into());
        file_config.executor.sandbox_mode = "file-sandbox".into();
        std::fs::write(&path, serde_json::to_string(&file_config).unwrap()).unwrap();

        std::env::set_var("HIVEMIND_CONFIG", path.as_os_str());
        std::env::set_var("JWT_SECRET", "env-jwt-secret-at-least-32-bytes");
        let (private_key, public_key) = generate_worker_execution_test_key_pair();
        std::env::set_var("WORKER_EXECUTION_PRIVATE_KEY_PEM", private_key);
        std::env::set_var("WORKER_EXECUTION_PUBLIC_KEY_PEM", public_key);
        std::env::set_var("NODEPOOL_GRPC_ENDPOINT", "env-nodepool:50051");
        std::env::set_var("MASTER_HTTP_ADDR", "env-master:8082");
        std::env::set_var("MASTER_UI_DIR", "./env/master-ui");
        std::env::set_var("WORKER_UI_DIR", "./env/worker-ui");
        std::env::set_var("WORKER_ADVERTISE_ADDR", "");
        std::env::remove_var("EXECUTOR_SANDBOX_MODE");

        // When: the runtime loads the configuration through its public entry point.
        // Change to temp directory to avoid loading workspace .env file
        let orig_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(path.parent().unwrap()).unwrap();
        let loaded = HivemindConfig::load();
        std::env::set_current_dir(orig_dir).unwrap();

        for (name, value) in old_env {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        std::fs::remove_file(&path).unwrap();

        // Then: environment values override secrets/endpoints/UI paths while file defaults survive.
        let loaded = loaded.unwrap();
        assert_eq!(loaded.auth.jwt_secret, "env-jwt-secret-at-least-32-bytes");
        assert!(loaded
            .auth
            .worker_execution_private_key_pem
            .contains("BEGIN PRIVATE KEY"));
        assert!(loaded
            .auth
            .worker_execution_public_key_pem
            .contains("BEGIN PUBLIC KEY"));
        assert_eq!(
            loaded.server.nodepool_grpc_endpoint.as_deref(),
            Some("env-nodepool:50051")
        );
        assert_eq!(loaded.server.master_http_addr, "env-master:8082");
        assert_eq!(loaded.server.master_ui_dir, "./env/master-ui");
        assert_eq!(loaded.server.worker_ui_dir, "./env/worker-ui");
        assert_eq!(
            loaded.server.worker_advertise_addr.as_deref(),
            Some("file-worker:50053")
        );
        assert_eq!(loaded.executor.sandbox_mode, "file-sandbox");
    }

    #[test]
    fn current_directory_dotenv_does_not_load_a_parent_package_file() {
        let _environment_lock = lock_environment();
        let original_dir = std::env::current_dir().unwrap();
        let root = std::env::temp_dir().join(format!(
            "hivemind-config-nested-dotenv-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let parent = root.join("release");
        let package = parent.join("master");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(parent.join(".env"), "MASTER_HTTP_ADDR=parent-dotenv:8082\n").unwrap();

        let old_config = std::env::var_os("HIVEMIND_CONFIG");
        let old_master_addr = std::env::var_os("MASTER_HTTP_ADDR");
        std::env::remove_var("HIVEMIND_CONFIG");
        std::env::remove_var("MASTER_HTTP_ADDR");
        std::env::set_current_dir(&package).unwrap();

        let isolated =
            HivemindConfig::load_with_dotenv_policy(DotenvLoadingPolicy::CurrentDirectoryOnly);
        let legacy = HivemindConfig::load();

        std::env::set_current_dir(original_dir).unwrap();
        match old_config {
            Some(value) => std::env::set_var("HIVEMIND_CONFIG", value),
            None => std::env::remove_var("HIVEMIND_CONFIG"),
        }
        match old_master_addr {
            Some(value) => std::env::set_var("MASTER_HTTP_ADDR", value),
            None => std::env::remove_var("MASTER_HTTP_ADDR"),
        }
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(
            isolated.unwrap().server.master_http_addr,
            "0.0.0.0:8082",
            "package-local loading must not discover a parent .env"
        );
        assert_eq!(
            legacy.unwrap().server.master_http_addr,
            "parent-dotenv:8082",
            "legacy loading must preserve parent-search behavior for all-mode"
        );
    }

    #[test]
    fn executable_dotenv_ignores_the_launch_directory_and_preserves_explicit_env() {
        let _environment_lock = lock_environment();
        let original_dir = std::env::current_dir().unwrap();
        let root = std::env::temp_dir().join(format!(
            "hivemind-config-executable-dotenv-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let package = root.join("master");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(root.join(".env"), "MASTER_HTTP_ADDR=workspace:8082\n").unwrap();
        std::fs::write(package.join(".env"), "MASTER_HTTP_ADDR=package:8082\n").unwrap();

        let old_master_addr = std::env::var_os("MASTER_HTTP_ADDR");
        std::env::remove_var("MASTER_HTTP_ADDR");
        std::env::set_current_dir(&root).unwrap();
        let executable = package.join("hivemind-master.exe");
        load_dotenv(
            DotenvLoadingPolicy::ExecutableDirectoryOnly,
            Some(&executable),
        );
        let packaged = std::env::var("MASTER_HTTP_ADDR").unwrap();

        std::env::set_var("MASTER_HTTP_ADDR", "operator:8082");
        load_dotenv(
            DotenvLoadingPolicy::ExecutableDirectoryOnly,
            Some(&executable),
        );
        let explicit = std::env::var("MASTER_HTTP_ADDR").unwrap();

        std::env::remove_var("MASTER_HTTP_ADDR");
        std::fs::remove_file(package.join(".env")).unwrap();
        load_dotenv(
            DotenvLoadingPolicy::ExecutableDirectoryOnly,
            Some(&executable),
        );
        let missing = std::env::var_os("MASTER_HTTP_ADDR");

        std::env::set_current_dir(original_dir).unwrap();
        match old_master_addr {
            Some(value) => std::env::set_var("MASTER_HTTP_ADDR", value),
            None => std::env::remove_var("MASTER_HTTP_ADDR"),
        }
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(packaged, "package:8082");
        assert_eq!(explicit, "operator:8082");
        assert!(
            missing.is_none(),
            "the launch directory must not supply .env"
        );
    }

    #[test]
    fn current_directory_dotenv_preserves_explicit_config_and_environment_priority() {
        let _environment_lock = lock_environment();
        let original_dir = std::env::current_dir().unwrap();
        let root = std::env::temp_dir().join(format!(
            "hivemind-config-dotenv-priority-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();

        let mut explicit_config = HivemindConfig::default();
        explicit_config.database.url = "postgres://config-database".into();
        explicit_config.redis.url = "redis://explicit-config:6379".into();
        let mut dotenv_config = HivemindConfig::default();
        dotenv_config.redis.url = "redis://dotenv-config:6379".into();
        std::fs::write(
            root.join("explicit-config.json"),
            serde_json::to_vec(&explicit_config).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("dotenv-config.json"),
            serde_json::to_vec(&dotenv_config).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join(".env"),
            concat!(
                "HIVEMIND_CONFIG=dotenv-config.json\n",
                "DATABASE_URL=postgres://dotenv-database\n",
                "MASTER_HTTP_ADDR=dotenv-master:8082\n"
            ),
        )
        .unwrap();

        let old_config = std::env::var_os("HIVEMIND_CONFIG");
        let old_database_url = std::env::var_os("DATABASE_URL");
        let old_redis_url = std::env::var_os("REDIS_URL");
        let old_master_addr = std::env::var_os("MASTER_HTTP_ADDR");
        std::env::remove_var("REDIS_URL");
        std::env::set_var("HIVEMIND_CONFIG", "explicit-config.json");
        std::env::set_var("DATABASE_URL", "postgres://operator-database");
        std::env::set_var("MASTER_HTTP_ADDR", "operator-master:8082");
        std::env::set_current_dir(&root).unwrap();

        let explicit =
            HivemindConfig::load_with_dotenv_policy(DotenvLoadingPolicy::CurrentDirectoryOnly);
        std::env::remove_var("HIVEMIND_CONFIG");
        std::env::remove_var("DATABASE_URL");
        std::env::remove_var("MASTER_HTTP_ADDR");
        let dotenv =
            HivemindConfig::load_with_dotenv_policy(DotenvLoadingPolicy::CurrentDirectoryOnly);

        std::env::set_current_dir(original_dir).unwrap();
        match old_config {
            Some(value) => std::env::set_var("HIVEMIND_CONFIG", value),
            None => std::env::remove_var("HIVEMIND_CONFIG"),
        }
        match old_database_url {
            Some(value) => std::env::set_var("DATABASE_URL", value),
            None => std::env::remove_var("DATABASE_URL"),
        }
        match old_redis_url {
            Some(value) => std::env::set_var("REDIS_URL", value),
            None => std::env::remove_var("REDIS_URL"),
        }
        match old_master_addr {
            Some(value) => std::env::set_var("MASTER_HTTP_ADDR", value),
            None => std::env::remove_var("MASTER_HTTP_ADDR"),
        }
        std::fs::remove_dir_all(root).unwrap();

        let explicit = explicit.unwrap();
        assert_eq!(explicit.redis.url, "redis://explicit-config:6379");
        assert_eq!(explicit.database.url, "postgres://operator-database");
        assert_eq!(explicit.server.master_http_addr, "operator-master:8082");

        let dotenv = dotenv.unwrap();
        assert_eq!(dotenv.redis.url, "redis://dotenv-config:6379");
        assert_eq!(dotenv.database.url, "postgres://dotenv-database");
        assert_eq!(dotenv.server.master_http_addr, "dotenv-master:8082");
    }

    #[test]
    fn blank_endpoint_environment_values_preserve_file_configuration() {
        let _environment_lock = lock_environment();
        let old_endpoint = std::env::var_os("NODEPOOL_GRPC_ENDPOINT");
        let old_addr = std::env::var_os("NODEPOOL_GRPC_ADDR");
        std::env::set_var("NODEPOOL_GRPC_ENDPOINT", "   ");
        std::env::set_var("NODEPOOL_GRPC_ADDR", "");

        let mut config = HivemindConfig::default();
        config.server.nodepool_grpc_endpoint = Some("file-nodepool:50051".into());
        config.server.nodepool_grpc_addr = "file-bind:50051".into();
        config.apply_env_overrides().unwrap();

        match old_endpoint {
            Some(value) => std::env::set_var("NODEPOOL_GRPC_ENDPOINT", value),
            None => std::env::remove_var("NODEPOOL_GRPC_ENDPOINT"),
        }
        match old_addr {
            Some(value) => std::env::set_var("NODEPOOL_GRPC_ADDR", value),
            None => std::env::remove_var("NODEPOOL_GRPC_ADDR"),
        }

        assert_eq!(
            config.server.nodepool_grpc_endpoint.as_deref(),
            Some("file-nodepool:50051")
        );
        assert_eq!(config.server.nodepool_grpc_addr, "file-bind:50051");
    }

    #[test]
    fn invalid_numeric_environment_value_returns_configuration_error() {
        // Given: a malformed value at the shared environment parsing seam.
        let error = parse_env::<u64>("EXECUTOR_MAX_MEMORY_MB", "not-a-memory-limit")
            .expect_err("malformed numeric override must fail configuration loading");

        // Then: the invalid variable is named instead of silently falling back.
        assert!(error.to_string().contains("EXECUTOR_MAX_MEMORY_MB"));
    }

    #[test]
    fn jwt_secret_validation_rejects_missing_or_known_placeholders() {
        for secret in [
            "",
            "   ",
            "CHANGE_ME_IN_PRODUCTION",
            "change-me-in-production",
        ] {
            let mut auth = AuthConfig {
                jwt_secret: secret.into(),
                worker_execution_private_key_pem: String::new(),
                worker_execution_public_key_pem: default_worker_execution_public_key_pem(),
                token_expiry_hours: 24,
                refresh_expiry_hours: 168,
                bcrypt_cost: 12,
            };

            let error = auth.validate_jwt_secret().unwrap_err().to_string();

            assert!(
                error.contains("JWT_SECRET"),
                "unexpected validation error for {secret:?}: {error}"
            );

            auth.jwt_secret = "unit-test-secret-with-at-least-32-bytes".into();
            auth.validate_jwt_secret().unwrap();
        }
    }

    #[test]
    fn jwt_secret_validation_accepts_non_default_secret() {
        let auth = AuthConfig {
            jwt_secret: "unit-test-secret-with-at-least-32-bytes".into(),
            worker_execution_private_key_pem: String::new(),
            worker_execution_public_key_pem: default_worker_execution_public_key_pem(),
            token_expiry_hours: 24,
            refresh_expiry_hours: 168,
            bcrypt_cost: 12,
        };

        auth.validate_jwt_secret().unwrap();
    }

    #[test]
    fn worker_execution_private_key_validation_rejects_empty_or_invalid_pem() {
        // Given: missing and invalid private key material.
        for secret in ["", "   ", "not-a-pem", "CHANGE_ME_WORKER_EXECUTION_SECRET"] {
            let mut auth = HivemindConfig::default().auth;
            auth.worker_execution_private_key_pem = secret.into();

            // When: nodepool validates the signing key.
            let error = auth
                .validate_worker_execution_private_key()
                .unwrap_err()
                .to_string();

            // Then: startup receives a precise private-key failure.
            assert!(
                error.contains("WORKER_EXECUTION_PRIVATE_KEY_PEM"),
                "unexpected validation error for {secret:?}: {error}"
            );
        }
    }

    #[test]
    fn worker_execution_private_key_validation_accepts_generated_ed25519_pem() {
        // Given: an ephemeral platform private key used by the test.
        let mut auth = HivemindConfig::default().auth;
        let (private_key, _) = generate_worker_execution_test_key_pair();
        auth.worker_execution_private_key_pem = private_key;

        // When/Then: nodepool accepts a valid Ed25519 private key PEM.
        auth.validate_worker_execution_private_key().unwrap();
    }

    #[test]
    fn worker_execution_public_key_validation_accepts_default_platform_key() {
        // Given: the embedded official/sample public key.
        let auth = HivemindConfig::default().auth;

        // When/Then: workers can verify with the default public key.
        auth.validate_worker_execution_public_key().unwrap();
    }

    #[test]
    fn vpn_startup_timeout_defaults_and_loads_from_environment() {
        let _environment_lock = lock_environment();
        let old = std::env::var_os("VPN_STARTUP_TIMEOUT_SECS");
        std::env::set_var("VPN_STARTUP_TIMEOUT_SECS", "17");

        let loaded = HivemindConfig::load_from_env();

        match old {
            Some(value) => std::env::set_var("VPN_STARTUP_TIMEOUT_SECS", value),
            None => std::env::remove_var("VPN_STARTUP_TIMEOUT_SECS"),
        }

        assert_eq!(HivemindConfig::default().vpn.startup_timeout_secs, 120);
        assert_eq!(loaded.vpn.startup_timeout_secs, 17);
    }

    #[test]
    fn vpn_startup_timeout_rejects_invalid_environment_values() {
        let _environment_lock = lock_environment();
        for value in ["0", "301", "not-a-duration"] {
            let old = std::env::var_os("VPN_STARTUP_TIMEOUT_SECS");
            std::env::set_var("VPN_STARTUP_TIMEOUT_SECS", value);

            let error = HivemindConfig::default()
                .apply_env_overrides()
                .expect_err("invalid VPN startup timeout must fail configuration loading");

            match old {
                Some(value) => std::env::set_var("VPN_STARTUP_TIMEOUT_SECS", value),
                None => std::env::remove_var("VPN_STARTUP_TIMEOUT_SECS"),
            }
            assert!(error.to_string().contains("VPN_STARTUP_TIMEOUT_SECS"));
        }
    }

    #[test]
    fn json_config_omitting_vpn_startup_timeout_uses_default() {
        let mut json = serde_json::to_value(HivemindConfig::default()).unwrap();
        json["vpn"]
            .as_object_mut()
            .unwrap()
            .remove("startup_timeout_secs");

        let config: HivemindConfig = serde_json::from_value(json).unwrap();

        assert_eq!(config.vpn.startup_timeout_secs, 120);
    }
}
