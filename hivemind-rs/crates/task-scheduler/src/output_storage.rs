//! Placement, retention and billing of sealed task outputs.
//!
//! Nodepool is the authority: it picks the storage Workers, charges the task
//! owner, enforces the retention limit and decides what a Worker must delete.
//! It records digests only. It never sees a decryption key or any content.

use anyhow::{bail, ensure, Result};
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub const TOTAL_SHARDS: usize = 5;
pub const MAX_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;
pub const DEFAULT_CPT_PER_MIB_DAY: i64 = 40;
/// Largest sealed output accepted, with room for the sealing overhead.
pub const MAX_SEALED_BYTES: i64 = 8 * 1024 * 1024 + 64;
/// A Worker is stable enough to store shards once it has been registered this
/// long and has reported within the heartbeat window. No uptime history is
/// kept, so this is a lower bound on age and not a measured availability.
pub const STABLE_MIN_AGE_SECS: i64 = 24 * 60 * 60;
pub const STABLE_HEARTBEAT_SECS: i64 = 120;

const MIB: i64 = 1024 * 1024;
const DAY: i64 = 24 * 60 * 60;

/// `ceil(MiB) * ceil(days) * rate`, both at least one.
pub fn storage_price(size_bytes: i64, seconds: i64, cpt_per_mib_day: i64) -> Result<i64> {
    ensure!(
        size_bytes >= 0 && seconds > 0 && cpt_per_mib_day >= 0,
        "invalid storage price input"
    );
    let mib = ((size_bytes + MIB - 1) / MIB).max(1);
    let days = (seconds + DAY - 1) / DAY;
    mib.checked_mul(days)
        .and_then(|units| units.checked_mul(cpt_per_mib_day))
        .ok_or_else(|| anyhow::anyhow!("storage price overflow"))
}

#[derive(Debug, Clone)]
pub struct ShardDigest {
    pub sha256: String,
    pub size_bytes: i64,
}

#[derive(Debug, Clone)]
pub struct PlacementRequest {
    pub task_id: String,
    pub name: String,
    pub sealed_sha256: String,
    pub sealed_size: i64,
    pub shards: Vec<ShardDigest>,
    pub retention_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PlacedShard {
    pub shard_index: i16,
    pub worker_id: String,
    pub sha256: String,
    pub size_bytes: i64,
    pub state: String,
}

#[derive(Debug, Clone)]
pub struct StoredObject {
    pub id: Uuid,
    pub sealed_sha256: String,
    pub sealed_size: i64,
    pub charged_cpt: i64,
    pub expires_at: DateTime<Utc>,
    pub shards: Vec<PlacedShard>,
}

#[derive(sqlx::FromRow)]
struct ObjectRow {
    id: Uuid,
    owner: String,
    sealed_sha256: String,
    sealed_size: i64,
    charged_cpt: i64,
    cpt_per_mib_day: i64,
    state: String,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

const OBJECT_COLUMNS: &str = "id, owner, sealed_sha256, sealed_size, charged_cpt, \
     cpt_per_mib_day, state, created_at, expires_at";

fn is_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn validate(request: &PlacementRequest) -> Result<()> {
    ensure!(
        !request.name.is_empty()
            && request.name.len() <= 64
            && request
                .name
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')),
        "invalid output name"
    );
    ensure!(
        is_digest(&request.sealed_sha256),
        "invalid sealed output digest"
    );
    ensure!(
        (1..=MAX_SEALED_BYTES).contains(&request.sealed_size),
        "sealed output size is out of range"
    );
    ensure!(
        (1..=MAX_RETENTION_SECS).contains(&request.retention_secs),
        "retention must be between one second and seven days"
    );
    ensure!(
        request.shards.len() == TOTAL_SHARDS
            && request
                .shards
                .iter()
                .all(|s| is_digest(&s.sha256) && s.size_bytes > 0 && s.size_bytes <= MAX_SEALED_BYTES),
        "exactly five valid shard digests are required"
    );
    Ok(())
}

async fn ledger(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    owner: &str,
    kind: &str,
    amount: i64,
    key: String,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO ledger_entries (task_id, payer_user, kind, amount_cpt, currency, status, idempotency_key)
         VALUES ($1, $2, $3, $4, 'CPT', 'settled', $5)",
    )
    .bind(task_id)
    .bind(owner)
    .bind(kind)
    .bind(amount)
    .bind(key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub struct OutputStorage {
    pool: PgPool,
    cpt_per_mib_day: i64,
}

impl OutputStorage {
    pub fn new(pool: PgPool, cpt_per_mib_day: i64) -> Self {
        Self {
            pool,
            cpt_per_mib_day: cpt_per_mib_day.max(0),
        }
    }

    /// Picks five stable Workers, charges the task owner for the whole
    /// retention and records the placement, atomically. Repeating the same
    /// request returns the existing placement without charging again. A short
    /// balance or too few stable Workers changes nothing.
    pub async fn place(&self, request: &PlacementRequest) -> Result<StoredObject> {
        validate(request)?;
        let mut tx = self.pool.begin().await?;
        // Lock the task so concurrent placements of one output serialise.
        let owner: Option<String> =
            sqlx::query_scalar("SELECT owner FROM tasks WHERE task_id = $1 FOR UPDATE")
                .bind(&request.task_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(owner) = owner else {
            bail!("task not found");
        };

        let existing = sqlx::query_as::<_, ObjectRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {OBJECT_COLUMNS} FROM output_objects WHERE task_id = $1 AND name = $2"
        )))
        .bind(&request.task_id)
        .bind(&request.name)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = existing {
            ensure!(
                row.state == "active"
                    && row.sealed_sha256 == request.sealed_sha256
                    && row.sealed_size == request.sealed_size,
                "a different or deleted output already uses this name"
            );
            tx.commit().await?;
            return self.load(row).await;
        }

        let workers: Vec<String> = sqlx::query_scalar(
            "SELECT worker_id FROM worker_nodes
             WHERE status = 'ACTIVE' AND provider_enabled
               AND storage_available_gb > 0
               AND registered_at <= NOW() - make_interval(secs => $1)
               AND last_heartbeat >= NOW() - make_interval(secs => $2)
             ORDER BY registered_at, worker_id
             LIMIT 64",
        )
        .bind(STABLE_MIN_AGE_SECS as f64)
        .bind(STABLE_HEARTBEAT_SECS as f64)
        .fetch_all(&mut *tx)
        .await?;
        ensure!(
            workers.len() >= TOTAL_SHARDS,
            "not enough stable Workers: need {TOTAL_SHARDS}, have {}",
            workers.len()
        );
        // Spread load: start at a different Worker for each output.
        let start = usize::from(Uuid::new_v4().as_bytes()[0]) % workers.len();

        let price = storage_price(
            request.sealed_size,
            request.retention_secs,
            self.cpt_per_mib_day,
        )?;
        let debited = sqlx::query(
            "UPDATE users SET balance = balance - $1, updated_at = NOW()
             WHERE username = $2 AND balance >= $1",
        )
        .bind(price)
        .bind(&owner)
        .execute(&mut *tx)
        .await?;
        ensure!(
            debited.rows_affected() == 1,
            "insufficient balance for storage"
        );

        let row = sqlx::query_as::<_, ObjectRow>(sqlx::AssertSqlSafe(format!(
            "INSERT INTO output_objects
                 (task_id, name, owner, sealed_sha256, sealed_size, charged_cpt,
                  cpt_per_mib_day, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, NOW() + make_interval(secs => $8))
             RETURNING {OBJECT_COLUMNS}"
        )))
        .bind(&request.task_id)
        .bind(&request.name)
        .bind(&owner)
        .bind(&request.sealed_sha256)
        .bind(request.sealed_size)
        .bind(price)
        .bind(self.cpt_per_mib_day)
        .bind(request.retention_secs as f64)
        .fetch_one(&mut *tx)
        .await?;

        for (index, shard) in request.shards.iter().enumerate() {
            sqlx::query(
                "INSERT INTO output_shards (object_id, shard_index, worker_id, sha256, size_bytes)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(row.id)
            .bind(index as i16)
            .bind(&workers[(start + index) % workers.len()])
            .bind(&shard.sha256)
            .bind(shard.size_bytes)
            .execute(&mut *tx)
            .await?;
        }
        ledger(
            &mut tx,
            &request.task_id,
            &owner,
            "output_storage_fee",
            price,
            format!("output-storage-fee:{}", row.id),
        )
        .await?;
        tx.commit().await?;
        self.load(row).await
    }

    async fn load(&self, row: ObjectRow) -> Result<StoredObject> {
        let shards = sqlx::query_as::<_, PlacedShard>(
            "SELECT shard_index, worker_id, sha256, size_bytes, state
             FROM output_shards WHERE object_id = $1 ORDER BY shard_index",
        )
        .bind(row.id)
        .fetch_all(&self.pool)
        .await?;
        Ok(StoredObject {
            id: row.id,
            sealed_sha256: row.sealed_sha256,
            sealed_size: row.sealed_size,
            charged_cpt: row.charged_cpt,
            expires_at: row.expires_at,
            shards,
        })
    }

    /// The owner's live, unexpired object. A foreign or missing one is `None`.
    pub async fn locate(
        &self,
        owner: &str,
        task_id: &str,
        name: &str,
    ) -> Result<Option<StoredObject>> {
        let row = sqlx::query_as::<_, ObjectRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {OBJECT_COLUMNS} FROM output_objects
             WHERE task_id = $1 AND name = $2 AND owner = $3
               AND state = 'active' AND expires_at > NOW()"
        )))
        .bind(task_id)
        .bind(name)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(self.load(row).await?)),
            None => Ok(None),
        }
    }

    /// A Worker confirms it stored its own shard. The digest must match what
    /// was placed. Returns false for anything else.
    pub async fn confirm_stored(
        &self,
        worker_id: &str,
        object_id: Uuid,
        shard_index: i16,
        sha256: &str,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE output_shards s SET state = 'stored'
             FROM output_objects o
             WHERE o.id = s.object_id AND o.state = 'active' AND o.expires_at > NOW()
               AND s.object_id = $1 AND s.shard_index = $2 AND s.worker_id = $3
               AND s.sha256 = $4 AND s.state IN ('assigned', 'stored')",
        )
        .bind(object_id)
        .bind(shard_index)
        .bind(worker_id)
        .bind(sha256)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() == 1)
    }

    /// Deletes the owner's object early and refunds the whole days not used.
    /// Returns the refund, or `None` when there is nothing of theirs to delete.
    pub async fn delete(&self, owner: &str, task_id: &str, name: &str) -> Result<Option<i64>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query_as::<_, ObjectRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {OBJECT_COLUMNS} FROM output_objects
             WHERE task_id = $1 AND name = $2 AND owner = $3 AND state = 'active'
             FOR UPDATE"
        )))
        .bind(task_id)
        .bind(name)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        debug_assert_eq!(row.owner, owner);
        debug_assert_eq!(row.state, "active");
        let used = (Utc::now() - row.created_at).num_seconds().max(1);
        let used_cost = storage_price(row.sealed_size, used, row.cpt_per_mib_day)?;
        let refund = (row.charged_cpt - used_cost).max(0);
        sqlx::query("UPDATE output_objects SET state = 'deleted', refunded_cpt = $2 WHERE id = $1")
            .bind(row.id)
            .bind(refund)
            .execute(&mut *tx)
            .await?;
        if refund > 0 {
            sqlx::query(
                "UPDATE users SET balance = balance + $1, updated_at = NOW() WHERE username = $2",
            )
            .bind(refund)
            .bind(owner)
            .execute(&mut *tx)
            .await?;
            ledger(
                &mut tx,
                task_id,
                owner,
                "output_storage_refund",
                refund,
                format!("output-storage-refund:{}", row.id),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(Some(refund))
    }

    /// Marks every object past its expiry as deleted. Nothing is refunded:
    /// the owner paid for exactly that period.
    pub async fn expire_due(&self) -> Result<u64> {
        let updated = sqlx::query(
            "UPDATE output_objects SET state = 'deleted'
             WHERE state = 'active' AND expires_at <= NOW()",
        )
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected())
    }

    /// Shards this Worker must erase, including ones never confirmed stored.
    pub async fn shards_to_delete(&self, worker_id: &str) -> Result<Vec<(Uuid, i16)>> {
        Ok(sqlx::query_as(
            "SELECT s.object_id, s.shard_index FROM output_shards s
             JOIN output_objects o ON o.id = s.object_id
             WHERE s.worker_id = $1 AND s.state <> 'deleted'
               AND (o.state = 'deleted' OR o.expires_at <= NOW())
             ORDER BY s.object_id, s.shard_index
             LIMIT 256",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Records a Worker's deletion report, only for a shard it actually held
    /// and that is due for deletion.
    pub async fn confirm_deleted(
        &self,
        worker_id: &str,
        object_id: Uuid,
        shard_index: i16,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE output_shards s SET state = 'deleted'
             FROM output_objects o
             WHERE o.id = s.object_id AND s.object_id = $1 AND s.shard_index = $2
               AND s.worker_id = $3 AND (o.state = 'deleted' OR o.expires_at <= NOW())",
        )
        .bind(object_id)
        .bind(shard_index)
        .bind(worker_id)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    fn request(task_id: &str, name: &str) -> PlacementRequest {
        PlacementRequest {
            task_id: task_id.to_owned(),
            name: name.to_owned(),
            sealed_sha256: digest('a'),
            sealed_size: 2 * MIB + 1,
            shards: (0..TOTAL_SHARDS)
                .map(|_| ShardDigest {
                    sha256: digest('b'),
                    size_bytes: MIB,
                })
                .collect(),
            retention_secs: 3 * DAY,
        }
    }

    #[test]
    fn price_rounds_up_to_whole_mib_and_days() {
        assert_eq!(storage_price(1, 1, 40).unwrap(), 40);
        assert_eq!(storage_price(MIB, DAY, 40).unwrap(), 40);
        assert_eq!(storage_price(MIB + 1, DAY + 1, 40).unwrap(), 160);
        assert_eq!(storage_price(8 * MIB, 7 * DAY, 40).unwrap(), 2240);
        assert_eq!(storage_price(MIB, DAY, 0).unwrap(), 0);
        assert!(storage_price(i64::MAX / 2, 7 * DAY, i64::MAX).is_err());
        assert!(storage_price(1, 0, 40).is_err());
    }

    #[test]
    fn requests_outside_the_limits_are_refused() {
        let ok = request("t", "out");
        validate(&ok).unwrap();
        let mut bad = ok.clone();
        bad.retention_secs = MAX_RETENTION_SECS + 1;
        assert!(validate(&bad).is_err());
        let mut bad = ok.clone();
        bad.shards.pop();
        assert!(validate(&bad).is_err());
        let mut bad = ok.clone();
        bad.name = "../x".into();
        assert!(validate(&bad).is_err());
        let mut bad = ok.clone();
        bad.sealed_size = MAX_SEALED_BYTES + 1;
        assert!(validate(&bad).is_err());
    }

    async fn balance(pool: &PgPool, user: &str) -> i64 {
        sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn worker(pool: &PgPool, id: &str, age_secs: i64) {
        sqlx::query(
            "INSERT INTO worker_nodes (worker_id, username, ip, storage_available_gb, registered_at)
             VALUES ($1, 'provider', '127.0.0.1', 10, NOW() - make_interval(secs => $2))",
        )
        .bind(id)
        .bind(age_secs as f64)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn placement_charges_once_and_deletion_refunds_and_reaches_the_workers() {
        let Ok(fixture) =
            hivemind_database::postgres::create_isolated_test_pool("output_storage_lifecycle").await
        else {
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .unwrap();
        for (user, funds) in [("payer", 1000), ("poor", 10)] {
            sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'h', $2)")
                .bind(user)
                .bind(funds as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        for (task, owner) in [("t1", "payer"), ("t2", "poor")] {
            sqlx::query("INSERT INTO tasks (task_id, owner) VALUES ($1, $2)")
                .bind(task)
                .bind(owner)
                .execute(&pool)
                .await
                .unwrap();
        }
        let storage = OutputStorage::new(pool.clone(), DEFAULT_CPT_PER_MIB_DAY);

        // Four stable Workers and one that is too new: not enough, nothing charged.
        for n in 0..4 {
            worker(&pool, &format!("w{n}"), 2 * DAY).await;
        }
        worker(&pool, "newcomer", 60).await;
        assert!(storage.place(&request("t1", "out")).await.is_err());
        assert_eq!(balance(&pool, "payer").await, 1000);

        worker(&pool, "w4", 2 * DAY).await;
        // 3 MiB (rounded up) for 3 days at 40.
        let placed = storage.place(&request("t1", "out")).await.unwrap();
        assert_eq!(placed.charged_cpt, 360);
        assert_eq!(balance(&pool, "payer").await, 640);
        let mut holders: Vec<_> = placed.shards.iter().map(|s| s.worker_id.clone()).collect();
        holders.sort();
        assert_eq!(holders, ["w0", "w1", "w2", "w3", "w4"]);

        let replay = storage.place(&request("t1", "out")).await.unwrap();
        assert_eq!(replay.id, placed.id);
        assert_eq!(balance(&pool, "payer").await, 640, "no second charge");
        let mut changed = request("t1", "out");
        changed.sealed_sha256 = digest('c');
        assert!(storage.place(&changed).await.is_err());

        assert!(storage.place(&request("t2", "out")).await.is_err());
        assert_eq!(balance(&pool, "poor").await, 10);

        let first = &placed.shards[0];
        let confirm = |w: String, d: String| {
            let storage = &storage;
            async move { storage.confirm_stored(&w, placed.id, 0, &d).await.unwrap() }
        };
        assert!(!confirm("someone-else".into(), first.sha256.clone()).await);
        assert!(!confirm(first.worker_id.clone(), digest('f')).await);
        assert!(confirm(first.worker_id.clone(), first.sha256.clone()).await);

        assert!(storage.locate("poor", "t1", "out").await.unwrap().is_none());
        let found = storage.locate("payer", "t1", "out").await.unwrap().unwrap();
        assert_eq!(found.shards[0].state, "stored");
        assert!(storage
            .shards_to_delete(&first.worker_id)
            .await
            .unwrap()
            .is_empty());
        assert!(!storage
            .confirm_deleted(&first.worker_id, placed.id, 0)
            .await
            .unwrap());

        // Deleted within the first day: one of three days is kept.
        assert_eq!(storage.delete("poor", "t1", "out").await.unwrap(), None);
        assert_eq!(
            storage.delete("payer", "t1", "out").await.unwrap(),
            Some(240)
        );
        assert_eq!(balance(&pool, "payer").await, 880);
        assert_eq!(storage.delete("payer", "t1", "out").await.unwrap(), None);
        assert!(storage.locate("payer", "t1", "out").await.unwrap().is_none());
        assert_eq!(
            storage.shards_to_delete(&first.worker_id).await.unwrap(),
            vec![(placed.id, 0)]
        );
        assert!(storage
            .confirm_deleted(&first.worker_id, placed.id, 0)
            .await
            .unwrap());
        assert!(storage
            .shards_to_delete(&first.worker_id)
            .await
            .unwrap()
            .is_empty());

        // Expiry deletes without a refund.
        let other = storage.place(&request("t1", "second")).await.unwrap();
        sqlx::query(
            "UPDATE output_objects SET expires_at = NOW() - INTERVAL '1 second' WHERE id = $1",
        )
        .bind(other.id)
        .execute(&pool)
        .await
        .unwrap();
        assert!(storage
            .locate("payer", "t1", "second")
            .await
            .unwrap()
            .is_none());
        assert_eq!(storage.expire_due().await.unwrap(), 1);
        assert_eq!(balance(&pool, "payer").await, 520);
        fixture.cleanup().await.ok();
    }
}
