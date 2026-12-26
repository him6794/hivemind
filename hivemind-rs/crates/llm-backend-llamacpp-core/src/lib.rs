//! The llama.cpp module logic, shared by the CPU and the Vulkan module libraries.
//!
//! Each module library is a shared object (`.dll` or `.so`) placed in its backend package next to the pinned
//! llama.cpp engine. The Worker loads it only after the package matches the signed catalog. The module runs the
//! engine as one loopback server per loaded model (see `hivemind_llm_runtime::LlamaServer`), so the engine's
//! memory and crashes stay in its own process.
//!
//! `LlamaCppBackend<false>` is the CPU module and `LlamaCppBackend<true>` is the Vulkan module. They differ in
//! the backend id, the device they serve, and how the engine is told to offload layers.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use hivemind_llm_backend_abi::{
    error_kind, BackendDescription, ChatTurn, DeviceInfo, DeviceReport, GenerateOutcome,
    GenerateRequest, LlmBackend, LoadRequest, LoadedBackend, LoadedInstance, ModuleError,
    ScoreRequest, ScoredAnswer, ScoredToken, TokenLogprob,
};
use hivemind_llm_runtime::{
    ChatMessage, CompletionRequest, GpuBackend, GpuOffloadPolicy, HardwareMemoryBudget,
    IsolationPolicy, LlamaServer, RuntimeError, ServerConfig,
};

/// The backend id the signed catalog names the CPU module by.
pub const CPU_BACKEND_ID: &str = "llamacpp-cpu";
/// The backend id the signed catalog names the Vulkan module by.
pub const VULKAN_BACKEND_ID: &str = "llamacpp-vulkan";
/// Kept for existing callers: the CPU module's backend id.
pub const BACKEND_ID: &str = CPU_BACKEND_ID;
/// The pinned llama.cpp release both modules were built and tested against.
pub const ENGINE_VERSION: &str = "b12110";
/// Isolation for development and tests: the engine runs directly on the host.
pub const DEV_ISOLATION: &str = "unsafe-dev-host";
/// Isolation for production: the engine runs in the platform sandbox (a Windows AppContainer).
pub const REQUIRED_ISOLATION: &str = "required";
/// The one device the Vulkan module reports.
pub const VULKAN_DEVICE_ID: &str = "gpu0";
/// The device class the Vulkan module serves. Vulkan is vendor-neutral, but the catalog lists only the vendor
/// classes a build has been verified on; this build is verified on Intel integrated graphics.
pub const VULKAN_DEVICE_CLASS: &str = "intel_gpu";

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

/// The module's entry point. `VULKAN` selects the CPU (`false`) or the Vulkan (`true`) module.
#[derive(Default)]
pub struct LlamaCppBackend<const VULKAN: bool>;

/// The CPU module's entry point.
pub type LlamaCppCpuBackend = LlamaCppBackend<false>;
/// The Vulkan module's entry point.
pub type LlamaCppVulkanBackend = LlamaCppBackend<true>;

impl<const VULKAN: bool> LlamaCppBackend<VULKAN> {
    fn backend_id() -> &'static str {
        if VULKAN {
            VULKAN_BACKEND_ID
        } else {
            CPU_BACKEND_ID
        }
    }

    fn device_id() -> &'static str {
        if VULKAN {
            VULKAN_DEVICE_ID
        } else {
            "cpu"
        }
    }

    fn device_class() -> &'static str {
        if VULKAN {
            VULKAN_DEVICE_CLASS
        } else {
            "cpu"
        }
    }
}

impl<const VULKAN: bool> LlmBackend for LlamaCppBackend<VULKAN> {
    fn describe(&self) -> BackendDescription {
        BackendDescription {
            backend_id: Self::backend_id().to_owned(),
            engine: "llama.cpp".to_owned(),
            engine_version: ENGINE_VERSION.to_owned(),
            device_classes: vec![Self::device_class().to_owned()],
        }
    }

    fn probe(&self) -> Result<DeviceReport, ModuleError> {
        let device = if VULKAN {
            DeviceInfo {
                id: VULKAN_DEVICE_ID.to_owned(),
                device_class: VULKAN_DEVICE_CLASS.to_owned(),
                name: "Vulkan GPU".to_owned(),
                // The Worker fills in the memory figures from its own inventory.
                memory_total_bytes: 0,
                memory_free_bytes: 0,
            }
        } else {
            DeviceInfo {
                id: "cpu".to_owned(),
                device_class: "cpu".to_owned(),
                name: "host CPU".to_owned(),
                // The Worker fills in the memory figures from its own inventory.
                memory_total_bytes: 0,
                memory_free_bytes: 0,
            }
        };
        Ok(DeviceReport {
            devices: vec![device],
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
        if request.device_id != Self::device_id() {
            return Err(ModuleError::new(
                error_kind::INVALID_REQUEST,
                format!(
                    "device `{}` is not this module's device `{}`",
                    request.device_id,
                    Self::device_id()
                ),
            ));
        }
        let mut config = ServerConfig::new(
            PathBuf::from(&request.engine_binary),
            PathBuf::from(&request.model_path),
            request.context_size,
            request.threads,
        );
        if VULKAN {
            // The host planned this model against a memory budget. The engine offloads the layers that
            // budget holds, and nothing is offloaded when it holds none.
            let budget = request.memory_budget.ok_or_else(|| {
                ModuleError::new(
                    error_kind::INVALID_REQUEST,
                    "the Vulkan module needs the host's memory budget to size its offload",
                )
            })?;
            if budget.available_vram_bytes == 0 {
                return Err(ModuleError::new(
                    error_kind::INSUFFICIENT_MEMORY,
                    "no accelerator memory is free for this model",
                ));
            }
            let model_bytes = std::fs::metadata(&request.model_path)
                .map_err(|error| {
                    ModuleError::new(
                        error_kind::INVALID_REQUEST,
                        format!("the model file cannot be read: {error}"),
                    )
                })?
                .len();
            config.gpu_backend = GpuBackend::Vulkan;
            config.gpu_layers = GpuOffloadPolicy::Auto;
            config.memory_budget = Some(HardwareMemoryBudget {
                available_ram_bytes: budget.available_ram_bytes,
                available_vram_bytes: budget.available_vram_bytes,
                backend: GpuBackend::Vulkan,
            });
            config.model_bytes = Some(model_bytes);
        } else {
            if request.gpu_layers != 0 {
                return Err(ModuleError::new(
                    error_kind::INVALID_REQUEST,
                    "the CPU backend runs with zero GPU layers",
                ));
            }
            config.gpu_backend = GpuBackend::Cpu;
            config.gpu_layers = GpuOffloadPolicy::Fixed(0);
        }
        config.parallel_slots = request.parallel_slots;
        config.startup_timeout = Duration::from_millis(request.startup_timeout_ms.max(1_000));
        let server = runtime()?
            .block_on(LlamaServer::start(&config, policy))
            .map_err(engine_error)?;
        let context_size = server.effective_context_size();
        let gpu_layers = server.gpu_layers();
        Ok(LoadedBackend {
            instance: Box::new(LlamaInstance { server }),
            context_size,
            gpu_layers,
        })
    }
}

/// One model server.
struct LlamaInstance {
    server: LlamaServer,
}

impl LoadedInstance for LlamaInstance {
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

    fn score(&self, request: &ScoreRequest) -> Result<ScoredAnswer, ModuleError> {
        let scored = runtime()?
            .block_on(self.server.score(
                &request.prompt,
                &request.answer,
                request.max_tokens as usize,
                request.offset as usize,
            ))
            .map_err(engine_error)?;
        Ok(ScoredAnswer {
            answer_tokens: scored.answer_tokens as u64,
            tokens: scored
                .steps
                .into_iter()
                .map(|step| ScoredToken {
                    token: step.token,
                    top: step
                        .top
                        .into_iter()
                        .map(|(token, logprob)| TokenLogprob { token, logprob })
                        .collect(),
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu_request(device: &str, isolation: &str) -> LoadRequest {
        LoadRequest {
            model_path: "/models/none.gguf".to_owned(),
            engine_binary: "/runtime/llama-server".to_owned(),
            device_id: device.to_owned(),
            context_size: 512,
            parallel_slots: 1,
            threads: 1,
            gpu_layers: 0,
            isolation: isolation.to_owned(),
            startup_timeout_ms: 1_000,
            memory_budget: None,
        }
    }

    fn vulkan_request(memory_budget: Option<ModuleMemoryBudgetFixture>) -> LoadRequest {
        LoadRequest {
            device_id: VULKAN_DEVICE_ID.to_owned(),
            memory_budget: memory_budget.map(|budget| {
                hivemind_llm_backend_abi::ModuleMemoryBudget {
                    available_ram_bytes: budget.ram,
                    available_vram_bytes: budget.vram,
                }
            }),
            ..cpu_request("cpu", DEV_ISOLATION)
        }
    }

    #[derive(Clone, Copy)]
    struct ModuleMemoryBudgetFixture {
        ram: u64,
        vram: u64,
    }

    #[test]
    fn the_cpu_module_names_its_catalog_backend_and_the_pinned_engine() {
        let description = LlamaCppCpuBackend::default().describe();
        assert_eq!(description.backend_id, CPU_BACKEND_ID);
        assert_eq!(description.engine_version, ENGINE_VERSION);
        assert_eq!(description.device_classes, vec!["cpu".to_owned()]);
    }

    #[test]
    fn the_vulkan_module_names_its_catalog_backend_and_the_intel_gpu_class() {
        let description = LlamaCppVulkanBackend::default().describe();
        assert_eq!(description.backend_id, VULKAN_BACKEND_ID);
        assert_eq!(description.engine_version, ENGINE_VERSION);
        assert_eq!(
            description.device_classes,
            vec![VULKAN_DEVICE_CLASS.to_owned()]
        );
    }

    #[test]
    fn the_probes_offer_one_device_each() {
        let cpu = LlamaCppCpuBackend::default().probe().expect("probe");
        assert_eq!(cpu.devices.len(), 1);
        assert_eq!(cpu.devices[0].device_class, "cpu");

        let gpu = LlamaCppVulkanBackend::default().probe().expect("probe");
        assert_eq!(gpu.devices.len(), 1);
        assert_eq!(gpu.devices[0].id, VULKAN_DEVICE_ID);
        assert_eq!(gpu.devices[0].device_class, VULKAN_DEVICE_CLASS);
    }

    #[test]
    fn an_unknown_isolation_is_refused_before_any_process_starts() {
        let request = cpu_request("cpu", "none");
        match LlamaCppCpuBackend::default().load(request) {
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
        let request = cpu_request("cpu", REQUIRED_ISOLATION);
        match LlamaCppCpuBackend::default().load(request) {
            Err(error) => assert_eq!(error.kind, error_kind::UNAVAILABLE, "{}", error.message),
            Ok(_) => panic!("there is no engine or bridge at this path"),
        }
    }

    #[test]
    fn a_cpu_module_refuses_a_gpu_device() {
        let request = cpu_request("gpu0", DEV_ISOLATION);
        assert!(LlamaCppCpuBackend::default().load(request).is_err());
    }

    #[test]
    fn the_vulkan_module_refuses_the_cpu_device_and_an_unknown_gpu() {
        let budget = Some(ModuleMemoryBudgetFixture {
            ram: 1 << 30,
            vram: 1 << 30,
        });
        let mut request = vulkan_request(budget);
        request.device_id = "cpu".to_owned();
        assert!(LlamaCppVulkanBackend::default().load(request).is_err());

        let mut request = vulkan_request(budget);
        request.device_id = "gpu7".to_owned();
        assert!(LlamaCppVulkanBackend::default().load(request).is_err());
    }

    #[test]
    fn the_vulkan_module_refuses_to_load_without_the_hosts_memory_budget() {
        match LlamaCppVulkanBackend::default().load(vulkan_request(None)) {
            Err(error) => assert_eq!(error.kind, error_kind::INVALID_REQUEST, "{}", error.message),
            Ok(_) => panic!("a GPU load without a budget must be refused"),
        }
    }

    #[test]
    fn the_vulkan_module_refuses_when_no_accelerator_memory_is_free() {
        let budget = Some(ModuleMemoryBudgetFixture {
            ram: 1 << 30,
            vram: 0,
        });
        match LlamaCppVulkanBackend::default().load(vulkan_request(budget)) {
            Err(error) => {
                assert_eq!(
                    error.kind,
                    error_kind::INSUFFICIENT_MEMORY,
                    "{}",
                    error.message
                )
            }
            Ok(_) => panic!("no free accelerator memory must be refused"),
        }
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
