//! Long-running hosting of an owner's input files.
//!
//! The owner's Master keeps the files of a submitted task on its own disk and serves them to
//! the task's Workers over the overlay. Nodepool sees digests only. A file stays until the task
//! ends, and at most [`MAX_AGE`]. After a restart the files are served again as soon as their
//! owner makes a request, because account tokens are never written to disk.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use chrono::Utc;
use general_compute_runtime::{hcode_artifacts::MAX_ARTIFACTS, sha256_digest, ArtifactManifest};
use serde::{Deserialize, Serialize};
use tokio::{sync::Notify, task::JoinSet};
use tonic::transport::{Channel, Endpoint};

use crate::{
    check_manifest,
    owner::{HostedArtifact, NodepoolRefused, OwnerPeerIdentity, OwnerSourceClient},
    GrpcArtifactPeer,
};

/// The overlay port Workers and Nodepool dial. Nodepool fixes it.
pub const OVERLAY_PORT: u16 = 50054;
/// Nodepool expires every input after a day, so a file older than this has no reader left.
pub const MAX_AGE: Duration = Duration::from_secs(25 * 60 * 60);
/// Most bytes one host keeps on disk.
pub const DEFAULT_QUOTA_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Registrations last 60 seconds and a probe observation 30, so both are renewed inside that.
const RENEW_EVERY: Duration = Duration::from_secs(15);
/// Tasks renewed at once.
const MAX_PARALLEL_TASKS: usize = 4;
/// Files of one task renewed at once.
const MAX_PARALLEL_FILES: usize = 4;
/// Failed rounds after which an automatically chosen task is uploaded instead.
const FALLBACK_AFTER_FAILURES: u32 = 4;
const META_FILE: &str = "task.json";

/// This process's place on the overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlaySession {
    /// Changes whenever the overlay session is replaced.
    pub id: String,
    /// `host:port` that reaches Nodepool.
    pub nodepool: String,
    /// The label this client enrolled with, without the account part.
    pub client_label: String,
}

#[tonic::async_trait]
pub trait Overlay: Send + Sync + 'static {
    /// The live session, or none while this process is not on the overlay.
    async fn session(&self) -> Option<OverlaySession>;
    /// Forwards the overlay port to a loopback listener.
    async fn expose(&self, overlay_port: u16, local_port: u16) -> Result<()>;
    /// Uploads one chunk to Nodepool's temporary staging. Used only when Workers cannot reach
    /// this host and the owner did not insist on peer transfer.
    async fn upload(
        &self,
        token: &str,
        task_id: &str,
        artifact_id: &str,
        offset: u64,
        sha256: &str,
        bytes: Vec<u8>,
    ) -> Result<()>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Meta {
    task_id: String,
    owner: String,
    /// The owner asked for peer transfer, so the files never go to Nodepool.
    peer_only: bool,
    created_at: i64,
    manifests: Vec<ArtifactManifest>,
}

struct Entry {
    meta: Meta,
    dir: PathBuf,
    /// Offsets still to be received, for each manifest.
    missing: Vec<BTreeSet<u64>>,
    failures: u32,
    last_error: Option<String>,
}

impl Entry {
    fn size(&self) -> u64 {
        self.meta.manifests.iter().map(|m| m.size_bytes).sum()
    }

    fn complete(&self) -> bool {
        self.missing.iter().all(BTreeSet::is_empty)
    }

    fn file(&self, index: usize) -> PathBuf {
        self.dir.join(index.to_string())
    }
}

#[derive(Default)]
struct Tokens {
    current: String,
    /// A newer token of the same account, tried when Nodepool refuses the current one.
    next: Option<String>,
}

#[derive(Default)]
struct State {
    entries: BTreeMap<String, Entry>,
    /// Keyed by account name.
    tokens: HashMap<String, Tokens>,
}

pub struct OwnerHost {
    root: PathBuf,
    quota: u64,
    public_key: String,
    overlay: Arc<dyn Overlay>,
    state: Mutex<State>,
    wake: Notify,
}

/// What one round did for one task.
enum Round {
    Serving,
    /// Nodepool no longer knows the task as live.
    Ended,
    LoginExpired,
    Failed(String),
}

impl OwnerHost {
    /// Opens the store and picks up files kept by an earlier run. It hashes them, so call it
    /// off the async executor.
    pub fn open(
        root: PathBuf,
        quota: u64,
        public_key: &str,
        overlay: Arc<dyn Overlay>,
    ) -> Result<Self> {
        // Reject an unusable key now rather than at the first submission.
        hivemind_auth::artifact_read::ArtifactReadTokenVerifier::from_pem(public_key)?;
        create_private_dir(&root)?;
        let mut entries = BTreeMap::new();
        for found in std::fs::read_dir(&root)? {
            let dir = found?.path();
            match load_entry(&dir) {
                Ok(entry) if !expired(&entry.meta) => {
                    entries.insert(entry.meta.task_id.clone(), entry);
                }
                // Expired, or never finished being created.
                _ => {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
        Ok(Self {
            root,
            quota,
            public_key: public_key.to_owned(),
            overlay,
            state: Mutex::new(State {
                entries,
                tokens: HashMap::new(),
            }),
            wake: Notify::new(),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Whether files can be served from here at all.
    pub async fn available(&self) -> bool {
        self.overlay.session().await.is_some()
    }

    /// Reserves space for a task's files before the task is created.
    pub fn prepare(
        &self,
        owner: &str,
        token: &str,
        task_id: &str,
        manifests: Vec<ArtifactManifest>,
        peer_only: bool,
    ) -> Result<()> {
        ensure!(!owner.is_empty(), "peer transfer needs a signed-in account");
        ensure!(
            !manifests.is_empty() && manifests.len() <= MAX_ARTIFACTS,
            "invalid source count"
        );
        for manifest in &manifests {
            check_manifest(manifest)?;
        }
        let mut state = self.state();
        ensure!(
            !state.entries.contains_key(task_id),
            "task_id already exists"
        );
        let used: u64 = state.entries.values().map(Entry::size).sum();
        let wanted: u64 = manifests.iter().map(|m| m.size_bytes).sum();
        ensure!(
            used.saturating_add(wanted) <= self.quota,
            "this machine already keeps too many task files"
        );
        // A task id is not a safe file name on every platform; its digest is.
        let dir = self
            .root
            .join(sha256_digest(task_id.as_bytes()).trim_start_matches("sha256:"));
        let _ = std::fs::remove_dir_all(&dir);
        let entry = Entry {
            missing: manifests
                .iter()
                .map(|m| m.chunks.iter().map(|chunk| chunk.offset).collect())
                .collect(),
            meta: Meta {
                task_id: task_id.to_owned(),
                owner: owner.to_owned(),
                peer_only,
                created_at: Utc::now().timestamp(),
                manifests,
            },
            dir,
            failures: 0,
            last_error: None,
        };
        if let Err(error) = create_files(&entry) {
            let _ = std::fs::remove_dir_all(&entry.dir);
            return Err(error);
        }
        state.entries.insert(task_id.to_owned(), entry);
        state.tokens.insert(
            owner.to_owned(),
            Tokens {
                current: token.to_owned(),
                next: None,
            },
        );
        Ok(())
    }

    /// Forgets a task and deletes its files.
    pub fn discard(&self, task_id: &str) {
        let removed = self.state().entries.remove(task_id);
        if let Some(entry) = removed {
            if let Err(error) = std::fs::remove_dir_all(&entry.dir) {
                tracing::warn!(%error, "could not delete the files of a finished task");
            }
        }
    }

    /// Stores one chunk. Returns false when the task is not hosted here.
    pub fn put_chunk(
        &self,
        task_id: &str,
        artifact_id: &str,
        offset: u64,
        sha256: &str,
        bytes: &[u8],
    ) -> Result<bool> {
        let (path, index) = {
            let state = self.state();
            let Some(entry) = state.entries.get(task_id) else {
                return Ok(false);
            };
            let index = entry
                .meta
                .manifests
                .iter()
                .position(|m| m.artifact_id == artifact_id)
                .context("the task declares no such artifact")?;
            let chunk = entry.meta.manifests[index]
                .chunks
                .iter()
                .find(|chunk| chunk.offset == offset)
                .context("the manifest has no chunk at this offset")?;
            ensure!(
                chunk.size_bytes == bytes.len() as u64
                    && chunk.sha256 == sha256
                    && sha256_digest(bytes) == chunk.sha256,
                "chunk does not match the task manifest"
            );
            if !entry.missing[index].contains(&offset) {
                return Ok(true);
            }
            (entry.file(index), index)
        };
        let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(bytes)?;
        file.sync_data()?;
        let complete = {
            let mut state = self.state();
            let Some(entry) = state.entries.get_mut(task_id) else {
                bail!("the task was cancelled");
            };
            entry.missing[index].remove(&offset);
            entry.complete()
        };
        if complete {
            self.wake.notify_one();
        }
        Ok(true)
    }

    /// Remembers an account's latest token, only while that account has files here. The name
    /// comes from an unverified token, so it is used only once Nodepool refused the old one.
    pub fn note_token(&self, owner: &str, token: &str) {
        let mut state = self.state();
        if owner.is_empty()
            || !state
                .entries
                .values()
                .any(|entry| entry.meta.owner == owner)
        {
            return;
        }
        match state.tokens.get_mut(owner) {
            Some(tokens) if tokens.current != token => tokens.next = Some(token.to_owned()),
            Some(_) => {}
            None => {
                state.tokens.insert(
                    owner.to_owned(),
                    Tokens {
                        current: token.to_owned(),
                        next: None,
                    },
                );
                drop(state);
                self.wake.notify_one();
            }
        }
    }

    /// Whether files are being served with this token, which therefore has to keep working.
    pub fn uses_token(&self, token: &str) -> bool {
        self.state()
            .tokens
            .values()
            .any(|tokens| tokens.current == token || tokens.next.as_deref() == Some(token))
    }

    /// Why a hosted task is not being served, if it is not.
    pub fn problem(&self, task_id: &str) -> Option<String> {
        self.state()
            .entries
            .get(task_id)
            .and_then(|entry| entry.last_error.clone())
    }

    /// Serves and renews until the process ends.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        let peer = Arc::new(GrpcArtifactPeer::hosting(
            &self.public_key,
            // Replaced by the first session, before the port is reachable.
            Endpoint::from_static("http://127.0.0.1:1").connect_lazy(),
        )?);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let local_port = listener.local_addr()?.port();
        let service = peer.clone().server();
        let mut server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let mut session: Option<OverlaySession> = None;
        let mut client: Option<OwnerSourceClient> = None;
        let mut hosted: HashMap<String, Vec<HostedArtifact>> = HashMap::new();
        loop {
            tokio::select! {
                ended = &mut server => {
                    bail!("the file listener stopped: {ended:?}");
                }
                () = self.wake.notified() => {}
                () = tokio::time::sleep(RENEW_EVERY) => {}
            }
            self.drop_expired(&peer);
            let work = self.ready();
            hosted.retain(|task_id, _| work.iter().any(|item| &item.meta.task_id == task_id));
            if work.is_empty() {
                continue;
            }
            let Some(current) = self.overlay.session().await else {
                self.note_failures(&work, "this machine is not on the overlay");
                continue;
            };
            if session.as_ref() != Some(&current) {
                match self.attach(&current, &peer, local_port).await {
                    Ok(channel) => {
                        client = Some(OwnerSourceClient::new(channel));
                        session = Some(current.clone());
                        hosted.clear();
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not publish the file port on the overlay");
                        self.note_failures(&work, "the overlay port could not be opened");
                        continue;
                    }
                }
            }
            let Some(client) = client.clone() else {
                continue;
            };
            let mut work = work.into_iter();
            let mut running = JoinSet::new();
            loop {
                while running.len() < MAX_PARALLEL_TASKS {
                    let Some(item) = work.next() else { break };
                    let kept = hosted.remove(&item.meta.task_id).unwrap_or_default();
                    let (client, peer) = (client.clone(), peer.clone());
                    let label = current.client_label.clone();
                    running.spawn(async move {
                        let (kept, round) = serve_task(&client, &peer, &label, &item, kept).await;
                        (item, kept, round)
                    });
                }
                let Some(done) = running.join_next().await else {
                    break;
                };
                let Ok((item, kept, round)) = done else {
                    continue;
                };
                if self.finish_round(&peer, &item, round).await {
                    hosted.insert(item.meta.task_id, kept);
                }
            }
        }
    }

    async fn attach(
        &self,
        session: &OverlaySession,
        peer: &GrpcArtifactPeer,
        local_port: u16,
    ) -> Result<Channel> {
        let address = session.nodepool.trim_start_matches("http://");
        let channel = Endpoint::from_shared(format!("http://{address}"))?
            .connect_timeout(Duration::from_secs(5))
            .connect()
            .await?;
        peer.set_nodepool(channel.clone());
        self.overlay.expose(OVERLAY_PORT, local_port).await?;
        Ok(channel)
    }

    fn ready(&self) -> Vec<Work> {
        let state = self.state();
        state
            .entries
            .values()
            .filter(|entry| entry.complete())
            .filter_map(|entry| {
                Some(Work {
                    meta: entry.meta.clone(),
                    files: (0..entry.meta.manifests.len())
                        .map(|index| entry.file(index))
                        .collect(),
                    token: state.tokens.get(&entry.meta.owner)?.current.clone(),
                })
            })
            .collect()
    }

    fn drop_expired(&self, peer: &GrpcArtifactPeer) {
        let old: Vec<String> = self
            .state()
            .entries
            .values()
            .filter(|entry| expired(&entry.meta))
            .map(|entry| entry.meta.task_id.clone())
            .collect();
        for task_id in old {
            peer.remove_task(&task_id);
            self.discard(&task_id);
        }
    }

    fn note_failures(&self, work: &[Work], reason: &str) {
        let mut state = self.state();
        for item in work {
            if let Some(entry) = state.entries.get_mut(&item.meta.task_id) {
                entry.last_error = Some(reason.to_owned());
            }
        }
    }

    /// Records a round. Returns whether the task is still hosted.
    async fn finish_round(&self, peer: &GrpcArtifactPeer, item: &Work, round: Round) -> bool {
        let task_id = &item.meta.task_id;
        let failures = {
            let mut state = self.state();
            let Some(entry) = state.entries.get_mut(task_id) else {
                // Cancelled while the round ran.
                peer.remove_task(task_id);
                return false;
            };
            match round {
                Round::Serving => {
                    entry.failures = 0;
                    entry.last_error = None;
                    return true;
                }
                Round::Ended => None,
                Round::LoginExpired => {
                    entry.last_error = Some("sign in again to keep serving the files".into());
                    if let Some(tokens) = state.tokens.get_mut(&item.meta.owner) {
                        if let Some(next) = tokens.next.take() {
                            tokens.current = next;
                            self.wake.notify_one();
                        }
                    }
                    return true;
                }
                Round::Failed(reason) => {
                    tracing::warn!(task_id = %task_id, %reason, "task files are not being served");
                    entry.last_error = Some(reason);
                    entry.failures += 1;
                    Some(entry.failures)
                }
            }
        };
        match failures {
            None => {
                peer.remove_task(task_id);
                self.discard(task_id);
                false
            }
            Some(count) if count >= FALLBACK_AFTER_FAILURES && !item.meta.peer_only => {
                match self.upload(item).await {
                    Ok(()) => {
                        tracing::warn!(task_id = %task_id, "Workers cannot reach this machine; the task files were staged on Nodepool until the task ends");
                        peer.remove_task(task_id);
                        self.discard(task_id);
                        false
                    }
                    Err(error) => {
                        tracing::warn!(task_id = %task_id, %error, "staging the task files failed too");
                        true
                    }
                }
            }
            Some(_) => true,
        }
    }

    async fn upload(&self, item: &Work) -> Result<()> {
        for (manifest, path) in item.meta.manifests.iter().zip(&item.files) {
            for chunk in &manifest.chunks {
                let (path, offset, size) = (path.clone(), chunk.offset, chunk.size_bytes);
                let bytes =
                    tokio::task::spawn_blocking(move || read_range(&path, offset, size)).await??;
                self.overlay
                    .upload(
                        &item.token,
                        &item.meta.task_id,
                        &manifest.artifact_id,
                        chunk.offset,
                        &chunk.sha256,
                        bytes,
                    )
                    .await?;
            }
        }
        Ok(())
    }
}

struct Work {
    meta: Meta,
    files: Vec<PathBuf>,
    token: String,
}

/// Publishes a task's files, or renews them if they already are published.
///
/// The files go in parallel, so a task with many of them is renewed well before the first
/// observation expires.
async fn serve_task(
    client: &OwnerSourceClient,
    peer: &Arc<GrpcArtifactPeer>,
    label: &str,
    item: &Work,
    hosted: Vec<HostedArtifact>,
) -> (Vec<HostedArtifact>, Round) {
    let count = item.meta.manifests.len();
    let result: Result<Vec<HostedArtifact>> = async {
        let mut steps: Vec<std::pin::Pin<Box<dyn Future<Output = Result<HostedArtifact>> + Send>>> =
            Vec::new();
        if hosted.len() == count {
            for mut artifact in hosted {
                let peer = peer.clone();
                steps.push(Box::pin(async move {
                    artifact.renew(&peer).await?;
                    Ok(artifact)
                }));
            }
        } else {
            let label = format!("user:{}:{label}", item.meta.owner);
            let identity: OwnerPeerIdentity = client.resolve_identity(&item.token, &label).await?;
            for (manifest, path) in item.meta.manifests.iter().zip(&item.files) {
                let (client, peer, identity) = (client.clone(), peer.clone(), identity.clone());
                let (token, task_id) = (item.token.clone(), item.meta.task_id.clone());
                let (manifest, path) = (manifest.clone(), path.clone());
                steps.push(Box::pin(async move {
                    let (artifact, pinned) = HostedArtifact::publish_file(
                        client, &token, identity, &task_id, manifest, path,
                    )
                    .await?;
                    peer.insert_source(pinned)?;
                    artifact.probe().await?;
                    Ok(artifact)
                }));
            }
        }
        let mut steps = steps.into_iter();
        let mut running = JoinSet::new();
        let mut done = Vec::with_capacity(count);
        loop {
            while running.len() < MAX_PARALLEL_FILES {
                let Some(step) = steps.next() else { break };
                running.spawn(step);
            }
            match running.join_next().await {
                Some(artifact) => done.push(artifact??),
                None => return Ok(done),
            }
        }
    }
    .await;
    match result {
        Ok(hosted) => (hosted, Round::Serving),
        Err(error) => {
            // Start over next time: the registration may have lapsed or moved.
            let round = match error.downcast_ref::<NodepoolRefused>().map(|e| e.0) {
                Some(tonic::Code::NotFound) => Round::Ended,
                Some(tonic::Code::Unauthenticated) => Round::LoginExpired,
                _ => Round::Failed(format!("{error:#}")),
            };
            (Vec::new(), round)
        }
    }
}

fn expired(meta: &Meta) -> bool {
    Utc::now().timestamp().saturating_sub(meta.created_at) > MAX_AGE.as_secs() as i64
}

fn read_range(path: &Path, offset: u64, size: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; usize::try_from(size)?];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn create_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("cannot create {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn create_files(entry: &Entry) -> Result<()> {
    create_private_dir(&entry.dir)?;
    for (index, manifest) in entry.meta.manifests.iter().enumerate() {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(entry.file(index))?
            .set_len(manifest.size_bytes)?;
    }
    // Written last: a directory without it was never finished.
    std::fs::write(entry.dir.join(META_FILE), serde_json::to_vec(&entry.meta)?)?;
    Ok(())
}

fn load_entry(dir: &Path) -> Result<Entry> {
    let meta: Meta = serde_json::from_slice(&std::fs::read(dir.join(META_FILE))?)?;
    let mut missing = Vec::new();
    for (index, manifest) in meta.manifests.iter().enumerate() {
        check_manifest(manifest)?;
        let path = dir.join(index.to_string());
        missing.push(
            manifest
                .chunks
                .iter()
                .filter(|chunk| {
                    !read_range(&path, chunk.offset, chunk.size_bytes)
                        .is_ok_and(|bytes| sha256_digest(&bytes) == chunk.sha256)
                })
                .map(|chunk| chunk.offset)
                .collect(),
        );
    }
    Ok(Entry {
        meta,
        dir: dir.to_owned(),
        missing,
        failures: 0,
        last_error: None,
    })
}

#[cfg(test)]
mod tests;
