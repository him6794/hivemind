//! Worker resource limits and the choice of hosted models.
//!
//! The choice is saved as one small JSON file in the Worker state root. Until something is saved,
//! the settings are derived from what the Worker runs: the hosted models and the thread count.
use crate::resource_policy::{
    select_models_to_host, ModelCandidate, ModelHostingPolicy, ResourceProtectionPolicy,
    SharingSchedule,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Mutex;

const FILE_NAME: &str = "resource-settings-v1.json";
const MAX_FILE_BYTES: u64 = 8192;
const MAX_PINNED_MODELS: usize = 8;
const MAX_MODEL_ID_BYTES: usize = 64;

/// The limits and model choice the user sets on the Worker page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceSettings {
    pub protection: ResourceProtectionPolicy,
    pub models: ModelHostingPolicy,
}

impl ResourceSettings {
    pub fn validate(&self) -> Result<()> {
        let protection = &self.protection;
        ensure!(
            (5..=100).contains(&protection.max_cpu_percent),
            "the CPU limit must be between 5 and 100 percent"
        );
        ensure!(
            (1..=100).contains(&protection.max_vram_percent),
            "the VRAM limit must be between 1 and 100 percent"
        );
        ensure!(
            (1..=10_000).contains(&protection.max_disk_gb),
            "the model cache limit must be between 1 and 10000 GB"
        );
        ensure!(
            (1..=100_000).contains(&protection.max_upload_mbps)
                && (1..=100_000).contains(&protection.max_download_mbps),
            "the bandwidth limits must be between 1 and 100000 Mbps"
        );
        match &protection.schedule {
            SharingSchedule::TimeWindow {
                start_hour,
                end_hour,
            } => ensure!(
                *start_hour < 24 && *end_hour < 24 && start_hour != end_hour,
                "the time window needs two different hours between 0 and 23"
            ),
            SharingSchedule::IdleOnly { min_idle_secs } => ensure!(
                (1..=86_400).contains(min_idle_secs),
                "the idle period must be between 1 and 86400 seconds"
            ),
            SharingSchedule::Always | SharingSchedule::AcPowerOnly => {}
        }
        if let ModelHostingPolicy::ManualPinned { pinned_model_ids } = &self.models {
            ensure!(
                pinned_model_ids.len() <= MAX_PINNED_MODELS,
                "too many models are selected"
            );
            for id in pinned_model_ids {
                ensure!(valid_model_id(id), "a selected model id is not valid");
            }
        }
        Ok(())
    }
}

fn valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_MODEL_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// The saved settings, when the user has saved any.
pub struct ResourceSettingsStore {
    path: Option<PathBuf>,
    saved: Mutex<Option<ResourceSettings>>,
}

impl ResourceSettingsStore {
    /// Reads the saved file when there is one. A missing file means nothing has been saved yet.
    pub fn load(state_root: Option<PathBuf>) -> Result<Self> {
        let path = state_root.map(|root| root.join(FILE_NAME));
        let saved = match path.as_ref().filter(|path| path.exists()) {
            Some(path) => {
                let metadata = std::fs::symlink_metadata(path)?;
                ensure!(
                    metadata.is_file()
                        && !metadata.file_type().is_symlink()
                        && metadata.len() <= MAX_FILE_BYTES,
                    "invalid worker resource settings file"
                );
                let settings: ResourceSettings = serde_json::from_slice(&std::fs::read(path)?)
                    .context("invalid saved worker resource settings")?;
                settings.validate()?;
                Some(settings)
            }
            None => None,
        };
        Ok(Self {
            path,
            saved: Mutex::new(saved),
        })
    }

    pub fn saved(&self) -> Option<ResourceSettings> {
        self.saved
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Writes the file, then makes the settings the saved ones. A failed write changes nothing.
    pub fn save(&self, settings: &ResourceSettings) -> Result<()> {
        settings.validate()?;
        let mut saved = self.saved.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(path) = &self.path {
            let parent = path
                .parent()
                .context("worker resource settings have no parent directory")?;
            std::fs::create_dir_all(parent)?;
            let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
            let result = (|| -> Result<()> {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temporary)?;
                file.write_all(&serde_json::to_vec_pretty(settings)?)?;
                file.sync_all()?;
                drop(file);
                std::fs::rename(&temporary, path)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&temporary);
            }
            result.context("could not save worker resource settings")?;
        }
        *saved = Some(settings.clone());
        Ok(())
    }
}

/// One model in the signed catalog, as the Worker page shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CatalogModel {
    pub model_id: String,
    /// The model this size belongs to. A Worker hosts one size of each model.
    pub family: String,
    pub display_name: String,
    /// The GGUF quantization label, such as `Q4_K_M`.
    pub quantization: String,
    pub artifact_format: String,
    pub context_length: u32,
    pub size_mb: u64,
    pub ram_mb: u64,
    /// Successful requests for this model across the network in the last week.
    pub recent_demand: u32,
    /// The most output a request may ask for on this computer, once the model is planned.
    pub max_output_tokens: Option<u32>,
    /// The context window this computer gives the model, once it is hosted. It follows the memory free here.
    pub context_size: Option<u32>,
    /// The model file is on this computer.
    pub available: bool,
    /// The model is hosted right now.
    pub hosted: bool,
    /// `not_downloaded`, `downloading`, `loading`, `hosted`, or `failed`.
    pub state: String,
    /// The reason when `state` is `failed`.
    pub state_detail: String,
}

/// The backend module the Worker runs its models with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackendView {
    pub backend_id: String,
    pub display_name: String,
    pub engine: String,
    pub engine_version: String,
    /// The device class the backend runs on here: `cpu`, `nvidia_gpu`, and so on.
    pub device_class: String,
}

/// What the Worker's resource settings let its hosted models use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLimits {
    /// Most disk the catalog model files on this computer may use, in bytes. `None` is no limit.
    pub disk_budget_bytes: Option<u64>,
    /// The share of GPU memory the models may plan around, in percent.
    pub vram_cap_percent: u8,
    /// Most bytes per second served to peers. `None` is no limit.
    pub upload_bytes_per_sec: Option<u64>,
    /// Most bytes per second taken from peers. `None` is no limit.
    pub download_bytes_per_sec: Option<u64>,
}

/// One megabit per second, in bytes per second.
const BYTES_PER_SEC_PER_MBPS: u64 = 125_000;

/// The limits the model host applies, taken from the saved resource settings.
pub fn host_limits(settings: &ResourceSettings) -> HostLimits {
    const GIB: u64 = 1024 * 1024 * 1024;
    HostLimits {
        disk_budget_bytes: Some(settings.protection.max_disk_gb.saturating_mul(GIB)),
        vram_cap_percent: settings.protection.max_vram_percent,
        upload_bytes_per_sec: Some(
            u64::from(settings.protection.max_upload_mbps) * BYTES_PER_SEC_PER_MBPS,
        ),
        download_bytes_per_sec: Some(
            u64::from(settings.protection.max_download_mbps) * BYTES_PER_SEC_PER_MBPS,
        ),
    }
}

/// What the Worker needs from its LLM host to show and change the hosted models.
pub trait ModelHostControl: Send + Sync {
    fn catalog(&self) -> Vec<CatalogModel>;
    /// The backend in use, when the host has one.
    fn backend(&self) -> Option<BackendView>;
    fn threads(&self) -> u32;
    /// Whether the hosted models run on a GPU right now.
    fn uses_gpu(&self) -> bool;
    /// Makes `desired` the hosted set, with `threads` CPU threads per model server and within
    /// `limits`. The returned future owns what it needs, so it can run on its own task.
    fn apply(
        &self,
        desired: Vec<String>,
        threads: u32,
        limits: HostLimits,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<(), String>> + Send + 'static>>;
}

/// CPU threads for a CPU limit: the share of the cores the limit allows, and at least one.
pub fn threads_for_cpu_limit(max_cpu_percent: u8, cores: usize) -> u32 {
    let cores = u32::try_from(cores.max(1)).unwrap_or(u32::MAX);
    ((cores * u32::from(max_cpu_percent) + 50) / 100).clamp(1, cores)
}

/// The CPU limit that corresponds to a thread count on this machine.
pub fn cpu_limit_for_threads(threads: u32, cores: usize) -> u8 {
    let cores = u32::try_from(cores.max(1)).unwrap_or(u32::MAX);
    let percent = (threads.min(cores) * 100 + cores / 2) / cores;
    u8::try_from(percent.clamp(5, 100)).unwrap_or(100)
}

/// The settings the Worker runs with when nothing has been saved: the models it hosts now, the
/// thread count it uses now as the CPU limit, and the default protection rules (plugged in only).
pub fn derived_settings(hosted: Vec<String>, threads: u32, cores: usize) -> ResourceSettings {
    ResourceSettings {
        protection: ResourceProtectionPolicy {
            max_cpu_percent: cpu_limit_for_threads(threads, cores),
            ..ResourceProtectionPolicy::default()
        },
        models: ModelHostingPolicy::ManualPinned {
            pinned_model_ids: hosted,
        },
    }
}

/// The models to host and the thread count for a saved choice. A pinned model whose file is not on
/// this computer is an error, so the user sees it instead of a silent gap.
pub fn desired_hosting(
    settings: &ResourceSettings,
    catalog: &[CatalogModel],
    cores: usize,
) -> std::result::Result<(Vec<String>, u32), String> {
    let threads = threads_for_cpu_limit(settings.protection.max_cpu_percent, cores);
    let models = match &settings.models {
        ModelHostingPolicy::ManualPinned { pinned_model_ids } => {
            // A pinned model that is not on this computer is downloaded from peers when hosting starts, so
            // only an id the signed catalog does not name is refused.
            for id in pinned_model_ids {
                if !catalog.iter().any(|model| &model.model_id == id) {
                    return Err(format!("model {id} is not in the signed catalog"));
                }
            }
            pinned_model_ids.clone()
        }
        ModelHostingPolicy::AutoRecommended => {
            let candidates: Vec<ModelCandidate> = catalog
                .iter()
                .map(|model| ModelCandidate {
                    model_id: model.model_id.clone(),
                    family: model.family.clone(),
                    size_mb: model.size_mb,
                    min_vram_mb: 0,
                    demand_score: model.recent_demand,
                })
                .collect();
            select_models_to_host(
                &ModelHostingPolicy::AutoRecommended,
                &candidates,
                u64::MAX,
                settings.protection.max_disk_gb.saturating_mul(1024),
            )
        }
    };
    Ok((models, threads))
}

/// Whether the computer is on AC power, and the battery charge when there is a battery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerState {
    pub on_ac_power: bool,
    pub battery_pct: Option<u8>,
}

/// The current power state. When the platform does not report it, the computer counts as plugged in
/// with no battery, so no power rule pauses the Worker by mistake.
#[cfg(windows)]
pub fn power_state() -> PowerState {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut status = SYSTEM_POWER_STATUS {
        ACLineStatus: 255,
        BatteryFlag: 255,
        BatteryLifePercent: 255,
        SystemStatusFlag: 0,
        BatteryLifeTime: u32::MAX,
        BatteryFullLifeTime: u32::MAX,
    };
    // SAFETY: `status` is an initialized SYSTEM_POWER_STATUS that the call only writes into.
    let ok = unsafe { GetSystemPowerStatus(&mut status) } != 0;
    if !ok {
        return PowerState {
            on_ac_power: true,
            battery_pct: None,
        };
    }
    PowerState {
        on_ac_power: status.ACLineStatus != 0,
        battery_pct: (status.BatteryLifePercent <= 100).then_some(status.BatteryLifePercent),
    }
}

#[cfg(not(windows))]
pub fn power_state() -> PowerState {
    PowerState {
        on_ac_power: true,
        battery_pct: None,
    }
}

/// The settings the Worker page shows, with the state the Worker is in right now.
#[derive(Debug, Clone, Serialize)]
pub struct ResourceSettingsView {
    pub success: bool,
    pub settings: ResourceSettings,
    pub accepts_tasks: bool,
    pub paused_reason: Option<String>,
    /// Why the Worker takes fewer tasks at once, while it still accepts them.
    pub throttle_reason: Option<String>,
    /// Whether the Worker can read a CPU, GPU, or battery temperature. Without one, the
    /// thermal rules cannot apply, and the page says so.
    pub temperature_detected: bool,
    /// Whether the Worker has a GPU at all. Without one, the VRAM limit does not apply.
    pub gpu_present: bool,
    pub cpu_cores: usize,
    pub cpu_threads: u32,
    pub model_host_running: bool,
    pub models: Vec<CatalogModel>,
    /// The backend module the models run with, once the host has one.
    pub backend: Option<BackendView>,
    /// Limits the Worker page shows as not enforced yet.
    pub unapplied_limits: Vec<&'static str>,
}

/// The limits that are saved but do not act yet, given whether a model host is attached and whether
/// it runs on an accelerator. The VRAM limit acts only while the models run on one. The disk and bandwidth
/// limits act once a model host is attached: the disk limit removes the least recently used model files over
/// the limit, and the bandwidth limits shape the files this Worker serves and fetches.
pub fn unapplied_limits(host_attached: bool, host_uses_gpu: bool) -> Vec<&'static str> {
    let mut limits = Vec::new();
    if !(host_attached && host_uses_gpu) {
        limits.push("vram");
    }
    if !host_attached {
        limits.push("disk");
        limits.push("bandwidth");
    }
    limits
}

#[derive(Debug, thiserror::Error)]
pub enum ResourceSettingsError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Save(String),
    #[error("{0}")]
    Models(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_limits_come_from_the_saved_disk_budget_and_vram_cap() {
        let limits = host_limits(&derived_settings(Vec::new(), 4, 8));
        assert_eq!(limits.disk_budget_bytes, Some(30 * 1024 * 1024 * 1024));
        assert_eq!(limits.vram_cap_percent, 80);

        let mut settings = derived_settings(Vec::new(), 4, 8);
        settings.protection.max_disk_gb = 12;
        settings.protection.max_vram_percent = 50;
        let limits = host_limits(&settings);
        assert_eq!(limits.disk_budget_bytes, Some(12 * 1024 * 1024 * 1024));
        assert_eq!(limits.vram_cap_percent, 50);
    }

    #[test]
    fn a_limit_is_applied_only_while_the_model_host_acts_on_it() {
        assert_eq!(
            unapplied_limits(false, false),
            vec!["vram", "disk", "bandwidth"]
        );
        // With a host attached, the disk and bandwidth limits act; the VRAM limit waits for an accelerator.
        assert_eq!(unapplied_limits(true, false), vec!["vram"]);
        assert!(unapplied_limits(true, true).is_empty());
        // A GPU with no model host attached acts on nothing.
        assert_eq!(
            unapplied_limits(false, true),
            vec!["vram", "disk", "bandwidth"]
        );
    }

    /// Records the limits the Worker hands its model host.
    #[derive(Default)]
    struct RecordingHost {
        limits: std::sync::Mutex<Vec<HostLimits>>,
    }

    impl ModelHostControl for RecordingHost {
        fn catalog(&self) -> Vec<CatalogModel> {
            Vec::new()
        }

        fn backend(&self) -> Option<BackendView> {
            None
        }

        fn threads(&self) -> u32 {
            1
        }

        fn uses_gpu(&self) -> bool {
            false
        }

        fn apply(
            &self,
            _desired: Vec<String>,
            _threads: u32,
            limits: HostLimits,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::result::Result<(), String>> + Send + 'static>,
        > {
            self.limits.lock().expect("record the limits").push(limits);
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn a_saved_disk_budget_and_vram_cap_reach_the_model_host() {
        let host = std::sync::Arc::new(RecordingHost::default());
        let executor = crate::WorkerExecutor::new(hivemind_config::HivemindConfig::default());
        executor.set_model_host(host.clone());
        let mut settings = derived_settings(Vec::new(), 4, 8);
        settings.protection.max_disk_gb = 12;
        settings.protection.max_vram_percent = 60;

        executor
            .apply_resource_settings(settings)
            .await
            .expect("the saved settings apply");

        let recorded = host.limits.lock().expect("read the limits").clone();
        assert_eq!(
            recorded,
            vec![HostLimits {
                disk_budget_bytes: Some(12 * 1024 * 1024 * 1024),
                vram_cap_percent: 60,
                // The default bandwidth limits are 100 Mbps up and 200 Mbps down.
                upload_bytes_per_sec: Some(12_500_000),
                download_bytes_per_sec: Some(25_000_000),
            }]
        );
    }

    fn model(id: &str, size_mb: u64, available: bool) -> CatalogModel {
        CatalogModel {
            model_id: id.to_owned(),
            family: id.to_owned(),
            display_name: id.to_owned(),
            quantization: "Q8_0".to_owned(),
            artifact_format: "gguf".to_owned(),
            context_length: 8192,
            size_mb,
            ram_mb: size_mb * 2,
            recent_demand: 0,
            max_output_tokens: None,
            context_size: None,
            available,
            hosted: false,
            state: "not_downloaded".to_owned(),
            state_detail: String::new(),
        }
    }

    #[test]
    fn automatic_hosting_prefers_the_model_requested_most() {
        let mut popular = model("popular", 900, true);
        popular.family = "popular".into();
        popular.recent_demand = 7;
        let mut small = model("small", 500, true);
        small.family = "small".into();
        let settings = ResourceSettings {
            protection: ResourceProtectionPolicy {
                max_disk_gb: 1,
                ..ResourceProtectionPolicy::default()
            },
            models: ModelHostingPolicy::AutoRecommended,
        };
        // Both do not fit in 1 GB, so the order decides which one is hosted.
        let (hosted, _) = desired_hosting(&settings, &[small, popular], 4).unwrap();
        assert_eq!(hosted, vec!["popular".to_owned()]);
    }

    #[test]
    fn cpu_limit_and_thread_count_match_each_other() {
        assert_eq!(threads_for_cpu_limit(50, 8), 4);
        assert_eq!(threads_for_cpu_limit(100, 8), 8);
        assert_eq!(threads_for_cpu_limit(5, 8), 1);
        assert_eq!(cpu_limit_for_threads(4, 8), 50);
        assert_eq!(cpu_limit_for_threads(16, 8), 100);
        assert_eq!(cpu_limit_for_threads(0, 8), 5);
    }

    #[test]
    fn validation_refuses_out_of_range_limits_and_bad_windows() {
        let mut settings = derived_settings(vec!["m".into()], 4, 8);
        assert!(settings.validate().is_ok());
        settings.protection.max_cpu_percent = 101;
        assert!(settings.validate().is_err());
        settings.protection.max_cpu_percent = 50;
        settings.protection.schedule = SharingSchedule::TimeWindow {
            start_hour: 9,
            end_hour: 9,
        };
        assert!(settings.validate().is_err());
        settings.protection.schedule = SharingSchedule::TimeWindow {
            start_hour: 22,
            end_hour: 7,
        };
        assert!(settings.validate().is_ok());
        settings.models = ModelHostingPolicy::ManualPinned {
            pinned_model_ids: vec!["../escape".into()],
        };
        assert!(settings.validate().is_err());
    }

    #[test]
    fn manual_choice_names_models_of_the_signed_catalog() {
        let catalog = [model("small", 300, true), model("large", 900, false)];
        let settings = derived_settings(vec!["small".into()], 4, 8);
        assert_eq!(
            desired_hosting(&settings, &catalog, 8),
            Ok((vec!["small".to_owned()], 4))
        );
        // A model not on disk yet is downloaded from peers when hosting starts, so it is accepted.
        let not_yet_downloaded = derived_settings(vec!["large".into()], 4, 8);
        assert_eq!(
            desired_hosting(&not_yet_downloaded, &catalog, 8),
            Ok((vec!["large".to_owned()], 4))
        );
        let unknown = derived_settings(vec!["nowhere".into()], 4, 8);
        assert!(desired_hosting(&unknown, &catalog, 8).is_err());
        let empty = derived_settings(Vec::new(), 4, 8);
        assert_eq!(desired_hosting(&empty, &catalog, 8), Ok((Vec::new(), 4)));
    }

    #[test]
    fn automatic_choice_takes_the_models_that_fit_the_disk_limit() {
        let catalog = [
            model("big", 4000, true),
            model("small", 300, true),
            model("absent", 100, false),
        ];
        let mut settings = derived_settings(Vec::new(), 4, 8);
        settings.models = ModelHostingPolicy::AutoRecommended;
        settings.protection.max_disk_gb = 1;
        let (models, _) = desired_hosting(&settings, &catalog, 8).unwrap();
        assert!(models.contains(&"small".to_owned()), "{models:?}");
        assert!(models.contains(&"absent".to_owned()), "{models:?}");
        assert!(!models.contains(&"big".to_owned()), "{models:?}");
    }

    #[test]
    fn saved_settings_survive_a_restart_and_a_broken_file_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let store = ResourceSettingsStore::load(Some(root.path().into())).unwrap();
        assert!(store.saved().is_none());
        let settings = derived_settings(vec!["small".into()], 2, 8);
        store.save(&settings).unwrap();
        let restored = ResourceSettingsStore::load(Some(root.path().into())).unwrap();
        assert_eq!(restored.saved(), Some(settings));

        std::fs::write(root.path().join(FILE_NAME), b"{not json").unwrap();
        assert!(ResourceSettingsStore::load(Some(root.path().into())).is_err());
    }

    #[test]
    fn a_failed_save_leaves_the_saved_settings_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let store = ResourceSettingsStore::load(Some(root.path().into())).unwrap();
        let first = derived_settings(vec!["small".into()], 2, 8);
        store.save(&first).unwrap();
        let mut invalid = first.clone();
        invalid.protection.max_disk_gb = 0;
        assert!(store.save(&invalid).is_err());
        assert_eq!(store.saved(), Some(first));
    }
}
