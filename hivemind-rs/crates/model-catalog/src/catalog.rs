//! Catalog schema, validation, and signature handling.
//!
//! Schema v2 names two things a Worker needs: the models it may host, and the backend
//! packages that can run them on its hardware. A backend package is a zip that carries
//! one backend module library (loaded at run time) and the engine files it needs. Both are
//! pinned by SHA-256 and by a BitTorrent infohash, so the Worker fetches them from peers and
//! trusts them only after the signed catalog's digests check out.

use std::collections::HashSet;

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::artifact::ArtifactFormat;
use crate::device::DeviceClass;
use crate::license::is_allowed_license;

/// Schema identifier every catalog must carry.
pub const CATALOG_SCHEMA: &str = "hivemind-model-catalog/v2";
/// Largest catalog accepted. The size is checked before the signature is verified.
pub const MAX_CATALOG_BYTES: usize = 1 << 20;
/// Largest number of models in one catalog.
pub const MAX_MODELS: usize = 64;
/// Largest number of backend packages in one catalog.
pub const MAX_BACKENDS: usize = 16;
/// Largest GGUF file a catalog entry may describe.
pub const MAX_MODEL_FILE_BYTES: u64 = 16 << 30;
/// Largest backend package (zip) a catalog entry may describe.
pub const MAX_PACKAGE_BYTES: u64 = 4 << 30;
/// Largest context window a catalog entry may declare.
pub const MAX_CONTEXT_LENGTH: u32 = 131_072;
/// Smallest BitTorrent piece length. Piece lengths must be a multiple of it.
pub const MIN_PIECE_LENGTH: u32 = 16 << 10;
/// Largest BitTorrent piece length.
pub const MAX_PIECE_LENGTH: u32 = 16 << 20;
/// The backend module ABI version this build loads. A module built for another version is
/// refused before it is loaded.
pub const BACKEND_ABI_VERSION: u32 = 1;
/// Platforms a backend package can target.
pub const SUPPORTED_PLATFORMS: &[&str] = &["win-x64", "linux-x64"];
/// Largest price per million tokens, in whole CPT.
const MAX_PRICE_CPT_PER_MILLION: i64 = 1_000_000_000_000;
/// Largest amount of host memory a catalog may state for one backend, in bytes.
const MAX_HOST_MEMORY_BYTES: u64 = 1 << 40;

/// Reasons a catalog or key is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("catalog is {0} bytes, which is over the size limit")]
    TooLarge(usize),
    #[error("signature is missing, malformed, or does not verify under the pinned key")]
    BadSignature,
    #[error("catalog does not parse against the schema: {0}")]
    Parse(String),
    #[error("invalid field `{field}`: {reason}")]
    Invalid { field: &'static str, reason: String },
    #[error("model `{0}` is not in the catalog")]
    UnknownModel(String),
    #[error("backend `{0}` is not in the catalog")]
    UnknownBackend(String),
    #[error("key must be 32 bytes encoded as 64 hex characters")]
    MalformedKey,
}

/// A signed list of models and backend packages. The signature covers the exact catalog bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub schema: String,
    pub generation: u64,
    pub issued_at: String,
    pub backends: Vec<BackendEntry>,
    pub models: Vec<ModelEntry>,
}

/// One backend package: a module library and the engine files it runs with, for one platform and
/// the device classes it serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendEntry {
    pub backend_id: String,
    pub display_name: String,
    pub platform: String,
    pub accelerators: Vec<DeviceClass>,
    /// Higher is preferred when a Worker matches several backends. Ties keep catalog order.
    pub priority: u32,
    pub requires: BackendRequirements,
    pub module: ModulePin,
    pub package: PackagePin,
}

/// What a Worker must have before a backend is offered to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendRequirements {
    /// Host RAM the backend needs before it can start, in bytes.
    pub min_ram_bytes: u64,
    /// Memory on the accelerator (VRAM or NPU memory) the backend needs, in bytes. Zero for CPU.
    pub min_accelerator_bytes: u64,
}

/// The backend module library inside the package, and the engine executable the module runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModulePin {
    pub abi_version: u32,
    pub engine: String,
    pub engine_version: String,
    /// File name of the module library inside the package (`.dll` on win-x64, `.so` on linux-x64).
    pub library_file: String,
    /// File name of the engine executable inside the package, such as `llama-server.exe`.
    pub engine_file: String,
}

/// The backend package archive. `manifest_sha256` pins the file listing inside the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackagePin {
    pub file_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub manifest_sha256: String,
    pub swarm: SwarmPin,
}

/// One model the network may serve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    pub model_id: String,
    /// The model this file is a size of, such as `smollm2-360m-instruct`. The sizes of one family are alternatives:
    /// a Worker hosts one of them, so a family has at most one entry for each quantization.
    pub family: String,
    pub display_name: String,
    pub artifact_format: ArtifactFormat,
    /// The GGUF quantization label, such as `Q4_K_M` or `Q8_0`. It is shown to users and checked
    /// against the file's own header before the file is hosted.
    pub quantization: String,
    pub context_length: u32,
    /// Memory the model needs on the host, in bytes: the weights plus working memory. Admission uses this value.
    pub ram_bytes: u64,
    pub gguf: GgufPin,
    pub swarm: SwarmPin,
    pub license: LicensePin,
    pub prices: PricePin,
}

/// Identity of the GGUF file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GgufPin {
    pub file_name: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// Identity of the private swarm metainfo for one artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmPin {
    /// SHA-256 of the metainfo file bytes.
    pub metainfo_sha256: String,
    /// BitTorrent v1 infohash, 40 hex characters.
    pub infohash: String,
    pub piece_length: u32,
}

/// The license that admits the model, with the text that was checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LicensePin {
    pub spdx: String,
    pub text_sha256: String,
    pub text_source: String,
    pub model_card: String,
}

/// Prices in whole CPT per million tokens, one rate for prompt tokens and one for
/// completion tokens. Quota is bought in blocks of one million tokens of each kind
/// at these rates. See `price.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PricePin {
    pub input_cpt_per_million_tokens: i64,
    pub output_cpt_per_million_tokens: i64,
}

impl Catalog {
    /// Verifies the signature over the exact bytes, then parses and validates the catalog.
    /// Nothing in the bytes is trusted before the signature checks out.
    pub fn verify_and_parse(
        bytes: &[u8],
        signature_hex: &str,
        key: &VerifyingKey,
    ) -> Result<Self, CatalogError> {
        if bytes.len() > MAX_CATALOG_BYTES {
            return Err(CatalogError::TooLarge(bytes.len()));
        }
        let signature = parse_signature(signature_hex)?;
        key.verify(bytes, &signature)
            .map_err(|_| CatalogError::BadSignature)?;
        let catalog: Catalog =
            serde_json::from_slice(bytes).map_err(|err| CatalogError::Parse(err.to_string()))?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// Checks every field. The bytes must already be verified when this is called from outside.
    pub fn validate(&self) -> Result<(), CatalogError> {
        if self.schema != CATALOG_SCHEMA {
            return Err(invalid("schema", format!("expected `{CATALOG_SCHEMA}`")));
        }
        if self.generation == 0 {
            return Err(invalid("generation", "must be at least 1"));
        }
        check_text("issued_at", &self.issued_at, 64)?;

        if self.backends.is_empty() || self.backends.len() > MAX_BACKENDS {
            return Err(invalid(
                "backends",
                format!("must contain 1 to {MAX_BACKENDS} entries"),
            ));
        }
        let mut backend_ids = HashSet::new();
        let mut infohashes = HashSet::new();
        let mut has_cpu_backend = false;
        for backend in &self.backends {
            backend.validate()?;
            if !backend_ids.insert(backend.backend_id.as_str()) {
                return Err(invalid(
                    "backends[].backend_id",
                    format!("duplicate id `{}`", backend.backend_id),
                ));
            }
            if backend.accelerators.contains(&DeviceClass::Cpu) {
                has_cpu_backend = true;
            }
            if !infohashes.insert(backend.package.swarm.infohash.as_str()) {
                return Err(invalid(
                    "backends[].package.swarm.infohash",
                    "already used by another artifact",
                ));
            }
        }
        if !has_cpu_backend {
            return Err(invalid(
                "backends",
                "at least one backend must run on the cpu, so every Worker has a fallback",
            ));
        }

        if self.models.is_empty() || self.models.len() > MAX_MODELS {
            return Err(invalid(
                "models",
                format!("must contain 1 to {MAX_MODELS} entries"),
            ));
        }
        let mut model_ids = HashSet::new();
        let mut family_sizes = HashSet::new();
        for model in &self.models {
            model.validate()?;
            if !model_ids.insert(model.model_id.as_str()) {
                return Err(invalid(
                    "models[].model_id",
                    format!("duplicate id `{}`", model.model_id),
                ));
            }
            if !family_sizes.insert((model.family.as_str(), model.quantization.as_str())) {
                return Err(invalid(
                    "models[].quantization",
                    format!(
                        "`{}` is listed twice for the family `{}`",
                        model.quantization, model.family
                    ),
                ));
            }
            if !infohashes.insert(model.swarm.infohash.as_str()) {
                return Err(invalid(
                    "models[].swarm.infohash",
                    "already used by another artifact",
                ));
            }
        }
        Ok(())
    }

    /// Returns the entry for `model_id`.
    pub fn model(&self, model_id: &str) -> Result<&ModelEntry, CatalogError> {
        self.models
            .iter()
            .find(|model| model.model_id == model_id)
            .ok_or_else(|| CatalogError::UnknownModel(model_id.to_owned()))
    }

    /// Returns the entry for `backend_id`.
    pub fn backend(&self, backend_id: &str) -> Result<&BackendEntry, CatalogError> {
        self.backends
            .iter()
            .find(|backend| backend.backend_id == backend_id)
            .ok_or_else(|| CatalogError::UnknownBackend(backend_id.to_owned()))
    }

    /// Every infohash the catalog names, models and backend packages alike, as lowercase hex.
    /// The swarm tracker accepts announces only for these.
    #[must_use]
    pub fn swarm_infohashes(&self) -> Vec<String> {
        self.models
            .iter()
            .map(|model| model.swarm.infohash.clone())
            .chain(
                self.backends
                    .iter()
                    .map(|backend| backend.package.swarm.infohash.clone()),
            )
            .collect()
    }
}

impl BackendEntry {
    fn validate(&self) -> Result<(), CatalogError> {
        check_id("backends[].backend_id", &self.backend_id)?;
        check_text("backends[].display_name", &self.display_name, 128)?;
        if !SUPPORTED_PLATFORMS.contains(&self.platform.as_str()) {
            return Err(invalid(
                "backends[].platform",
                format!("must be one of {}", SUPPORTED_PLATFORMS.join(", ")),
            ));
        }
        if self.accelerators.is_empty() || self.accelerators.len() > 8 {
            return Err(invalid(
                "backends[].accelerators",
                "must list 1 to 8 device classes",
            ));
        }
        let distinct: HashSet<DeviceClass> = self.accelerators.iter().copied().collect();
        if distinct.len() != self.accelerators.len() {
            return Err(invalid(
                "backends[].accelerators",
                "must not list a device class twice",
            ));
        }
        if self.priority > 1000 {
            return Err(invalid("backends[].priority", "must be 0 to 1000"));
        }
        if self.requires.min_ram_bytes > MAX_HOST_MEMORY_BYTES
            || self.requires.min_accelerator_bytes > MAX_HOST_MEMORY_BYTES
        {
            return Err(invalid(
                "backends[].requires",
                format!("memory requirements must be at most {MAX_HOST_MEMORY_BYTES} bytes"),
            ));
        }
        self.module.validate(&self.platform)?;
        self.package.validate()
    }
}

impl ModulePin {
    fn validate(&self, platform: &str) -> Result<(), CatalogError> {
        if self.abi_version != BACKEND_ABI_VERSION {
            return Err(invalid(
                "backends[].module.abi_version",
                format!("this build loads ABI version {BACKEND_ABI_VERSION}"),
            ));
        }
        check_text("backends[].module.engine", &self.engine, 64)?;
        check_text("backends[].module.engine_version", &self.engine_version, 64)?;
        check_file_name("backends[].module.library_file", &self.library_file)?;
        let extension = library_extension(platform);
        if !self.library_file.ends_with(extension) {
            return Err(invalid(
                "backends[].module.library_file",
                format!("must end with {extension} on {platform}"),
            ));
        }
        check_file_name("backends[].module.engine_file", &self.engine_file)?;
        if self.engine_file == self.library_file {
            return Err(invalid(
                "backends[].module.engine_file",
                "must differ from the module library",
            ));
        }
        Ok(())
    }
}

impl PackagePin {
    fn validate(&self) -> Result<(), CatalogError> {
        check_file_name("backends[].package.file_name", &self.file_name)?;
        if !self.file_name.ends_with(".zip") {
            return Err(invalid(
                "backends[].package.file_name",
                "must end with .zip",
            ));
        }
        if self.size_bytes == 0 || self.size_bytes > MAX_PACKAGE_BYTES {
            return Err(invalid(
                "backends[].package.size_bytes",
                format!("must be 1 to {MAX_PACKAGE_BYTES}"),
            ));
        }
        check_hex("backends[].package.sha256", &self.sha256, 32)?;
        check_hex(
            "backends[].package.manifest_sha256",
            &self.manifest_sha256,
            32,
        )?;
        self.swarm.validate(
            "backends[].package.swarm.metainfo_sha256",
            "backends[].package.swarm.infohash",
            "backends[].package.swarm.piece_length",
        )
    }
}

impl ModelEntry {
    fn validate(&self) -> Result<(), CatalogError> {
        check_id("models[].model_id", &self.model_id)?;
        check_id("models[].family", &self.family)?;
        check_text("models[].display_name", &self.display_name, 128)?;
        if !self.artifact_format.is_hostable_now() {
            return Err(invalid(
                "models[].artifact_format",
                format!(
                    "`{}` is not hosted by this build yet",
                    self.artifact_format.as_str()
                ),
            ));
        }
        if !is_valid_quantization_label(&self.quantization) {
            return Err(invalid(
                "models[].quantization",
                "use a GGUF quantization label such as Q4_K_M, Q8_0, or F16",
            ));
        }
        if self.context_length == 0 || self.context_length > MAX_CONTEXT_LENGTH {
            return Err(invalid(
                "models[].context_length",
                format!("must be 1 to {MAX_CONTEXT_LENGTH}"),
            ));
        }
        if self.gguf.size_bytes == 0 || self.gguf.size_bytes > MAX_MODEL_FILE_BYTES {
            return Err(invalid(
                "models[].gguf.size_bytes",
                format!("must be 1 to {MAX_MODEL_FILE_BYTES}"),
            ));
        }
        if self.ram_bytes < self.gguf.size_bytes {
            return Err(invalid(
                "models[].ram_bytes",
                "must be at least the GGUF size",
            ));
        }
        check_file_name("models[].gguf.file_name", &self.gguf.file_name)?;
        if !self.gguf.file_name.ends_with(".gguf") {
            return Err(invalid("models[].gguf.file_name", "must end with .gguf"));
        }
        check_hex("models[].gguf.sha256", &self.gguf.sha256, 32)?;
        self.swarm.validate(
            "models[].swarm.metainfo_sha256",
            "models[].swarm.infohash",
            "models[].swarm.piece_length",
        )?;
        if !is_allowed_license(&self.license.spdx) {
            return Err(invalid(
                "models[].license.spdx",
                format!(
                    "`{}` is not on the admitted license list",
                    self.license.spdx
                ),
            ));
        }
        check_hex(
            "models[].license.text_sha256",
            &self.license.text_sha256,
            32,
        )?;
        check_https("models[].license.text_source", &self.license.text_source)?;
        check_https("models[].license.model_card", &self.license.model_card)?;
        check_price(
            "models[].prices.input_cpt_per_million_tokens",
            self.prices.input_cpt_per_million_tokens,
        )?;
        check_price(
            "models[].prices.output_cpt_per_million_tokens",
            self.prices.output_cpt_per_million_tokens,
        )
    }
}

impl SwarmPin {
    fn validate(
        &self,
        metainfo_field: &'static str,
        infohash_field: &'static str,
        piece_field: &'static str,
    ) -> Result<(), CatalogError> {
        check_hex(metainfo_field, &self.metainfo_sha256, 32)?;
        check_hex(infohash_field, &self.infohash, 20)?;
        let piece = self.piece_length;
        if !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&piece)
            || !piece.is_multiple_of(MIN_PIECE_LENGTH)
        {
            return Err(invalid(
                piece_field,
                "must be a multiple of 16 KiB between 16 KiB and 16 MiB",
            ));
        }
        Ok(())
    }
}

/// The module library extension for a platform.
#[must_use]
pub fn library_extension(platform: &str) -> &'static str {
    if platform.starts_with("win") {
        ".dll"
    } else {
        ".so"
    }
}

/// Whether `value` is a GGUF quantization label: `F16`, `F32`, `BF16`, `MXFP4`, or a `Q`, `IQ`, or
/// `TQ` family with its bit count and an optional suffix, such as `Q4_K_M`, `Q8_0`, or `IQ4_XS`.
#[must_use]
pub fn is_valid_quantization_label(value: &str) -> bool {
    if matches!(value, "F16" | "F32" | "BF16" | "MXFP4") {
        return true;
    }
    if value.len() > 16
        || !value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return false;
    }
    let prefix_len = if value.starts_with("IQ") || value.starts_with("TQ") {
        2
    } else if value.starts_with('Q') {
        1
    } else {
        return false;
    };
    let rest = &value[prefix_len..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 2 {
        return false;
    }
    let tail = &rest[digits..];
    tail.is_empty() || tail.starts_with('_')
}

/// Signs catalog bytes. Returns the signature as 128 hex characters.
pub fn sign_catalog(bytes: &[u8], key: &SigningKey) -> String {
    hex::encode(key.sign(bytes).to_bytes())
}

/// Parses a 64-hex-character Ed25519 public key.
pub fn parse_public_key_hex(value: &str) -> Result<VerifyingKey, CatalogError> {
    let bytes = decode_32(value)?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| CatalogError::MalformedKey)
}

/// Parses a 64-hex-character Ed25519 seed. Used by development tooling only.
pub fn parse_secret_key_hex(value: &str) -> Result<SigningKey, CatalogError> {
    Ok(SigningKey::from_bytes(&decode_32(value)?))
}

/// SHA-256 of `bytes`, lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn parse_signature(value: &str) -> Result<Signature, CatalogError> {
    let bytes = hex::decode(value.trim()).map_err(|_| CatalogError::BadSignature)?;
    let array: [u8; 64] = bytes.try_into().map_err(|_| CatalogError::BadSignature)?;
    Ok(Signature::from_bytes(&array))
}

fn decode_32(value: &str) -> Result<[u8; 32], CatalogError> {
    let bytes = hex::decode(value.trim()).map_err(|_| CatalogError::MalformedKey)?;
    bytes.try_into().map_err(|_| CatalogError::MalformedKey)
}

fn invalid(field: &'static str, reason: impl Into<String>) -> CatalogError {
    CatalogError::Invalid {
        field,
        reason: reason.into(),
    }
}

fn check_text(field: &'static str, value: &str, max_len: usize) -> Result<(), CatalogError> {
    if value.is_empty() || value.len() > max_len || value.chars().any(char::is_control) {
        return Err(invalid(
            field,
            format!("must be 1 to {max_len} characters with no control characters"),
        ));
    }
    Ok(())
}

fn check_hex(field: &'static str, value: &str, byte_len: usize) -> Result<(), CatalogError> {
    let ok = value.len() == byte_len * 2
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if ok {
        Ok(())
    } else {
        Err(invalid(
            field,
            format!("must be {} lowercase hex characters", byte_len * 2),
        ))
    }
}

/// Model and backend ids: 1 to 64 characters from `a-z 0-9 . _ -`, starting with a letter or digit.
fn check_id(field: &'static str, value: &str) -> Result<(), CatalogError> {
    let bytes = value.as_bytes();
    let ok = !bytes.is_empty()
        && bytes.len() <= 64
        && matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9')
        && bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(invalid(
            field,
            "use 1 to 64 characters from a-z, 0-9, '.', '_', '-', starting with a letter or digit",
        ))
    }
}

fn check_file_name(field: &'static str, value: &str) -> Result<(), CatalogError> {
    let forbidden = value.chars().any(|c| {
        c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    });
    if value.is_empty() || value.len() > 255 || value == "." || value == ".." || forbidden {
        return Err(invalid(field, "must be a plain file name"));
    }
    Ok(())
}

fn check_https(field: &'static str, value: &str) -> Result<(), CatalogError> {
    if value.starts_with("https://") && value.len() <= 512 && !value.chars().any(char::is_control) {
        Ok(())
    } else {
        Err(invalid(
            field,
            "must be an https URL of at most 512 characters",
        ))
    }
}

fn check_price(field: &'static str, value: i64) -> Result<(), CatalogError> {
    if (0..=MAX_PRICE_CPT_PER_MILLION).contains(&value) {
        Ok(())
    } else {
        Err(invalid(
            field,
            format!("must be 0 to {MAX_PRICE_CPT_PER_MILLION}"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMOLLM2_SHA: &str = "48ab3034d0dd401fbc721eb1df3217902fee7dab9078992d66431f09b7750201";
    const LICENSE_SHA: &str = "c274f80372d90c012937370f0e1f15087d22e308ef98b27cea5dc0d2d088366c";
    const HEX64: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const HEX64_B: &str = "2222222222222222222222222222222222222222222222222222222222222222";
    const MODEL_INFOHASH: &str = "2222222222222222222222222222222222222222";
    const BACKEND_INFOHASH: &str = "3333333333333333333333333333333333333333";

    fn fixture_value() -> serde_json::Value {
        serde_json::json!({
            "schema": CATALOG_SCHEMA,
            "generation": 1,
            "issued_at": "2026-12-01T00:00:00Z",
            "backends": [{
                "backend_id": "llamacpp-cpu",
                "display_name": "llama.cpp CPU",
                "platform": "win-x64",
                "accelerators": ["cpu"],
                "priority": 10,
                "requires": { "min_ram_bytes": 1073741824, "min_accelerator_bytes": 0 },
                "module": {
                    "abi_version": 1,
                    "engine": "llama.cpp",
                    "engine_version": "b12110",
                    "library_file": "hivemind_llm_backend_llamacpp.dll",
                    "engine_file": "llama-server.exe"
                },
                "package": {
                    "file_name": "llamacpp-cpu-win-x64-b12110.zip",
                    "size_bytes": 50000000,
                    "sha256": HEX64,
                    "manifest_sha256": HEX64_B,
                    "swarm": {
                        "metainfo_sha256": HEX64,
                        "infohash": BACKEND_INFOHASH,
                        "piece_length": 1048576
                    }
                }
            }],
            "models": [{
                "model_id": "smollm2-360m-instruct-q8_0",
                "family": "smollm2-360m-instruct",
                "display_name": "SmolLM2 360M Instruct",
                "artifact_format": "gguf",
                "quantization": "Q8_0",
                "context_length": 8192,
                "ram_bytes": 1073741824,
                "gguf": {
                    "file_name": "smollm2-360m-instruct-q8_0.gguf",
                    "size_bytes": 386404992,
                    "sha256": SMOLLM2_SHA
                },
                "swarm": {
                    "metainfo_sha256": HEX64,
                    "infohash": MODEL_INFOHASH,
                    "piece_length": 1048576
                },
                "license": {
                    "spdx": "Apache-2.0",
                    "text_sha256": LICENSE_SHA,
                    "text_source": "https://spdx.org/licenses/Apache-2.0.txt",
                    "model_card": "https://huggingface.co/HuggingFaceTB/SmolLM2-360M-Instruct-GGUF"
                },
                "prices": {
                    "input_cpt_per_million_tokens": 50,
                    "output_cpt_per_million_tokens": 200
                }
            }]
        })
    }

    fn fixture_json() -> String {
        fixture_value().to_string()
    }

    fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    fn signed(json: &str) -> (Vec<u8>, String) {
        let bytes = json.as_bytes().to_vec();
        let signature = sign_catalog(&bytes, &signing_key());
        (bytes, signature)
    }

    fn verify_value(value: &serde_json::Value) -> Result<Catalog, CatalogError> {
        let (bytes, signature) = signed(&value.to_string());
        Catalog::verify_and_parse(&bytes, &signature, &signing_key().verifying_key())
    }

    fn invalid_field(result: Result<Catalog, CatalogError>) -> &'static str {
        match result {
            Err(CatalogError::Invalid { field, .. }) => field,
            other => panic!("expected an invalid field, got {other:?}"),
        }
    }

    #[test]
    fn a_signed_catalog_verifies_and_exposes_the_model_and_backend() {
        let (bytes, signature) = signed(&fixture_json());
        let key = signing_key().verifying_key();
        let catalog = Catalog::verify_and_parse(&bytes, &signature, &key).expect("valid catalog");
        let model = catalog
            .model("smollm2-360m-instruct-q8_0")
            .expect("model present");
        assert_eq!(model.gguf.sha256, SMOLLM2_SHA);
        assert_eq!(model.quantization, "Q8_0");
        assert_eq!(model.artifact_format, ArtifactFormat::Gguf);
        let backend = catalog.backend("llamacpp-cpu").expect("backend present");
        assert_eq!(backend.accelerators, vec![DeviceClass::Cpu]);
        assert!(catalog.model("missing").is_err());
        assert!(catalog.backend("missing").is_err());
        assert_eq!(
            catalog.swarm_infohashes(),
            vec![MODEL_INFOHASH.to_owned(), BACKEND_INFOHASH.to_owned()]
        );
    }

    #[test]
    fn one_changed_byte_fails_the_signature_before_parsing() {
        let (mut bytes, signature) = signed(&fixture_json());
        let index = bytes.iter().position(|b| *b == b'1').expect("a digit");
        bytes[index] = b'2';
        let key = signing_key().verifying_key();
        assert_eq!(
            Catalog::verify_and_parse(&bytes, &signature, &key),
            Err(CatalogError::BadSignature)
        );
    }

    #[test]
    fn a_catalog_signed_by_another_key_is_refused() {
        let (bytes, signature) = signed(&fixture_json());
        let other = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
        assert_eq!(
            Catalog::verify_and_parse(&bytes, &signature, &other),
            Err(CatalogError::BadSignature)
        );
    }

    #[test]
    fn oversized_bytes_are_refused_before_the_signature_is_checked() {
        let bytes = vec![b' '; MAX_CATALOG_BYTES + 1];
        let key = signing_key().verifying_key();
        assert!(matches!(
            Catalog::verify_and_parse(&bytes, "00", &key),
            Err(CatalogError::TooLarge(_))
        ));
    }

    #[test]
    fn a_license_outside_the_admitted_list_is_refused() {
        let json = fixture_json().replace("\"Apache-2.0\"", "\"Llama-3.2-Community\"");
        let err = signed(&json);
        let key = signing_key().verifying_key();
        match Catalog::verify_and_parse(&err.0, &err.1, &key) {
            Err(CatalogError::Invalid { field, .. }) => {
                assert_eq!(field, "models[].license.spdx");
            }
            other => panic!("expected a license refusal, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_model_ids_are_refused() {
        let mut value = fixture_value();
        let first = value["models"][0].clone();
        value["models"]
            .as_array_mut()
            .expect("models is an array")
            .push(first);
        assert!(matches!(
            verify_value(&value),
            Err(CatalogError::Invalid {
                field: "models[].model_id",
                ..
            })
        ));
    }

    #[test]
    fn uppercase_or_short_digests_are_refused() {
        let json = fixture_json().replace(SMOLLM2_SHA, &SMOLLM2_SHA.to_uppercase());
        let (bytes, signature) = signed(&json);
        let key = signing_key().verifying_key();
        assert!(matches!(
            Catalog::verify_and_parse(&bytes, &signature, &key),
            Err(CatalogError::Invalid {
                field: "models[].gguf.sha256",
                ..
            })
        ));
    }

    #[test]
    fn a_file_name_that_escapes_the_directory_is_refused() {
        let json = fixture_json().replace(
            "\"smollm2-360m-instruct-q8_0.gguf\"",
            "\"../smollm2-360m-instruct-q8_0.gguf\"",
        );
        let (bytes, signature) = signed(&json);
        let key = signing_key().verifying_key();
        assert!(matches!(
            Catalog::verify_and_parse(&bytes, &signature, &key),
            Err(CatalogError::Invalid {
                field: "models[].gguf.file_name",
                ..
            })
        ));
    }

    #[test]
    fn unknown_fields_are_refused() {
        let json = fixture_json().replace("\"generation\":1,", "\"generation\":1,\"extra\":1,");
        let (bytes, signature) = signed(&json);
        let key = signing_key().verifying_key();
        assert!(matches!(
            Catalog::verify_and_parse(&bytes, &signature, &key),
            Err(CatalogError::Parse(_))
        ));
    }

    #[test]
    fn the_v1_schema_is_refused_so_old_catalogs_are_reissued() {
        let mut value = fixture_value();
        value["schema"] = serde_json::json!("hivemind-model-catalog/v1");
        assert_eq!(invalid_field(verify_value(&value)), "schema");
    }

    #[test]
    fn a_model_without_a_quantization_label_is_refused() {
        let mut value = fixture_value();
        value["models"][0]
            .as_object_mut()
            .expect("model is an object")
            .remove("quantization");
        assert!(matches!(verify_value(&value), Err(CatalogError::Parse(_))));
    }

    #[test]
    fn a_malformed_quantization_label_is_refused() {
        for label in ["q8_0", "Q4KM", "Q", "Q123_0", "int4", ""] {
            let mut value = fixture_value();
            value["models"][0]["quantization"] = serde_json::json!(label);
            assert_eq!(
                invalid_field(verify_value(&value)),
                "models[].quantization",
                "label {label:?} should be refused"
            );
        }
    }

    #[test]
    fn real_quantization_labels_are_accepted() {
        for label in [
            "Q8_0", "Q4_K_M", "Q5_K_S", "IQ4_XS", "F16", "BF16", "Q2_K", "TQ1_0",
        ] {
            assert!(is_valid_quantization_label(label), "{label} should pass");
        }
    }

    #[test]
    fn a_model_without_a_family_is_refused() {
        let mut value = fixture_value();
        value["models"][0]
            .as_object_mut()
            .expect("model is an object")
            .remove("family");
        assert!(matches!(verify_value(&value), Err(CatalogError::Parse(_))));
    }

    #[test]
    fn a_malformed_family_is_refused() {
        for family in ["Smollm2", "", "qwen 7b", "../qwen", "-qwen"] {
            let mut value = fixture_value();
            value["models"][0]["family"] = serde_json::json!(family);
            assert_eq!(
                invalid_field(verify_value(&value)),
                "models[].family",
                "family {family:?} should be refused"
            );
        }
    }

    #[test]
    fn two_sizes_of_one_family_need_different_quantizations() {
        let mut value = fixture_value();
        let mut twin = value["models"][0].clone();
        twin["model_id"] = serde_json::json!("smollm2-360m-instruct-q8_0-copy");
        value["models"] = serde_json::json!([value["models"][0].clone(), twin]);
        assert_eq!(invalid_field(verify_value(&value)), "models[].quantization");
    }

    #[test]
    fn two_sizes_of_one_family_with_different_quantizations_are_accepted() {
        let mut value = fixture_value();
        let mut small = value["models"][0].clone();
        small["model_id"] = serde_json::json!("smollm2-360m-instruct-q4_k_m");
        small["quantization"] = serde_json::json!("Q4_K_M");
        small["gguf"]["file_name"] = serde_json::json!("smollm2-360m-instruct-q4_k_m.gguf");
        small["swarm"]["infohash"] = serde_json::json!("abcdef0123456789abcdef0123456789abcdef01");
        value["models"] = serde_json::json!([value["models"][0].clone(), small]);
        let result = verify_value(&value);
        assert!(result.is_ok(), "{:?}", result.err());
    }

    #[test]
    fn a_catalog_without_a_cpu_backend_is_refused() {
        let mut value = fixture_value();
        value["backends"][0]["accelerators"] = serde_json::json!(["nvidia_gpu"]);
        assert_eq!(invalid_field(verify_value(&value)), "backends");
    }

    #[test]
    fn a_library_with_the_wrong_extension_for_its_platform_is_refused() {
        let mut value = fixture_value();
        value["backends"][0]["module"]["library_file"] =
            serde_json::json!("hivemind_llm_backend_llamacpp.so");
        assert_eq!(
            invalid_field(verify_value(&value)),
            "backends[].module.library_file"
        );
    }

    #[test]
    fn a_module_built_for_another_abi_is_refused() {
        let mut value = fixture_value();
        value["backends"][0]["module"]["abi_version"] = serde_json::json!(2);
        assert_eq!(
            invalid_field(verify_value(&value)),
            "backends[].module.abi_version"
        );
    }

    #[test]
    fn a_package_must_be_a_zip() {
        let mut value = fixture_value();
        value["backends"][0]["package"]["file_name"] = serde_json::json!("backend.tar");
        assert_eq!(
            invalid_field(verify_value(&value)),
            "backends[].package.file_name"
        );
    }

    #[test]
    fn an_infohash_may_name_only_one_artifact() {
        // The backend is validated first, so the model that reuses its infohash is the one named.
        let mut value = fixture_value();
        value["backends"][0]["package"]["swarm"]["infohash"] = serde_json::json!(MODEL_INFOHASH);
        assert_eq!(
            invalid_field(verify_value(&value)),
            "models[].swarm.infohash"
        );
    }

    #[test]
    fn a_format_this_build_cannot_host_is_refused() {
        let mut value = fixture_value();
        value["models"][0]["artifact_format"] = serde_json::json!("onnx");
        assert_eq!(
            invalid_field(verify_value(&value)),
            "models[].artifact_format"
        );
    }

    #[test]
    fn keys_round_trip_through_hex() {
        let secret = hex::encode([7u8; 32]);
        let signer = parse_secret_key_hex(&secret).expect("seed");
        let public = hex::encode(signer.verifying_key().to_bytes());
        assert_eq!(
            parse_public_key_hex(&public).expect("public"),
            signer.verifying_key()
        );
        assert_eq!(
            parse_public_key_hex("abcd"),
            Err(CatalogError::MalformedKey)
        );
    }
}
