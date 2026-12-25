//! What Workers uploaded to other accounts, as the downloading Workers report it.
//!
//! The downloader knows which peer sent each piece that passed its hash, and tells Nodepool over its own signed-in
//! connection. A report is still a claim, so it buys little: nothing is paid for it, one account's reports count for at
//! most one copy of each file, and one account can give an uploader only a part of the full preference. The preference
//! itself only decides between Workers that are otherwise about as good.

use super::*;
use hivemind_proto::ModelDownloadSource;
use sqlx::Postgres;

const GIB: i64 = 1 << 30;
/// How far back uploads count.
const UPLOAD_DAYS: i32 = 30;
/// Uploads that give the full preference, and the most of them one downloading account counts for.
const FULL_UPLOAD_BYTES: i64 = 32 * GIB;
const UPLOAD_BYTES_PER_ACCOUNT: i64 = 8 * GIB;
/// What the full preference is worth in the routing score, where 10 is 10 ms of round-trip time.
pub(super) const UPLOAD_BONUS: f64 = 10.0;

/// The size of the catalog file with `infohash`.
pub(super) fn file_size(catalog: &Catalog, infohash: &str) -> Option<u64> {
    let models = catalog
        .models
        .iter()
        .map(|model| (&model.swarm.infohash, model.gguf.size_bytes));
    let packages = catalog
        .backends
        .iter()
        .map(|backend| (&backend.package.swarm.infohash, backend.package.size_bytes));
    models
        .chain(packages)
        .find(|(found, _)| found.eq_ignore_ascii_case(infohash))
        .map(|(_, size)| size)
}

/// Records one report. `uploaders` are the (worker, owner, bytes) that Nodepool itself knows as peers of the file.
/// Returns the bytes that count.
pub(super) async fn record(
    pool: &PgPool,
    infohash: &str,
    size: u64,
    downloader: &str,
    uploaders: &[(String, String, u64)],
) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let downloader = downloader.to_lowercase();
    // Reports of one account about one file are counted one after the other.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("llm-upload|{downloader}|{infohash}"))
        .execute(&mut *tx)
        .await?;
    let counted: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(bytes), 0)::bigint FROM llm_model_uploads
         WHERE downloader_owner = $1 AND infohash = $2
           AND created_at > NOW() - ($3::int * INTERVAL '1 day')",
    )
    .bind(&downloader)
    .bind(infohash)
    .bind(UPLOAD_DAYS)
    .fetch_one(&mut *tx)
    .await?;
    let mut left = size.saturating_sub(u64::try_from(counted).unwrap_or(0));
    let mut credited = 0;
    for (worker_id, owner, bytes) in uploaders {
        let bytes = (*bytes).min(left);
        if bytes == 0 || owner.to_lowercase() == downloader {
            continue;
        }
        sqlx::query(
            "INSERT INTO llm_model_uploads (infohash, uploader_worker, downloader_owner, bytes)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(infohash)
        .bind(worker_id)
        .bind(&downloader)
        .bind(i64::try_from(bytes).unwrap_or(i64::MAX))
        .execute(&mut *tx)
        .await?;
        left -= bytes;
        credited += bytes;
    }
    tx.commit().await?;
    Ok(credited)
}

/// How much of the full preference each of `workers` has, from 0 to 1. Workers without uploads are left out.
pub(super) async fn shares<'e>(
    db: impl sqlx::Executor<'e, Database = Postgres>,
    workers: &[String],
) -> Result<HashMap<String, f64>, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT uploader_worker, SUM(LEAST(bytes, $3))::bigint FROM (
             SELECT uploader_worker, SUM(bytes) AS bytes FROM llm_model_uploads
             WHERE uploader_worker = ANY($1) AND created_at > NOW() - ($2::int * INTERVAL '1 day')
             GROUP BY uploader_worker, downloader_owner) per_account
         GROUP BY uploader_worker",
    )
    .bind(workers)
    .bind(UPLOAD_DAYS)
    .bind(UPLOAD_BYTES_PER_ACCOUNT)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(worker, bytes)| (worker, (bytes as f64 / FULL_UPLOAD_BYTES as f64).min(1.0)))
        .collect())
}

impl SwarmTracker {
    /// The Workers behind the reported addresses. An address that no live peer of the file announced is left out.
    pub(super) fn uploaders(
        &self,
        infohash: &[u8; 20],
        sources: &[ModelDownloadSource],
        now: Instant,
    ) -> Vec<(String, String, u64)> {
        let state = self.lock();
        let live = state
            .registry
            .live_peers(infohash, None, now, usize::MAX, false);
        sources
            .iter()
            .filter_map(|source| {
                let addr: SocketAddr = source.peer_addr.parse().ok()?;
                let peer = live.iter().find(|entry| entry.addr == addr)?;
                let meta = state.peers.get(&(*infohash, peer.peer_id))?;
                Some((meta.worker_id.clone(), meta.owner.clone(), source.bytes))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn uploads_count_once_per_account_and_file_and_never_within_an_account() {
        // Without a database this returns early, as the other database tests in this crate do.
        let config = hivemind_config::HivemindConfig::for_test();
        let Ok(fixture) =
            hivemind_database::postgres::create_isolated_test_pool_with_config(&config, "uploads")
                .await
        else {
            assert!(std::env::var("HIVEMIND_REQUIRE_TEST_DATABASE").is_err());
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .unwrap();
        let size = 16 * GIB as u64;
        let from = |worker: &str, owner: &str, bytes| (worker.to_owned(), owner.to_owned(), bytes);

        let own = [from("w1", "Alice", size)];
        assert_eq!(record(&pool, "f", size, "alice", &own).await.unwrap(), 0);
        let first = [from("w1", "alice", size / 2), from("w2", "carol", size)];
        // Together they cannot have sent more than the file.
        assert_eq!(record(&pool, "f", size, "bob", &first).await.unwrap(), size);
        // Downloading it again counts nothing more, under any spelling of the name.
        assert_eq!(record(&pool, "f", size, "BOB", &first).await.unwrap(), 0);

        let names = ["w1".to_owned(), "w2".to_owned(), "w3".to_owned()];
        let after_one = shares(&pool, &names).await.unwrap();
        assert_eq!(after_one["w1"], 0.25);
        assert!(!after_one.contains_key("w3"));
        // More from the same account does not raise it; other accounts do.
        record(&pool, "g", size, "bob", &[from("w1", "alice", size)])
            .await
            .unwrap();
        assert_eq!(shares(&pool, &names).await.unwrap()["w1"], 0.25);
        for name in ["dave", "erin", "frank", "grace"] {
            record(&pool, "f", size, name, &[from("w1", "alice", size)])
                .await
                .unwrap();
        }
        assert_eq!(shares(&pool, &names).await.unwrap()["w1"], 1.0);

        pool.close().await;
        fixture.cleanup().await.ok();
    }

    #[test]
    fn only_live_peers_of_the_file_are_credited() {
        let tracker = SwarmTracker::new();
        let (hash, now) = ([7u8; 20], Instant::now());
        tracker.allow(&[hex::encode(hash)]);
        tracker
            .announce(
                hash,
                worker_peer_id("w1"),
                AnnounceReport {
                    meta: PeerMeta {
                        worker_id: "w1".into(),
                        owner: "alice".into(),
                        lan_addr: String::new(),
                        seen: now,
                    },
                    addr: "100.64.0.9:18450".parse().unwrap(),
                    bytes_left: 0,
                    stopped: false,
                },
                now,
            )
            .unwrap();
        let source = |peer_addr: &str| ModelDownloadSource {
            peer_addr: peer_addr.into(),
            bytes: 5,
        };
        let sources = [
            source("100.64.0.9:18450"),
            source("100.64.0.10:18450"),
            source("nonsense"),
        ];
        assert_eq!(
            tracker.uploaders(&hash, &sources, now),
            [("w1".to_owned(), "alice".to_owned(), 5)]
        );
        assert!(tracker.uploaders(&[8; 20], &sources, now).is_empty());
    }
}
