//! Placement, retention and billing of sealed task outputs.
//!
//! Nodepool is the authority: it picks the storage Workers, charges the task
//! owner, enforces the retention limit and decides what a Worker must delete.
//! It records digests only. It never sees a decryption key or any content.

use anyhow::{bail, ensure, Result};
use chrono::{DateTime, Utc};
use hivemind_output_storage::{erasure, DATA_SHARDS};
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

/// A keeper silent for this long is replaced.
pub const REPAIR_AFTER_SECS: i64 = 30 * 60;
/// How often a fully stored object's keepers must send their shards back.
pub const AUDIT_EVERY_SECS: i64 = 24 * 60 * 60;
/// A keeper is paid only if it proved possession this close to the end.
const PROOF_WINDOW_SECS: i64 = 2 * AUDIT_EVERY_SECS;
/// Share of the fee paid to keepers; the rest is the platform's.
const KEEPER_PERCENT: i64 = 90;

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
    /// Workers that computed the output and hold its sealed bytes.
    pub holders: Vec<String>,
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
            && request.shards.iter().all(|s| is_digest(&s.sha256)
                && s.size_bytes > 0
                && s.size_bytes <= MAX_SEALED_BYTES),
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
             WHERE status IN ('ACTIVE', 'IDLE', 'BUSY') AND provider_enabled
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
                  cpt_per_mib_day, expires_at, holders)
             VALUES ($1, $2, $3, $4, $5, $6, $7, NOW() + make_interval(secs => $8), $9)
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
        .bind(serde_json::to_string(&request.holders)?)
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

/// How long relayed ciphertext and a retrieval request stay in Nodepool.
const STAGING_SECS: f64 = 600.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    Upload {
        object_id: Uuid,
        sealed_sha256: String,
    },
    Store {
        object_id: Uuid,
        index: i16,
        sha256: String,
        bytes: Vec<u8>,
    },
    Return {
        object_id: Uuid,
        index: i16,
        sha256: String,
    },
    Delete {
        object_id: Uuid,
        index: i16,
    },
}

#[derive(Debug, Clone)]
pub struct Fetched {
    pub sealed_sha256: String,
    pub sealed_size: i64,
    pub expires_at: DateTime<Utc>,
    pub available: Vec<i16>,
    pub bytes: Option<Vec<u8>>,
}

fn sha256_of(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{:x}", Sha256::digest(bytes))
}

impl OutputStorage {
    /// Records the key a task's outputs are sealed to. Written before the task
    /// exists so no dispatch can miss it, and keyed by owner so another account
    /// naming the same task id has no effect.
    pub async fn set_task_key(
        &self,
        task_id: &str,
        owner: &str,
        recipient_key: &[u8],
        salt: &[u8],
        retention_secs: i64,
    ) -> Result<()> {
        ensure!(
            recipient_key.len() == 32 && salt.len() == 32,
            "output key and salt must be 32 bytes"
        );
        ensure!(
            (0..=MAX_RETENTION_SECS).contains(&retention_secs),
            "retention must be at most seven days"
        );
        sqlx::query(
            "INSERT INTO task_output_keys (task_id, owner, recipient_key, salt, retention_secs)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(task_id)
        .bind(owner)
        .bind(recipient_key)
        .bind(salt)
        .bind(if retention_secs == 0 {
            MAX_RETENTION_SECS
        } else {
            retention_secs
        })
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Places the outputs of certified tasks that asked for storage. A task that
    /// cannot be placed (balance, Workers) is retried for as long as the
    /// computing Workers still hold the bytes.
    pub async fn place_certified(
        &self,
        repo: &crate::task_repository::TaskRepository,
    ) -> Result<u64> {
        let due: Vec<(String, i64)> = sqlx::query_as(
            "SELECT k.task_id, k.retention_secs FROM task_output_keys k
             JOIN tasks t ON t.task_id = k.task_id AND t.owner = k.owner
             JOIN managed_consensus_certificates c ON c.task_id = k.task_id
             WHERE k.placed_at IS NULL AND c.created_at > NOW() - INTERVAL '24 hours'
             LIMIT 32",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut placed = 0;
        for (task_id, retention_secs) in due {
            let mut complete = true;
            for output in repo.task_output_artifacts(&task_id).await? {
                if output.shard_sha256.len() != TOTAL_SHARDS {
                    continue;
                }
                // Data shards carry a third of the sealed bytes, rounded up.
                let shard_size = (output.size_bytes as i64 + 2) / 3;
                let request = PlacementRequest {
                    task_id: task_id.clone(),
                    name: output.name,
                    sealed_sha256: output.sha256,
                    sealed_size: output.size_bytes as i64,
                    shards: output
                        .shard_sha256
                        .into_iter()
                        .map(|sha256| ShardDigest {
                            sha256,
                            size_bytes: shard_size,
                        })
                        .collect(),
                    retention_secs,
                    holders: output.holder_worker_ids,
                };
                match self.place(&request).await {
                    Ok(_) => placed += 1,
                    Err(error) => {
                        complete = false;
                        tracing::warn!(task_id = %task_id, error = %error, "output not stored yet");
                        // Only the reasons an owner can act on are kept verbatim.
                        let text = error.to_string();
                        let problem = if text.starts_with("not enough stable Workers")
                            || text.starts_with("insufficient balance")
                        {
                            text
                        } else {
                            "storage is temporarily unavailable".to_owned()
                        };
                        sqlx::query("UPDATE task_output_keys SET problem = $2 WHERE task_id = $1")
                            .bind(&task_id)
                            .bind(problem)
                            .execute(&self.pool)
                            .await?;
                    }
                }
            }
            if complete {
                sqlx::query("UPDATE task_output_keys SET placed_at = NOW() WHERE task_id = $1")
                    .bind(&task_id)
                    .execute(&self.pool)
                    .await?;
            }
        }
        Ok(placed)
    }

    /// Why the owner's output cannot be fetched. `None` for a task that is not
    /// theirs, so the answer never reveals that another account's task exists.
    pub async fn why_missing(
        &self,
        owner: &str,
        task_id: &str,
        name: &str,
    ) -> Result<Option<String>> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1 AND owner = $2")
                .bind(task_id)
                .bind(owner)
                .fetch_optional(&self.pool)
                .await?;
        let Some(status) = status else {
            return Ok(None);
        };
        let gone: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM output_objects
                 WHERE task_id = $1 AND name = $2 AND owner = $3)",
        )
        .bind(task_id)
        .bind(name)
        .bind(owner)
        .fetch_one(&self.pool)
        .await?;
        if gone {
            return Ok(Some("this output has expired or was deleted".into()));
        }
        let request: Option<(bool, Option<String>, bool, bool)> = sqlx::query_as(
            "SELECT k.placed_at IS NOT NULL, k.problem, c.task_id IS NOT NULL,
                    COALESCE(c.created_at <= NOW() - INTERVAL '24 hours', FALSE)
             FROM task_output_keys k
             LEFT JOIN managed_consensus_certificates c ON c.task_id = k.task_id
             WHERE k.task_id = $1 AND k.owner = $2",
        )
        .bind(task_id)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await?;
        Ok(Some(match request {
            None => "this task did not ask for output storage (submit with --output-key)".into(),
            Some((true, ..)) => "the task saved no output with this name".into(),
            Some((_, _, false, _)) => {
                format!("the task has no certified result yet (status {status})")
            }
            Some((_, problem, _, gave_up)) => {
                let problem = problem.unwrap_or_else(|| "placement is pending".into());
                if gave_up {
                    format!("the output was not stored within 24 hours and is lost: {problem}")
                } else {
                    format!("not stored yet, Nodepool keeps retrying: {problem}")
                }
            }
        }))
    }

    /// Expires objects and drops relayed bytes that are no longer needed.
    pub async fn maintain(&self) -> Result<()> {
        self.expire_due().await?;
        self.settle_ended().await?;
        self.audit_due().await?;
        self.repair_lost().await?;
        sqlx::query(
            "DELETE FROM output_shard_staging s USING output_objects o
             WHERE o.id = s.object_id AND (s.expires_at <= NOW() OR o.state <> 'active')",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query("DELETE FROM output_fetch_requests WHERE expires_at <= NOW()")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn request_shards(&self, object_id: Uuid) -> Result<()> {
        sqlx::query(
            "INSERT INTO output_fetch_requests (object_id, expires_at)
             VALUES ($1, NOW() + make_interval(secs => $2))
             ON CONFLICT (object_id) DO UPDATE SET expires_at = EXCLUDED.expires_at",
        )
        .bind(object_id)
        .bind(STAGING_SECS)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Asks the keepers of fully stored objects to prove they still have them.
    pub async fn audit_due(&self) -> Result<u64> {
        let due: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE output_objects o SET audited_at = NOW()
             WHERE o.state = 'active' AND o.expires_at > NOW()
               AND (o.audited_at IS NULL OR o.audited_at <= NOW() - make_interval(secs => $1))
               AND NOT EXISTS (SELECT 1 FROM output_shards s
                   WHERE s.object_id = o.id AND s.state <> 'stored')
             RETURNING o.id",
        )
        .bind(AUDIT_EVERY_SECS as f64)
        .fetch_all(&self.pool)
        .await?;
        for object_id in &due {
            self.request_shards(*object_id).await?;
        }
        Ok(due.len() as u64)
    }

    /// Pays the keepers of ended objects, once. Each proven shard earns a fifth
    /// of the keepers' share of what the owner actually paid.
    pub async fn settle_ended(&self) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let ended: Vec<(Uuid, String, String, i64)> = sqlx::query_as(
            "UPDATE output_objects SET settled = TRUE
             WHERE state = 'deleted' AND NOT settled
             RETURNING id, task_id, owner, charged_cpt - refunded_cpt",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut paid = 0;
        for (object_id, task_id, owner, fee) in ended {
            let share = fee.saturating_mul(KEEPER_PERCENT) / 100 / TOTAL_SHARDS as i64;
            if share <= 0 {
                continue;
            }
            let keepers: Vec<(i16, String, String)> = sqlx::query_as(
                "SELECT s.shard_index, s.worker_id, w.username FROM output_shards s
                 JOIN worker_nodes w ON w.worker_id = s.worker_id
                 WHERE s.object_id = $1
                   AND s.verified_at >= NOW() - make_interval(secs => $2)",
            )
            .bind(object_id)
            .bind(PROOF_WINDOW_SECS as f64)
            .fetch_all(&mut *tx)
            .await?;
            for (index, worker_id, provider) in keepers {
                let credited = sqlx::query(
                    "UPDATE users SET balance = balance + $1, updated_at = NOW()
                     WHERE username = $2",
                )
                .bind(share)
                .bind(&provider)
                .execute(&mut *tx)
                .await?;
                if credited.rows_affected() != 1 {
                    continue;
                }
                sqlx::query(
                    "INSERT INTO ledger_entries (task_id, payer_user, provider_worker_id,
                         provider_user, kind, amount_cpt, currency, status, idempotency_key)
                     VALUES ($1, $2, $3, $4, 'output_storage_provider_credit', $5, 'CPT',
                         'settled', $6)",
                )
                .bind(&task_id)
                .bind(&owner)
                .bind(&worker_id)
                .bind(&provider)
                .bind(share)
                .bind(format!("output-storage-credit:{object_id}:{index}"))
                .execute(&mut *tx)
                .await?;
                paid += 1;
            }
        }
        tx.commit().await?;
        Ok(paid)
    }

    /// Moves the shards of silent keepers to other stable Workers. A shard that
    /// was stored is rebuilt from any three of the others. Nodepool handles
    /// ciphertext only, and each rebuilt shard must match its certified digest.
    pub async fn repair_lost(&self) -> Result<u64> {
        let lost: Vec<(Uuid, i16, String, i64, String)> = sqlx::query_as(
            "SELECT s.object_id, s.shard_index, s.state, o.sealed_size, s.sha256
             FROM output_shards s
             JOIN output_objects o ON o.id = s.object_id
             LEFT JOIN worker_nodes w ON w.worker_id = s.worker_id
             WHERE o.state = 'active' AND o.expires_at > NOW()
               AND (w.worker_id IS NULL OR NOT w.provider_enabled
                    OR w.last_heartbeat < NOW() - make_interval(secs => $1))
             ORDER BY s.object_id, s.shard_index
             LIMIT 64",
        )
        .bind(REPAIR_AFTER_SECS as f64)
        .fetch_all(&self.pool)
        .await?;
        let mut moved = 0;
        for (object_id, index, state, sealed_size, sha256) in lost {
            let replacement: Option<String> = sqlx::query_scalar(
                "SELECT w.worker_id FROM worker_nodes w
                 WHERE w.status IN ('ACTIVE', 'IDLE', 'BUSY') AND w.provider_enabled
                   AND w.storage_available_gb > 0
                   AND w.registered_at <= NOW() - make_interval(secs => $2)
                   AND w.last_heartbeat >= NOW() - make_interval(secs => $3)
                   AND NOT EXISTS (SELECT 1 FROM output_shards s
                       WHERE s.object_id = $1 AND s.worker_id = w.worker_id)
                 ORDER BY random() LIMIT 1",
            )
            .bind(object_id)
            .bind(STABLE_MIN_AGE_SECS as f64)
            .bind(STABLE_HEARTBEAT_SECS as f64)
            .fetch_optional(&self.pool)
            .await?;
            let Some(replacement) = replacement else {
                continue;
            };
            // A shard never stored can still be uploaded by the computing Worker.
            if state == "stored" {
                let staged: Vec<(i16, Vec<u8>)> = sqlx::query_as(
                    "SELECT shard_index, bytes FROM output_shard_staging
                     WHERE object_id = $1 AND expires_at > NOW()",
                )
                .bind(object_id)
                .fetch_all(&self.pool)
                .await?;
                if staged.len() < DATA_SHARDS {
                    self.request_shards(object_id).await?;
                    continue;
                }
                let shards: Vec<erasure::Shard> = staged
                    .into_iter()
                    .map(|(i, bytes)| erasure::Shard {
                        index: i as u8,
                        bytes,
                    })
                    .collect();
                let sealed =
                    erasure::decode(&shards, DATA_SHARDS, TOTAL_SHARDS, sealed_size as usize)?;
                let rebuilt = erasure::encode(&sealed, DATA_SHARDS, TOTAL_SHARDS)?
                    .swap_remove(index as usize);
                if rebuilt.sha256() != sha256 {
                    tracing::warn!(%object_id, index, "rebuilt shard does not match; not moved");
                    continue;
                }
                sqlx::query(
                    "INSERT INTO output_shard_staging (object_id, shard_index, bytes, expires_at)
                     VALUES ($1, $2, $3, NOW() + make_interval(secs => $4))
                     ON CONFLICT (object_id, shard_index)
                     DO UPDATE SET bytes = EXCLUDED.bytes, expires_at = EXCLUDED.expires_at",
                )
                .bind(object_id)
                .bind(index)
                .bind(rebuilt.bytes)
                .bind(STAGING_SECS)
                .execute(&self.pool)
                .await?;
            }
            sqlx::query(
                "UPDATE output_shards SET worker_id = $3, state = 'assigned', verified_at = NULL
                 WHERE object_id = $1 AND shard_index = $2",
            )
            .bind(object_id)
            .bind(index)
            .bind(&replacement)
            .execute(&self.pool)
            .await?;
            // The new keeper is audited once it has stored the shard.
            sqlx::query("UPDATE output_objects SET audited_at = NULL WHERE id = $1")
                .bind(object_id)
                .execute(&self.pool)
                .await?;
            moved += 1;
        }
        Ok(moved)
    }

    /// What this Worker should do now. Byte-carrying work is one item per call
    /// so a reply stays within the message limit.
    pub async fn jobs_for(&self, worker_id: &str) -> Result<Vec<Job>> {
        let mut jobs: Vec<Job> = self
            .shards_to_delete(worker_id)
            .await?
            .into_iter()
            .map(|(object_id, index)| Job::Delete { object_id, index })
            .collect();

        let uploads: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT o.id, o.sealed_sha256 FROM output_objects o
             WHERE o.state = 'active' AND o.expires_at > NOW()
               AND o.holders::jsonb ? $1
               AND EXISTS (SELECT 1 FROM output_shards s
                   WHERE s.object_id = o.id AND s.state = 'assigned'
                     AND NOT EXISTS (SELECT 1 FROM output_shard_staging g
                         WHERE g.object_id = s.object_id AND g.shard_index = s.shard_index))
             ORDER BY o.created_at LIMIT 4",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?;
        jobs.extend(
            uploads
                .into_iter()
                .map(|(object_id, sealed_sha256)| Job::Upload {
                    object_id,
                    sealed_sha256,
                }),
        );

        let store: Option<(Uuid, i16, String, Vec<u8>)> = sqlx::query_as(
            "SELECT s.object_id, s.shard_index, s.sha256, g.bytes FROM output_shards s
             JOIN output_objects o ON o.id = s.object_id
             JOIN output_shard_staging g
               ON g.object_id = s.object_id AND g.shard_index = s.shard_index
             WHERE s.worker_id = $1 AND s.state = 'assigned'
               AND o.state = 'active' AND o.expires_at > NOW()
             LIMIT 1",
        )
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?;
        if let Some((object_id, index, sha256, bytes)) = store {
            jobs.push(Job::Store {
                object_id,
                index,
                sha256,
                bytes,
            });
        }

        let returns: Vec<(Uuid, i16, String)> = sqlx::query_as(
            "SELECT s.object_id, s.shard_index, s.sha256 FROM output_shards s
             JOIN output_objects o ON o.id = s.object_id
             JOIN output_fetch_requests f ON f.object_id = o.id AND f.expires_at > NOW()
             WHERE s.worker_id = $1 AND s.state = 'stored'
               AND o.state = 'active' AND o.expires_at > NOW()
               AND NOT EXISTS (SELECT 1 FROM output_shard_staging g
                   WHERE g.object_id = s.object_id AND g.shard_index = s.shard_index)
             LIMIT 4",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?;
        jobs.extend(
            returns
                .into_iter()
                .map(|(object_id, index, sha256)| Job::Return {
                    object_id,
                    index,
                    sha256,
                }),
        );
        Ok(jobs)
    }

    /// Accepts ciphertext from a computing Worker (upload) or from the shard's
    /// own holder while the owner is asking for it. The bytes must match the
    /// certified shard digest.
    pub async fn put_shard(
        &self,
        worker_id: &str,
        object_id: Uuid,
        index: i16,
        bytes: &[u8],
    ) -> Result<bool> {
        let expected: Option<(String,)> = sqlx::query_as(
            "SELECT s.sha256 FROM output_shards s
             JOIN output_objects o ON o.id = s.object_id
             WHERE s.object_id = $1 AND s.shard_index = $2
               AND o.state = 'active' AND o.expires_at > NOW()
               AND ((o.holders::jsonb ? $3 AND s.state = 'assigned')
                 OR (s.worker_id = $3 AND s.state = 'stored' AND EXISTS (
                        SELECT 1 FROM output_fetch_requests f
                        WHERE f.object_id = o.id AND f.expires_at > NOW())))",
        )
        .bind(object_id)
        .bind(index)
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?;
        if expected.is_none_or(|(sha256,)| sha256 != sha256_of(bytes)) {
            return Ok(false);
        }
        // A keeper returning the exact bytes proves it still has them.
        sqlx::query(
            "UPDATE output_shards SET verified_at = NOW()
             WHERE object_id = $1 AND shard_index = $2 AND worker_id = $3 AND state = 'stored'",
        )
        .bind(object_id)
        .bind(index)
        .bind(worker_id)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO output_shard_staging (object_id, shard_index, bytes, expires_at)
             VALUES ($1, $2, $3, NOW() + make_interval(secs => $4))
             ON CONFLICT (object_id, shard_index)
             DO UPDATE SET bytes = EXCLUDED.bytes, expires_at = EXCLUDED.expires_at",
        )
        .bind(object_id)
        .bind(index)
        .bind(bytes)
        .bind(STAGING_SECS)
        .execute(&self.pool)
        .await?;
        Ok(true)
    }

    /// Records a stored shard and releases its relayed copy.
    pub async fn accept_stored(
        &self,
        worker_id: &str,
        object_id: Uuid,
        index: i16,
        sha256: &str,
    ) -> Result<bool> {
        let accepted = self
            .confirm_stored(worker_id, object_id, index, sha256)
            .await?;
        if accepted {
            sqlx::query(
                "DELETE FROM output_shard_staging WHERE object_id = $1 AND shard_index = $2",
            )
            .bind(object_id)
            .bind(index)
            .execute(&self.pool)
            .await?;
        }
        Ok(accepted)
    }

    /// The owner's retrieval. Asks the storing Workers for their shards and
    /// reports which are here now; `index` returns that shard's bytes.
    pub async fn fetch(
        &self,
        owner: &str,
        task_id: &str,
        name: &str,
        index: Option<i16>,
    ) -> Result<Option<Fetched>> {
        let Some(object) = self.locate(owner, task_id, name).await? else {
            return Ok(None);
        };
        sqlx::query(
            "INSERT INTO output_fetch_requests (object_id, expires_at)
             VALUES ($1, NOW() + make_interval(secs => $2))
             ON CONFLICT (object_id) DO UPDATE SET expires_at = EXCLUDED.expires_at",
        )
        .bind(object.id)
        .bind(STAGING_SECS)
        .execute(&self.pool)
        .await?;
        let available: Vec<i16> = sqlx::query_scalar(
            "SELECT shard_index FROM output_shard_staging
             WHERE object_id = $1 AND expires_at > NOW() ORDER BY shard_index",
        )
        .bind(object.id)
        .fetch_all(&self.pool)
        .await?;
        let bytes = match index {
            Some(index) => {
                sqlx::query_scalar(
                    "SELECT bytes FROM output_shard_staging
                     WHERE object_id = $1 AND shard_index = $2 AND expires_at > NOW()",
                )
                .bind(object.id)
                .bind(index)
                .fetch_optional(&self.pool)
                .await?
            }
            None => None,
        };
        Ok(Some(Fetched {
            sealed_sha256: object.sealed_sha256,
            sealed_size: object.sealed_size,
            expires_at: object.expires_at,
            available,
            bytes,
        }))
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
            holders: vec!["w0".into()],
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
            hivemind_database::postgres::create_isolated_test_pool("output_storage_lifecycle")
                .await
        else {
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .unwrap();
        for (user, funds) in [("payer", 1000), ("poor", 10)] {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'h', $2)",
            )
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
        // A heartbeat reports IDLE or BUSY, not the column default.
        sqlx::query(
            "UPDATE worker_nodes SET status = CASE WHEN worker_id = 'w0' THEN 'BUSY' ELSE 'IDLE' END",
        )
        .execute(&pool)
        .await
        .unwrap();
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
        assert!(storage
            .locate("payer", "t1", "out")
            .await
            .unwrap()
            .is_none());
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
        let why = |owner: &'static str, task: &'static str| {
            let storage = &storage;
            async move { storage.why_missing(owner, task, "second").await.unwrap() }
        };
        assert_eq!(why("poor", "t1").await, None, "not their task");
        assert!(why("payer", "t1")
            .await
            .unwrap()
            .contains("expired or was deleted"));
        assert!(why("poor", "t2").await.unwrap().contains("did not ask"));
        storage
            .set_task_key("t2", "poor", &[1; 32], &[2; 32], 0)
            .await
            .unwrap();
        assert!(why("poor", "t2")
            .await
            .unwrap()
            .contains("no certified result"));
        assert_eq!(storage.expire_due().await.unwrap(), 1);
        assert_eq!(balance(&pool, "payer").await, 520);

        // Relay: the computing Worker uploads, a storing Worker takes and keeps
        // the shard, and only the owner's request brings it back.
        let data = vec![7u8; 100];
        let mut relay = request("t1", "relay");
        relay.holders = vec!["computer".into()];
        relay.shards = (0..TOTAL_SHARDS)
            .map(|_| ShardDigest {
                sha256: sha256_of(&data),
                size_bytes: 100,
            })
            .collect();
        let object = storage.place(&relay).await.unwrap();
        let keeper = object.shards[0].worker_id.clone();
        assert!(storage
            .jobs_for("computer")
            .await
            .unwrap()
            .contains(&Job::Upload {
                object_id: object.id,
                sealed_sha256: relay.sealed_sha256.clone()
            }));
        assert!(!storage
            .put_shard("intruder", object.id, 0, &data)
            .await
            .unwrap());
        assert!(!storage
            .put_shard("computer", object.id, 0, b"wrong")
            .await
            .unwrap());
        assert!(storage
            .put_shard("computer", object.id, 0, &data)
            .await
            .unwrap());
        assert!(storage
            .jobs_for(&keeper)
            .await
            .unwrap()
            .iter()
            .any(|job| matches!(
                job,
                Job::Store { bytes, .. } if *bytes == data
            )));
        assert!(storage
            .accept_stored(&keeper, object.id, 0, &sha256_of(&data))
            .await
            .unwrap());
        // Nothing returns until the owner asks, and a stranger's ask does nothing.
        assert!(!storage
            .put_shard(&keeper, object.id, 0, &data)
            .await
            .unwrap());
        assert!(storage
            .fetch("poor", "t1", "relay", None)
            .await
            .unwrap()
            .is_none());
        let asked = storage
            .fetch("payer", "t1", "relay", None)
            .await
            .unwrap()
            .unwrap();
        assert!(asked.available.is_empty());
        assert!(storage
            .jobs_for(&keeper)
            .await
            .unwrap()
            .contains(&Job::Return {
                object_id: object.id,
                index: 0,
                sha256: sha256_of(&data)
            }));
        assert!(storage
            .put_shard(&keeper, object.id, 0, &data)
            .await
            .unwrap());
        let got = storage
            .fetch("payer", "t1", "relay", Some(0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.available, vec![0]);
        assert_eq!(got.bytes.as_deref(), Some(&data[..]));
        storage.maintain().await.unwrap();
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn silent_keepers_are_replaced_and_proven_keepers_are_paid_once() {
        let Ok(fixture) =
            hivemind_database::postgres::create_isolated_test_pool("output_storage_repair").await
        else {
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .unwrap();
        for (user, funds) in [("payer", 1000), ("provider", 0)] {
            sqlx::query(
                "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'h', $2)",
            )
            .bind(user)
            .bind(funds as i64)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO tasks (task_id, owner) VALUES ('t', 'payer')")
            .execute(&pool)
            .await
            .unwrap();
        for n in 0..5 {
            worker(&pool, &format!("w{n}"), 2 * DAY).await;
        }
        let sealed: Vec<u8> = (0..100u8).collect();
        let shards = erasure::encode(&sealed, DATA_SHARDS, TOTAL_SHARDS).unwrap();
        let storage = OutputStorage::new(pool.clone(), 1000);
        let mut wanted = request("t", "out");
        wanted.sealed_size = sealed.len() as i64;
        wanted.holders = vec!["computer".into()];
        wanted.retention_secs = DAY;
        wanted.shards = shards
            .iter()
            .map(|s| ShardDigest {
                sha256: s.sha256(),
                size_bytes: s.bytes.len() as i64,
            })
            .collect();
        let object = storage.place(&wanted).await.unwrap();
        let keeper = |i: usize| object.shards[i].worker_id.clone();
        for (i, shard) in shards.iter().enumerate() {
            assert!(storage
                .put_shard("computer", object.id, i as i16, &shard.bytes)
                .await
                .unwrap());
            assert!(storage
                .accept_stored(&keeper(i), object.id, i as i16, &shard.sha256())
                .await
                .unwrap());
        }

        // Keeper 0 goes silent and a spare appears.
        worker(&pool, "spare", 2 * DAY).await;
        sqlx::query(
            "UPDATE worker_nodes SET last_heartbeat = NOW() - INTERVAL '1 hour'
             WHERE worker_id = $1",
        )
        .bind(keeper(0))
        .execute(&pool)
        .await
        .unwrap();
        // First pass only asks the others for their shards.
        assert_eq!(storage.repair_lost().await.unwrap(), 0);
        for (i, shard) in shards.iter().enumerate().skip(1) {
            assert!(storage
                .put_shard(&keeper(i), object.id, i as i16, &shard.bytes)
                .await
                .unwrap());
        }
        assert_eq!(storage.repair_lost().await.unwrap(), 1);
        assert!(storage
            .jobs_for("spare")
            .await
            .unwrap()
            .contains(&Job::Store {
                object_id: object.id,
                index: 0,
                sha256: shards[0].sha256(),
                bytes: shards[0].bytes.clone(),
            }));
        assert!(storage
            .accept_stored("spare", object.id, 0, &shards[0].sha256())
            .await
            .unwrap());

        // The spare proves possession when audited; then the object expires.
        assert_eq!(storage.audit_due().await.unwrap(), 1);
        assert_eq!(storage.audit_due().await.unwrap(), 0, "not again today");
        assert!(storage
            .put_shard("spare", object.id, 0, &shards[0].bytes)
            .await
            .unwrap());
        sqlx::query("UPDATE output_objects SET expires_at = NOW() WHERE id = $1")
            .bind(object.id)
            .execute(&pool)
            .await
            .unwrap();
        storage.maintain().await.unwrap();
        storage.maintain().await.unwrap();
        // 1000 charged, 90% split five ways: 180 for each of the five keepers.
        assert_eq!(balance(&pool, "provider").await, 900);
        assert_eq!(balance(&pool, "payer").await, 0);
        fixture.cleanup().await.ok();
    }
}
