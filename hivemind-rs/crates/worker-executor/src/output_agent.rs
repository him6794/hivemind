//! The Worker's side of sealed output storage.
//!
//! Before reporting, a computing Worker seals each saved tensor to the owner's
//! key and keeps the sealed bytes. Afterwards it polls Nodepool for work:
//! upload shards of its own outputs, keep shards of other Workers' outputs,
//! send them back when the owner asks, and erase them when told to. Every call
//! is outbound, so no listener or port forwarding is needed.

use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{ensure, Context, Result};
use hivemind_output_storage::{erasure, seal, DATA_SHARDS, TOTAL_SHARDS};
use hivemind_proto::{
    output_storage_service_client::OutputStorageServiceClient, ConfirmShardRequest,
    OutputArtifactClaim, PutShardRequest, StorageJob, StoragePollRequest,
};
use sha2::{Digest, Sha256};
use tonic::transport::Channel;

const POLL_INTERVAL: Duration = Duration::from_secs(15);
/// After a task saved a tensor, the next pipeline node may be waiting for it, so polls come this often...
const BUSY_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// ...for this long. The other replicas and the consensus round finish in the meantime.
const BUSY_WINDOW: Duration = Duration::from_secs(120);

static LAST_SAVED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Tells the agent that a task on this Worker saved a tensor.
pub fn note_saved_output() {
    *LAST_SAVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());
}

fn saved_recently() -> bool {
    LAST_SAVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some_and(|at| at.elapsed() < BUSY_WINDOW)
}
/// A computed output waits this long to be placed, as long as Nodepool retries.
const SEALED_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// A day past the longest retention, in case a delete job never arrives.
const SHARD_TTL: Duration = Duration::from_secs(8 * 24 * 60 * 60);
const DEFAULT_SHARD_CAPACITY_MB: u64 = 1024;

fn sha256_of(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// Ciphertext files on this Worker: sealed outputs awaiting placement and the
/// shards it keeps for others. File names are derived from validated values only.
#[derive(Debug, Clone)]
pub struct ShardStore {
    root: PathBuf,
    capacity_bytes: u64,
}

impl ShardStore {
    pub fn open(root: &Path, capacity_bytes: u64) -> Result<Self> {
        for sub in ["sealed", "shards"] {
            std::fs::create_dir_all(root.join(sub))
                .with_context(|| format!("cannot create {}", root.join(sub).display()))?;
        }
        Ok(Self {
            root: root.to_path_buf(),
            capacity_bytes,
        })
    }

    /// `<Worker state root>/sealed-outputs`, or `HIVEMIND_OUTPUT_SHARD_DIR`.
    pub fn from_env() -> Option<Self> {
        let root = match std::env::var("HIVEMIND_OUTPUT_SHARD_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
        {
            Some(value) if value.trim().eq_ignore_ascii_case("off") => return None,
            Some(value) => PathBuf::from(value.trim()),
            None => default_root()?,
        };
        let capacity = std::env::var("HIVEMIND_OUTPUT_SHARD_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_SHARD_CAPACITY_MB)
            .saturating_mul(1024 * 1024);
        Self::open(&root, capacity)
            .map_err(|error| tracing::warn!(%error, "sealed output storage is disabled"))
            .ok()
    }

    fn sealed_path(&self, sha256: &str) -> Result<PathBuf> {
        let hex = sha256
            .strip_prefix("sha256:")
            .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .context("invalid digest")?;
        Ok(self.root.join("sealed").join(hex))
    }

    fn shard_path(&self, object_id: &str, index: u32) -> Result<PathBuf> {
        let id = uuid::Uuid::parse_str(object_id).context("invalid object id")?;
        ensure!((index as usize) < TOTAL_SHARDS, "invalid shard index");
        Ok(self
            .root
            .join("shards")
            .join(format!("{}-{index}", id.simple())))
    }

    fn used_bytes(&self) -> u64 {
        ["sealed", "shards"]
            .iter()
            .filter_map(|sub| std::fs::read_dir(self.root.join(sub)).ok())
            .flatten()
            .filter_map(|entry| entry.ok()?.metadata().ok())
            .map(|m| m.len())
            .sum()
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        // A retry overwrites the file in place, so its current size is not extra use.
        let replaced = std::fs::metadata(path).map_or(0, |m| m.len());
        ensure!(
            self.used_bytes()
                .saturating_sub(replaced)
                .saturating_add(bytes.len() as u64)
                <= self.capacity_bytes,
            "sealed output storage is full"
        );
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Removes files past their lifetime.
    pub fn sweep(&self, now: SystemTime) {
        for (sub, ttl) in [("sealed", SEALED_TTL), ("shards", SHARD_TTL)] {
            let Ok(entries) = std::fs::read_dir(self.root.join(sub)) else {
                continue;
            };
            for entry in entries.flatten() {
                let old = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > ttl));
                if old {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

#[cfg(not(test))]
fn default_root() -> Option<PathBuf> {
    crate::attempt_stop_fence::worker_state_root()
        .ok()
        .map(|root| root.join("sealed-outputs"))
}

#[cfg(test)]
fn default_root() -> Option<PathBuf> {
    None
}

fn shards_of(sealed: &[u8]) -> Result<Vec<erasure::Shard>> {
    erasure::encode(sealed, DATA_SHARDS, TOTAL_SHARDS)
}

/// Seals each claimed tensor, keeps the sealed bytes and returns the claims to
/// report instead: the sealed digest and size plus the five shard digests.
/// `plaintext` reads a tensor back from the output store.
pub fn seal_claims(
    claims: &[OutputArtifactClaim],
    recipient_key: &[u8],
    salt: &[u8],
    task_id: &str,
    store: &ShardStore,
    plaintext: impl Fn(&OutputArtifactClaim) -> Option<Vec<u8>>,
) -> Result<Vec<OutputArtifactClaim>> {
    let recipient: [u8; 32] = recipient_key
        .try_into()
        .context("output key must be 32 bytes")?;
    let salt: [u8; 32] = salt.try_into().context("output salt must be 32 bytes")?;
    claims
        .iter()
        .map(|claim| {
            let bytes = plaintext(claim)
                .with_context(|| format!("saved tensor {} cannot be read back", claim.name))?;
            let sealed = seal::seal(&recipient, &salt, task_id, &claim.name, &bytes)?;
            let sha256 = sha256_of(&sealed);
            store.write(&store.sealed_path(&sha256)?, &sealed)?;
            Ok(OutputArtifactClaim {
                name: claim.name.clone(),
                sha256,
                size_bytes: sealed.len() as u64,
                shard_sha256: shards_of(&sealed)?
                    .iter()
                    .map(erasure::Shard::sha256)
                    .collect(),
            })
        })
        .collect()
}

async fn run_job(
    client: &mut OutputStorageServiceClient<Channel>,
    token: &str,
    worker_id: &str,
    store: &ShardStore,
    job: StorageJob,
) -> Result<()> {
    let put = |index: u32, bytes: Vec<u8>| PutShardRequest {
        token: token.into(),
        worker_id: worker_id.into(),
        object_id: job.object_id.clone(),
        shard_index: index,
        bytes,
    };
    let confirm = |deleted: bool| ConfirmShardRequest {
        token: token.into(),
        worker_id: worker_id.into(),
        object_id: job.object_id.clone(),
        shard_index: job.shard_index,
        sha256: job.sha256.clone(),
        deleted,
    };
    match job.kind.as_str() {
        "upload" => {
            let sealed = std::fs::read(store.sealed_path(&job.sha256)?)?;
            ensure!(sha256_of(&sealed) == job.sha256, "sealed output is damaged");
            for shard in shards_of(&sealed)? {
                // Nodepool refuses shards already placed, which is harmless.
                client
                    .put_shard(put(u32::from(shard.index), shard.bytes))
                    .await?;
            }
        }
        "store" => {
            ensure!(sha256_of(&job.bytes) == job.sha256, "shard does not match");
            store.write(
                &store.shard_path(&job.object_id, job.shard_index)?,
                &job.bytes,
            )?;
            client.confirm(confirm(false)).await?;
        }
        "return" => {
            let bytes = std::fs::read(store.shard_path(&job.object_id, job.shard_index)?)?;
            ensure!(sha256_of(&bytes) == job.sha256, "kept shard is damaged");
            client.put_shard(put(job.shard_index, bytes)).await?;
        }
        "delete" => {
            let path = store.shard_path(&job.object_id, job.shard_index)?;
            match std::fs::remove_file(path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into())
                }
                _ => {}
            }
            client.confirm(confirm(true)).await?;
        }
        "handover" => {
            // The next node of a pipeline reads this tensor.
            let bytes = crate::hcode_cache::shared_output_store_from_env()
                .and_then(|store| store.get(&job.sha256, u64::try_from(job.size_bytes).ok()?))
                .context("the saved tensor is no longer here")?;
            client.put_shard(put(0, bytes)).await?;
        }
        other => anyhow::bail!("unknown storage job {other}"),
    }
    Ok(())
}

/// One poll and the work it returns. A failed job is logged and offered again
/// by a later poll.
pub async fn run_once(
    client: &mut OutputStorageServiceClient<Channel>,
    token: &str,
    worker_id: &str,
    store: &ShardStore,
) -> Result<usize> {
    let jobs = client
        .poll(StoragePollRequest {
            token: token.into(),
            worker_id: worker_id.into(),
        })
        .await?
        .into_inner()
        .jobs;
    let count = jobs.len();
    for job in jobs {
        let kind = job.kind.clone();
        if let Err(error) = run_job(client, token, worker_id, store, job).await {
            tracing::warn!(%kind, %error, "sealed output job failed");
        }
    }
    Ok(count)
}

/// Polls until `shutdown` is set.
pub fn start_output_agent(
    nodepool_addr: std::sync::Arc<std::sync::Mutex<String>>,
    worker_id: String,
    token: crate::nodepool_client::LoopToken,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let Some(store) = ShardStore::from_env() else {
        return;
    };
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(BUSY_POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut polled: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if !saved_recently() && polled.is_some_and(|at| at.elapsed() < POLL_INTERVAL) {
                        continue;
                    }
                    polled = Some(std::time::Instant::now());
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() { break; }
                    continue;
                }
            }
            store.sweep(SystemTime::now());
            let addr = nodepool_addr.lock().map(|a| a.clone()).unwrap_or_default();
            if addr.is_empty() {
                continue;
            }
            let endpoint = crate::nodepool_client::nodepool_endpoint(&addr);
            let poll = async {
                let mut client = OutputStorageServiceClient::connect(endpoint)
                    .await?
                    .max_decoding_message_size(hivemind_proto::OUTPUT_STORAGE_MESSAGE_MAX_BYTES)
                    .max_encoding_message_size(hivemind_proto::OUTPUT_STORAGE_MESSAGE_MAX_BYTES);
                run_once(&mut client, &token.current(), &worker_id, &store).await
            };
            match tokio::time::timeout(Duration::from_secs(60), poll).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => tracing::debug!(%error, "sealed output poll failed"),
                Err(_) => tracing::debug!("sealed output poll timed out"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewriting_a_stored_file_does_not_count_it_twice() {
        let dir = tempfile::tempdir().unwrap();
        let store = ShardStore::open(dir.path(), 100).unwrap();
        let path = dir.path().join("sealed").join("a".repeat(64));
        store.write(&path, &[1; 80]).unwrap();
        store.write(&path, &[2; 80]).unwrap();
        assert!(store.write(&path.with_file_name("b"), &[3; 80]).is_err());
    }

    #[test]
    fn sealed_claims_keep_only_ciphertext_and_replicas_agree() {
        let dir = tempfile::tempdir().unwrap();
        let store = ShardStore::open(dir.path(), 1024 * 1024).unwrap();
        let plain = vec![5u8; 3000];
        let claim = OutputArtifactClaim {
            name: "out".into(),
            sha256: sha256_of(&plain),
            size_bytes: 3000,
            shard_sha256: Vec::new(),
        };
        let owner = [9u8; 32];
        let key = seal::public_key(&owner);
        let run = || {
            seal_claims(
                std::slice::from_ref(&claim),
                &key,
                &[1; 32],
                "task",
                &store,
                |_| Some(plain.clone()),
            )
            .unwrap()
        };
        let sealed = run();
        assert_eq!(sealed, run());
        assert_eq!(sealed[0].shard_sha256.len(), TOTAL_SHARDS);
        let bytes = std::fs::read(store.sealed_path(&sealed[0].sha256).unwrap()).unwrap();
        assert_ne!(sealed[0].sha256, claim.sha256);
        assert!(!bytes.windows(100).any(|w| w == &plain[..100]));
        assert_eq!(seal::open(&owner, "task", "out", &bytes).unwrap(), plain);
    }

    #[test]
    fn store_paths_refuse_traversal_and_the_capacity_holds() {
        let dir = tempfile::tempdir().unwrap();
        let store = ShardStore::open(dir.path(), 10).unwrap();
        assert!(store.shard_path("../escape", 0).is_err());
        assert!(store
            .shard_path(&uuid::Uuid::new_v4().to_string(), 5)
            .is_err());
        assert!(store.sealed_path("sha256:../x").is_err());
        let path = store
            .shard_path(&uuid::Uuid::new_v4().to_string(), 1)
            .unwrap();
        assert!(store.write(&path, &[0; 11]).is_err());
        store.write(&path, &[0; 10]).unwrap();
        store.sweep(SystemTime::now() + SHARD_TTL + Duration::from_secs(60));
        assert!(!path.exists());
    }
}
