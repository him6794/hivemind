//! What an account has earned as a provider, read from the ledger.
//!
//! Every Worker dashboard asks for this every few seconds. Each half of these queries therefore
//! matches one partial index (`idx_ledger_entries_provider_time`, `idx_ledger_entries_worker_time`);
//! joined by `OR` they would read the whole ledger.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

/// The first condition is what the partial indexes are built on, the second is the exact rule.
macro_rules! settled_credits {
    ($columns:literal, $owner:literal) => {
        concat!(
            "SELECT ",
            $columns,
            " FROM ledger_entries
              WHERE status = 'settled' AND kind LIKE '%provider_credit%'
                AND (kind IN ('provider_credit', 'output_storage_provider_credit',
                              'llm_provider_credit')
                     OR kind ~ '^consensus_provider_credit_[0-9]+$')
                AND ",
            $owner
        )
    };
}

macro_rules! by_account {
    ($columns:literal) => {
        settled_credits!($columns, "provider_user = $1")
    };
}

/// Older entries name only the Worker, whose registered owner earned them.
macro_rules! by_worker {
    ($columns:literal) => {
        settled_credits!(
            $columns,
            "provider_user IS NULL AND provider_worker_id IN (
                 SELECT worker_id FROM worker_nodes WHERE username = $1)"
        )
    };
}

#[derive(Debug, sqlx::FromRow)]
pub struct Earning {
    pub task_id: String,
    pub payer_user: String,
    pub provider_worker_id: Option<String>,
    pub amount_cpt: i64,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

pub async fn total(pool: &PgPool, account: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(concat!(
        "SELECT (COALESCE((",
        by_account!("SUM(amount_cpt)"),
        "), 0) + COALESCE((",
        by_worker!("SUM(amount_cpt)"),
        "), 0))::BIGINT"
    ))
    .bind(account)
    .fetch_one(pool)
    .await
}

/// The latest entries, newest first.
pub async fn recent(pool: &PgPool, account: &str, limit: i64) -> sqlx::Result<Vec<Earning>> {
    sqlx::query_as(concat!(
        "(",
        by_account!("task_id, payer_user, provider_worker_id, amount_cpt, status, created_at"),
        " ORDER BY created_at DESC LIMIT $2) UNION ALL (",
        by_worker!("task_id, payer_user, provider_worker_id, amount_cpt, status, created_at"),
        " ORDER BY created_at DESC LIMIT $2) ORDER BY created_at DESC LIMIT $2"
    ))
    .bind(account)
    .bind(limit)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn earnings_count_each_settled_credit_once_and_use_the_indexes() {
        let config = hivemind_config::HivemindConfig::for_test();
        let fixture = match hivemind_database::postgres::create_isolated_test_pool_with_config(
            &config, "earnings",
        )
        .await
        {
            Ok(fixture) => fixture,
            Err(error) => {
                assert!(
                    std::env::var("HIVEMIND_REQUIRE_TEST_DATABASE").is_err(),
                    "{error}"
                );
                return;
            }
        };
        let pool = &fixture.pool;
        hivemind_database::postgres::run_migrations(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO worker_nodes (worker_id, username, ip) VALUES ('wa', 'ann', '10.0.0.1'), ('wb', 'bob', '10.0.0.2')")
            .execute(pool)
            .await
            .unwrap();
        // (worker, account, kind, amount, status, age in minutes)
        for (n, (worker, account, kind, amount, status, age)) in [
            ("wa", Some("ann"), "provider_credit", 1_i64, "settled", 9),
            ("wa", None, "provider_credit", 2, "settled", 8),
            (
                "wb",
                Some("ann"),
                "consensus_provider_credit_12",
                4,
                "settled",
                7,
            ),
            ("wa", Some("ann"), "llm_provider_credit", 8, "settled", 6),
            (
                "wa",
                None,
                "output_storage_provider_credit",
                16,
                "settled",
                5,
            ),
            // None of these is Ann's settled income.
            ("wa", Some("bob"), "provider_credit", 100, "settled", 4),
            ("wb", None, "provider_credit", 200, "settled", 3),
            ("wa", Some("ann"), "provider_credit", 400, "pending", 2),
            ("wa", Some("ann"), "platform_fee", 800, "settled", 1),
            (
                "wa",
                Some("ann"),
                "consensus_provider_credit_x",
                1600,
                "settled",
                1,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query(
                "INSERT INTO ledger_entries (task_id, payer_user, provider_worker_id, provider_user,
                     kind, amount_cpt, status, idempotency_key, created_at)
                 VALUES ($1, 'payer', $2, $3, $4, $5, $6, $1, NOW() - $7 * INTERVAL '1 minute')",
            )
            .bind(format!("t{n}"))
            .bind(worker)
            .bind(account)
            .bind(kind)
            .bind(amount)
            .bind(status)
            .bind(age)
            .execute(pool)
            .await
            .unwrap();
        }
        assert_eq!(total(pool, "ann").await.unwrap(), 31);
        assert_eq!(total(pool, "bob").await.unwrap(), 300);
        assert_eq!(total(pool, "nobody").await.unwrap(), 0);
        let amounts = |rows: Vec<Earning>| rows.iter().map(|r| r.amount_cpt).collect::<Vec<_>>();
        assert_eq!(
            amounts(recent(pool, "ann", 100).await.unwrap()),
            [16, 8, 4, 2, 1]
        );
        assert_eq!(amounts(recent(pool, "ann", 2).await.unwrap()), [16, 8]);

        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
        for (query, index) in [
            (
                concat!("EXPLAIN ", by_account!("amount_cpt")),
                "idx_ledger_entries_provider_time",
            ),
            (
                concat!("EXPLAIN ", by_worker!("amount_cpt")),
                "idx_ledger_entries_worker_time",
            ),
        ] {
            let plan: Vec<String> = sqlx::query_scalar(query)
                .bind("ann")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
            assert!(plan.join("\n").contains(index), "{plan:#?}");
        }
        drop(tx);
        fixture.cleanup().await.ok();
    }
}
