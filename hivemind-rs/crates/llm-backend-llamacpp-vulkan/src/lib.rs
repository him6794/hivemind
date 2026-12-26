//! The llama.cpp Vulkan module library. The logic is in `hivemind-llm-backend-llamacpp-core`; this crate exports
//! the Vulkan backend type as the shared object a verified `llamacpp-vulkan` backend package names.

pub use hivemind_llm_backend_llamacpp_core::*;

// The export macro calls the trait methods by name, so the trait must be in scope here.
use hivemind_llm_backend_abi::LlmBackend as _;

hivemind_llm_backend_abi::export_llm_backend!(LlamaCppVulkanBackend);
