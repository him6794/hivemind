use super::*;
use crate::owner::tests::{Fixture, ARTIFACT, OWNER_TOKEN, TASK};
use std::sync::atomic::{AtomicBool, Ordering};

/// Stands in for the overlay: the exposed port is loopback, and Nodepool dials it directly.
struct Loopback {
    fixture: Arc<Fixture>,
    online: AtomicBool,
    /// Whether Nodepool can reach the exposed port.
    reachable: bool,
    uploads: Mutex<Vec<(u64, usize)>>,
}

#[tonic::async_trait]
impl Overlay for Loopback {
    async fn session(&self) -> Option<OverlaySession> {
        self.online.load(Ordering::SeqCst).then(|| OverlaySession {
            id: "one".into(),
            nodepool: self.fixture.endpoint(),
            client_label: "owner-host".into(),
        })
    }

    async fn expose(&self, overlay_port: u16, local_port: u16) -> Result<()> {
        assert_eq!(overlay_port, OVERLAY_PORT);
        let port = if self.reachable { local_port } else { 1 };
        self.fixture
            .set_peer_url(format!("http://127.0.0.1:{port}"));
        Ok(())
    }

    async fn upload(
        &self,
        token: &str,
        task_id: &str,
        artifact_id: &str,
        offset: u64,
        sha256: &str,
        bytes: Vec<u8>,
    ) -> Result<()> {
        assert_eq!((token, task_id, artifact_id), (OWNER_TOKEN, TASK, ARTIFACT));
        assert_eq!(sha256_digest(&bytes), sha256);
        self.uploads.lock().unwrap().push((offset, bytes.len()));
        Ok(())
    }
}

struct Rig {
    fixture: Arc<Fixture>,
    overlay: Arc<Loopback>,
    root: PathBuf,
}

impl Rig {
    async fn new(reachable: bool) -> Self {
        let fixture = Arc::new(Fixture::start().await);
        let overlay = Arc::new(Loopback {
            fixture: fixture.clone(),
            online: AtomicBool::new(true),
            reachable,
            uploads: Mutex::default(),
        });
        let root = std::env::temp_dir().join(format!("owner-host-{}", uuid::Uuid::new_v4()));
        Self {
            fixture,
            overlay,
            root,
        }
    }

    fn open(&self) -> Arc<OwnerHost> {
        Arc::new(
            OwnerHost::open(
                self.root.clone(),
                DEFAULT_QUOTA_BYTES,
                &self.fixture.public,
                self.overlay.clone(),
            )
            .unwrap(),
        )
    }

    fn prepare(&self, host: &OwnerHost, peer_only: bool) {
        host.prepare(
            "alice",
            OWNER_TOKEN,
            TASK,
            vec![self.fixture.manifest.clone()],
            peer_only,
        )
        .unwrap();
    }

    fn send(&self, host: &OwnerHost) {
        for chunk in &self.fixture.manifest.chunks {
            let start = chunk.offset as usize;
            let bytes = &self.fixture.bytes[start..start + chunk.size_bytes as usize];
            assert!(host
                .put_chunk(TASK, ARTIFACT, chunk.offset, &chunk.sha256, bytes)
                .unwrap());
        }
    }

    fn files(&self) -> usize {
        std::fs::read_dir(&self.root).unwrap().count()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..600 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test]
async fn a_submitted_file_is_served_from_disk_and_deleted_when_the_task_ends() {
    let rig = Rig::new(true).await;
    let host = rig.open();
    tokio::spawn(host.clone().run());
    rig.prepare(&host, true);
    assert!(!host
        .put_chunk("another-task", ARTIFACT, 0, "sha256:x", b"x")
        .unwrap());
    let first = &rig.fixture.manifest.chunks[0];
    assert!(host
        .put_chunk(TASK, ARTIFACT, 0, &first.sha256, b"not these bytes")
        .is_err());
    assert_eq!(
        rig.fixture.probes(),
        0,
        "an incomplete file is never offered"
    );
    rig.send(&host);
    eventually("Nodepool verified the file through this host", || {
        rig.fixture.validations() == 1
    })
    .await;
    eventually("the round is recorded", || host.problem(TASK).is_none()).await;
    assert!(rig.overlay.uploads.lock().unwrap().is_empty());

    rig.fixture.end_task();
    host.wake.notify_one();
    eventually("the files are deleted", || rig.files() == 0).await;
}

#[tokio::test]
async fn files_survive_a_restart_and_wait_for_their_owner_to_return() {
    let rig = Rig::new(true).await;
    let first = rig.open();
    rig.prepare(&first, true);
    rig.send(&first);
    drop(first);

    let host = rig.open();
    tokio::spawn(host.clone().run());
    host.wake.notify_one();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.fixture.probes(), 0, "no token is kept on disk");
    host.note_token("mallory", "other");
    host.note_token("alice", "forged-or-expired");
    host.note_token("alice", OWNER_TOKEN);
    eventually("served again", || rig.fixture.validations() == 1).await;
}

#[tokio::test]
async fn a_damaged_or_abandoned_store_entry_is_not_served() {
    let rig = Rig::new(true).await;
    let host = rig.open();
    rig.prepare(&host, true);
    rig.send(&host);
    drop(host);
    let entry = std::fs::read_dir(&rig.root)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    std::fs::write(entry.path().join("0"), b"changed").unwrap();
    std::fs::create_dir(rig.root.join("unfinished")).unwrap();
    let host = rig.open();
    assert_eq!(rig.files(), 1, "the unfinished directory is removed");
    host.note_token("alice", OWNER_TOKEN);
    assert!(
        host.ready().is_empty(),
        "the damaged file is incomplete again"
    );
    rig.send(&host);
    assert_eq!(host.ready().len(), 1);
}

#[tokio::test]
async fn an_unreachable_host_stages_the_files_only_if_the_owner_allows_it() {
    for peer_only in [false, true] {
        let rig = Rig::new(false).await;
        let host = rig.open();
        rig.prepare(&host, peer_only);
        rig.send(&host);
        let runner = tokio::spawn(host.clone().run());
        for _ in 0..FALLBACK_AFTER_FAILURES {
            let before = host.state().entries.get(TASK).map(|e| e.failures);
            host.wake.notify_one();
            eventually("a round fails", || {
                host.state().entries.get(TASK).map(|e| e.failures) != before
            })
            .await;
        }
        if peer_only {
            assert!(host.problem(TASK).is_some());
            assert!(rig.overlay.uploads.lock().unwrap().is_empty());
        } else {
            eventually("the entry is dropped", || rig.files() == 0).await;
            let total: usize = rig
                .overlay
                .uploads
                .lock()
                .unwrap()
                .iter()
                .map(|u| u.1)
                .sum();
            assert_eq!(total, rig.fixture.bytes.len());
        }
        runner.abort();
    }
}

#[tokio::test]
async fn a_host_refuses_more_than_its_quota_and_a_second_task_with_the_same_id() {
    let rig = Rig::new(true).await;
    let host = OwnerHost::open(
        rig.root.clone(),
        rig.fixture.manifest.size_bytes,
        &rig.fixture.public,
        rig.overlay.clone(),
    )
    .unwrap();
    rig.prepare(&host, true);
    let again = |task: &str| {
        host.prepare(
            "alice",
            OWNER_TOKEN,
            task,
            vec![rig.fixture.manifest.clone()],
            true,
        )
    };
    assert!(again(TASK).unwrap_err().to_string().contains("exists"));
    assert!(again("other").unwrap_err().to_string().contains("too many"));
    host.discard(TASK);
    assert_eq!(rig.files(), 0);
    again("other").unwrap();
}
