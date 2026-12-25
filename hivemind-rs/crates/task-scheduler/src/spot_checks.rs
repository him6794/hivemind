//! Spot checks of completed managed tasks.
//!
//! Nodepool sends a sample of certified tasks to a verifier Worker its operator named in
//! `HIVEMIND_SPOT_CHECK_VERIFIERS`, and compares that output with the one the replicas agreed on. A verdict
//! changes no settlement, reputation or balance. The verifier never checks a task its own account computed.
//!
//! Sampling is off unless `HIVEMIND_SPOT_CHECK_RATE_BPS` is above zero. `HIVEMIND_SPOT_CHECK_SEED` stays on
//! Nodepool, so a Worker cannot tell which tasks will be run again.

use crate::task_repository::{ManagedConsensusAssignment, TaskRepository};
use anyhow::{ensure, Context, Result};
use hivemind_managed_consensus::output_digest;
use hivemind_managed_consensus::spot_check::{
    classify, is_sampled, RerunOutcome, SpotCheckVerdict,
};
use hivemind_proto::ManagedConsensusResult;
use prost::Message;
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Certificates older than this are never sampled, so turning sampling on does not queue the whole history.
const SAMPLE_WINDOW_DAYS: i32 = 7;
/// A re-run that has not answered after this long is handed out again, and its input access ends.
pub(crate) const CLAIM_TIMEOUT_MINUTES: i32 = 15;

#[derive(Debug, Clone)]
pub struct SpotCheckSettings {
    pub rate_bps: u64,
    pub seed: String,
    pub verifiers: Vec<String>,
}

impl SpotCheckSettings {
    /// `None` when spot checks are off. A half-set configuration is an error, not silence.
    pub fn from_env() -> Result<Option<Self>> {
        let rate_bps = match std::env::var("HIVEMIND_SPOT_CHECK_RATE_BPS") {
            Ok(rate) => rate
                .trim()
                .parse::<u64>()
                .context("HIVEMIND_SPOT_CHECK_RATE_BPS must be a whole number")?,
            Err(_) => 0,
        };
        if rate_bps == 0 {
            return Ok(None);
        }
        let seed = std::env::var("HIVEMIND_SPOT_CHECK_SEED").unwrap_or_default();
        ensure!(
            seed.len() >= 16,
            "set HIVEMIND_SPOT_CHECK_SEED to at least 16 characters"
        );
        let verifiers: Vec<String> = std::env::var("HIVEMIND_SPOT_CHECK_VERIFIERS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        ensure!(
            !verifiers.is_empty(),
            "set HIVEMIND_SPOT_CHECK_VERIFIERS to the Worker ids that re-run tasks"
        );
        Ok(Some(Self {
            rate_bps,
            seed,
            verifiers,
        }))
    }
}

/// Decides for each new certificate whether it is re-run. The decision is stored, so a task is sampled once even
/// if the rate or the seed changes later.
pub(crate) async fn record_samples(pool: &PgPool, rate_bps: u64, seed: &[u8]) -> Result<()> {
    // A task whose files came from its owner's machine has no copy a verifier could read later.
    let tasks: Vec<(String, bool)> = sqlx::query_as(
        "SELECT c.task_id, EXISTS (SELECT 1 FROM general_compute_artifacts a
                                   WHERE a.task_id = c.task_id AND a.transport_mode = 'p2p')
         FROM managed_consensus_certificates c
         WHERE c.created_at > NOW() - ($1::int * INTERVAL '1 day')
           AND NOT EXISTS (SELECT 1 FROM managed_spot_checks s WHERE s.task_id = c.task_id)
         ORDER BY c.created_at
         LIMIT 500",
    )
    .bind(SAMPLE_WINDOW_DAYS)
    .fetch_all(pool)
    .await?;
    for (task_id, peer_served) in tasks {
        sqlx::query(
            "INSERT INTO managed_spot_checks (task_id, sampled) VALUES ($1, $2)
             ON CONFLICT (task_id) DO NOTHING",
        )
        .bind(&task_id)
        .bind(!peer_served && is_sampled(&task_id, seed, rate_bps))
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The result the certificate's replicas agreed on. `None` when it is a failure or is no longer stored.
pub(crate) async fn agreed_result(
    pool: &PgPool,
    task_id: &str,
) -> Result<Option<ManagedConsensusResult>> {
    let bytes: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT r.result_json FROM managed_consensus_certificates c
         JOIN managed_consensus_replicas r
           ON r.attempt_id = c.attempt_id AND r.result_digest = c.result_digest
         WHERE c.task_id = $1 AND r.result_json IS NOT NULL
         LIMIT 1",
    )
    .bind(task_id)
    .fetch_optional(pool)
    .await?;
    Ok(bytes
        .and_then(|bytes| ManagedConsensusResult::decode(bytes.as_slice()).ok())
        .filter(|result| result.status == "completed"))
}

/// Reserves the oldest sampled task for `worker_id`, owned by `owner`, and records the identity its execution
/// token will carry. Only a reservation lets that Worker read the task's inputs.
pub(crate) async fn claim(
    pool: &PgPool,
    worker_id: &str,
    owner: &str,
    worker_ip: &str,
) -> Result<Option<(String, ManagedConsensusAssignment)>> {
    let nonce = Uuid::new_v4().simple().to_string();
    let row = sqlx::query(
        "WITH due AS (
             SELECT s.task_id FROM managed_spot_checks s
             WHERE s.sampled AND s.verdict IS NULL
               AND (s.claimed_at IS NULL OR s.claimed_at < NOW() - ($4::int * INTERVAL '1 minute'))
               AND NOT EXISTS (
                   SELECT 1 FROM managed_consensus_replicas r
                   WHERE r.task_id = s.task_id
                     AND (LOWER(r.provider_user) = LOWER($2) OR r.worker_id = $1))
             ORDER BY s.created_at, s.task_id
             LIMIT 1
             FOR UPDATE SKIP LOCKED
         )
         UPDATE managed_spot_checks s
         SET claimed_at = NOW(), verifier = $1,
             execution_id = 'spot-exec-' || $3, worker_attempt_id = 'spot-attempt-' || $3,
             round_id = 'spot-round-' || $3, replica_id = 'spot-replica-' || $3,
             request_digest = c.request_digest
         FROM due, managed_consensus_certificates c
         WHERE s.task_id = due.task_id AND c.task_id = due.task_id
         RETURNING s.task_id, c.attempt_id, s.execution_id, s.worker_attempt_id, s.round_id,
                   s.replica_id, s.request_digest",
    )
    .bind(worker_id)
    .bind(owner)
    .bind(&nonce)
    .bind(CLAIM_TIMEOUT_MINUTES)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| {
        (
            row.get("task_id"),
            ManagedConsensusAssignment {
                replica_id: row.get("replica_id"),
                worker_id: worker_id.to_owned(),
                worker_ip: worker_ip.to_owned(),
                attempt_id: row.get("attempt_id"),
                execution_id: row.get("execution_id"),
                round_id: row.get("round_id"),
                worker_attempt_id: row.get("worker_attempt_id"),
                request_digest: row.get("request_digest"),
            },
        )
    }))
}

/// Gives a reservation back when the verifier could not be reached, so it is tried again.
async fn release(pool: &PgPool, task_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE managed_spot_checks SET claimed_at = NULL
         WHERE task_id = $1 AND verdict IS NULL",
    )
    .bind(task_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Records the verdict of the re-run reserved for `worker_id`. A verdict is written once.
pub(crate) async fn submit(
    pool: &PgPool,
    worker_id: &str,
    task_id: &str,
    rerun: RerunOutcome,
) -> Result<&'static str> {
    let verdict = match agreed_result(pool, task_id)
        .await?
        .map_or(SpotCheckVerdict::Unverified, |agreed| {
            classify(&output_digest(&agreed.output), &rerun)
        }) {
        SpotCheckVerdict::Verified => "verified",
        SpotCheckVerdict::Mismatch => "mismatch",
        SpotCheckVerdict::Unverified => "unverified",
    };
    let updated = sqlx::query(
        "UPDATE managed_spot_checks SET verdict = $3, checked_at = NOW()
         WHERE task_id = $1 AND verifier = $2 AND verdict IS NULL",
    )
    .bind(task_id)
    .bind(worker_id)
    .bind(verdict)
    .execute(pool)
    .await?;
    ensure!(
        updated.rows_affected() == 1,
        "this spot check is not reserved for that Worker or already has a verdict"
    );
    Ok(verdict)
}

/// One pass: sample new certificates, then give each reachable verifier one task and record what it returns.
pub async fn run_once(
    repo: &TaskRepository,
    settings: &SpotCheckSettings,
    private_key_pem: &str,
) -> Result<()> {
    let pool = &repo.pool;
    record_samples(pool, settings.rate_bps, settings.seed.as_bytes()).await?;
    for worker_id in &settings.verifiers {
        let worker = sqlx::query(
            "SELECT username, ip FROM worker_nodes WHERE worker_id = $1 AND status <> 'OFFLINE'",
        )
        .bind(worker_id)
        .fetch_optional(pool)
        .await?;
        let Some(worker) = worker else {
            continue;
        };
        let owner: String = worker.get("username");
        let ip: String = worker.get("ip");
        let Some((task_id, assignment)) = claim(pool, worker_id, &owner, &ip).await? else {
            continue;
        };
        let Some(task) = repo.find_by_task_id(&task_id).await? else {
            continue;
        };
        let Some(agreed) = agreed_result(pool, &task_id).await? else {
            submit(pool, worker_id, &task_id, RerunOutcome::Failed).await?;
            continue;
        };
        let rerun = crate::dispatcher::execute_spot_check(
            repo,
            &task,
            &assignment,
            private_key_pem,
            agreed.usage_units,
        )
        .await;
        match rerun {
            Ok(result) if result.status == "completed" => {
                submit(
                    pool,
                    worker_id,
                    &task_id,
                    RerunOutcome::Completed(result.output),
                )
                .await?;
            }
            Ok(_) => {
                submit(pool, worker_id, &task_id, RerunOutcome::Failed).await?;
            }
            Err(error) => {
                tracing::warn!(%task_id, %worker_id, %error, "spot check could not be run");
                release(pool, &task_id).await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hivemind_config::HivemindConfig;

    async fn completed_task(pool: &PgPool, task_id: &str, input: &str, output: &str) {
        sqlx::query(
            "INSERT INTO tasks (task_id, owner, status, task_source, torrent_source)
             VALUES ($1, 'alice', 'COMPLETED', 'source', $2)",
        )
        .bind(task_id)
        .bind(input)
        .execute(pool)
        .await
        .unwrap();
        let attempt = Uuid::new_v4();
        let digest = format!("sha256:{}", "a".repeat(64));
        sqlx::query(
            "INSERT INTO managed_consensus_attempts
                (id, task_id, execution_id, round_id, request_digest, replica_count, quorum, deadline)
             VALUES ($1, $2, 'e', 'r', $3, 2, 2, NOW())",
        )
        .bind(attempt)
        .bind(task_id)
        .bind(&digest)
        .execute(pool)
        .await
        .unwrap();
        let result = ManagedConsensusResult {
            status: "completed".into(),
            output: output.as_bytes().to_vec(),
            usage_units: 42,
            ..Default::default()
        };
        sqlx::query(
            "INSERT INTO managed_consensus_replicas
                (task_id, attempt_id, replica_id, worker_id, provider_user, execution_id,
                 worker_attempt_id, request_digest, state, result_digest, result_json)
             VALUES ($1, $2, 'a', 'w', 'bob', 'e', 'wa', $3, 'reported', $3, $4)",
        )
        .bind(task_id)
        .bind(attempt)
        .bind(&digest)
        .bind(result.encode_to_vec())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO managed_consensus_certificates
                (task_id, attempt_id, execution_id, round_id, protocol_version, request_digest,
                 result_digest, output_bytes, quorum, matching_votes, participant_worker_ids,
                 participant_replica_ids, certificate_digest)
             VALUES ($1, $2, 'e', 'r', 1, $3, $3, 1, 2, 2, '[]', '[]', $4)",
        )
        .bind(task_id)
        .bind(attempt)
        .bind(&digest)
        .bind(format!("sha256:{task_id:0>64}"))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sampled_tasks_are_claimed_once_and_judged_by_their_output() {
        // Without a database this returns early, as the other database tests in this crate do.
        let config = HivemindConfig::for_test();
        let Ok(fixture) =
            hivemind_database::postgres::create_isolated_test_pool_with_config(&config, "spot")
                .await
        else {
            assert!(std::env::var("HIVEMIND_REQUIRE_TEST_DATABASE").is_err());
            return;
        };
        let pool = fixture.pool.clone();
        hivemind_database::postgres::run_migrations(&pool)
            .await
            .unwrap();
        let seed = b"0123456789abcdef";
        completed_task(&pool, "same", "1", "4").await;
        completed_task(&pool, "differs", "2", "9").await;
        completed_task(&pool, "breaks", "3", "16").await;

        record_samples(&pool, 10_000, seed).await.unwrap();
        // The account whose Worker computed the tasks checks none of them.
        assert!(claim(&pool, "v1", "bob", "10.0.0.1:1")
            .await
            .unwrap()
            .is_none());

        let mut claimed = Vec::new();
        while let Some((task_id, assignment)) =
            claim(&pool, "v1", "root", "10.0.0.1:1").await.unwrap()
        {
            assert_eq!(assignment.worker_id, "v1");
            assert!(assignment.execution_id.starts_with("spot-exec-"));
            claimed.push(task_id);
        }
        claimed.sort();
        assert_eq!(claimed, ["breaks", "differs", "same"]);

        let done = |output: &str| RerunOutcome::Completed(output.as_bytes().to_vec());
        assert!(submit(&pool, "other", "same", done("4")).await.is_err());
        assert_eq!(
            submit(&pool, "v1", "same", done("4")).await.unwrap(),
            "verified"
        );
        assert_eq!(
            submit(&pool, "v1", "differs", done("8")).await.unwrap(),
            "mismatch"
        );
        assert_eq!(
            submit(&pool, "v1", "breaks", RerunOutcome::TimedOut)
                .await
                .unwrap(),
            "unverified"
        );
        // A verdict is final.
        assert!(submit(&pool, "v1", "same", done("5")).await.is_err());

        pool.close().await;
        fixture.cleanup().await.ok();
    }
}
