//! The programs a pipeline node can run: every runtime a task can be submitted with.
//!
//! A JSON runtime (`hcode`, `production_sandboxed_dsl`, `wasm-wasi-v1`) takes the dependency outputs inside its JSON
//! input. A manifest runtime takes a request manifest as a template: the runner gives each task its
//! own identifiers, adds the dependency outputs and computes the request digest again.

use general_compute_runtime::managed_gpu::{ManagedGpuRequest, MANAGED_GPU_RUNTIME_VERSION};
use general_compute_runtime::{
    sha256_digest, ArtifactChunk, ArtifactManifest, ArtifactRole, GeneralComputeRequest,
};
use hivemind_proto::JobNode;
use serde_json::{Map, Value};

pub const HCODE: &str = "hcode";
pub const DSL: &str = "production_sandboxed_dsl";
pub const WASM: &str = hivemind_wasm_runtime::RUNTIME;
pub const GENERAL_COMPUTE: &str = general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION;
/// The input artifact that carries the dependency outputs into a general-compute program.
pub const DEPS_ARTIFACT_ID: &str = "deps";

pub fn runtime_of(node: &JobNode) -> &str {
    match node.runtime.trim() {
        "" => HCODE,
        runtime => runtime,
    }
}

/// Whether the runtime can read the tensors its dependencies saved.
pub fn takes_files(runtime: &str) -> bool {
    matches!(runtime, HCODE | GENERAL_COMPUTE)
}

pub fn takes_json_input(runtime: &str) -> bool {
    matches!(runtime, HCODE | DSL | WASM)
}

/// The manifest template of a node, empty for a JSON runtime.
pub fn template_of(node: &JobNode) -> &[u8] {
    match runtime_of(node) {
        GENERAL_COMPUTE => &node.general_compute_manifest_json,
        MANAGED_GPU_RUNTIME_VERSION => &node.managed_gpu_manifest_json,
        _ => &[],
    }
}

/// Checks one node. The error completes the sentence "node <id> ...".
pub fn validate_node(node: &JobNode) -> Result<(), String> {
    let runtime = runtime_of(node);
    if node.max_cpt <= 0 {
        return Err("needs a positive max_cpt".into());
    }
    if runtime != DSL
        && (!node.managed_dsl_backend_id.is_empty()
            || !node.managed_dsl_semantics_manifest_sha256.is_empty())
    {
        return Err(format!("may name a DSL identity only with runtime {DSL}"));
    }
    if runtime != GENERAL_COMPUTE && !node.general_compute_manifest_json.is_empty() {
        return Err(format!(
            "may carry a general-compute manifest only with runtime {GENERAL_COMPUTE}"
        ));
    }
    if runtime != MANAGED_GPU_RUNTIME_VERSION && !node.managed_gpu_manifest_json.is_empty() {
        return Err(format!(
            "may carry a GPU manifest only with runtime {MANAGED_GPU_RUNTIME_VERSION}"
        ));
    }
    match runtime {
        HCODE | DSL | WASM => {
            if runtime == WASM {
                hivemind_wasm_runtime::decode_module(&node.source)
                    .map_err(|error| format!("cannot run: {error}"))?;
            } else if node.source.trim().is_empty()
                || node.source.len() > hivemind_proto::MANAGED_TASK_SOURCE_MAX_BYTES
            {
                return Err("needs a program within the size limit".into());
            }
            if !node.input.is_empty()
                && (node.input.len() > hivemind_proto::MANAGED_JSON_INPUT_MAX_BYTES
                    || serde_json::from_str::<Value>(&node.input).is_err())
            {
                return Err("has an input that is not JSON within the size limit".into());
            }
            if runtime == DSL {
                if node.managed_dsl_backend_id.trim().is_empty() {
                    return Err("needs managed_dsl_backend_id".into());
                }
                if node.managed_dsl_semantics_manifest_sha256
                    != general_compute_runtime::MANAGED_DSL_SEMANTICS_MANIFEST_SHA256
                {
                    return Err("needs the canonical DSL semantics digest".into());
                }
                if node.max_cpt > hivemind_proto::MANAGED_BUDGET_MAX_USAGE_UNITS {
                    return Err("has a max_cpt above the usage-unit limit".into());
                }
            }
            Ok(())
        }
        GENERAL_COMPUTE | MANAGED_GPU_RUNTIME_VERSION => {
            if !node.source.is_empty() || !node.input.is_empty() {
                return Err("takes its program and input from its manifest only".into());
            }
            // Render once as the runner will, so a bad template is refused at creation.
            let deps = (!node.depends_on.is_empty()).then(Map::new);
            render(runtime, template_of(node), "check", deps.as_ref(), &[])?;
            if runtime == MANAGED_GPU_RUNTIME_VERSION {
                let request: ManagedGpuRequest = serde_json::from_slice(template_of(node))
                    .map_err(|_| "has an invalid GPU manifest".to_string())?;
                if u64::try_from(node.max_cpt).ok() != Some(request.reservation_cpt) {
                    return Err("needs max_cpt equal to the manifest's reservation_cpt".into());
                }
            }
            Ok(())
        }
        _ => Err(format!("has an unsupported runtime {runtime}")),
    }
}

/// The manifest submitted for one task. The same arguments always give the same bytes.
pub fn render(
    runtime: &str,
    template: &[u8],
    task_id: &str,
    deps: Option<&Map<String, Value>>,
    files: &[ArtifactManifest],
) -> Result<Vec<u8>, String> {
    match runtime {
        GENERAL_COMPUTE => render_general_compute(template, task_id, deps, files),
        MANAGED_GPU_RUNTIME_VERSION => render_managed_gpu(template, task_id, deps),
        _ => Err(format!("runtime {runtime} has no manifest")),
    }
}

fn render_general_compute(
    template: &[u8],
    task_id: &str,
    deps: Option<&Map<String, Value>>,
    files: &[ArtifactManifest],
) -> Result<Vec<u8>, String> {
    let limit = hivemind_proto::GENERAL_COMPUTE_MANIFEST_MAX_BYTES;
    if template.is_empty() || template.len() > limit {
        return Err("needs a general-compute manifest within the size limit".into());
    }
    let mut request: GeneralComputeRequest = serde_json::from_slice(template)
        .map_err(|_| "has an invalid general-compute manifest".to_string())?;
    request.execution_id = task_id.into();
    request.attempt_id = format!("{task_id}-a1");
    request.idempotency_key = task_id.into();
    if let Some(deps) = deps {
        if request.source_artifact.artifact_id == DEPS_ARTIFACT_ID
            || request
                .input_artifacts
                .iter()
                .any(|artifact| artifact.artifact_id == DEPS_ARTIFACT_ID)
        {
            return Err(format!(
                "has dependencies, so the artifact id {DEPS_ARTIFACT_ID} is reserved"
            ));
        }
        let bytes = Value::Object(deps.clone()).to_string().into_bytes();
        let sha256 = sha256_digest(&bytes);
        let size_bytes = bytes.len() as u64;
        request.input_artifacts.push(ArtifactManifest {
            artifact_id: DEPS_ARTIFACT_ID.into(),
            role: ArtifactRole::Input,
            size_bytes,
            mime_type: "application/json".into(),
            sha256: sha256.clone(),
            chunks: vec![ArtifactChunk {
                offset: 0,
                size_bytes,
                sha256,
            }],
            inline_bytes: Some(bytes),
        });
    }
    request.input_artifacts.extend(files.iter().cloned());
    request.request_digest = request.canonical_request_digest();
    request
        .validate()
        .map_err(|_| "has an invalid general-compute manifest".to_string())?;
    let rendered = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    if rendered.len() > limit {
        return Err("has a manifest that is too large with the dependency outputs".into());
    }
    Ok(rendered)
}

fn render_managed_gpu(
    template: &[u8],
    task_id: &str,
    deps: Option<&Map<String, Value>>,
) -> Result<Vec<u8>, String> {
    let limit = hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES;
    if template.is_empty() || template.len() > limit {
        return Err("needs a GPU manifest within the size limit".into());
    }
    let mut request: ManagedGpuRequest =
        serde_json::from_slice(template).map_err(|_| "has an invalid GPU manifest".to_string())?;
    request.execution_id = task_id.into();
    request.attempt_id = format!("{task_id}-a1");
    request.idempotency_key = task_id.into();
    if let Some(deps) = deps {
        let own = serde_json::from_str::<Value>(&request.input_json)
            .map_err(|_| "has a GPU manifest whose input_json is not JSON".to_string())?;
        request.input_json = serde_json::json!({ "input": own, "deps": deps }).to_string();
    }
    request.request_digest = request.canonical_request_digest();
    request
        .validate()
        .map_err(|_| "has an invalid GPU manifest".to_string())?;
    let rendered = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    if rendered.len() > limit {
        return Err("has a manifest that is too large with the dependency outputs".into());
    }
    Ok(rendered)
}
