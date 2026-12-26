//! Sealed, erasure-coded storage for task outputs.
//!
//! An output leaves the Worker that computed it as ciphertext sealed to the
//! task owner's public key. Only the owner holds the decryption key. It is split into
//! `DATA_SHARDS + PARITY_SHARDS` shards. Any `DATA_SHARDS` of them rebuild the
//! ciphertext, and no single storing Worker can read the content. Sealing is
//! deterministic so every replica of a task produces byte-identical shards and
//! the shard digests can be certified by consensus like any other result.

pub mod erasure;
pub mod seal;

/// Shards needed to rebuild an output.
pub const DATA_SHARDS: usize = 3;
/// Extra shards that let an output survive lost Workers.
pub const PARITY_SHARDS: usize = 2;
/// Shards placed on distinct Workers for one output.
pub const TOTAL_SHARDS: usize = DATA_SHARDS + PARITY_SHARDS;
/// Longest time Nodepool keeps an output, in seconds.
pub const MAX_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;
