//! Deletes credentials that stopped working long ago, so that their tables do not grow with every sign-in.

use sqlx::PgPool;
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Tables whose rows mean nothing once `expires_at` has passed. The week is for looking into a problem.
const TABLES: [&str; 4] = [
    "account_sessions",
    "account_tokens",
    "enrollment_credentials",
    "hcode_artifact_read_leases",
];

pub async fn delete_expired(pool: &PgPool) -> sqlx::Result<u64> {
    let mut deleted = 0;
    for table in TABLES {
        deleted += sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE expires_at < NOW() - INTERVAL '7 days'"
        )))
        .execute(pool)
        .await?
        .rows_affected();
    }
    Ok(deleted)
}

pub fn spawn(pool: PgPool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(INTERVAL);
        loop {
            ticker.tick().await;
            match delete_expired(&pool).await {
                Ok(0) => {}
                Ok(deleted) => tracing::info!(deleted, "deleted expired credentials"),
                Err(error) => tracing::warn!(%error, "expired credentials were not deleted"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_sessions_that_ended_long_ago_are_deleted() {
        let Ok(fixture) = hivemind_database::postgres::create_isolated_test_pool("expiry").await
        else {
            return;
        };
        let pool = &fixture.pool;
        hivemind_database::postgres::run_migrations(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ('u', 'x', 0)")
            .execute(pool)
            .await
            .unwrap();
        for (id, days) in [("old", -8), ("recent", -6), ("open", 1)] {
            sqlx::query(
                "INSERT INTO account_sessions (id, username, expires_at)
                 VALUES ($1, 'u', NOW() + $2 * INTERVAL '1 day')",
            )
            .bind(id)
            .bind(days)
            .execute(pool)
            .await
            .unwrap();
        }
        assert_eq!(delete_expired(pool).await.unwrap(), 1);
        let left: Vec<String> = sqlx::query_scalar("SELECT id FROM account_sessions ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(left, ["open", "recent"]);
        fixture.cleanup().await.unwrap();
    }
}
