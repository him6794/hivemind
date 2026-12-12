//! Signed model catalog: schema, validation, Ed25519 verification, the CPT price table with
//! prepaid token quota, and the device and artifact vocabulary a backend package is matched with.
//!
//! The catalog is the only source of model identity, quantization, license, digests, swarm
//! metainfo, price, and backend packages. Its bytes are verified against a pinned public key
//! before they are parsed, and every field is validated before use.

mod artifact;
mod catalog;
mod device;
mod license;
pub mod multiformat;
mod price;

pub use artifact::ArtifactFormat;
pub use catalog::{
    is_valid_quantization_label, library_extension, parse_public_key_hex, parse_secret_key_hex,
    sha256_hex, sign_catalog, BackendEntry, BackendRequirements, Catalog, CatalogError, GgufPin,
    LicensePin, ModelEntry, ModulePin, PackagePin, PricePin, SwarmPin, BACKEND_ABI_VERSION,
    CATALOG_SCHEMA, MAX_BACKENDS, MAX_CATALOG_BYTES, MAX_CONTEXT_LENGTH, MAX_MODELS,
    MAX_MODEL_FILE_BYTES, MAX_PACKAGE_BYTES, MAX_PIECE_LENGTH, MIN_PIECE_LENGTH,
    SUPPORTED_PLATFORMS,
};
pub use device::DeviceClass;
pub use license::{is_allowed_license, ALLOWED_SPDX_LICENSES};
pub use multiformat::{AcceleratorKind, HardwareArtifactPin, MultiFormatModelEntry};
pub use price::{Admission, BlockQuota, QuotaError, TOKENS_PER_BLOCK};
