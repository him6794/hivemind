//! Runs catalog-pinned llama.cpp packages and GGUF models on one host.
//!
//! The crate checks the runtime package against its manifest, checks the model
//! file against its catalog digest, computes a safe GPU offload (`-ngl`) and
//! context/KV-cache plan from host RAM/VRAM, starts a loopback-only server with
//! a permission-restricted per-process key file (`--api-key-file`), and returns
//! either unary or streamed token chunks and billing counts. Production
//! providers must run under `IsolationPolicy::Required` / `RequiredOci`. On Windows,
//! `Required` runs the server in an AppContainer with no network capability, grants
//! only the files it needs, and applies a job object and process mitigations (see
//! `sandbox_windows`). On Linux, `RequiredOci` runs a rootless OCI container with a
//! read-only rootfs, deny-all network, cgroups, and seccomp. Other hosts fail closed.

pub mod gguf;
pub mod isolation;
pub mod layers;
pub mod manifest;
pub mod memory;
pub mod mux;
#[cfg(windows)]
pub mod sandbox_windows;
pub mod server;

pub use gguf::{file_type_label, read_summary, GgufError, GgufSummary};
pub use isolation::{
    build_oci_spec, build_pipe_oci_spec, ExecutionBackend, IsolationPolicy, OciSandboxConfig,
    SandboxMounts, CONTAINER_API_KEY_FILE, CONTAINER_MODEL_FILE, CONTAINER_RUNTIME_DIR,
    DEFAULT_SANDBOX_CPU_PERIOD_US, DEFAULT_SANDBOX_MEMORY_LIMIT_BYTES, DEFAULT_SANDBOX_PIDS_LIMIT,
};
pub use layers::{LayerEngine, LayerEngineConfig};
pub use manifest::{
    generate as generate_manifest, parse_pinned, sha256_file, FileDigest, ManifestError,
    RuntimeManifest,
};
pub use memory::{plan_context, usable_for_model, working_bytes, ContextPlan};
pub use server::{
    build_server_args, compute_safe_offload_plan, parse_sse_data_line, ApiKeyFile, ChatMessage,
    CompletionRequest, CompletionResponse, GpuBackend, GpuOffloadPolicy, HardwareMemoryBudget,
    LlamaServer, OffloadPlan, RuntimeError, ServerConfig, StreamChunk, MAX_CHAT_MESSAGES,
    MAX_NEW_TOKENS, MAX_PARALLEL_SLOTS, MAX_PROMPT_BYTES, MAX_STOP_SEQUENCES,
    MAX_STOP_SEQUENCE_BYTES, MIN_SAFE_CONTEXT,
};
