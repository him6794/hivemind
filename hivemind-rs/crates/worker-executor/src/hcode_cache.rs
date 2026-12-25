//! Bounded, content-addressed cache for verified hcode artifact chunks.
//!
//! A cache hit is never an authorization. Callers must ask Nodepool to authorize
//! the chunk for the current assignment before they use cached bytes, and the
//! cache re-verifies the content on every read. A chunk that no longer matches
//! its digest is removed instead of being served or overwritten in place.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use general_compute_runtime::hcode_artifacts::CHUNK_BYTES;
use general_compute_runtime::sha256_digest;

const EXTENSION: &str = "chunk";
const TEMP_EXTENSION: &str = "tmp";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    pub entries: usize,
    pub bytes: u64,
    /// Chunks removed because the stored bytes no longer matched their digest.
    pub quarantined: u64,
    pub evicted: u64,
    pub expired: u64,
}

struct Entry {
    size: u64,
    stored_at: SystemTime,
    last_access: SystemTime,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    total: u64,
    stats: CacheStats,
}

pub struct ChunkCache {
    dir: PathBuf,
    capacity_bytes: u64,
    max_entry_bytes: u64,
    ttl: Duration,
    state: Mutex<State>,
}

impl ChunkCache {
    /// Opens the cache directory and rebuilds the index from the files in it.
    /// Leftover temporary files from an interrupted write are deleted.
    pub fn open(dir: impl Into<PathBuf>, capacity_bytes: u64, ttl: Duration) -> io::Result<Self> {
        let dir = dir.into();
        if capacity_bytes < CHUNK_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cache capacity must hold at least one chunk",
            ));
        }
        fs::create_dir_all(&dir)?;
        let mut state = State::default();
        for item in fs::read_dir(&dir)? {
            let item = item?;
            let path = item.path();
            let metadata = item.metadata()?;
            if !metadata.is_file() {
                continue;
            }
            match path.extension().and_then(|ext| ext.to_str()) {
                Some(EXTENSION) => {
                    let Some(key) = path.file_stem().and_then(|stem| stem.to_str()) else {
                        continue;
                    };
                    if !is_hex_digest(key) {
                        continue;
                    }
                    let stored_at = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    state.total += metadata.len();
                    state.entries.insert(
                        key.to_owned(),
                        Entry {
                            size: metadata.len(),
                            stored_at,
                            last_access: stored_at,
                        },
                    );
                }
                Some(TEMP_EXTENSION) => {
                    let _ = fs::remove_file(&path);
                }
                _ => {}
            }
        }
        let cache = Self {
            dir,
            capacity_bytes,
            max_entry_bytes: CHUNK_BYTES as u64,
            ttl,
            state: Mutex::new(state),
        };
        cache.evict_to_fit(0, SystemTime::now());
        Ok(cache)
    }

    /// Raises the largest entry this store accepts above one transfer chunk.
    /// The output store keeps whole saved tensors, which can exceed a chunk.
    #[must_use]
    pub fn with_max_entry_bytes(mut self, max_entry_bytes: u64) -> Self {
        self.max_entry_bytes = max_entry_bytes;
        self
    }

    #[must_use]
    pub fn stats(&self) -> CacheStats {
        let state = self.lock();
        CacheStats {
            entries: state.entries.len(),
            bytes: state.total,
            ..state.stats
        }
    }

    /// Returns the verified bytes of the chunk, or `None` on a miss, an expired
    /// entry, or content that no longer matches `sha256`.
    pub fn get(&self, sha256: &str, size_bytes: u64) -> Option<Vec<u8>> {
        self.get_at(sha256, size_bytes, SystemTime::now())
    }

    pub fn get_at(&self, sha256: &str, size_bytes: u64, now: SystemTime) -> Option<Vec<u8>> {
        let key = key_for(sha256)?;
        {
            let mut state = self.lock();
            let entry = state.entries.get(&key)?;
            if entry.size != size_bytes {
                return None;
            }
            if self.is_expired(entry, now) {
                self.remove_locked(&mut state, &key);
                state.stats.expired += 1;
                return None;
            }
        }
        // Disk reads and hashing happen outside the lock.
        let bytes = fs::read(self.path_for(&key)).ok();
        let verified = bytes.as_ref().is_some_and(|bytes| {
            bytes.len() as u64 == size_bytes && sha256_digest(bytes) == sha256
        });
        let mut state = self.lock();
        if !verified {
            if state.entries.contains_key(&key) {
                self.remove_locked(&mut state, &key);
                state.stats.quarantined += 1;
            }
            return None;
        }
        if let Some(entry) = state.entries.get_mut(&key) {
            entry.last_access = now;
        }
        bytes
    }

    /// Stores a chunk whose bytes match `sha256`. Returns `false` when the bytes
    /// do not match, are larger than the entry limit or the capacity, or cannot
    /// be written.
    pub fn put(&self, sha256: &str, bytes: &[u8]) -> bool {
        self.put_at(sha256, bytes, SystemTime::now())
    }

    pub fn put_at(&self, sha256: &str, bytes: &[u8], now: SystemTime) -> bool {
        let Some(key) = key_for(sha256) else {
            return false;
        };
        let size = bytes.len() as u64;
        if size == 0
            || size > self.max_entry_bytes.min(self.capacity_bytes)
            || sha256_digest(bytes) != sha256
        {
            return false;
        }
        // A chunk that is already stored is rewritten in place, so it needs no extra room.
        let replaced = self.lock().entries.get(&key).map_or(0, |entry| entry.size);
        self.evict_to_fit(size.saturating_sub(replaced), now);
        // Write to a temporary file, then rename, so a reader never sees a partial chunk
        // and a crash leaves only a temporary file that `open` deletes.
        let temp = self.dir.join(format!("{key}.{TEMP_EXTENSION}"));
        let written = fs::File::create(&temp)
            .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
            .and_then(|()| fs::rename(&temp, self.path_for(&key)));
        if written.is_err() {
            let _ = fs::remove_file(&temp);
            return false;
        }
        let mut state = self.lock();
        if let Some(previous) = state.entries.remove(&key) {
            state.total = state.total.saturating_sub(previous.size);
        }
        state.total += size;
        state.entries.insert(
            key,
            Entry {
                size,
                stored_at: now,
                last_access: now,
            },
        );
        true
    }

    fn evict_to_fit(&self, incoming: u64, now: SystemTime) {
        let mut state = self.lock();
        let expired: Vec<String> = state
            .entries
            .iter()
            .filter(|(_, entry)| self.is_expired(entry, now))
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.remove_locked(&mut state, &key);
            state.stats.expired += 1;
        }
        while state.total + incoming > self.capacity_bytes {
            let oldest = state
                .entries
                .iter()
                .min_by_key(|(key, entry)| (entry.last_access, (*key).clone()))
                .map(|(key, _)| key.clone());
            let Some(key) = oldest else { break };
            self.remove_locked(&mut state, &key);
            state.stats.evicted += 1;
        }
    }

    fn is_expired(&self, entry: &Entry, now: SystemTime) -> bool {
        now.duration_since(entry.stored_at)
            .is_ok_and(|age| age >= self.ttl)
    }

    fn remove_locked(&self, state: &mut State, key: &str) {
        if let Some(entry) = state.entries.remove(key) {
            state.total = state.total.saturating_sub(entry.size);
        }
        let _ = fs::remove_file(self.path_for(key));
    }

    fn path_for(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.{EXTENSION}"))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.dir
    }
}

/// Directory for the cache. Unset disables caching.
pub const CACHE_DIR_ENV: &str = "HIVEMIND_HCODE_CACHE_DIR";
pub const CACHE_MB_ENV: &str = "HIVEMIND_HCODE_CACHE_MB";
pub const CACHE_TTL_ENV: &str = "HIVEMIND_HCODE_CACHE_TTL_SECS";
const DEFAULT_CACHE_MB: u64 = 512;
const DEFAULT_TTL_SECS: u64 = 3600;

/// The process-wide cache, opened once from the environment. It is opt-in: with
/// `HIVEMIND_HCODE_CACHE_DIR` unset, or a directory that cannot be opened, this
/// returns `None` and downloads simply go to the peer path.
pub fn shared_cache_from_env() -> Option<std::sync::Arc<ChunkCache>> {
    static CACHE: std::sync::OnceLock<Option<std::sync::Arc<ChunkCache>>> =
        std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let dir = std::env::var(CACHE_DIR_ENV)
                .ok()
                .filter(|dir| !dir.trim().is_empty())?;
            let number = |name: &str, default: u64| {
                std::env::var(name)
                    .ok()
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .filter(|value| *value > 0)
                    .unwrap_or(default)
            };
            let capacity = number(CACHE_MB_ENV, DEFAULT_CACHE_MB).saturating_mul(1024 * 1024);
            let ttl = Duration::from_secs(number(CACHE_TTL_ENV, DEFAULT_TTL_SECS));
            match ChunkCache::open(&dir, capacity, ttl) {
                Ok(cache) => Some(std::sync::Arc::new(cache)),
                Err(error) => {
                    tracing::warn!(%error, "hcode chunk cache is disabled");
                    None
                }
            }
        })
        .clone()
}

pub const OUTPUT_DIR_ENV: &str = "HIVEMIND_HCODE_OUTPUT_DIR";
pub const OUTPUT_MB_ENV: &str = "HIVEMIND_HCODE_OUTPUT_MB";
pub const OUTPUT_TTL_ENV: &str = "HIVEMIND_HCODE_OUTPUT_TTL_SECS";
const DEFAULT_OUTPUT_MB: u64 = 1024;
const DEFAULT_OUTPUT_TTL_SECS: u64 = 24 * 3600;

/// Where this Worker keeps the tensors its hcode programs saved, so peers can
/// read them later. It is separate from the download cache so a burst of
/// downloads cannot evict an output another task still needs.
///
/// The directory is `HIVEMIND_HCODE_OUTPUT_DIR` when set, `off` to disable it,
/// and otherwise `hcode-outputs` under the Worker state root, so a Worker needs
/// no configuration. If the store cannot be opened, a program that saves a
/// tensor fails rather than claim bytes this Worker cannot serve.
pub fn shared_output_store_from_env() -> Option<std::sync::Arc<ChunkCache>> {
    static STORE: std::sync::OnceLock<Option<std::sync::Arc<ChunkCache>>> =
        std::sync::OnceLock::new();
    STORE
        .get_or_init(|| {
            let dir = output_dir_from(std::env::var(OUTPUT_DIR_ENV).ok().as_deref())?;
            let number = |name: &str, default: u64| {
                std::env::var(name)
                    .ok()
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .filter(|value| *value > 0)
                    .unwrap_or(default)
            };
            let capacity = number(OUTPUT_MB_ENV, DEFAULT_OUTPUT_MB).saturating_mul(1024 * 1024);
            let ttl = Duration::from_secs(number(OUTPUT_TTL_ENV, DEFAULT_OUTPUT_TTL_SECS));
            match ChunkCache::open(&dir, capacity, ttl) {
                Ok(store) => Some(std::sync::Arc::new(store.with_max_entry_bytes(
                    managed_function_runtime::MAX_SAVED_TENSOR_BYTES as u64,
                ))),
                Err(error) => {
                    tracing::warn!(%error, "hcode output store is disabled");
                    None
                }
            }
        })
        .clone()
}

/// Resolves the output directory from the environment value. A blank value
/// means "use the default"; `off` disables the store.
fn output_dir_from(configured: Option<&str>) -> Option<PathBuf> {
    match configured.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) if value.eq_ignore_ascii_case("off") => None,
        Some(value) => Some(PathBuf::from(value)),
        None => default_output_dir(),
    }
}

#[cfg(not(test))]
fn default_output_dir() -> Option<PathBuf> {
    match crate::attempt_stop_fence::worker_state_root() {
        Ok(root) => Some(root.join("hcode-outputs")),
        Err(error) => {
            tracing::warn!(%error, "no Worker state root, so the hcode output store is disabled");
            None
        }
    }
}

/// Tests never touch the real state directory.
#[cfg(test)]
fn default_output_dir() -> Option<PathBuf> {
    None
}

/// Accepts only `sha256:<64 hex>` and returns the bare hex, so a digest can never
/// escape the cache directory through its file name.
fn key_for(sha256: &str) -> Option<String> {
    let hex = sha256.strip_prefix("sha256:")?;
    is_hex_digest(hex).then(|| hex.to_owned())
}

fn is_hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn chunk(seed: u8, len: usize) -> (String, Vec<u8>) {
        let bytes = vec![seed; len];
        (sha256_digest(&bytes), bytes)
    }

    fn cache(dir: &Path, chunks: u64) -> ChunkCache {
        ChunkCache::open(dir, chunks * CHUNK_BYTES as u64, HOUR).unwrap()
    }

    #[test]
    fn a_stored_chunk_is_returned_and_verified() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path(), 4);
        let (digest, bytes) = chunk(1, 1000);
        assert!(cache.get(&digest, 1000).is_none());
        assert!(cache.put(&digest, &bytes));
        assert_eq!(cache.get(&digest, 1000).as_deref(), Some(&bytes[..]));
        assert!(cache.get(&digest, 999).is_none(), "a wrong size is a miss");
        assert_eq!(cache.stats().entries, 1);
    }

    #[test]
    fn bytes_that_do_not_match_the_digest_are_never_stored() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path(), 4);
        let (digest, mut bytes) = chunk(2, 64);
        bytes[0] ^= 1;
        assert!(!cache.put(&digest, &bytes));
        assert!(!cache.put("sha256:../../etc/passwd", b"x"));
        assert!(!cache.put(&digest, &[]));
        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn a_corrupted_file_is_removed_and_can_be_stored_again() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path(), 4);
        let (digest, bytes) = chunk(3, 512);
        assert!(cache.put(&digest, &bytes));
        let path = cache.path_for(&key_for(&digest).unwrap());
        let mut damaged = fs::read(&path).unwrap();
        damaged[10] ^= 0xff;
        fs::write(&path, damaged).unwrap();
        assert!(cache.get(&digest, 512).is_none());
        assert!(!path.exists(), "the damaged file is deleted");
        assert_eq!(cache.stats().quarantined, 1);
        assert_eq!(cache.stats().bytes, 0);
        assert!(cache.put(&digest, &bytes));
        assert_eq!(cache.get(&digest, 512).as_deref(), Some(&bytes[..]));
    }

    #[test]
    fn the_least_recently_used_chunk_is_evicted_first() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path(), 2);
        let start = SystemTime::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let (a, a_bytes) = chunk(10, CHUNK_BYTES);
        let (b, b_bytes) = chunk(11, CHUNK_BYTES);
        let (c, c_bytes) = chunk(12, CHUNK_BYTES);
        assert!(cache.put_at(&a, &a_bytes, at(1)));
        assert!(cache.put_at(&b, &b_bytes, at(2)));
        // Reading A makes B the oldest access.
        assert!(cache.get_at(&a, CHUNK_BYTES as u64, at(3)).is_some());
        assert!(cache.put_at(&c, &c_bytes, at(4)));
        assert!(cache.get_at(&b, CHUNK_BYTES as u64, at(5)).is_none());
        assert!(cache.get_at(&a, CHUNK_BYTES as u64, at(5)).is_some());
        assert!(cache.get_at(&c, CHUNK_BYTES as u64, at(5)).is_some());
        let stats = cache.stats();
        assert_eq!((stats.entries, stats.evicted), (2, 1));
        assert!(stats.bytes <= 2 * CHUNK_BYTES as u64);
    }

    #[test]
    fn an_expired_chunk_is_a_miss_and_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let cache =
            ChunkCache::open(dir.path(), 4 * CHUNK_BYTES as u64, Duration::from_secs(60)).unwrap();
        let start = SystemTime::now();
        let (digest, bytes) = chunk(5, 100);
        assert!(cache.put_at(&digest, &bytes, start));
        assert!(cache
            .get_at(&digest, 100, start + Duration::from_secs(59))
            .is_some());
        assert!(cache
            .get_at(&digest, 100, start + Duration::from_secs(61))
            .is_none());
        assert!(!cache.path_for(&key_for(&digest).unwrap()).exists());
        assert_eq!(cache.stats().expired, 1);
    }

    #[test]
    fn reopening_rebuilds_the_index_and_drops_interrupted_writes() {
        let dir = tempfile::tempdir().unwrap();
        let (digest, bytes) = chunk(6, 2048);
        {
            let cache = cache(dir.path(), 4);
            assert!(cache.put(&digest, &bytes));
        }
        fs::write(
            dir.path().join(format!("{}.tmp", "a".repeat(64))),
            b"partial",
        )
        .unwrap();
        fs::write(dir.path().join("not-a-digest.chunk"), b"stray").unwrap();
        let reopened = cache(dir.path(), 4);
        assert_eq!(reopened.stats().entries, 1);
        assert_eq!(reopened.get(&digest, 2048).as_deref(), Some(&bytes[..]));
        assert!(!dir.path().join(format!("{}.tmp", "a".repeat(64))).exists());
    }

    #[test]
    fn a_capacity_below_one_chunk_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ChunkCache::open(dir.path(), 1024, HOUR).is_err());
    }

    #[test]
    fn the_output_directory_is_configurable_defaulted_or_switched_off() {
        assert_eq!(
            output_dir_from(Some("/data/out")),
            Some(PathBuf::from("/data/out"))
        );
        assert_eq!(output_dir_from(Some("off")), None);
        assert_eq!(output_dir_from(Some("OFF")), None);
        // Blank and unset both fall back to the default, which tests disable.
        assert_eq!(output_dir_from(Some("  ")), default_output_dir());
        assert_eq!(output_dir_from(None), default_output_dir());
    }
}
