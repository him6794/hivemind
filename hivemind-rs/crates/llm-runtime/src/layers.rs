//! Starts a `layer-engine` process, which holds some of a model's layers, under the same policies as the model
//! server. The engine is reached over its stdin and stdout only, so its sandbox allows no socket at all.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hivemind_petals::process::{EngineClient, EngineInfo};
use tokio::process::Command;

use crate::isolation::{
    build_pipe_oci_spec, verify_no_symlink, ExecutionBackend, IsolationPolicy, OciSandboxConfig,
    CONTAINER_RUNTIME_DIR,
};
use crate::server::{
    bind_process_to_parent, oci_run_command, spawn_drain, ProcessGuard, RuntimeError,
};

const CONTAINER_HEAD_FILE: &str = "/opt/hivemind/model/head.gguf";
const CONTAINER_LAYERS_FILE: &str = "/opt/hivemind/model/layers.gguf";

/// How to start one layer engine. At least one of the two parts is needed.
#[derive(Debug, Clone)]
pub struct LayerEngineConfig {
    pub binary: PathBuf,
    /// Tokenizer, chat template, and token embeddings: `hivemind_petals::shard::Part::Head`.
    pub head: Option<PathBuf>,
    /// The layers: `hivemind_petals::shard::Part::Layers`.
    pub layers: Option<PathBuf>,
    /// Requests that may hold a cache at once.
    pub sequences: u32,
    /// Tokens each of them may hold.
    pub context_size: u32,
    pub threads: u32,
    pub gpu_layers: u32,
    /// What the engine is expected to need. The Windows sandbox stops it well above this.
    pub memory_bytes: u64,
    pub startup_timeout: Duration,
}

impl LayerEngineConfig {
    fn args(&self, head: Option<&Path>, layers: Option<&Path>) -> Vec<String> {
        let mut args = Vec::new();
        let mut add = |name: &str, value: String| args.extend([name.to_owned(), value]);
        if let Some(head) = head {
            add("--head", head.to_string_lossy().into_owned());
        }
        if let Some(layers) = layers {
            add("--layers", layers.to_string_lossy().into_owned());
            add("--seqs", self.sequences.to_string());
            add("--ctx", self.context_size.to_string());
            add("--threads", self.threads.to_string());
            add("--gpu-layers", self.gpu_layers.to_string());
            add("--cache-type", crate::gguf::KV_CACHE_TYPE.to_owned());
        }
        args
    }

    fn runtime_dir(&self) -> Result<&Path, RuntimeError> {
        self.binary.parent().ok_or(RuntimeError::InvalidConfig(
            "binary path has no parent directory",
        ))
    }
}

/// A running layer engine. Dropping it ends the process.
pub struct LayerEngine {
    client: EngineClient,
    info: EngineInfo,
    // Dropped in this order: the process first, then the files it had open.
    _process: Process,
}

enum Process {
    Child {
        _child: Box<tokio::process::Child>,
        _guard: ProcessGuard,
        _bundle: Option<tempfile::TempDir>,
    },
    #[cfg(windows)]
    Sandboxed {
        _job: crate::sandbox_windows::Job,
        _grants: crate::sandbox_windows::Grants,
        _scratch: tempfile::TempDir,
    },
}

impl LayerEngine {
    /// Starts the engine and waits until its parts are loaded.
    pub async fn start(
        config: &LayerEngineConfig,
        policy: &IsolationPolicy,
    ) -> Result<Self, RuntimeError> {
        if config.head.is_none() && config.layers.is_none() {
            return Err(RuntimeError::InvalidConfig(
                "a layer engine needs a head part or layers",
            ));
        }
        let log = Arc::new(Mutex::new(VecDeque::new()));
        let (client, process) = match policy.require_backend()? {
            ExecutionBackend::Host => {
                let mut command = Command::new(&config.binary);
                command.args(config.args(config.head.as_deref(), config.layers.as_deref()));
                spawn(command, None, &log)?
            }
            ExecutionBackend::Oci(sandbox) => {
                let sandbox = sandbox.sized_for(config.memory_bytes, config.threads);
                let (command, bundle) = oci_command(config, &sandbox)?;
                spawn(command, Some(bundle), &log)?
            }
            ExecutionBackend::WindowsAppContainer => start_in_appcontainer(config, &log)?,
        };
        let info = tokio::time::timeout(config.startup_timeout, client.info())
            .await
            .map_err(|_| RuntimeError::Startup("the layer engine did not load in time".to_owned()))?
            .map_err(|error| {
                let log = log.lock().unwrap_or_else(PoisonError::into_inner);
                let text: Vec<u8> = log.iter().copied().collect();
                RuntimeError::Startup(format!(
                    "{error}: {}",
                    String::from_utf8_lossy(&text).trim()
                ))
            })?;
        Ok(Self {
            client,
            info,
            _process: process,
        })
    }

    pub fn client(&self) -> &EngineClient {
        &self.client
    }

    pub fn info(&self) -> &EngineInfo {
        &self.info
    }
}

fn spawn(
    mut command: Command,
    bundle: Option<tempfile::TempDir>,
    log: &Arc<Mutex<VecDeque<u8>>>,
) -> Result<(EngineClient, Process), RuntimeError> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| RuntimeError::Startup(error.to_string()))?;
    // Bind before anything else runs under the child; on failure the child is dropped and killed.
    #[cfg_attr(not(windows), allow(clippy::let_unit_value))]
    let guard = bind_process_to_parent(&child)?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(RuntimeError::Startup(
            "the layer engine has no pipes".to_owned(),
        ));
    };
    spawn_drain(stderr, Arc::clone(log));
    Ok((
        EngineClient::new(stdin, stdout),
        Process::Child {
            _child: Box::new(child),
            _guard: guard,
            _bundle: bundle,
        },
    ))
}

fn oci_command(
    config: &LayerEngineConfig,
    sandbox: &OciSandboxConfig,
) -> Result<(Command, tempfile::TempDir), RuntimeError> {
    let runtime_dir = config.runtime_dir()?;
    let name = config
        .binary
        .file_name()
        .ok_or(RuntimeError::InvalidConfig("binary path has no file name"))?
        .to_string_lossy();
    verify_no_symlink(runtime_dir)?;
    let mut files = Vec::new();
    for (inside, part) in [
        (CONTAINER_HEAD_FILE, &config.head),
        (CONTAINER_LAYERS_FILE, &config.layers),
    ] {
        if let Some(part) = part {
            verify_no_symlink(part)?;
            files.push((inside, part.as_path()));
        }
    }
    let mut args = vec![format!("{CONTAINER_RUNTIME_DIR}/{name}")];
    args.extend(
        config.args(
            config.head.as_ref().map(|_| Path::new(CONTAINER_HEAD_FILE)),
            config
                .layers
                .as_ref()
                .map(|_| Path::new(CONTAINER_LAYERS_FILE)),
        ),
    );
    let bundle = tempfile::tempdir()?;
    let spec = build_pipe_oci_spec(sandbox, runtime_dir, &files, &args)?;
    Ok((oci_run_command(sandbox, &spec, bundle.path())?, bundle))
}

#[cfg(windows)]
fn start_in_appcontainer(
    config: &LayerEngineConfig,
    log: &Arc<Mutex<VecDeque<u8>>>,
) -> Result<(EngineClient, Process), RuntimeError> {
    let scratch = tempfile::Builder::new()
        .prefix("hivemind-llm-sandbox-")
        .tempdir()?;
    let read_files: Vec<PathBuf> = config.head.iter().chain(&config.layers).cloned().collect();
    let sandbox = crate::sandbox_windows::start_piped(&crate::sandbox_windows::PipePlan {
        program: &config.binary,
        args: &config.args(config.head.as_deref(), config.layers.as_deref()),
        runtime_dir: config.runtime_dir()?,
        read_files: &read_files,
        scratch_dir: scratch.path(),
        memory_limit_bytes: config
            .memory_bytes
            .saturating_mul(3)
            .max(crate::server::SANDBOX_MIN_MEMORY_BYTES),
    })
    .map_err(|error| RuntimeError::Startup(format!("the sandbox could not start: {error}")))?;
    spawn_drain(tokio::fs::File::from_std(sandbox.log), Arc::clone(log));
    Ok((
        EngineClient::new(
            tokio::fs::File::from_std(sandbox.stdin),
            tokio::fs::File::from_std(sandbox.stdout),
        ),
        Process::Sandboxed {
            _job: sandbox.job,
            _grants: sandbox.grants,
            _scratch: scratch,
        },
    ))
}

#[cfg(not(windows))]
fn start_in_appcontainer(
    _config: &LayerEngineConfig,
    _log: &Arc<Mutex<VecDeque<u8>>>,
) -> Result<(EngineClient, Process), RuntimeError> {
    Err(RuntimeError::IsolationUnavailable(
        "the AppContainer sandbox exists only on Windows",
    ))
}
