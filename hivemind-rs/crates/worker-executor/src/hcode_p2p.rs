//! Direct, verified chunk download from probed overlay sources.
//!
//! Nodepool discovers sources and authorizes each read lease; the source peer
//! returns the bytes. The Worker checks every chunk and then the complete
//! artifact. The control-plane trait cannot return chunk content, so this path
//! has no Nodepool byte fallback: a failed source is replaced only by another
//! authorized source, and a chunk without a verified source fails the attempt.

use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use chrono::Utc;
use general_compute_runtime::hcode_artifacts::{CHUNK_BYTES, MAX_FILE_BYTES};
use general_compute_runtime::{sha256_digest, ArtifactChunk, ArtifactManifest};
use hivemind_proto::{
    hcode_artifact_peer_service_client::HcodeArtifactPeerServiceClient,
    hcode_artifact_read_lease_service_client::HcodeArtifactReadLeaseServiceClient,
    HcodeArtifactChunkAuthorization, HcodeArtifactChunkDownload, HcodeArtifactReadLease,
    HcodePeerReadRequest, HcodeSourceAvailability, HcodeSourceRegistration,
    IssueHcodeReadLeaseRequest,
};
use tonic::transport::{Channel, Endpoint};

use crate::hcode_cache::ChunkCache;
use crate::nodepool_client::nodepool_endpoint;

/// Fixed overlay-only artifact service port, as registered by Nodepool.
pub const HCODE_SOURCE_PORT: u32 = 50054;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Nodepool returns at most eight sources for one artifact. Never try more.
const MAX_SOURCES_PER_CHUNK: usize = 8;
/// Most chunks one artifact fetches at once.
const MAX_LANES: usize = 4;

/// How a download treats slow links and sources that are between two registrations.
///
/// An owner renews its registration while a task runs. A lease issued just before a renewal is
/// refused by the owner, and until the new registration is probed Nodepool lists no source. Both
/// end by themselves, so a chunk asks Nodepool again. Every round needs a new listing and lease.
#[derive(Debug, Clone, Copy)]
pub struct DownloadPolicy {
    pub rounds: u32,
    pub pause: Duration,
    pub lanes: usize,
}

impl DownloadPolicy {
    /// One attempt, one chunk at a time.
    pub const SINGLE: Self = Self {
        rounds: 1,
        pause: Duration::ZERO,
        lanes: 1,
    };
    pub const WORKER: Self = Self {
        rounds: 10,
        pause: Duration::from_secs(2),
        lanes: MAX_LANES,
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pDownloadError {
    /// The manifest does not describe a contiguous, bounded artifact.
    InvalidManifest(&'static str),
    /// Nodepool reported no source whose registration and observation are live.
    NoLiveSource { offset: u64 },
    /// Every authorized candidate was tried; none returned the expected bytes.
    SourcesExhausted { offset: u64, attempted: usize },
    /// A Nodepool control call failed. No byte request was made.
    ControlPlane(String),
    /// Every chunk matched, but the assembled artifact did not.
    ArtifactDigestMismatch,
    /// The whole-artifact hashing task did not complete.
    HashingFailed,
}

impl std::fmt::Display for P2pDownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidManifest(reason) => write!(f, "invalid artifact manifest: {reason}"),
            Self::NoLiveSource { offset } => {
                write!(f, "no live source for the chunk at offset {offset}")
            }
            Self::SourcesExhausted { offset, attempted } => write!(
                f,
                "{attempted} authorized source(s) failed for the chunk at offset {offset}"
            ),
            Self::ControlPlane(reason) => write!(f, "source control call failed: {reason}"),
            Self::ArtifactDigestMismatch => {
                f.write_str("assembled artifact does not match its manifest digest")
            }
            Self::HashingFailed => f.write_str("artifact digest verification did not complete"),
        }
    }
}

impl std::error::Error for P2pDownloadError {}

/// Nodepool's discovery and lease authority. It returns metadata and
/// capabilities only; chunk bytes never come back through this trait.
#[tonic::async_trait]
pub trait P2pControlPlane: Send + Sync {
    async fn list_sources(
        &self,
        request: HcodeArtifactChunkDownload,
    ) -> Result<Vec<HcodeSourceAvailability>, String>;

    async fn issue_lease(
        &self,
        request: IssueHcodeReadLeaseRequest,
    ) -> Result<HcodeArtifactReadLease, String>;

    /// Metadata-only authorization of one chunk for the current assignment. It is
    /// required before cached bytes are used. A control plane that cannot give it
    /// disables the cache and leaves the peer path unchanged.
    async fn authorize_chunk(
        &self,
        _request: HcodeArtifactChunkDownload,
    ) -> Result<HcodeArtifactChunkAuthorization, String> {
        Err("chunk authorization is not supported".into())
    }
}

/// The data plane of one source. The implementation must send only the
/// purpose-separated read token from the lease, never the execution token.
#[tonic::async_trait]
pub trait P2pPeerReader: Send + Sync {
    async fn read_chunk(
        &self,
        overlay_ipv4: &str,
        port: u32,
        source_id: &str,
        read_token: &str,
    ) -> Result<Vec<u8>, String>;
}

/// Production control plane. Every call goes to Nodepool; no successful
/// discovery or lease is cached.
pub struct NodepoolP2pControl {
    endpoint: Arc<Mutex<String>>,
    require_external_overlay: bool,
    connection: ChannelSlot,
}

/// The last channel and the address it was opened for. A chunk takes several calls, so
/// opening a connection for each would dominate small reads. A channel reconnects by itself.
#[derive(Default)]
struct ChannelSlot(Mutex<Option<(String, Channel)>>);

impl ChannelSlot {
    fn get(&self, address: &str) -> Option<Channel> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|(kept, _)| kept == address)
            .map(|(_, channel)| channel.clone())
    }

    fn set(&self, address: String, channel: &Channel) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) =
            Some((address, channel.clone()));
    }
}

impl NodepoolP2pControl {
    #[must_use]
    pub fn new_shared(endpoint: Arc<Mutex<String>>, require_external_overlay: bool) -> Self {
        Self {
            endpoint,
            require_external_overlay,
            connection: ChannelSlot::default(),
        }
    }

    async fn client(&self) -> Result<HcodeArtifactReadLeaseServiceClient<Channel>, String> {
        Ok(HcodeArtifactReadLeaseServiceClient::new(
            self.channel().await?,
        ))
    }

    async fn channel(&self) -> Result<Channel, String> {
        let configured = self
            .endpoint
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let endpoint = if self.require_external_overlay {
            hivemind_client_runtime::external_overlay_endpoint(
                hivemind_client_runtime::ClientRole::Worker,
                &configured,
            )
            .await
            .map_err(|error| error.to_string())?
        } else {
            configured
        };
        if endpoint.trim().is_empty() {
            return Err("Nodepool endpoint is not ready".into());
        }
        let address = nodepool_endpoint(&endpoint);
        if let Some(channel) = self.connection.get(&address) {
            return Ok(channel);
        }
        let channel = Endpoint::from_shared(address.clone())
            .map_err(|error| error.to_string())?
            .connect_timeout(CONNECT_TIMEOUT)
            .connect()
            .await
            .map_err(|error| error.to_string())?;
        self.connection.set(address, &channel);
        Ok(channel)
    }
}

#[tonic::async_trait]
impl P2pControlPlane for NodepoolP2pControl {
    async fn list_sources(
        &self,
        request: HcodeArtifactChunkDownload,
    ) -> Result<Vec<HcodeSourceAvailability>, String> {
        let response = tokio::time::timeout(CONTROL_TIMEOUT, async {
            let mut client = self.client().await?;
            client
                .list_read_sources(request)
                .await
                .map_err(|status| format!("{:?}", status.code()))
        })
        .await
        .map_err(|_| "source discovery timed out".to_owned())??;
        Ok(response.into_inner().sources)
    }

    async fn issue_lease(
        &self,
        request: IssueHcodeReadLeaseRequest,
    ) -> Result<HcodeArtifactReadLease, String> {
        let response = tokio::time::timeout(CONTROL_TIMEOUT, async {
            let mut client = self.client().await?;
            client
                .issue_read_lease(request)
                .await
                .map_err(|status| format!("{:?}", status.code()))
        })
        .await
        .map_err(|_| "read lease request timed out".to_owned())??;
        Ok(response.into_inner())
    }

    async fn authorize_chunk(
        &self,
        request: HcodeArtifactChunkDownload,
    ) -> Result<HcodeArtifactChunkAuthorization, String> {
        let response = tokio::time::timeout(CONTROL_TIMEOUT, async {
            let mut client = hivemind_proto::general_compute_artifact_service_client::GeneralComputeArtifactServiceClient::new(
                self.channel().await?,
            );
            client
                .authorize_hcode_chunk(request)
                .await
                .map_err(|status| format!("{:?}", status.code()))
        })
        .await
        .map_err(|_| "chunk authorization timed out".to_owned())??;
        Ok(response.into_inner())
    }
}

/// Turns a validated overlay `ip:port` target into the address this process
/// dials. On Windows the embedded userspace VPN has no OS route to the overlay,
/// so its outbound TCP goes through a local bridge. Elsewhere the target is used.
#[tonic::async_trait]
pub trait OverlayDial: Send + Sync {
    async fn dial_address(&self, overlay_target: &str) -> Result<String, String>;
}

/// Worker dialer. It asks the process's VPN session for a bridge to the target.
pub struct UserspaceOverlayDial;

#[tonic::async_trait]
impl OverlayDial for UserspaceOverlayDial {
    async fn dial_address(&self, overlay_target: &str) -> Result<String, String> {
        hivemind_client_runtime::userspace_tcp_bridge(
            hivemind_client_runtime::ClientRole::Worker,
            overlay_target,
        )
        .await
        .map_err(|error| error.to_string())
    }
}

/// Production overlay reader. The address comes only from a Nodepool lease and
/// must be a canonical overlay IPv4 on the fixed artifact port. Only a validated
/// target reaches the dialer.
pub struct OverlayPeerReader {
    dial: Arc<dyn OverlayDial>,
    connection: ChannelSlot,
}

impl OverlayPeerReader {
    #[must_use]
    pub fn new(dial: Arc<dyn OverlayDial>) -> Self {
        Self {
            dial,
            connection: ChannelSlot::default(),
        }
    }

    /// Reader for a Worker process, using the process's VPN session to dial.
    #[must_use]
    pub fn for_worker() -> Self {
        Self::new(Arc::new(UserspaceOverlayDial))
    }
}

#[tonic::async_trait]
impl P2pPeerReader for OverlayPeerReader {
    async fn read_chunk(
        &self,
        overlay_ipv4: &str,
        port: u32,
        source_id: &str,
        read_token: &str,
    ) -> Result<Vec<u8>, String> {
        let target = overlay_target(overlay_ipv4, port)?;
        let address = self.dial.dial_address(&target).await?;
        let channel = match self.connection.get(&address) {
            Some(channel) => channel,
            None => {
                let channel = Endpoint::from_shared(format!("http://{address}"))
                    .map_err(|error| error.to_string())?
                    .connect_timeout(CONNECT_TIMEOUT)
                    .timeout(READ_TIMEOUT)
                    .connect()
                    .await
                    .map_err(|error| error.to_string())?;
                self.connection.set(address, &channel);
                channel
            }
        };
        let mut client = HcodeArtifactPeerServiceClient::new(channel)
            .max_encoding_message_size(8192)
            .max_decoding_message_size(CHUNK_BYTES + 1024);
        let response = client
            .read_chunk(HcodePeerReadRequest {
                source_id: source_id.to_owned(),
                token: read_token.to_owned(),
            })
            .await
            .map_err(|status| format!("{:?}", status.code()))?;
        Ok(response.into_inner().bytes)
    }
}

/// Validates a Nodepool-issued overlay address and returns its `ip:port` target.
fn overlay_target(overlay_ipv4: &str, port: u32) -> Result<String, String> {
    let ip = Ipv4Addr::from_str(overlay_ipv4).map_err(|_| "source address is not IPv4")?;
    let overlay_network = u32::from(Ipv4Addr::new(100, 64, 0, 0));
    if u32::from(ip) & 0xffc0_0000 != overlay_network || ip.to_string() != overlay_ipv4 {
        return Err("source address is outside the overlay".into());
    }
    if port != HCODE_SOURCE_PORT {
        return Err("source port is not the overlay artifact port".into());
    }
    Ok(format!("{ip}:{HCODE_SOURCE_PORT}"))
}

/// Downloads one artifact from authorized peers. Each chunk is verified before
/// it is appended, and the complete artifact is verified before it is returned.
pub async fn download_artifact(
    control: &dyn P2pControlPlane,
    peers: &dyn P2pPeerReader,
    token: &str,
    task_id: &str,
    artifact: &ArtifactManifest,
) -> Result<Vec<u8>, P2pDownloadError> {
    download_artifact_cached(
        control,
        peers,
        None,
        DownloadPolicy::SINGLE,
        token,
        task_id,
        artifact,
    )
    .await
}

/// Like `download_artifact`, with an optional chunk cache. A cached chunk is used
/// only after Nodepool authorizes that chunk for the current assignment and the
/// authorization repeats the manifest digests. Everything else, including a miss,
/// a corrupt entry or a refused authorization, takes the normal peer path.
pub async fn download_artifact_cached(
    control: &dyn P2pControlPlane,
    peers: &dyn P2pPeerReader,
    cache: Option<&Arc<ChunkCache>>,
    policy: DownloadPolicy,
    token: &str,
    task_id: &str,
    artifact: &ArtifactManifest,
) -> Result<Vec<u8>, P2pDownloadError> {
    validate_layout(artifact)?;
    let next = AtomicUsize::new(0);
    let parts = Mutex::new(vec![None; artifact.chunks.len()]);
    // Each lane takes the next chunk until none is left. The first failure stops them all.
    let lane = |number: usize| {
        let (next, parts) = (&next, &parts);
        async move {
            while number < policy.lanes.max(1) {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(chunk) = artifact.chunks.get(index) else {
                    break;
                };
                let payload = fetch_chunk(
                    control, peers, cache, policy, token, task_id, artifact, chunk,
                )
                .await?;
                parts.lock().unwrap_or_else(|error| error.into_inner())[index] = Some(payload);
            }
            Ok::<(), P2pDownloadError>(())
        }
    };
    tokio::try_join!(lane(0), lane(1), lane(2), lane(3))?;
    let mut bytes = Vec::with_capacity(artifact.size_bytes as usize);
    for part in parts
        .into_inner()
        .unwrap_or_else(|error| error.into_inner())
    {
        bytes.extend_from_slice(&part.ok_or(P2pDownloadError::ArtifactDigestMismatch)?);
    }
    let (bytes, digest) = tokio::task::spawn_blocking(move || {
        let digest = sha256_digest(&bytes);
        (bytes, digest)
    })
    .await
    .map_err(|_| P2pDownloadError::HashingFailed)?;
    if bytes.len() as u64 != artifact.size_bytes || digest != artifact.sha256 {
        return Err(P2pDownloadError::ArtifactDigestMismatch);
    }
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_chunk(
    control: &dyn P2pControlPlane,
    peers: &dyn P2pPeerReader,
    cache: Option<&Arc<ChunkCache>>,
    policy: DownloadPolicy,
    token: &str,
    task_id: &str,
    artifact: &ArtifactManifest,
    chunk: &ArtifactChunk,
) -> Result<Vec<u8>, P2pDownloadError> {
    if let Some(payload) = cached_chunk(control, cache, token, task_id, artifact, chunk).await {
        return Ok(payload);
    }
    let mut round = 1;
    let payload = loop {
        match download_chunk(control, peers, token, task_id, artifact, chunk).await {
            Ok(payload) => break payload,
            Err(P2pDownloadError::InvalidManifest(reason)) => {
                return Err(P2pDownloadError::InvalidManifest(reason))
            }
            Err(error) if round >= policy.rounds => return Err(error),
            Err(_) => {
                round += 1;
                tokio::time::sleep(policy.pause).await;
            }
        }
    };
    if let Some(cache) = cache {
        let cache = Arc::clone(cache);
        let (digest, stored) = (chunk.sha256.clone(), payload.clone());
        // Hashing and disk writes must not block the async executor.
        let _ = tokio::task::spawn_blocking(move || cache.put(&digest, &stored)).await;
    }
    Ok(payload)
}
async fn download_chunk(
    control: &dyn P2pControlPlane,
    peers: &dyn P2pPeerReader,
    token: &str,
    task_id: &str,
    artifact: &ArtifactManifest,
    chunk: &ArtifactChunk,
) -> Result<Vec<u8>, P2pDownloadError> {
    let offset = chunk.offset;
    let coordinate = HcodeArtifactChunkDownload {
        token: token.to_owned(),
        task_id: task_id.to_owned(),
        artifact_id: artifact.artifact_id.clone(),
        offset: i64::try_from(offset)
            .map_err(|_| P2pDownloadError::InvalidManifest("chunk offset"))?,
    };
    let sources = control
        .list_sources(coordinate.clone())
        .await
        .map_err(P2pDownloadError::ControlPlane)?;
    // Read after the answer: a source that expired while Nodepool replied is not live.
    let now = Utc::now().timestamp_millis();
    let candidates: Vec<HcodeSourceAvailability> = sources
        .into_iter()
        .filter(|source| is_live(source, task_id, artifact, now))
        .take(MAX_SOURCES_PER_CHUNK)
        .collect();
    if candidates.is_empty() {
        return Err(P2pDownloadError::NoLiveSource { offset });
    }
    let mut attempted = 0;
    for candidate in &candidates {
        let Some(registration) = candidate.source.as_ref() else {
            continue;
        };
        attempted += 1;
        let request = IssueHcodeReadLeaseRequest {
            chunk: Some(coordinate.clone()),
            source_id: registration.source_id.clone(),
        };
        let Ok(lease) = control.issue_lease(request).await else {
            continue;
        };
        if !lease_binds(&lease, registration, task_id, artifact, chunk, now) {
            continue;
        }
        let Ok(payload) = peers
            .read_chunk(
                &lease.overlay_ipv4,
                lease.port,
                &registration.source_id,
                &lease.token,
            )
            .await
        else {
            continue;
        };
        if payload.len() as u64 == chunk.size_bytes && sha256_digest(&payload) == chunk.sha256 {
            return Ok(payload);
        }
    }
    Err(P2pDownloadError::SourcesExhausted { offset, attempted })
}

async fn cached_chunk(
    control: &dyn P2pControlPlane,
    cache: Option<&Arc<ChunkCache>>,
    token: &str,
    task_id: &str,
    artifact: &ArtifactManifest,
    chunk: &ArtifactChunk,
) -> Option<Vec<u8>> {
    let cache = cache?;
    let coordinate = HcodeArtifactChunkDownload {
        token: token.to_owned(),
        task_id: task_id.to_owned(),
        artifact_id: artifact.artifact_id.clone(),
        offset: i64::try_from(chunk.offset).ok()?,
    };
    // Authorization comes first, so a cached chunk is never served for a task
    // whose assignment is gone, whatever is on disk.
    let authorization = control.authorize_chunk(coordinate).await.ok()?;
    let matches = authorization.artifact_sha256 == artifact.sha256
        && same_u64(artifact.size_bytes, authorization.artifact_size_bytes)
        && authorization.chunk_sha256 == chunk.sha256
        && same_u64(chunk.size_bytes, authorization.chunk_size_bytes);
    if !matches {
        return None;
    }
    let cache = Arc::clone(cache);
    let (digest, size) = (chunk.sha256.clone(), chunk.size_bytes);
    tokio::task::spawn_blocking(move || cache.get(&digest, size))
        .await
        .ok()?
}

fn is_live(
    availability: &HcodeSourceAvailability,
    task_id: &str,
    artifact: &ArtifactManifest,
    now: i64,
) -> bool {
    let Some(registration) = availability.source.as_ref() else {
        return false;
    };
    registration.task_id == task_id
        && registration.artifact_id == artifact.artifact_id
        && registration.artifact_sha256 == artifact.sha256
        && same_u64(artifact.size_bytes, registration.artifact_size_bytes)
        && registration.port == HCODE_SOURCE_PORT
        && registration.expires_at_unix_ms > now
        && availability.available_until_unix_ms > now
}

/// Every field of the lease must repeat the registration, the task, the
/// artifact, the chunk coordinate and its digests. A signed token alone is not
/// enough, so a mismatched lease never reaches the peer.
fn lease_binds(
    lease: &HcodeArtifactReadLease,
    registration: &HcodeSourceRegistration,
    task_id: &str,
    artifact: &ArtifactManifest,
    chunk: &ArtifactChunk,
    now: i64,
) -> bool {
    let Some(authorization) = lease.authorization.as_ref() else {
        return false;
    };
    let Some(scope) = authorization.chunk.as_ref() else {
        return false;
    };
    lease.port == HCODE_SOURCE_PORT
        && lease.overlay_ipv4 == registration.overlay_ipv4
        && !lease.token.is_empty()
        && authorization.source_id == registration.source_id
        && authorization.registration_id == registration.registration_id
        && authorization.task_id == task_id
        && authorization.artifact_id == artifact.artifact_id
        && authorization.offset == chunk.offset
        && authorization.expires_at_unix_ms > now
        && scope.artifact_sha256 == artifact.sha256
        && same_u64(artifact.size_bytes, scope.artifact_size_bytes)
        && scope.chunk_sha256 == chunk.sha256
        && same_u64(chunk.size_bytes, scope.chunk_size_bytes)
}

fn validate_layout(artifact: &ArtifactManifest) -> Result<(), P2pDownloadError> {
    if artifact.size_bytes == 0
        || artifact.size_bytes > MAX_FILE_BYTES
        || artifact.chunks.is_empty()
    {
        return Err(P2pDownloadError::InvalidManifest(
            "artifact size or chunk count",
        ));
    }
    let mut expected_offset = 0_u64;
    for chunk in &artifact.chunks {
        if chunk.offset != expected_offset
            || chunk.size_bytes == 0
            || chunk.size_bytes > CHUNK_BYTES as u64
        {
            return Err(P2pDownloadError::InvalidManifest("chunk layout"));
        }
        expected_offset = expected_offset
            .checked_add(chunk.size_bytes)
            .ok_or(P2pDownloadError::InvalidManifest("chunk layout"))?;
    }
    if expected_offset != artifact.size_bytes {
        return Err(P2pDownloadError::InvalidManifest(
            "chunks do not cover the artifact",
        ));
    }
    Ok(())
}

fn same_u64(value: u64, expected: i64) -> bool {
    i64::try_from(value).is_ok_and(|value| value == expected)
}

#[cfg(test)]
mod tests;
