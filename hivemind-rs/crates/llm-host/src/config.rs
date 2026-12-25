//! Hosting settings, read from `LLM_HOST_*` environment variables.
//!
//! Hosting is off unless `LLM_HOST_ENABLED=true`. When it is on, the catalog, its signature, the pinned
//! public key, the model store, and the model list are all required. The backend module and the model
//! files are not configured here: the Worker downloads what its hardware needs from the catalog.
//!
//! Isolation: `LLM_HOST_ISOLATION=required` (the default) runs models in the platform sandbox: an AppContainer on
//! Windows, a rootless container on Linux (which needs the `runc` or `crun` package). Other platforms have none, and
//! it is refused there. `unsafe-dev-host` runs models
//! directly on the host, for development and tests on a machine you control. A Worker that turns hosting on
//! without it stops with the reason in its log, and it keeps running without serving LLM requests.

use crate::hardware::HardwareInventory;
use hivemind_llm_runtime::IsolationPolicy;
use std::net::SocketAddr;
use std::path::PathBuf;

pub const ENV_ENABLED: &str = "LLM_HOST_ENABLED";
pub const ENV_CATALOG: &str = "LLM_HOST_CATALOG";
pub const ENV_CATALOG_SIGNATURE: &str = "LLM_HOST_CATALOG_SIGNATURE";
pub const ENV_CATALOG_PUBLIC_KEY: &str = "LLM_HOST_CATALOG_PUBLIC_KEY";
pub const ENV_METAINFO_DIR: &str = "LLM_HOST_METAINFO_DIR";
pub const ENV_MODELS_DIR: &str = "LLM_HOST_MODELS_DIR";
pub const ENV_MODELS: &str = "LLM_HOST_MODELS";
pub const ENV_CONTEXT: &str = "LLM_HOST_CONTEXT";
pub const ENV_THREADS: &str = "LLM_HOST_THREADS";
pub const ENV_MAX_CONCURRENT: &str = "LLM_HOST_MAX_CONCURRENT";
pub const ENV_MAX_QUEUE: &str = "LLM_HOST_MAX_QUEUE";
pub const ENV_MAX_OUTPUT_TOKENS: &str = "LLM_HOST_MAX_OUTPUT_TOKENS";
pub const ENV_ISOLATION: &str = "LLM_HOST_ISOLATION";
pub const ENV_TRUST_TIER: &str = "LLM_HOST_TRUST_TIER";
pub const ENV_GPU: &str = "LLM_HOST_GPU";
pub const ENV_BACKEND: &str = "LLM_HOST_BACKEND";
pub const ENV_SEED_LISTEN: &str = "LLM_HOST_SEED_LISTEN";
pub const ENV_SEED_ADVERTISE: &str = "LLM_HOST_SEED_ADVERTISE";

const MAX_HOSTED_MODELS: usize = 8;
const MAX_CONTEXT: u32 = 131_072;
const MAX_THREADS: u32 = 256;
const MAX_CONCURRENT: usize = 8;
const MAX_QUEUED: usize = 64;
const MAX_OUTPUT_TOKENS: u32 = 4096;
const TRUST_TIERS: [&str; 3] = ["tier0_private", "tier1_public", "tier2_tee"];

/// What this Worker hosts and how.
#[derive(Debug, Clone)]
pub struct HostConfig {
    pub catalog_path: PathBuf,
    pub catalog_signature_path: PathBuf,
    pub catalog_public_key_path: PathBuf,
    /// Where model files and backend packages are kept once downloaded.
    pub store_dir: PathBuf,
    /// Where the metainfo files are read from, each named `<infohash>.metainfo`.
    pub metainfo_dir: PathBuf,
    pub model_ids: Vec<String>,
    /// The window each slot asks for, before the memory plan. `None` uses each catalog window.
    pub context_size: Option<u32>,
    pub threads: u32,
    /// Requests one model decodes at once. Nodepool never dispatches more than this.
    pub max_concurrent_requests: usize,
    /// Requests that may wait for a slot. Further requests are refused as busy at once.
    pub max_queued_requests: usize,
    /// The most output one request may ask for. The memory plan may lower it for a given model.
    pub max_output_tokens: u32,
    pub isolation: IsolationPolicy,
    /// Trust tier the models are advertised under. Nodepool labels replies from other owners' Workers
    /// as public whatever this says.
    pub trust_tier: String,
    /// Whether backends for accelerators may be used (`LLM_HOST_GPU`). `Cpu` uses only CPU backends.
    pub gpu_mode: GpuMode,
    /// Which backend to use: `auto` picks the best one the catalog offers for this hardware.
    pub backend: BackendChoice,
    /// Where this Worker accepts peer connections for the files it holds, and the address it announces.
    pub seed: Option<SeedConfig>,
    /// What this computer has. The Worker fills it in before the host starts; the environment does not.
    pub inventory: HardwareInventory,
}

/// Whether accelerator backends may be used (`LLM_HOST_GPU`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuMode {
    /// Only CPU backends. This stays the default until accelerator backends have been validated on real hardware.
    #[default]
    Cpu,
    /// The best backend the catalog offers for the hardware found.
    Auto,
}

/// Which backend the Worker uses (`LLM_HOST_BACKEND`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BackendChoice {
    /// The best backend the catalog offers for this hardware, falling back to the next one if a backend
    /// does not start.
    #[default]
    Auto,
    /// One backend by its catalog id. Nothing else is tried.
    Named(String),
}

/// The peer endpoint for the files this Worker holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedConfig {
    /// Where the Worker listens. Binding can use a wildcard address.
    pub listen: SocketAddr,
    /// The `host:port` other Workers dial, when it is not simply this Worker's own address and `listen`'s port.
    pub advertise: Option<SocketAddr>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} must be set when LLM_HOST_ENABLED=true")]
    Missing(&'static str),
    #[error("{name} is invalid: {reason}")]
    Invalid { name: &'static str, reason: String },
}

impl HostConfig {
    /// Reads the settings. Returns `Ok(None)` unless `LLM_HOST_ENABLED` is `true`.
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, ConfigError> {
        let enabled = non_empty(lookup(ENV_ENABLED)).unwrap_or_default();
        match enabled.as_str() {
            "" | "false" => return Ok(None),
            "true" => {}
            other => {
                return Err(ConfigError::Invalid {
                    name: ENV_ENABLED,
                    reason: format!("expected true or false, got `{other}`"),
                })
            }
        }

        let required_path = |name: &'static str| -> Result<PathBuf, ConfigError> {
            non_empty(lookup(name))
                .map(PathBuf::from)
                .ok_or(ConfigError::Missing(name))
        };
        let catalog_path = required_path(ENV_CATALOG)?;
        let metainfo_dir = match non_empty(lookup(ENV_METAINFO_DIR)) {
            Some(value) => PathBuf::from(value),
            None => catalog_path
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".")),
        };
        let models_value = non_empty(lookup(ENV_MODELS)).ok_or(ConfigError::Missing(ENV_MODELS))?;
        let context_size = match non_empty(lookup(ENV_CONTEXT)) {
            Some(value) => Some(parse_bounded(ENV_CONTEXT, &value, 1, MAX_CONTEXT)?),
            None => None,
        };
        let threads = match non_empty(lookup(ENV_THREADS)) {
            Some(value) => parse_bounded(ENV_THREADS, &value, 1, MAX_THREADS)?,
            None => 4,
        };
        let max_concurrent_requests = match non_empty(lookup(ENV_MAX_CONCURRENT)) {
            Some(value) => parse_bounded(ENV_MAX_CONCURRENT, &value, 1, MAX_CONCURRENT)?,
            None => 1,
        };
        let max_queued_requests = match non_empty(lookup(ENV_MAX_QUEUE)) {
            Some(value) => parse_bounded(ENV_MAX_QUEUE, &value, 0, MAX_QUEUED)?,
            None => 4,
        };
        let max_output_tokens = match non_empty(lookup(ENV_MAX_OUTPUT_TOKENS)) {
            Some(value) => parse_bounded(ENV_MAX_OUTPUT_TOKENS, &value, 1, MAX_OUTPUT_TOKENS)?,
            None => MAX_OUTPUT_TOKENS,
        };
        let isolation = match non_empty(lookup(ENV_ISOLATION))
            .unwrap_or_else(|| "required".to_owned())
            .as_str()
        {
            // `required` is the platform sandbox. Where there is none it is refused here, with the reason, instead
            // of failing for every model.
            "required" if cfg!(any(windows, target_os = "linux")) => IsolationPolicy::Required,
            "required" => {
                return Err(ConfigError::Invalid {
                    name: ENV_ISOLATION,
                    reason: "this platform has no sandbox for hosted models; run the Worker on Windows or Linux, or \
                             set LLM_HOST_ISOLATION=unsafe-dev-host on a machine you control"
                        .to_owned(),
                })
            }
            "unsafe-dev-host" => IsolationPolicy::UnsafeDevelopmentHost,
            other => {
                return Err(ConfigError::Invalid {
                    name: ENV_ISOLATION,
                    reason: format!("expected required or unsafe-dev-host, got `{other}`"),
                })
            }
        };
        let trust_tier =
            non_empty(lookup(ENV_TRUST_TIER)).unwrap_or_else(|| "tier0_private".to_owned());
        if !TRUST_TIERS.contains(&trust_tier.as_str()) {
            return Err(ConfigError::Invalid {
                name: ENV_TRUST_TIER,
                reason: format!(
                    "expected one of {}, got `{trust_tier}`",
                    TRUST_TIERS.join(", ")
                ),
            });
        }
        let gpu_mode = match non_empty(lookup(ENV_GPU))
            .unwrap_or_else(|| "cpu".to_owned())
            .as_str()
        {
            "cpu" => GpuMode::Cpu,
            "auto" => GpuMode::Auto,
            other => {
                return Err(ConfigError::Invalid {
                    name: ENV_GPU,
                    reason: format!("expected cpu or auto, got `{other}`"),
                })
            }
        };
        let backend = match non_empty(lookup(ENV_BACKEND)) {
            None => BackendChoice::Auto,
            Some(value) if value == "auto" => BackendChoice::Auto,
            Some(value) => {
                if !is_backend_id(&value) {
                    return Err(ConfigError::Invalid {
                        name: ENV_BACKEND,
                        reason:
                            "expected `auto` or a backend id of letters, digits, '.', '_' and '-'"
                                .to_owned(),
                    });
                }
                BackendChoice::Named(value)
            }
        };
        let seed = seed_config(&lookup)?;

        Ok(Some(Self {
            catalog_path,
            catalog_signature_path: required_path(ENV_CATALOG_SIGNATURE)?,
            catalog_public_key_path: required_path(ENV_CATALOG_PUBLIC_KEY)?,
            store_dir: required_path(ENV_MODELS_DIR)?,
            metainfo_dir,
            model_ids: parse_model_ids(&models_value)?,
            context_size,
            threads,
            max_concurrent_requests,
            max_queued_requests,
            max_output_tokens,
            isolation,
            trust_tier,
            gpu_mode,
            backend,
            seed,
            inventory: HardwareInventory::default(),
        }))
    }

    /// Reads the settings from the process environment.
    pub fn from_env() -> Result<Option<Self>, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }
}

/// Where a Worker shares its models unless told otherwise. The overlay's access rules open this port.
const DEFAULT_SEED_LISTEN: &str = "0.0.0.0:18450";

/// The seed endpoint. On by default, because Nodepool sends requests only to Workers that share the model they
/// serve; `off` turns both off. An advertised address without a listener would announce a dead peer. A listener alone is
/// announced at the address this Worker has on the overlay.
fn seed_config(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<SeedConfig>, ConfigError> {
    let listen = non_empty(lookup(ENV_SEED_LISTEN));
    let advertise = non_empty(lookup(ENV_SEED_ADVERTISE));
    if listen
        .as_deref()
        .is_some_and(|listen| listen.eq_ignore_ascii_case("off"))
    {
        return Ok(None);
    }
    match (listen, advertise) {
        (None, None) => Ok(Some(SeedConfig {
            listen: DEFAULT_SEED_LISTEN.parse().expect("a valid address"),
            advertise: None,
        })),
        (Some(listen), advertise) => {
            let listen = listen
                .parse::<SocketAddr>()
                .map_err(|_| ConfigError::Invalid {
                    name: ENV_SEED_LISTEN,
                    reason: "expected host:port".to_owned(),
                })?;
            if listen.port() == 0 {
                return Err(ConfigError::Invalid {
                    name: ENV_SEED_LISTEN,
                    reason: "a fixed port is needed".to_owned(),
                });
            }
            let advertise = advertise
                .map(|advertise| advertise.parse::<SocketAddr>())
                .transpose()
                .map_err(|_| ConfigError::Invalid {
                    name: ENV_SEED_ADVERTISE,
                    reason: "expected host:port of an address peers can reach".to_owned(),
                })?;
            if advertise.is_some_and(|advertise| advertise.ip().is_unspecified()) {
                return Err(ConfigError::Invalid {
                    name: ENV_SEED_ADVERTISE,
                    reason: "a wildcard address cannot be announced".to_owned(),
                });
            }
            Ok(Some(SeedConfig { listen, advertise }))
        }
        (None, Some(_)) => Err(ConfigError::Missing(ENV_SEED_LISTEN)),
    }
}

fn is_backend_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn parse_bounded<T>(name: &'static str, value: &str, min: T, max: T) -> Result<T, ConfigError>
where
    T: std::str::FromStr + PartialOrd + std::fmt::Display + Copy,
    <T as std::str::FromStr>::Err: std::fmt::Display,
{
    let parsed: T = value.parse().map_err(|error| ConfigError::Invalid {
        name,
        reason: format!("{error}"),
    })?;
    if parsed < min || parsed > max {
        return Err(ConfigError::Invalid {
            name,
            reason: format!("must be from {min} to {max}"),
        });
    }
    Ok(parsed)
}

fn parse_model_ids(value: &str) -> Result<Vec<String>, ConfigError> {
    let mut ids: Vec<String> = Vec::new();
    for id in value.split(',').map(str::trim).filter(|id| !id.is_empty()) {
        if ids.iter().any(|existing| existing == id) {
            return Err(ConfigError::Invalid {
                name: ENV_MODELS,
                reason: format!("model `{id}` is listed more than once"),
            });
        }
        ids.push(id.to_owned());
    }
    if ids.is_empty() {
        return Err(ConfigError::Missing(ENV_MODELS));
    }
    if ids.len() > MAX_HOSTED_MODELS {
        return Err(ConfigError::Invalid {
            name: ENV_MODELS,
            reason: format!("at most {MAX_HOSTED_MODELS} models can be hosted"),
        });
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn complete(extra: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
        let mut pairs = vec![
            (ENV_ENABLED, "true".to_owned()),
            (ENV_CATALOG, "D:/cat/catalog.json".to_owned()),
            (ENV_CATALOG_SIGNATURE, "D:/cat/catalog.sig".to_owned()),
            (ENV_CATALOG_PUBLIC_KEY, "D:/cat/catalog.public".to_owned()),
            (ENV_MODELS_DIR, "D:/models".to_owned()),
            (ENV_MODELS, "smollm2-360m-instruct-q8_0".to_owned()),
            (ENV_ISOLATION, "unsafe-dev-host".to_owned()),
        ];
        for (key, value) in extra {
            pairs.retain(|(existing, _)| existing != key);
            pairs.push((*key, (*value).to_owned()));
        }
        pairs
    }

    fn lookup_owned(pairs: Vec<(&'static str, String)>) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn hosting_stays_off_unless_it_is_enabled() {
        assert!(HostConfig::from_lookup(lookup(&[]))
            .expect("unset is off")
            .is_none());
        assert!(HostConfig::from_lookup(lookup(&[(ENV_ENABLED, "false")]))
            .expect("false is off")
            .is_none());
        let error = HostConfig::from_lookup(lookup(&[(ENV_ENABLED, "yes please")]))
            .expect_err("unknown values are refused");
        assert!(matches!(
            error,
            ConfigError::Invalid {
                name: ENV_ENABLED,
                ..
            }
        ));
    }

    #[test]
    fn a_complete_configuration_uses_safe_defaults() {
        let config = HostConfig::from_lookup(lookup_owned(complete(&[])))
            .expect("valid")
            .expect("enabled");
        assert_eq!(config.model_ids, vec!["smollm2-360m-instruct-q8_0"]);
        assert_eq!(config.threads, 4);
        assert_eq!(config.max_concurrent_requests, 1);
        assert_eq!(config.max_queued_requests, 4);
        assert_eq!(config.max_output_tokens, 4096);
        assert_eq!(config.trust_tier, "tier0_private");
        assert_eq!(config.backend, BackendChoice::Auto);
        assert_eq!(config.gpu_mode, GpuMode::Cpu);
        assert_eq!(config.seed.map(|seed| seed.listen.port()), Some(18450));
        assert_eq!(config.context_size, None);
        assert_eq!(config.metainfo_dir, PathBuf::from("D:/cat"));
        assert!(matches!(
            config.isolation,
            IsolationPolicy::UnsafeDevelopmentHost
        ));
    }

    #[test]
    fn a_named_backend_must_be_a_catalog_style_id() {
        let named =
            HostConfig::from_lookup(lookup_owned(complete(&[(ENV_BACKEND, "llamacpp-cpu")])))
                .expect("valid")
                .expect("enabled");
        assert_eq!(
            named.backend,
            BackendChoice::Named("llamacpp-cpu".to_owned())
        );
        let error = HostConfig::from_lookup(lookup_owned(complete(&[(ENV_BACKEND, "../evil")])))
            .expect_err("path-like ids are refused");
        assert!(matches!(
            error,
            ConfigError::Invalid {
                name: ENV_BACKEND,
                ..
            }
        ));
    }

    #[test]
    fn gpu_use_is_off_unless_the_operator_asks_for_auto() {
        let auto = HostConfig::from_lookup(lookup_owned(complete(&[(ENV_GPU, "auto")])))
            .expect("auto is valid")
            .expect("enabled");
        assert_eq!(auto.gpu_mode, GpuMode::Auto);

        let error = HostConfig::from_lookup(lookup_owned(complete(&[(ENV_GPU, "cuda")])))
            .expect_err("a backend name is not a mode");
        assert!(matches!(error, ConfigError::Invalid { name: ENV_GPU, .. }));
    }

    #[test]
    fn required_isolation_is_the_platform_sandbox_where_one_exists() {
        let parsed =
            HostConfig::from_lookup(lookup_owned(complete(&[(ENV_ISOLATION, "required")])));
        if cfg!(any(windows, target_os = "linux")) {
            assert!(matches!(
                parsed,
                Ok(Some(ref config)) if config.isolation == IsolationPolicy::Required
            ));
        } else {
            match parsed {
                Err(ConfigError::Invalid { name, reason }) => {
                    assert_eq!(name, ENV_ISOLATION);
                    assert!(
                        reason.contains("unsafe-dev-host"),
                        "the reason names the development setting: {reason}"
                    );
                }
                other => panic!("expected an invalid setting here, got {other:?}"),
            }
        }
    }

    #[test]
    fn an_unknown_isolation_value_is_refused_with_the_accepted_ones() {
        let error = HostConfig::from_lookup(lookup_owned(complete(&[(ENV_ISOLATION, "none")])))
            .expect_err("unknown isolation is refused");
        match &error {
            ConfigError::Invalid { name, reason } => {
                assert_eq!(*name, ENV_ISOLATION);
                assert!(reason.contains("required"), "{reason}");
            }
            other => panic!("expected an invalid setting, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_path_is_named() {
        let mut pairs = complete(&[]);
        pairs.retain(|(key, _)| *key != ENV_CATALOG_PUBLIC_KEY);
        let error = HostConfig::from_lookup(lookup_owned(pairs)).expect_err("key path required");
        assert_eq!(error, ConfigError::Missing(ENV_CATALOG_PUBLIC_KEY));
    }

    #[test]
    fn the_model_list_rejects_duplicates_and_empty_lists() {
        let duplicate =
            HostConfig::from_lookup(lookup_owned(complete(&[(ENV_MODELS, "a-model, a-model")])))
                .expect_err("duplicates refused");
        assert!(matches!(
            duplicate,
            ConfigError::Invalid {
                name: ENV_MODELS,
                ..
            }
        ));
        let empty = HostConfig::from_lookup(lookup_owned(complete(&[(ENV_MODELS, " , ")])))
            .expect_err("empty list refused");
        assert_eq!(empty, ConfigError::Missing(ENV_MODELS));
    }

    #[test]
    fn isolation_and_trust_tier_must_be_named_values() {
        let bad_isolation =
            HostConfig::from_lookup(lookup_owned(complete(&[(ENV_ISOLATION, "none")])))
                .expect_err("unknown isolation refused");
        assert!(matches!(
            bad_isolation,
            ConfigError::Invalid {
                name: ENV_ISOLATION,
                ..
            }
        ));

        let bad_tier =
            HostConfig::from_lookup(lookup_owned(complete(&[(ENV_TRUST_TIER, "public")])))
                .expect_err("unknown tier refused");
        assert!(matches!(
            bad_tier,
            ConfigError::Invalid {
                name: ENV_TRUST_TIER,
                ..
            }
        ));
    }

    #[test]
    fn numeric_settings_have_bounds() {
        let threads = HostConfig::from_lookup(lookup_owned(complete(&[(ENV_THREADS, "0")])))
            .expect_err("zero threads refused");
        assert!(matches!(
            threads,
            ConfigError::Invalid {
                name: ENV_THREADS,
                ..
            }
        ));
        let concurrency =
            HostConfig::from_lookup(lookup_owned(complete(&[(ENV_MAX_CONCURRENT, "99")])))
                .expect_err("too many slots refused");
        assert!(matches!(
            concurrency,
            ConfigError::Invalid {
                name: ENV_MAX_CONCURRENT,
                ..
            }
        ));
        let output =
            HostConfig::from_lookup(lookup_owned(complete(&[(ENV_MAX_OUTPUT_TOKENS, "8192")])))
                .expect_err("above the protocol maximum refused");
        assert!(matches!(
            output,
            ConfigError::Invalid {
                name: ENV_MAX_OUTPUT_TOKENS,
                ..
            }
        ));
    }

    #[test]
    fn a_seed_needs_a_listener_and_never_announces_a_wildcard() {
        let both = HostConfig::from_lookup(lookup_owned(complete(&[
            (ENV_SEED_LISTEN, "0.0.0.0:18450"),
            (ENV_SEED_ADVERTISE, "100.64.0.7:18450"),
        ])))
        .expect("valid")
        .expect("enabled");
        let seed = both.seed.expect("seed configured");
        assert_eq!(seed.advertise, "100.64.0.7:18450".parse().ok());

        let listen_only = HostConfig::from_lookup(lookup_owned(complete(&[(
            ENV_SEED_LISTEN,
            "0.0.0.0:18450",
        )])))
        .expect("valid")
        .expect("enabled");
        assert_eq!(listen_only.seed.expect("seed configured").advertise, None);

        let default = HostConfig::from_lookup(lookup_owned(complete(&[])))
            .expect("valid")
            .expect("enabled");
        assert_eq!(default.seed.expect("on by default").listen.port(), 18450);
        let off = HostConfig::from_lookup(lookup_owned(complete(&[(ENV_SEED_LISTEN, "off")])))
            .expect("valid")
            .expect("enabled");
        assert!(off.seed.is_none());

        let advertise_only = HostConfig::from_lookup(lookup_owned(complete(&[(
            ENV_SEED_ADVERTISE,
            "100.64.0.7:18450",
        )])))
        .expect_err("a listener is required");
        assert_eq!(advertise_only, ConfigError::Missing(ENV_SEED_LISTEN));

        let wildcard = HostConfig::from_lookup(lookup_owned(complete(&[
            (ENV_SEED_LISTEN, "0.0.0.0:18450"),
            (ENV_SEED_ADVERTISE, "0.0.0.0:18450"),
        ])))
        .expect_err("a wildcard cannot be announced");
        assert!(matches!(
            wildcard,
            ConfigError::Invalid {
                name: ENV_SEED_ADVERTISE,
                ..
            }
        ));
    }
}
