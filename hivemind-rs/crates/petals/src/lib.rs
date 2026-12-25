//! Running one model across several Workers, each holding some of its layers.
//!
//! - [`shard`] cuts the parts a Worker needs out of a GGUF file, so it downloads and loads only those.
//! - [`process`] talks to the layer engine (`native/layer-engine`), which computes one part.
//!
//! Placement is planned by Nodepool (`hivemind-node-manager`), and Workers pass activations to each other
//! directly (`hivemind-llm-host`).

pub mod process;
pub mod shard;
