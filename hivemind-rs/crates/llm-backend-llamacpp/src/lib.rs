//! The llama.cpp CPU backend module.
//!
//! This library is built as a shared object (`hivemind_llm_backend_llamacpp.dll` on Windows) and placed in
//! the `llamacpp-cpu` backend package next to the pinned llama.cpp engine. The Worker loads it only after
//! the package matches the signed catalog. The module runs the engine as one loopback server per loaded
//! model (see `hivemind_llm_runtime::LlamaServer`), so the engine's memory and crashes stay in its own
//! process.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use hivemind_llm_backend_abi::{
    error_kind, BackendDescription, ChatTurn, DeviceInfo, DeviceReport, GenerateOutcome,
    GenerateRequest, LlmBackend, LoadRequest, LoadedBackend, LoadedInstance, ModuleError,
};
use hivemind_llm_runtime::{
    ChatMessage, CompletionRequest, GpuBackend, GpuOffloadPolicy, IsolationPolicy, LlamaServer,
    RuntimeError, ServerConfig,
};

/// The backend id the signed catalog names this module by.
pub const BACKEND_ID: &str = "llamacpp-cpu";
/// The pinned llama.cpp release this module was built and tested against.
pub const ENGINE_VERSION: &str = "b12110";
/// Isolation for development and tests: the engine runs directly on the host.
pub const DEV_ISOLATION: &str = "unsafe-dev-host";
/// Isolation for production: the engine runs in the platform sandbox (a Windows AppContainer).
pub const REQUIRED_ISOLATION: &str = "required";

/// The async runtime the module drives its engine servers with. Created once, on first use.
fn runtime() -> Result<&'static tokio::runtime::Runtime, ModuleError> {
    static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| ModuleError::new(error_kind::UNAVAILABLE, error.clone()))
}

/// Maps an engine failure onto the kinds the host understands.
fn engine_error(error: RuntimeError) -> ModuleError {
    let kind = match &error {
        RuntimeError::InsufficientMemory(_) => error_kind::INSUFFICIENT_MEMORY,
        RuntimeError::InvalidConfig(_)
        | RuntimeError::InvalidRequest(_)
        | RuntimeError::PromptTruncated => error_kind::INVALID_REQUEST,
        RuntimeError::IsolationUnavailable(_)
        | RuntimeError::Startup(_)
        | RuntimeError::Process(_)
        | RuntimeError::Transport(_) => error_kind::UNAVAILABLE,
        _ => error_kind::OTHER,
    };
    ModuleError::new(kind, error.to_string())
}

/// The module's entry point: one per library.
#[derive(Default)]
pub struct LlamaCppCpuBackend;

impl LlmBackend for LlamaCppCpuBackend {
    fn describe(&self) -> BackendDescription {
        BackendDescription {
            backend_id: BACKEND_ID.to_owned(),
            engine: "llama.cpp".to_owned(),
            engine_version: ENGINE_VERSION.to_owned(),
            device_classes: vec!["cpu".to_owned()],
        }
    }

    fn probe(&self) -> Result<DeviceReport, ModuleError> {
        Ok(DeviceReport {
            devices: vec![DeviceInfo {
                id: "cpu".to_owned(),
                device_class: "cpu".to_owned(),
                name: "host CPU".to_owned(),
                // The Worker fills in the memory figures from its own inventory.
                memory_total_bytes: 0,
                memory_free_bytes: 0,
            }],
        })
    }

    fn load(&self, request: LoadRequest) -> Result<LoadedBackend, ModuleError> {
        let policy = match request.isolation.as_str() {
            DEV_ISOLATION => IsolationPolicy::UnsafeDevelopmentHost,
            REQUIRED_ISOLATION => IsolationPolicy::Required,
            other => {
                return Err(ModuleError::new(
                    error_kind::INVALID_REQUEST,
                    format!(
                        "isolation `{other}` is not known: use `{REQUIRED_ISOLATION}` for production or `{DEV_ISOLATION}` on a machine you control"
                    ),
                ));
            }
        };
        if request.device_id != "cpu" {
            return Err(ModuleError::new(
                error_kind::INVALID_REQUEST,
                format!("device `{}` is not a CPU device", request.device_id),
            ));
        }
        if request.gpu_layers != 0 {
            return Err(ModuleError::new(
                error_kind::INVALID_REQUEST,
                "the CPU backend runs with zero GPU layers",
            ));
        }
        let mut config = ServerConfig::new(
            PathBuf::from(&request.engine_binary),
            PathBuf::from(&request.model_path),
            request.context_size,
            request.threads,
        );
        config.gpu_backend = GpuBackend::Cpu;
        config.gpu_layers = GpuOffloadPolicy::Fixed(0);
        config.parallel_slots = request.parallel_slots;
        config.startup_timeout = Duration::from_millis(request.startup_timeout_ms.max(1_000));
        let server = runtime()?
            .block_on(LlamaServer::start(&config, policy))
            .map_err(engine_error)?;
        let context_size = server.effective_context_size();
        let gpu_layers = server.gpu_layers();
        Ok(LoadedBackend {
            instance: Box::new(CpuInstance { server }),
            context_size,
            gpu_layers,
        })
    }
}

/// One model server.
struct CpuInstance {
    server: LlamaServer,
}

impl LoadedInstance for CpuInstance {
    fn render(&self, turns: &[ChatTurn]) -> Result<String, ModuleError> {
        let messages: Vec<ChatMessage> = turns
            .iter()
            .map(|turn| ChatMessage {
                role: turn.role.clone(),
                content: turn.content.clone(),
            })
            .collect();
        runtime()?
            .block_on(self.server.apply_template(&messages))
            .map_err(engine_error)
    }

    fn generate(
        &self,
        request: &GenerateRequest,
        on_piece: &mut dyn FnMut(&str) -> bool,
    ) -> Result<GenerateOutcome, ModuleError> {
        let completion = CompletionRequest {
            prompt: request.prompt.clone(),
            max_new_tokens: request.max_new_tokens,
            temperature: request.temperature,
            top_p: request.top_p,
            stop: request.stop.clone(),
            seed: request.seed,
        };
        runtime()?.block_on(async {
            let mut chunks = self
                .server
                .complete_stream(&completion)
                .await
                .map_err(engine_error)?;
            while let Some(item) = chunks.recv().await {
                let chunk = item.map_err(engine_error)?;
                if !chunk.delta.is_empty() && !on_piece(&chunk.delta) {
                    // Dropping the receiver ends the engine's stream, which stops the generation.
                    return Ok(GenerateOutcome {
                        prompt_tokens: 0,
                        completion_tokens: 0,
                        stop_type: "cancelled".to_owned(),
                    });
                }
                if chunk.stop {
                    let (Some(prompt_tokens), Some(completion_tokens)) =
                        (chunk.prompt_tokens, chunk.completion_tokens)
                    else {
                        return Err(ModuleError::new(
                            error_kind::UNAVAILABLE,
                            "the engine ended the stream without token counts",
                        ));
                    };
                    return Ok(GenerateOutcome {
                        prompt_tokens,
                        completion_tokens,
                        stop_type: chunk.stop_type.unwrap_or_default(),
                    });
                }
            }
            Err(ModuleError::new(
                error_kind::UNAVAILABLE,
                "the engine ended the stream without a final chunk",
            ))
        })
    }
}

// The exports the Worker looks up by name. Only the backend type above is specific to this library.
hivemind_llm_backend_abi::export_llm_backend!(LlamaCppCpuBackend);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_module_names_the_catalog_backend_and_the_pinned_engine() {
        let description = LlamaCppCpuBackend.describe();
        assert_eq!(description.backend_id, BACKEND_ID);
        assert_eq!(description.engine_version, ENGINE_VERSION);
        assert_eq!(description.device_classes, vec!["cpu".to_owned()]);
    }

    #[test]
    fn the_probe_offers_one_cpu_device() {
        let report = LlamaCppCpuBackend.probe().expect("probe");
        assert_eq!(report.devices.len(), 1);
        assert_eq!(report.devices[0].device_class, "cpu");
    }

    #[test]
    fn an_unknown_isolation_is_refused_before_any_process_starts() {
        let request = LoadRequest {
            model_path: "/models/none.gguf".to_owned(),
            engine_binary: "/runtime/llama-server".to_owned(),
            device_id: "cpu".to_owned(),
            context_size: 512,
            parallel_slots: 1,
            threads: 1,
            gpu_layers: 0,
            isolation: "none".to_owned(),
            startup_timeout_ms: 1_000,
        };
        match LlamaCppCpuBackend.load(request) {
            Err(error) => {
                assert_eq!(error.kind, error_kind::INVALID_REQUEST);
                assert!(error.message.contains("required"), "{}", error.message);
            }
            Ok(_) => panic!("an unknown isolation must be refused"),
        }
    }

    #[test]
    fn a_required_load_with_no_engine_behind_the_sandbox_is_unavailable() {
        // The engine path has no bridge beside it, so the sandbox cannot start. Nothing runs.
        let request = LoadRequest {
            model_path: "/models/none.gguf".to_owned(),
            engine_binary: "/runtime/llama-server".to_owned(),
            device_id: "cpu".to_owned(),
            context_size: 512,
            parallel_slots: 1,
            threads: 1,
            gpu_layers: 0,
            isolation: REQUIRED_ISOLATION.to_owned(),
            startup_timeout_ms: 1_000,
        };
        match LlamaCppCpuBackend.load(request) {
            Err(error) => assert_eq!(error.kind, error_kind::UNAVAILABLE, "{}", error.message),
            Ok(_) => panic!("there is no engine or bridge at this path"),
        }
    }

    #[test]
    fn a_load_onto_a_gpu_is_refused_by_this_module() {
        let request = LoadRequest {
            model_path: "/models/none.gguf".to_owned(),
            engine_binary: "/runtime/llama-server".to_owned(),
            device_id: "gpu0".to_owned(),
            context_size: 512,
            parallel_slots: 1,
            threads: 1,
            gpu_layers: 0,
            isolation: DEV_ISOLATION.to_owned(),
            startup_timeout_ms: 1_000,
        };
        assert!(LlamaCppCpuBackend.load(request).is_err());
    }

    #[test]
    fn engine_failures_keep_their_kind() {
        assert_eq!(
            engine_error(RuntimeError::InsufficientMemory("x".to_owned())).kind,
            error_kind::INSUFFICIENT_MEMORY
        );
        assert_eq!(
            engine_error(RuntimeError::PromptTruncated).kind,
            error_kind::INVALID_REQUEST
        );
        assert_eq!(
            engine_error(RuntimeError::Startup("no".to_owned())).kind,
            error_kind::UNAVAILABLE
        );
    }
}
