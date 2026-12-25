//! Worker-side LLM hosting.
//!
//! A Worker that opts in verifies a Nodepool-signed catalog, chooses the backend its hardware can run,
//! downloads the backend package and the models it needs from peers, loads them through the backend module,
//! answers Nodepool's inference calls, and re-reports the hosted models to Nodepool.
//!
//! Isolation: `LLM_HOST_ISOLATION` defaults to `required`, which is refused at configuration time because no
//! sandbox backend exists in this build. A development Worker must name `unsafe-dev-host` explicitly; that
//! setting is for development and tests only.

pub mod backends;
pub mod config;
pub mod distribution;
pub mod hardware;
pub mod host;
pub mod layer_host;
pub mod layer_run;
pub mod layers;
pub mod package;
pub mod report;
pub mod service;

pub use backends::{candidate_backends, device_for, BackendSelectError};
pub use config::{BackendChoice, ConfigError, GpuMode, HostConfig, SeedConfig};
pub use distribution::{IdentitySource, Offer, SeedAddress, SwarmClient};
pub use hardware::{Accelerator, HardwareInventory};
pub use hivemind_model_catalog::DeviceClass;
pub use host::{
    BackendSummary, CatalogModelSummary, HostError, HostLimits, HostedReport, InferInput,
    InferenceOutput, LlmHost, NodepoolLink, SamplingParams, StreamEvent, DEFAULT_VRAM_CAP_PERCENT,
};
pub use layer_host::{spawn_layer_sharing, LayerEndpoint};
pub use layers::{LayerDialer, LayerGrpcService, LayerSlot, MAX_LAYER_MESSAGE_BYTES};
pub use report::{hardware_label, spawn_status_reporter, STATUS_REPORT_INTERVAL};
pub use service::{ready_host_slot, AdmissionCheck, HostSlot, WorkerLlmGrpcService};
