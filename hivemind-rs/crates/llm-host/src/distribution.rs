//! Moving files between Workers: fetching the models and backend packages a Worker needs from its peers,
//! and offering the ones it holds.
//!
//! Peers are found through Nodepool's swarm tracker. A file is trusted only after its metainfo matches the
//! signed catalog and the whole downloaded file matches the catalog's digest. A Worker that holds a complete
//! file serves it through one listener, and announces that it is a seed.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hivemind_llm_runtime::sha256_file;
use hivemind_model_catalog::sha256_hex;
use hivemind_model_swarm::{
    download, DownloadOptions, Metainfo, SeedHub, SeedServer, DEFAULT_MAX_CONNECTIONS,
};
use hivemind_proto::model_swarm_tracker_service_client::ModelSwarmTrackerServiceClient;
use hivemind_proto::{
    AnnounceModelPeerRequest, GetModelPeersRequest, ModelDownloadSource, ReportModelDownloadRequest,
};
use rand::RngCore;

/// The suffix of a metainfo file. The file is named by the infohash it describes.
pub const METAINFO_SUFFIX: &str = ".metainfo";
/// How often a Worker re-announces the files it holds. Nodepool drops an announce after 180 seconds.
pub const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(60);

/// How soon the announcer looks again while this Worker has no address for peers.
const ADDRESS_RETRY: Duration = Duration::from_secs(5);
/// Most peers asked for at once.
const PEER_LIMIT: u32 = 32;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The identity this Worker registered under: its token and Worker ID. `None` before registration.
pub type IdentitySource = Arc<dyn Fn() -> Option<(String, String)> + Send + Sync>;

/// A file the Worker needs from the swarm: a model's GGUF file or a backend package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// What the file is, for logs and status: a model id or a backend id.
    pub label: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub metainfo_sha256: String,
    pub infohash: String,
    pub piece_length: u32,
}

/// Reasons a file cannot be fetched, offered, or announced.
#[derive(Debug, thiserror::Error)]
pub enum DistributionError {
    #[error("file error: {0}")]
    Io(String),
    #[error("the metainfo for {0} is missing or unreadable: {1}")]
    Metainfo(String, String),
    #[error("the metainfo for {0} does not match the signed catalog")]
    MetainfoMismatch(String),
    #[error("no peer is sharing {0} right now")]
    NoPeers(String),
    #[error("the download of {0} failed: {1}")]
    Download(String, String),
    #[error("the downloaded {0} does not match the signed catalog's digest")]
    DigestMismatch(String),
    #[error("Nodepool: {0}")]
    Nodepool(String),
    #[error("the file for {0} cannot be offered: {1}")]
    Offer(String, String),
}

fn io_error(error: std::io::Error) -> DistributionError {
    DistributionError::Io(error.to_string())
}

/// Reads the metainfo for `artifact` from `metainfo_dir` and checks it against the catalog: its digest, its
/// infohash, piece length, length, and file name must all be the ones the catalog pins.
pub fn load_metainfo(
    metainfo_dir: &Path,
    artifact: &Artifact,
) -> Result<Metainfo, DistributionError> {
    let path = metainfo_dir.join(format!("{}{METAINFO_SUFFIX}", artifact.infohash));
    let bytes = std::fs::read(&path)
        .map_err(|error| DistributionError::Metainfo(artifact.label.clone(), error.to_string()))?;
    if sha256_hex(&bytes) != artifact.metainfo_sha256 {
        return Err(DistributionError::MetainfoMismatch(artifact.label.clone()));
    }
    let metainfo = Metainfo::parse(&bytes)
        .map_err(|error| DistributionError::Metainfo(artifact.label.clone(), error.to_string()))?;
    if metainfo.infohash_hex() != artifact.infohash
        || metainfo.piece_length() != artifact.piece_length
        || metainfo.length() != artifact.size_bytes
        || metainfo.name() != artifact.file_name
    {
        return Err(DistributionError::MetainfoMismatch(artifact.label.clone()));
    }
    Ok(metainfo)
}

/// Whether the file at `path` has the given size and SHA-256. A file that cannot be read does not match.
#[must_use]
pub fn file_matches(path: &Path, size: u64, sha256: &str) -> bool {
    match sha256_file(path) {
        Ok((found_size, digest)) => found_size == size && digest == sha256,
        Err(_) => false,
    }
}

/// Who sent how much of a file.
pub type Sources = Vec<(SocketAddr, u64)>;

/// Downloads the file for `artifact` from `peers` into `destination`, then checks the whole file against the
/// catalog. A file already at `destination` that matches is kept. A partial download resumes where it stopped.
pub async fn fetch(
    artifact: &Artifact,
    metainfo: &Metainfo,
    destination: &Path,
    peers: &[SocketAddr],
    download_limit: Option<u64>,
) -> Result<Sources, DistributionError> {
    if destination.is_file() {
        if file_matches(destination, artifact.size_bytes, &artifact.sha256) {
            return Ok(Vec::new());
        }
        std::fs::remove_file(destination).map_err(io_error)?;
    }
    if peers.is_empty() {
        return Err(DistributionError::NoPeers(artifact.label.clone()));
    }
    // A new Worker's store is empty, down to its directories.
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(io_error)?;
    }
    let options = DownloadOptions {
        max_bytes_per_sec: download_limit,
        ..DownloadOptions::default()
    };
    let report = download(metainfo, peers, destination, options)
        .await
        .map_err(|error| DistributionError::Download(artifact.label.clone(), error.to_string()))?;
    if !file_matches(destination, artifact.size_bytes, &artifact.sha256) {
        let _ = std::fs::remove_file(destination);
        return Err(DistributionError::DigestMismatch(artifact.label.clone()));
    }
    Ok(report.sources)
}

/// This Worker's connection to Nodepool's swarm tracker. Each call dials Nodepool, as the status reporter does.
pub struct SwarmClient {
    endpoint: Arc<Mutex<String>>,
    identity: IdentitySource,
    dialer: Option<crate::layers::LayerDialer>,
    /// The address Nodepool listed, for each address the dialer gave for it.
    listed: Mutex<BTreeMap<SocketAddr, SocketAddr>>,
}

impl SwarmClient {
    /// `endpoint` is Nodepool's address, read on every call because it can change. `dialer` turns overlay addresses
    /// into ones this process can connect to: with the built-in overlay the system has no route to them.
    #[must_use]
    pub fn new(
        endpoint: Arc<Mutex<String>>,
        identity: IdentitySource,
        dialer: Option<crate::layers::LayerDialer>,
    ) -> Self {
        Self {
            endpoint,
            identity,
            dialer,
            listed: Mutex::new(BTreeMap::new()),
        }
    }

    async fn connect(
        &self,
    ) -> Result<
        (
            ModelSwarmTrackerServiceClient<tonic::transport::Channel>,
            String,
            String,
        ),
        DistributionError,
    > {
        let (token, worker_id) = (self.identity)().ok_or_else(|| {
            DistributionError::Nodepool("this Worker is not registered yet".to_owned())
        })?;
        let address = self
            .endpoint
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .trim()
            .to_owned();
        if address.is_empty() {
            return Err(DistributionError::Nodepool(
                "no Nodepool address is set".to_owned(),
            ));
        }
        let url = if address.starts_with("http://") || address.starts_with("https://") {
            address
        } else {
            format!("http://{address}")
        };
        let channel = tonic::transport::Endpoint::from_shared(url)
            .map_err(|error| DistributionError::Nodepool(error.to_string()))?
            .connect_timeout(CONNECT_TIMEOUT)
            .connect()
            .await
            .map_err(|error| DistributionError::Nodepool(error.to_string()))?;
        Ok((
            ModelSwarmTrackerServiceClient::new(channel),
            token,
            worker_id,
        ))
    }

    /// The peers Nodepool lists for `infohash`. Nodepool orders them with same-owner LAN peers first, then seeds.
    pub async fn peers(&self, infohash: &str) -> Result<Vec<SocketAddr>, DistributionError> {
        let (mut client, token, worker_id) = self.connect().await?;
        let reply = client
            .get_model_peers(GetModelPeersRequest {
                token,
                worker_id,
                infohash: infohash.to_owned(),
                limit: PEER_LIMIT,
            })
            .await
            .map_err(|status| DistributionError::Nodepool(status.message().to_owned()))?
            .into_inner();
        if !reply.success {
            return Err(DistributionError::Nodepool(reply.status_message));
        }
        let listed = reply
            .peers
            .iter()
            .filter_map(|peer| peer.peer_addr.parse::<SocketAddr>().ok());
        let Some(dialer) = &self.dialer else {
            return Ok(listed.collect());
        };
        let mut peers = Vec::new();
        for peer in listed {
            match dialer(peer.to_string()).await {
                Ok(address) => {
                    if let Ok(address) = address.parse::<SocketAddr>() {
                        self.listed
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(address, peer);
                        peers.push(address);
                    }
                }
                Err(error) => tracing::debug!(%peer, %error, "a peer cannot be reached"),
            }
        }
        Ok(peers)
    }

    /// Tells Nodepool which peers sent a file. Only the uploaders gain from it, so a failure is just logged.
    pub async fn credit(&self, infohash: &str, sources: Sources) {
        if sources.is_empty() {
            return;
        }
        let sources = {
            let listed = self.listed.lock().unwrap_or_else(PoisonError::into_inner);
            sources
                .into_iter()
                .map(|(address, bytes)| ModelDownloadSource {
                    peer_addr: listed.get(&address).unwrap_or(&address).to_string(),
                    bytes,
                })
                .collect()
        };
        let reported = async {
            let (mut client, token, worker_id) = self.connect().await?;
            client
                .report_model_download(ReportModelDownloadRequest {
                    token,
                    worker_id,
                    infohash: infohash.to_owned(),
                    sources,
                })
                .await
                .map_err(|status| DistributionError::Nodepool(status.message().to_owned()))
        };
        if let Err(error) = reported.await {
            tracing::debug!(%error, "the peers a file came from could not be reported");
        }
    }

    /// Tells Nodepool this Worker holds `infohash` and serves it at `peer_addr`. `bytes_left` is zero for a
    /// seed. Returns whether Nodepool counts this Worker as a seed of the file.
    pub async fn announce(
        &self,
        infohash: &str,
        peer_addr: SocketAddr,
        bytes_left: u64,
    ) -> Result<bool, DistributionError> {
        let (mut client, token, worker_id) = self.connect().await?;
        let reply = client
            .announce_model_peer(AnnounceModelPeerRequest {
                token,
                worker_id,
                infohash: infohash.to_owned(),
                peer_addr: peer_addr.to_string(),
                lan_addr: String::new(),
                bytes_left,
                stopped: false,
            })
            .await
            .map_err(|status| DistributionError::Nodepool(status.message().to_owned()))?
            .into_inner();
        if !reply.success {
            return Err(DistributionError::Nodepool(reply.status_message));
        }
        Ok(reply.seeding_eligible)
    }
}

/// A file this Worker serves, and what it needs to serve it again.
struct Held {
    label: String,
    metainfo: Metainfo,
    file: PathBuf,
}

/// Gives the address peers dial for this Worker's files, or `None` while it has none.
pub type SeedAddress = Arc<dyn Fn() -> Option<SocketAddr> + Send + Sync>;

/// The complete files this Worker serves to the swarm, through one listener.
pub struct Offer {
    hub: Arc<SeedHub>,
    advertise: SeedAddress,
    upload_limit: Mutex<Option<u64>>,
    held: Mutex<BTreeMap<[u8; 20], Held>>,
    added: tokio::sync::Notify,
}

impl Offer {
    /// `advertise` is the address peers dial. `upload_limit` is the most bytes per second served, `None` for no limit.
    #[must_use]
    pub fn new(hub: Arc<SeedHub>, advertise: SeedAddress, upload_limit: Option<u64>) -> Self {
        Self {
            hub,
            advertise,
            upload_limit: Mutex::new(upload_limit),
            held: Mutex::new(BTreeMap::new()),
            added: tokio::sync::Notify::new(),
        }
    }

    /// The address peers dial to reach this Worker's files, once there is one.
    #[must_use]
    pub fn advertise(&self) -> Option<SocketAddr> {
        (self.advertise)()
    }

    /// Starts serving `file`, which must be complete and match `metainfo`.
    pub fn offer(
        &self,
        label: &str,
        metainfo: Metainfo,
        file: PathBuf,
    ) -> Result<(), DistributionError> {
        let infohash = metainfo.infohash();
        let limit = *self
            .upload_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let seed = seed_for(&metainfo, &file, limit)
            .map_err(|error| DistributionError::Offer(label.to_owned(), error.to_string()))?;
        self.hub.add(seed);
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                infohash,
                Held {
                    label: label.to_owned(),
                    metainfo,
                    file,
                },
            );
        self.added.notify_one();
        Ok(())
    }

    /// Changes the upload limit and serves every held file with it from now on.
    pub fn set_upload_limit(&self, limit: Option<u64>) {
        *self
            .upload_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = limit;
        let held: Vec<(Metainfo, PathBuf)> = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|held| (held.metainfo.clone(), held.file.clone()))
            .collect();
        for (metainfo, file) in held {
            if let Ok(seed) = seed_for(&metainfo, &file, limit) {
                self.hub.add(seed);
            }
        }
    }

    /// The infohashes (lowercase hex) this Worker serves, in order.
    #[must_use]
    pub fn offered(&self) -> Vec<String> {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .map(hex::encode)
            .collect()
    }

    /// The labels of the files served, keyed by infohash, for status.
    #[must_use]
    pub fn labels(&self) -> BTreeMap<String, String> {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(infohash, held)| (hex::encode(infohash), held.label.clone()))
            .collect()
    }
}

fn seed_for(
    metainfo: &Metainfo,
    file: &Path,
    upload_limit: Option<u64>,
) -> Result<Arc<SeedServer>, std::io::Error> {
    let mut peer_id = [0u8; 20];
    peer_id[..8].copy_from_slice(b"-HMSEED-");
    rand::thread_rng().fill_bytes(&mut peer_id[8..]);
    SeedServer::with_upload_limit(
        metainfo.clone(),
        file.to_path_buf(),
        peer_id,
        DEFAULT_MAX_CONNECTIONS,
        upload_limit,
    )
}

/// Announces every file the offer holds now, again every `ANNOUNCE_INTERVAL`, and at once when a file is added: a model
/// takes requests only after its announce. Runs until the task is aborted.
/// A failed announce is logged and tried again next round.
pub fn spawn_announcer(client: Arc<SwarmClient>, offer: Arc<Offer>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(ANNOUNCE_INTERVAL);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                () = offer.added.notified() => {}
            }
            // The address is known soon after sign-in; waiting a whole interval for it would hide the files.
            let address = loop {
                match offer.advertise() {
                    Some(address) => break address,
                    None => tokio::time::sleep(ADDRESS_RETRY).await,
                }
            };
            for infohash in offer.offered() {
                if let Err(error) = client.announce(&infohash, address, 0).await {
                    tracing::warn!(%error, %infohash, "a file could not be announced to Nodepool; until it is, its model gets no requests");
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(length: u32) -> Vec<u8> {
        (0..length).map(|i| (i as u8).wrapping_mul(31)).collect()
    }

    /// Builds the artifact description and metainfo for a file, the way the catalog pins them.
    fn describe(dir: &Path, name: &str, bytes: &[u8]) -> (PathBuf, Artifact, Metainfo) {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write");
        let metainfo = Metainfo::from_file(&path, 16 << 10).expect("metainfo");
        let artifact = Artifact {
            label: name.to_owned(),
            file_name: name.to_owned(),
            size_bytes: bytes.len() as u64,
            sha256: sha256_hex(bytes),
            metainfo_sha256: sha256_hex(&metainfo.to_bytes()),
            infohash: metainfo.infohash_hex(),
            piece_length: 16 << 10,
        };
        (path, artifact, metainfo)
    }

    #[tokio::test]
    async fn a_file_fetched_from_a_seed_matches_the_catalog_digest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bytes = content(400_000);
        let (source, artifact, metainfo) = describe(dir.path(), "model.gguf", &bytes);

        let hub = SeedHub::new(8);
        let offer = Offer::new(hub.clone(), Arc::new(|| None), None);
        offer
            .offer(&artifact.label, metainfo.clone(), source)
            .expect("offered");
        assert_eq!(offer.offered(), vec![artifact.infohash.clone()]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let peer = listener.local_addr().expect("address");
        tokio::spawn(hub.clone().serve(listener));

        let target_dir = tempfile::tempdir().expect("tempdir");
        let destination = target_dir.path().join("not/yet/there/model.gguf");
        let sources = fetch(&artifact, &metainfo, &destination, &[peer], None)
            .await
            .expect("fetched");
        assert_eq!(sources, [(peer, 400_000)]);
        assert_eq!(std::fs::read(&destination).expect("read"), bytes);
        assert!(file_matches(
            &destination,
            artifact.size_bytes,
            &artifact.sha256
        ));
    }

    #[tokio::test]
    async fn a_fetch_with_no_peers_says_so_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_, artifact, metainfo) = describe(dir.path(), "model.gguf", &content(100_000));
        let destination = dir.path().join("elsewhere.gguf");
        assert!(matches!(
            fetch(&artifact, &metainfo, &destination, &[], None).await,
            Err(DistributionError::NoPeers(_))
        ));
        assert!(!destination.exists());
    }

    #[test]
    fn a_metainfo_that_does_not_match_the_catalog_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_, mut artifact, metainfo) = describe(dir.path(), "model.gguf", &content(100_000));
        std::fs::write(
            dir.path()
                .join(format!("{}{METAINFO_SUFFIX}", artifact.infohash)),
            metainfo.to_bytes(),
        )
        .expect("store metainfo");
        artifact.metainfo_sha256 = "0".repeat(64);
        assert!(
            load_metainfo(dir.path(), &artifact).is_err(),
            "a digest the catalog does not pin is refused"
        );
        artifact.metainfo_sha256 = sha256_hex(&metainfo.to_bytes());
        assert!(load_metainfo(dir.path(), &artifact).is_ok());
        artifact.size_bytes += 1;
        assert!(matches!(
            load_metainfo(dir.path(), &artifact),
            Err(DistributionError::MetainfoMismatch(_))
        ));
    }

    #[test]
    fn a_file_of_the_wrong_size_does_not_match() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bytes = content(1_000);
        let (path, artifact, _) = describe(dir.path(), "model.gguf", &bytes);
        assert!(file_matches(&path, artifact.size_bytes, &artifact.sha256));
        assert!(!file_matches(
            &path,
            artifact.size_bytes + 1,
            &artifact.sha256
        ));
        assert!(!file_matches(
            &dir.path().join("missing"),
            1,
            &artifact.sha256
        ));
    }

    #[test]
    fn an_upload_limit_change_keeps_the_held_files_served() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, _, metainfo) = describe(dir.path(), "model.gguf", &content(50_000));
        let hub = SeedHub::new(4);
        let offer = Offer::new(hub.clone(), Arc::new(|| None), Some(1 << 20));
        offer
            .offer("model", metainfo.clone(), path)
            .expect("offered");
        offer.set_upload_limit(None);
        assert_eq!(hub.infohashes(), vec![metainfo.infohash()]);
        assert_eq!(
            offer
                .labels()
                .get(&metainfo.infohash_hex())
                .map(String::as_str),
            Some("model")
        );
    }
}
