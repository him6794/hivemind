use anyhow::{Context, Result};
use hivemind_config::HivemindConfig;
#[cfg(any(test, debug_assertions))]
use sqlx::postgres::PgConnectOptions;
use sqlx::postgres::{PgPool, PgPoolOptions};
#[cfg(any(test, debug_assertions))]
use sqlx::AssertSqlSafe;
#[cfg(any(test, debug_assertions))]
use std::str::FromStr;
#[cfg(any(test, debug_assertions))]
use uuid::Uuid;

pub async fn create_pool(config: &HivemindConfig) -> Result<PgPool> {
    let pool = pool_options(config)
        .connect(&config.database.url)
        .await
        .context("Failed to connect to PostgreSQL")?;
    tracing::info!("Connected to PostgreSQL");
    Ok(pool)
}

/// SQLSTATE raised by PostgreSQL when it breaks a lock cycle.
const DEADLOCK_DETECTED: &str = "40P01";

/// Locks the named `users` rows in ascending username order.
///
/// A transaction that updates more than one `users.balance` row takes these locks
/// before its first balance update. Concurrent transactions then reach a shared
/// account in the same order, so they cannot close a lock cycle. Duplicate names
/// are locked once.
pub async fn lock_user_accounts(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    usernames: &[&str],
) -> Result<()> {
    let ordered: std::collections::BTreeSet<&str> = usernames.iter().copied().collect();
    for username in ordered {
        sqlx::query("SELECT username FROM users WHERE username = $1 FOR UPDATE")
            .bind(username)
            .fetch_optional(&mut **tx)
            .await
            .with_context(|| format!("failed to lock account {username}"))?;
    }
    Ok(())
}

/// True when the error chain contains PostgreSQL's `deadlock_detected` error.
pub fn is_deadlock_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::Database(database)) if database.code().as_deref() == Some(DEADLOCK_DETECTED)
        )
    })
}

fn pool_options(config: &HivemindConfig) -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(config.database.max_connections)
        .min_connections(config.database.min_connections)
        .idle_timeout(std::time::Duration::from_secs(
            config.database.idle_timeout_secs,
        ))
        .acquire_timeout(std::time::Duration::from_secs(
            config.database.connect_timeout_secs,
        ))
}

#[cfg(any(test, debug_assertions))]
pub struct IsolatedTestPool {
    pub pool: PgPool,
    admin_pool: PgPool,
    schema_name: String,
}

#[cfg(any(test, debug_assertions))]
impl IsolatedTestPool {
    pub fn schema_name(&self) -> &str {
        &self.schema_name
    }

    pub async fn cleanup(self) -> Result<()> {
        self.pool.close().await;
        let sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema_name);
        sqlx::query(AssertSqlSafe(sql))
            .execute(&self.admin_pool)
            .await?;
        self.admin_pool.close().await;
        Ok(())
    }
}

#[cfg(any(test, debug_assertions))]
pub async fn create_isolated_test_pool(test_name: &str) -> Result<IsolatedTestPool> {
    let config = HivemindConfig::for_test();
    create_isolated_test_pool_with_config(&config, test_name).await
}

#[cfg(any(test, debug_assertions))]
pub async fn create_isolated_test_pool_with_config(
    config: &HivemindConfig,
    test_name: &str,
) -> Result<IsolatedTestPool> {
    let result = create_isolated_test_pool_with_config_inner(config, test_name).await;
    if let Err(error) = &result {
        panic_if_required_test_database(error, "setup");
    }
    result
}

#[cfg(any(test, debug_assertions))]
async fn create_isolated_test_pool_with_config_inner(
    config: &HivemindConfig,
    test_name: &str,
) -> Result<IsolatedTestPool> {
    let schema_name = unique_test_schema_name(test_name);
    let admin_pool = match pool_options(config)
        .max_connections(1)
        .min_connections(0)
        .connect(&config.database.url)
        .await
        .context("Failed to connect to PostgreSQL test database")
    {
        Ok(pool) => pool,
        Err(error) => {
            #[cfg(any(test, debug_assertions))]
            panic_if_required_test_database(&error, "connection");
            return Err(error);
        }
    };

    let create_schema_sql = format!("CREATE SCHEMA {}", schema_name);
    sqlx::query(AssertSqlSafe(create_schema_sql))
        .execute(&admin_pool)
        .await?;

    let connect_options = PgConnectOptions::from_str(&config.database.url)?
        .options([("search_path", format!("{schema_name},public"))]);
    let pool = match pool_options(config)
        .max_connections(config.database.max_connections.clamp(1, 5))
        .min_connections(0)
        .connect_with(connect_options)
        .await
        .context("Failed to connect to isolated PostgreSQL test schema")
    {
        Ok(pool) => pool,
        Err(error) => {
            #[cfg(any(test, debug_assertions))]
            panic_if_required_test_database(&error, "isolated-schema connection");
            return Err(error);
        }
    };

    Ok(IsolatedTestPool {
        pool,
        admin_pool,
        schema_name,
    })
}

#[cfg(any(test, debug_assertions))]
fn unique_test_schema_name(test_name: &str) -> String {
    let label: String = test_name
        .chars()
        .filter_map(|ch| {
            if ch.is_ascii_alphanumeric() {
                Some(ch.to_ascii_lowercase())
            } else if ch == '_' || ch == '-' {
                Some('_')
            } else {
                None
            }
        })
        .take(18)
        .collect();
    let label = if label.is_empty() { "case" } else { &label };
    format!("hm_test_{}_{}", label, Uuid::new_v4().simple())
}

const MIGRATION_ADVISORY_LOCK_KEY: i64 = 7_184_239_104;

#[cfg(any(test, debug_assertions))]
fn required_test_database() -> bool {
    matches!(
        std::env::var("HIVEMIND_REQUIRE_TEST_DATABASE").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    )
}

#[cfg(any(test, debug_assertions))]
fn panic_if_required_test_database(error: impl std::fmt::Display, operation: &str) {
    if required_test_database() {
        panic!("required PostgreSQL test database {operation} failed: {error}");
    }
}

pub async fn run_migrations(pool: &PgPool) -> Result<()> {
    let result = run_migrations_inner(pool).await;
    #[cfg(any(test, debug_assertions))]
    if let Err(error) = &result {
        panic_if_required_test_database(error, "migration");
    }
    result
}

async fn run_migrations_inner(pool: &PgPool) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(MIGRATION_ADVISORY_LOCK_KEY)
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS account_sessions (
            id TEXT PRIMARY KEY,
            username VARCHAR(255) NOT NULL,
            expires_at TIMESTAMPTZ NOT NULL,
            revoked_at TIMESTAMPTZ,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS users (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            username VARCHAR(255) NOT NULL UNIQUE,
            password_hash VARCHAR(255) NOT NULL,
            balance BIGINT NOT NULL DEFAULT 0,
            is_active BOOLEAN NOT NULL DEFAULT true,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS worker_nodes (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            worker_id VARCHAR(255) NOT NULL UNIQUE,
            username VARCHAR(255) NOT NULL,
            ip VARCHAR(45) NOT NULL,
            virtual_ip VARCHAR(45),
            hostname VARCHAR(255),
            cpu_cores INTEGER NOT NULL DEFAULT 0,
            memory_gb INTEGER NOT NULL DEFAULT 0,
            cpu_score INTEGER NOT NULL DEFAULT 0,
            gpu_score INTEGER NOT NULL DEFAULT 0,
            gpu_memory_gb INTEGER NOT NULL DEFAULT 0,
            gpu_name VARCHAR(255),
            vram_mb BIGINT NOT NULL DEFAULT 0,
            storage_total_gb BIGINT NOT NULL DEFAULT 0,
            storage_available_gb BIGINT NOT NULL DEFAULT 0,
            provider_enabled BOOLEAN NOT NULL DEFAULT true,
            cpu_cores_limit INTEGER NOT NULL DEFAULT 0,
            memory_gb_limit INTEGER NOT NULL DEFAULT 0,
            gpu_memory_gb_limit INTEGER NOT NULL DEFAULT 0,
            storage_gb_limit BIGINT NOT NULL DEFAULT 0,
            min_cpt_per_hour BIGINT NOT NULL DEFAULT 0,
            location VARCHAR(255) NOT NULL DEFAULT '',
            status VARCHAR(20) NOT NULL DEFAULT 'ACTIVE',
            cpu_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
            memory_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
            gpu_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
            gpu_memory_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
            available_memory_gb INTEGER NOT NULL DEFAULT 0,
            queue_capacity INTEGER NOT NULL DEFAULT 0,
            general_compute_capabilities_json TEXT,
            managed_dsl_capabilities_json TEXT,
            admission_mode VARCHAR(32) NOT NULL DEFAULT 'private_static',
            dynamic_capabilities_json TEXT,
            dynamic_capabilities_digest VARCHAR(71),
            dynamic_admission_ready BOOLEAN NOT NULL DEFAULT false,
            dynamic_readiness_reason VARCHAR(255),
            dynamic_observed_at TIMESTAMPTZ,
            benchmark_report_json TEXT,
            resource_observation_json TEXT,
            last_heartbeat TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            registered_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS enrollment_credentials (
            credential_id UUID PRIMARY KEY,
            owner VARCHAR(255) NOT NULL REFERENCES users(username) ON DELETE CASCADE,
            role VARCHAR(16) NOT NULL CHECK (role IN ('master', 'worker')),
            client_instance_id VARCHAR(128) NOT NULL,
            token_sha256 VARCHAR(64) NOT NULL UNIQUE,
            issued_at TIMESTAMPTZ NOT NULL,
            expires_at TIMESTAMPTZ NOT NULL,
            redeemed_at TIMESTAMPTZ,
            redeemed_identity_id UUID
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS client_identities (
            identity_id UUID PRIMARY KEY,
            owner VARCHAR(255) NOT NULL REFERENCES users(username) ON DELETE CASCADE,
            role VARCHAR(16) NOT NULL CHECK (role IN ('master', 'worker')),
            client_instance_id VARCHAR(128) NOT NULL,
            worker_id VARCHAR(255) UNIQUE,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (owner, role, client_instance_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tasks (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL UNIQUE,
            owner VARCHAR(255) NOT NULL,
            worker_id VARCHAR(255),
            worker_ip VARCHAR(45),
            status VARCHAR(20) NOT NULL DEFAULT 'PENDING',
            status_message TEXT,
            output TEXT,
            result_torrent TEXT,
            torrent_source TEXT,
            runtime TEXT,
            task_source TEXT,
            general_compute_manifest_json BYTEA,
            managed_gpu_manifest_json BYTEA,
            managed_dsl_backend_id VARCHAR(255),
            managed_dsl_semantics_manifest_sha256 VARCHAR(71),
            expected_btih VARCHAR(64),
            cpu_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
            memory_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
            gpu_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
            gpu_memory_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
            req_cpu_score INTEGER NOT NULL DEFAULT 0,
            req_gpu_score INTEGER NOT NULL DEFAULT 0,
            req_memory_gb INTEGER NOT NULL DEFAULT 0,
            req_gpu_memory_gb INTEGER NOT NULL DEFAULT 0,
            req_storage_gb BIGINT NOT NULL DEFAULT 0,
            host_count INTEGER NOT NULL DEFAULT 1,
            max_cpt BIGINT NOT NULL DEFAULT 0,
            billing_settled BOOLEAN NOT NULL DEFAULT false,
            billed_amount BIGINT NOT NULL DEFAULT 0,
            managed_executed_ops BIGINT NOT NULL DEFAULT 0,
            managed_output_bytes BIGINT NOT NULL DEFAULT 0,
            managed_receipt_json TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0
                CONSTRAINT tasks_retry_count_nonnegative CHECK (retry_count >= 0),
            max_retries INTEGER NOT NULL DEFAULT 3
                CONSTRAINT tasks_max_retries_nonnegative CHECK (max_retries >= 0),
            deadline TIMESTAMPTZ,
            deterministic BOOLEAN NOT NULL DEFAULT false,
            side_effects BOOLEAN NOT NULL DEFAULT false,
            priority INTEGER NOT NULL DEFAULT 0,
            cpu_time_ms BIGINT NOT NULL DEFAULT 0,
            wall_time_ms BIGINT NOT NULL DEFAULT 0,
            peak_memory_mb BIGINT NOT NULL DEFAULT 0,
            download_bytes BIGINT NOT NULL DEFAULT 0,
            cache_hits BIGINT NOT NULL DEFAULT 0,
            execution_observation_json TEXT,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            last_update TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            completed_at TIMESTAMPTZ
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE tasks
         ADD COLUMN IF NOT EXISTS worker_id VARCHAR(255),
         ADD COLUMN IF NOT EXISTS worker_ip VARCHAR(45),
         ADD COLUMN IF NOT EXISTS status VARCHAR(20) NOT NULL DEFAULT 'PENDING',
         ADD COLUMN IF NOT EXISTS status_message TEXT,
         ADD COLUMN IF NOT EXISTS output TEXT,
         ADD COLUMN IF NOT EXISTS result_torrent TEXT,
         ADD COLUMN IF NOT EXISTS torrent_source TEXT,
         ADD COLUMN IF NOT EXISTS runtime TEXT,
         ADD COLUMN IF NOT EXISTS task_source TEXT,
         ADD COLUMN IF NOT EXISTS general_compute_manifest_json BYTEA,
         ADD COLUMN IF NOT EXISTS managed_gpu_manifest_json BYTEA,
         ADD COLUMN IF NOT EXISTS managed_dsl_backend_id VARCHAR(255),
         ADD COLUMN IF NOT EXISTS managed_dsl_semantics_manifest_sha256 VARCHAR(71),
         ADD COLUMN IF NOT EXISTS expected_btih VARCHAR(64),
         ADD COLUMN IF NOT EXISTS cpu_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS memory_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS gpu_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS gpu_memory_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS req_cpu_score INTEGER NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS req_gpu_score INTEGER NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS req_memory_gb INTEGER NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS req_gpu_memory_gb INTEGER NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS req_storage_gb BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS host_count INTEGER NOT NULL DEFAULT 1,
         ADD COLUMN IF NOT EXISTS max_cpt BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS billing_settled BOOLEAN NOT NULL DEFAULT false,
         ADD COLUMN IF NOT EXISTS billed_amount BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS managed_executed_ops BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS managed_output_bytes BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS managed_receipt_json TEXT,
         ADD COLUMN IF NOT EXISTS retry_count INTEGER NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS max_retries INTEGER NOT NULL DEFAULT 3,
         ADD COLUMN IF NOT EXISTS deadline TIMESTAMPTZ,
         ADD COLUMN IF NOT EXISTS deterministic BOOLEAN NOT NULL DEFAULT false,
         ADD COLUMN IF NOT EXISTS side_effects BOOLEAN NOT NULL DEFAULT false,
         ADD COLUMN IF NOT EXISTS priority INTEGER NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS cpu_time_ms BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS wall_time_ms BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS peak_memory_mb BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS download_bytes BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS cache_hits BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS execution_observation_json TEXT,
         ADD COLUMN IF NOT EXISTS created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
         ADD COLUMN IF NOT EXISTS last_update TIMESTAMPTZ NOT NULL DEFAULT NOW(),
         ADD COLUMN IF NOT EXISTS completed_at TIMESTAMPTZ;",
    )
    .execute(&mut *tx)
    .await?;

    let invalid_retry_rows: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM tasks
             WHERE retry_count IS NULL
                OR retry_count < 0
                OR max_retries IS NULL
                OR max_retries < 0
         )",
    )
    .fetch_one(&mut *tx)
    .await?;
    if invalid_retry_rows {
        anyhow::bail!(
            "tasks contains NULL or negative retry_count/max_retries; remediate the rows before starting"
        );
    }
    sqlx::query(
        "ALTER TABLE tasks
         ALTER COLUMN retry_count SET NOT NULL,
         ALTER COLUMN max_retries SET NOT NULL",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"DO $$
        BEGIN
            IF NOT EXISTS (
                SELECT 1
                FROM pg_constraint
                WHERE conrelid = 'tasks'::regclass
                  AND conname = 'tasks_retry_count_nonnegative'
            ) THEN
                ALTER TABLE tasks
                    ADD CONSTRAINT tasks_retry_count_nonnegative
                    CHECK (retry_count >= 0);
            END IF;
            IF NOT EXISTS (
                SELECT 1
                FROM pg_constraint
                WHERE conrelid = 'tasks'::regclass
                  AND conname = 'tasks_max_retries_nonnegative'
            ) THEN
                ALTER TABLE tasks
                    ADD CONSTRAINT tasks_max_retries_nonnegative
                    CHECK (max_retries >= 0);
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_consensus_policies (
            task_id VARCHAR(255) PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
            protocol_version INTEGER NOT NULL,
            replica_count INTEGER NOT NULL CHECK (replica_count >= 2 AND replica_count <= 7),
            quorum INTEGER NOT NULL,
            deterministic_required BOOLEAN NOT NULL DEFAULT true,
            mode VARCHAR(16) NOT NULL DEFAULT 'disabled',
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            CHECK (quorum > replica_count / 2 AND quorum <= replica_count)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_consensus_attempts (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            execution_id VARCHAR(255) NOT NULL,
            round_id VARCHAR(255) NOT NULL,
            request_digest VARCHAR(71) NOT NULL,
            replica_count INTEGER NOT NULL CHECK (replica_count >= 2 AND replica_count <= 7),
            quorum INTEGER NOT NULL,
            mode VARCHAR(16) NOT NULL DEFAULT 'enforce',
            state VARCHAR(32) NOT NULL DEFAULT 'pending',
            deadline TIMESTAMPTZ NOT NULL,
            failure_reason TEXT,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            completed_at TIMESTAMPTZ,
            UNIQUE (task_id, round_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE managed_consensus_attempts
         ADD COLUMN IF NOT EXISTS mode VARCHAR(16) NOT NULL DEFAULT 'enforce';",
    )
    .execute(&mut *tx)
    .await?;

    // NULL marks an attempt created before the initial count was persisted. Settlement
    // keeps its relaxed replica-set check for those rows.
    sqlx::query(
        "ALTER TABLE managed_consensus_attempts
         ADD COLUMN IF NOT EXISTS initial_replicas INTEGER CHECK (initial_replicas >= 1);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE managed_consensus_attempts
         ADD COLUMN IF NOT EXISTS added_replicas INTEGER NOT NULL DEFAULT 0
             CHECK (added_replicas >= 0);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_consensus_worker_reservations (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            attempt_id UUID NOT NULL REFERENCES managed_consensus_attempts(id) ON DELETE CASCADE,
            worker_id VARCHAR(255) NOT NULL,
            state VARCHAR(16) NOT NULL DEFAULT 'active',
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            released_at TIMESTAMPTZ,
            UNIQUE (attempt_id, worker_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_managed_consensus_worker_reservations_active
         ON managed_consensus_worker_reservations(worker_id, state);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_consensus_replicas (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            attempt_id UUID NOT NULL REFERENCES managed_consensus_attempts(id) ON DELETE CASCADE,
            replica_id VARCHAR(255) NOT NULL,
            worker_id VARCHAR(255) NOT NULL,
            worker_ip VARCHAR(255) NOT NULL DEFAULT '',
            provider_user VARCHAR(255) NOT NULL DEFAULT '',
            execution_id VARCHAR(255) NOT NULL,
            worker_attempt_id VARCHAR(255) NOT NULL,
            request_digest VARCHAR(71) NOT NULL,
            transfer_generation BIGINT,
            state VARCHAR(32) NOT NULL DEFAULT 'assigned',
            success BOOLEAN,
            result_digest VARCHAR(71),
            output_bytes BIGINT,
            result_json BYTEA,
            usage_units BIGINT,
            executed_ops BIGINT,
            rejection_reason TEXT,
            assigned_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            reported_at TIMESTAMPTZ,
            UNIQUE (attempt_id, replica_id),
            UNIQUE (attempt_id, worker_id),
            UNIQUE (attempt_id, worker_attempt_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE managed_consensus_replicas
         ADD COLUMN IF NOT EXISTS worker_ip VARCHAR(255) NOT NULL DEFAULT '',
         ADD COLUMN IF NOT EXISTS provider_user VARCHAR(255) NOT NULL DEFAULT '';",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_consensus_certificates (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            attempt_id UUID NOT NULL REFERENCES managed_consensus_attempts(id) ON DELETE RESTRICT,
            execution_id VARCHAR(255) NOT NULL,
            round_id VARCHAR(255) NOT NULL,
            protocol_version INTEGER NOT NULL,
            request_digest VARCHAR(71) NOT NULL,
            result_digest VARCHAR(71) NOT NULL,
            output_bytes BIGINT NOT NULL,
            quorum INTEGER NOT NULL,
            matching_votes INTEGER NOT NULL,
            participant_worker_ids JSONB NOT NULL,
            participant_replica_ids JSONB NOT NULL,
            certificate_digest VARCHAR(71) NOT NULL,
            evidence_level VARCHAR(32) NOT NULL DEFAULT 'replicated',
            mode VARCHAR(16) NOT NULL DEFAULT 'enforce',
            settlement_authorized BOOLEAN NOT NULL DEFAULT true,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (task_id),
            UNIQUE (attempt_id),
            UNIQUE (certificate_digest)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE managed_consensus_certificates
         ADD COLUMN IF NOT EXISTS mode VARCHAR(16) NOT NULL DEFAULT 'enforce',
         ADD COLUMN IF NOT EXISTS settlement_authorized BOOLEAN NOT NULL DEFAULT true;",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_consensus_settlements (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) UNIQUE NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            certificate_id UUID NOT NULL REFERENCES managed_consensus_certificates(id) ON DELETE RESTRICT,
            payer_user VARCHAR(255) NOT NULL,
            amount_cpt BIGINT NOT NULL CHECK (amount_cpt >= 0),
            platform_fee_cpt BIGINT NOT NULL CHECK (platform_fee_cpt >= 0),
            provider_total_cpt BIGINT NOT NULL CHECK (provider_total_cpt >= 0),
            billing_version VARCHAR(64) NOT NULL,
            cost_model_version VARCHAR(64) NOT NULL,
            settlement_basis VARCHAR(64) NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (certificate_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE managed_consensus_settlements
         ADD COLUMN IF NOT EXISTS id UUID DEFAULT gen_random_uuid();",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE managed_consensus_settlements SET id = gen_random_uuid() WHERE id IS NULL;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE managed_consensus_settlements ALTER COLUMN id SET NOT NULL;")
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_managed_consensus_settlements_certificate
         ON managed_consensus_settlements(certificate_id);",
    )
    .execute(&mut *tx)
    .await?;

    // v1 managed-function billing is usage-based and has a separate escrow
    // record from the frozen certificate settlement table above. The hold is
    // per attempt so retries cannot reuse or overwrite another attempt's
    // reservation, and certificate_id remains nullable for no-quorum outcomes.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_consensus_usage_holds (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            attempt_id UUID NOT NULL REFERENCES managed_consensus_attempts(id) ON DELETE CASCADE,
            owner VARCHAR(255) NOT NULL,
            max_cpt BIGINT NOT NULL CHECK (max_cpt > 0),
            replica_count INTEGER NOT NULL CHECK (replica_count >= 2 AND replica_count <= 7),
            reserved_usage_cpt BIGINT NOT NULL CHECK (reserved_usage_cpt >= 0),
            reserved_fee_cpt BIGINT NOT NULL CHECK (reserved_fee_cpt >= 0),
            held_total_cpt BIGINT NOT NULL CHECK (held_total_cpt >= 0),
            actual_usage_cpt BIGINT NOT NULL DEFAULT 0 CHECK (actual_usage_cpt >= 0),
            actual_fee_cpt BIGINT NOT NULL DEFAULT 0 CHECK (actual_fee_cpt >= 0),
            charged_amount_cpt BIGINT NOT NULL DEFAULT 0 CHECK (charged_amount_cpt >= 0),
            refund_cpt BIGINT NOT NULL DEFAULT 0 CHECK (refund_cpt >= 0),
            state VARCHAR(24) NOT NULL DEFAULT 'held'
                CHECK (state IN ('held', 'settled', 'released')),
            terminal_outcome VARCHAR(32) NOT NULL,
            certificate_id UUID REFERENCES managed_consensus_certificates(id) ON DELETE RESTRICT,
            billing_version VARCHAR(64) NOT NULL,
            cost_model_version VARCHAR(64) NOT NULL,
            settlement_basis VARCHAR(64) NOT NULL,
            settlement_plan_hash VARCHAR(71),
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            settled_at TIMESTAMPTZ,
            UNIQUE (task_id, attempt_id),
            UNIQUE (attempt_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_consensus_replica_payouts (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            hold_id UUID NOT NULL REFERENCES managed_consensus_usage_holds(id) ON DELETE CASCADE,
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            attempt_id UUID NOT NULL REFERENCES managed_consensus_attempts(id) ON DELETE CASCADE,
            replica_id VARCHAR(255) NOT NULL,
            worker_id VARCHAR(255) NOT NULL,
            provider_user VARCHAR(255),
            usage_units BIGINT NOT NULL CHECK (usage_units >= 0),
            payout_amount_cpt BIGINT NOT NULL CHECK (payout_amount_cpt >= 0),
            eligible BOOLEAN NOT NULL,
            result_digest VARCHAR(71),
            result_status VARCHAR(16),
            rejection_reason TEXT,
            idempotency_key TEXT NOT NULL UNIQUE,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (hold_id, replica_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_managed_consensus_usage_holds_task
         ON managed_consensus_usage_holds(task_id, state);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_managed_consensus_replica_payouts_task
         ON managed_consensus_replica_payouts(task_id, attempt_id);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_managed_consensus_attempts_active
         ON managed_consensus_attempts(state, deadline);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_managed_consensus_replicas_worker
         ON managed_consensus_replicas(worker_id, state);",
    )
    .execute(&mut *tx)
    .await?;
    // Rows arrive in this order, so a block range index of a few pages finds the recent ones.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_managed_consensus_replicas_assigned
         ON managed_consensus_replicas USING brin (assigned_at);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE tasks
         ADD COLUMN IF NOT EXISTS managed_consensus_version INTEGER,
         ADD COLUMN IF NOT EXISTS managed_consensus_mode VARCHAR(16),
         ADD COLUMN IF NOT EXISTS managed_replica_count INTEGER,
         ADD COLUMN IF NOT EXISTS managed_quorum INTEGER,
         ADD COLUMN IF NOT EXISTS managed_consensus_state VARCHAR(32),
         ADD COLUMN IF NOT EXISTS managed_consensus_attempt_id UUID,
         ADD COLUMN IF NOT EXISTS managed_result_digest VARCHAR(71),
         ADD COLUMN IF NOT EXISTS managed_certificate_id UUID,
         ADD COLUMN IF NOT EXISTS managed_votes_received INTEGER NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS managed_winning_votes INTEGER NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS managed_consensus_updated_at TIMESTAMPTZ;",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS general_compute_results (
            task_id VARCHAR(255) PRIMARY KEY,
            worker_id VARCHAR(255) NOT NULL,
            result_json BYTEA NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS general_compute_settlements (
            task_id VARCHAR(255) PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
            worker_id VARCHAR(255) NOT NULL,
            execution_id VARCHAR(255) NOT NULL,
            attempt_id VARCHAR(255) NOT NULL,
            idempotency_key VARCHAR(255) NOT NULL,
            request_digest VARCHAR(71) NOT NULL,
            billing_version VARCHAR(64) NOT NULL,
            cost_model_version VARCHAR(64) NOT NULL,
            usage_claim_json BYTEA NOT NULL,
            evidence_level VARCHAR(32) NOT NULL,
            settlement_basis VARCHAR(64) NOT NULL,
            amount_cpt BIGINT NOT NULL CHECK (amount_cpt >= 0),
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS general_compute_artifact_sources (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            artifact_id VARCHAR(255) NOT NULL,
            sha256 VARCHAR(71) NOT NULL,
            size_bytes BIGINT NOT NULL,
            content BYTEA NOT NULL,
            expires_at TIMESTAMPTZ,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (task_id, artifact_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE general_compute_artifact_sources
         ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ;",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_general_compute_artifact_sources_task
         ON general_compute_artifact_sources(task_id);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS general_compute_artifact_chunks (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            artifact_id VARCHAR(255) NOT NULL,
            offset_bytes BIGINT NOT NULL,
            size_bytes BIGINT NOT NULL,
            sha256 VARCHAR(71) NOT NULL,
            content BYTEA NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (task_id, artifact_id, offset_bytes)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_general_compute_artifact_chunks_task
         ON general_compute_artifact_chunks(task_id, artifact_id, offset_bytes);",
    )
    .execute(&mut *tx)
    .await?;

    // Immutable artifact identity and lifecycle state are separate from the
    // mutable per-attempt request manifest and from uploaded chunk content.
    // This lets retries/workers reuse the same artifact while preventing a
    // later manifest edit from changing the bytes that Nodepool will trust.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS general_compute_artifacts (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            artifact_id VARCHAR(255) NOT NULL,
            sha256 VARCHAR(71) NOT NULL,
            size_bytes BIGINT NOT NULL,
            expected_chunk_count BIGINT NOT NULL,
            availability_status VARCHAR(32) NOT NULL DEFAULT 'pending',
            complete BOOLEAN NOT NULL DEFAULT false,
            expires_at TIMESTAMPTZ,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (task_id, artifact_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    // New hcode admissions pin the account UUID. Legacy metadata cannot be
    // backfilled from a username that may now belong to a recreated account.
    sqlx::query(
        "ALTER TABLE general_compute_artifacts
         ADD COLUMN IF NOT EXISTS owner_user_id UUID REFERENCES users(id) ON DELETE SET NULL;",
    )
    .execute(&mut *tx)
    .await?;

    // `central` keeps the existing Nodepool byte store. `p2p` tasks are only
    // dispatchable while a live, probed source holds the artifact; they never
    // fall back to Nodepool bytes.
    sqlx::query(
        "ALTER TABLE general_compute_artifacts
         ADD COLUMN IF NOT EXISTS transport_mode VARCHAR(16) NOT NULL DEFAULT 'central'
         CHECK (transport_mode IN ('central', 'p2p'));",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_gpu_results (
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            attempt_id VARCHAR(256) NOT NULL,
            attempt_generation BIGINT NOT NULL CHECK (attempt_generation > 0),
            worker_id VARCHAR(255) NOT NULL,
            result_json BYTEA NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (task_id, attempt_generation)
        );",
    )
    .execute(&mut *tx)
    .await?;

    // Bind each managed GPU attempt to the exact operator-owned capability
    // snapshot and device selected at assignment time. Later registration
    // updates must not invalidate terminal handling for an in-flight attempt.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_gpu_attempt_bindings (
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            attempt_generation BIGINT NOT NULL CHECK (attempt_generation > 0),
            worker_id VARCHAR(255) NOT NULL,
            capability_snapshot_json BYTEA NOT NULL,
            selected_gpu_json BYTEA NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (task_id, attempt_generation)
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_managed_gpu_attempt_bindings_worker
         ON managed_gpu_attempt_bindings(worker_id);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE managed_gpu_attempt_bindings
         ALTER COLUMN attempt_generation SET NOT NULL;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"DO $$
        BEGIN
            IF NOT EXISTS (
                SELECT 1
                FROM pg_constraint
                WHERE conrelid = 'managed_gpu_attempt_bindings'::regclass
                  AND conname = 'managed_gpu_attempt_bindings_attempt_generation_positive'
            ) THEN
                ALTER TABLE managed_gpu_attempt_bindings
                    ADD CONSTRAINT managed_gpu_attempt_bindings_attempt_generation_positive
                    CHECK (attempt_generation > 0);
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;

    // table so stale immutable bindings cannot block task cleanup.
    sqlx::query(
        r#"DO $$
        DECLARE
            constraint_name text;
        BEGIN
            FOR constraint_name IN
                SELECT c.conname
                FROM pg_constraint c
                WHERE c.conrelid = 'managed_gpu_attempt_bindings'::regclass
                  AND c.confrelid = 'tasks'::regclass
                  AND c.contype = 'f'
                  AND c.confdeltype <> 'c'
            LOOP
                EXECUTE format(
                    'ALTER TABLE managed_gpu_attempt_bindings DROP CONSTRAINT %I',
                    constraint_name
                );
            END LOOP;

            IF NOT EXISTS (
                SELECT 1
                FROM pg_constraint c
                WHERE c.conrelid = 'managed_gpu_attempt_bindings'::regclass
                  AND c.confrelid = 'tasks'::regclass
                  AND c.contype = 'f'
                  AND c.confdeltype = 'c'
            ) THEN
                ALTER TABLE managed_gpu_attempt_bindings
                    ADD CONSTRAINT managed_gpu_attempt_bindings_task_id_fkey
                    FOREIGN KEY (task_id) REFERENCES tasks(task_id) ON DELETE CASCADE;
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;

    // Active GPU assignments from before immutable binding support cannot be
    // reconstructed safely. Quarantine them instead of inventing a device or
    // capability snapshot that Nodepool never authorized.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_gpu_attempt_quarantines (
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            attempt_generation BIGINT NOT NULL CHECK (attempt_generation > 0),
            worker_id VARCHAR(255),
            reason VARCHAR(255) NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (task_id, attempt_generation)
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_managed_gpu_attempt_quarantines_worker
         ON managed_gpu_attempt_quarantines(worker_id);",
    )
    .execute(&mut *tx)
    .await?;
    // Existing active assignments are reconciled after all legacy task columns
    // have been upgraded below.

    // Older installations created one GPU result row per task. Upgrade that
    // table to retain one immutable typed result for each attempt so a failed
    // attempt can be retried without losing its audit record.
    sqlx::query(
        "ALTER TABLE managed_gpu_results
         ADD COLUMN IF NOT EXISTS attempt_id VARCHAR(256);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE managed_gpu_results
         ADD COLUMN IF NOT EXISTS attempt_generation BIGINT;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE managed_gpu_results
         SET attempt_id = CASE
                 WHEN NULLIF(BTRIM(attempt_id), '') IS NULL THEN
                     CASE
                         WHEN OCTET_LENGTH('legacy-' || task_id) <= 256
                             THEN 'legacy-' || task_id
                         ELSE 'legacy-' || md5(task_id)
                     END
                 ELSE attempt_id
             END,
             attempt_generation = COALESCE(attempt_generation, 1)
         WHERE attempt_id IS NULL
            OR BTRIM(attempt_id) = ''
            OR attempt_generation IS NULL;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"DO $$
        BEGIN
            IF EXISTS (
                SELECT 1
                FROM managed_gpu_results
                WHERE OCTET_LENGTH(attempt_id) > 256
            ) THEN
                RAISE EXCEPTION 'managed_gpu_results.attempt_id exceeds 256 bytes';
            END IF;
            IF EXISTS (
                SELECT 1
                FROM managed_gpu_results
                WHERE attempt_generation IS NULL OR attempt_generation <= 0
            ) THEN
                RAISE EXCEPTION 'managed_gpu_results.attempt_generation must be positive';
            END IF;
            IF EXISTS (
                SELECT 1
                FROM managed_gpu_results
                GROUP BY task_id, attempt_generation
                HAVING COUNT(*) > 1
            ) THEN
                RAISE EXCEPTION 'managed_gpu_results contains duplicate task/generation rows';
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE managed_gpu_results
         ALTER COLUMN attempt_id TYPE VARCHAR(256)
             USING attempt_id::text;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE managed_gpu_results
         ALTER COLUMN attempt_id SET NOT NULL,
         ALTER COLUMN attempt_generation SET NOT NULL;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"DO $$
        DECLARE
            current_pk_name text;
            current_pk_definition text;
        BEGIN
            SELECT c.conname, pg_get_constraintdef(c.oid)
              INTO current_pk_name, current_pk_definition
            FROM pg_constraint c
            WHERE c.conrelid = 'managed_gpu_results'::regclass
              AND c.contype = 'p';

            IF current_pk_name IS NULL THEN
                ALTER TABLE managed_gpu_results
                    ADD CONSTRAINT managed_gpu_results_pkey
                    PRIMARY KEY (task_id, attempt_generation);
            ELSIF current_pk_definition <> 'PRIMARY KEY (task_id, attempt_generation)' THEN
                EXECUTE format(
                    'ALTER TABLE managed_gpu_results DROP CONSTRAINT %I',
                    current_pk_name
                );
                ALTER TABLE managed_gpu_results
                    ADD CONSTRAINT managed_gpu_results_pkey
                    PRIMARY KEY (task_id, attempt_generation);
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"DO $$
        BEGIN
            IF NOT EXISTS (
                SELECT 1
                FROM pg_constraint
                WHERE conrelid = 'managed_gpu_results'::regclass
                  AND conname = 'managed_gpu_results_attempt_generation_positive'
            ) THEN
                ALTER TABLE managed_gpu_results
                    ADD CONSTRAINT managed_gpu_results_attempt_generation_positive
                    CHECK (attempt_generation > 0);
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_managed_gpu_results_task_attempt
         ON managed_gpu_results(task_id, attempt_id);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_gpu_settlements (
            task_id VARCHAR(255) PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
            worker_id VARCHAR(255) NOT NULL,
            execution_id VARCHAR(256) NOT NULL,
            attempt_id VARCHAR(256) NOT NULL,
            idempotency_key VARCHAR(256) NOT NULL,
            request_digest VARCHAR(71) NOT NULL,
            attempt_generation BIGINT NOT NULL CHECK (attempt_generation > 0),
            billing_version VARCHAR(64) NOT NULL,
            cost_model_version VARCHAR(64) NOT NULL,
            usage_claim_json BYTEA NOT NULL,
            evidence_level VARCHAR(32) NOT NULL,
            settlement_basis VARCHAR(64) NOT NULL,
            amount_cpt BIGINT NOT NULL CHECK (amount_cpt >= 0),
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE managed_gpu_settlements
         ADD COLUMN IF NOT EXISTS attempt_generation BIGINT NOT NULL DEFAULT 1",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "ALTER TABLE managed_gpu_settlements
         ALTER COLUMN execution_id TYPE VARCHAR(256)
             USING execution_id::text,
         ALTER COLUMN attempt_id TYPE VARCHAR(256)
             USING attempt_id::text,
         ALTER COLUMN idempotency_key TYPE VARCHAR(256)
             USING idempotency_key::text;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE managed_gpu_settlements
         SET attempt_generation = 1
         WHERE attempt_generation IS NULL;",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        r#"DO $$
        BEGIN
            IF EXISTS (
                SELECT 1
                FROM managed_gpu_settlements
                WHERE NULLIF(BTRIM(execution_id), '') IS NULL
                   OR NULLIF(BTRIM(attempt_id), '') IS NULL
                   OR NULLIF(BTRIM(idempotency_key), '') IS NULL
            ) THEN
                RAISE EXCEPTION 'managed_gpu_settlements contains incomplete immutable identity';
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE managed_gpu_settlements
         ALTER COLUMN execution_id SET NOT NULL,
         ALTER COLUMN attempt_id SET NOT NULL,
         ALTER COLUMN idempotency_key SET NOT NULL;",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        r#"DO $$
        BEGIN
            IF EXISTS (
                SELECT 1
                FROM managed_gpu_settlements
                WHERE OCTET_LENGTH(execution_id) > 256
                   OR OCTET_LENGTH(attempt_id) > 256
                   OR OCTET_LENGTH(idempotency_key) > 256
            ) THEN
                RAISE EXCEPTION 'managed_gpu_settlements identity exceeds 256 bytes';
            END IF;
            IF EXISTS (
                SELECT 1
                FROM managed_gpu_settlements
                WHERE attempt_generation IS NULL OR attempt_generation <= 0
            ) THEN
                RAISE EXCEPTION 'managed_gpu_settlements.attempt_generation must be positive';
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE managed_gpu_settlements
         ALTER COLUMN attempt_generation SET DEFAULT 1,
         ALTER COLUMN attempt_generation SET NOT NULL;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"DO $$
        BEGIN
            IF NOT EXISTS (
                SELECT 1
                FROM pg_constraint
                WHERE conrelid = 'managed_gpu_settlements'::regclass
                  AND conname = 'managed_gpu_settlements_attempt_generation_positive'
            ) THEN
                ALTER TABLE managed_gpu_settlements
                    ADD CONSTRAINT managed_gpu_settlements_attempt_generation_positive
                    CHECK (attempt_generation > 0);
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_general_compute_artifacts_task
         ON general_compute_artifacts(task_id, artifact_id);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS general_compute_artifact_manifest_chunks (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            artifact_id VARCHAR(255) NOT NULL,
            offset_bytes BIGINT NOT NULL,
            size_bytes BIGINT NOT NULL,
            sha256 VARCHAR(71) NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (task_id, artifact_id, offset_bytes),
            FOREIGN KEY (task_id, artifact_id)
                REFERENCES general_compute_artifacts(task_id, artifact_id)
                ON DELETE CASCADE
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_general_compute_artifact_manifest_chunks
         ON general_compute_artifact_manifest_chunks(task_id, artifact_id, offset_bytes);",
    )
    .execute(&mut *tx)
    .await?;

    // Nodepool-owned cross-worker transfer coordination. A lease is scoped to
    // one immutable execution attempt and one Worker; reassignment revokes the
    // previous active row and allocates the next monotonically increasing
    // generation. Worker-local CAS state is never treated as shared storage.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS general_compute_transfer_leases (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
            execution_id VARCHAR(255) NOT NULL,
            attempt_id VARCHAR(255) NOT NULL,
            worker_id VARCHAR(255) NOT NULL,
            generation BIGINT NOT NULL CHECK (generation > 0),
            state VARCHAR(16) NOT NULL DEFAULT 'active',
            expires_at TIMESTAMPTZ,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (task_id, execution_id, attempt_id, worker_id, generation),
            CONSTRAINT general_compute_transfer_leases_state_check
                CHECK (state IN ('active', 'revoked', 'expired'))
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_general_compute_transfer_leases_active_task
         ON general_compute_transfer_leases(task_id)
         WHERE state = 'active';",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_general_compute_transfer_leases_identity
         ON general_compute_transfer_leases(task_id, execution_id, attempt_id, worker_id, generation);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE general_compute_transfer_leases
         ALTER COLUMN generation SET NOT NULL;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"DO $$
        BEGIN
            IF NOT EXISTS (
                SELECT 1
                FROM pg_constraint
                WHERE conrelid = 'general_compute_transfer_leases'::regclass
                  AND conname = 'general_compute_transfer_leases_generation_positive'
            ) THEN
                ALTER TABLE general_compute_transfer_leases
                    ADD CONSTRAINT general_compute_transfer_leases_generation_positive
                    CHECK (generation > 0);
            END IF;
        END $$;"#,
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS vpn_peers (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            worker_id VARCHAR(255) NOT NULL UNIQUE,
            hostname VARCHAR(255) NOT NULL,
            virtual_ip VARCHAR(45) NOT NULL UNIQUE,
            auth_key VARCHAR(255),
            online BOOLEAN NOT NULL DEFAULT false,
            last_seen TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    // Only newly authenticated issuance creates a binding. Legacy VPN rows and
    // caller-reported addresses must never be backfilled as verified identities.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS vpn_peer_enrollments (
            enrollment_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            peer_id UUID NOT NULL UNIQUE REFERENCES vpn_peers(id) ON DELETE CASCADE,
            user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            controller_url TEXT NOT NULL CHECK (octet_length(controller_url) BETWEEN 1 AND 4096),
            namespace VARCHAR(255) NOT NULL CHECK (length(namespace) > 0),
            headscale_key_id BIGINT NOT NULL CHECK (headscale_key_id > 0),
            issued_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (controller_url, headscale_key_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    // Enrollment IDs deliberately have no FK: re-issuance replaces the ID.
    // A source retains the old ID and fails the live equality check instead of
    // blocking VPN rotation or inheriting the new enrollment through a cascade.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS hcode_artifact_sources (
            source_id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            registration_id UUID NOT NULL,
            artifact_row_id UUID NOT NULL REFERENCES general_compute_artifacts(id) ON DELETE CASCADE,
            owner_user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            peer_id UUID NOT NULL REFERENCES vpn_peers(id) ON DELETE CASCADE,
            enrollment_id UUID NOT NULL,
            headscale_node_id BIGINT NOT NULL CHECK (headscale_node_id > 0),
            overlay_ipv4 VARCHAR(15) NOT NULL
                CHECK (family(overlay_ipv4::inet) = 4 AND overlay_ipv4::inet <<= '100.64.0.0/10'::inet),
            observed_at TIMESTAMPTZ NOT NULL,
            expires_at TIMESTAMPTZ NOT NULL,
            revoked_at TIMESTAMPTZ,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (artifact_row_id, peer_id),
            CHECK (expires_at > observed_at)
        );",
    )
    .execute(&mut *tx)
    .await?;

    // One replaceable pre-dispatch probe per source. Generation equality fences
    // observations across renewals; no JWT or sampled bytes are stored here.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS hcode_artifact_probes (
            source_id UUID PRIMARY KEY REFERENCES hcode_artifact_sources(source_id) ON DELETE CASCADE,
            probe_id UUID NOT NULL UNIQUE,
            registration_id UUID NOT NULL,
            enrollment_id UUID NOT NULL,
            artifact_row_id UUID NOT NULL REFERENCES general_compute_artifacts(id) ON DELETE CASCADE,
            owner_user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            scope JSONB NOT NULL,
            overlay_ipv4 VARCHAR(15) NOT NULL,
            owner_expires_at TIMESTAMPTZ NOT NULL,
            source_expires_at TIMESTAMPTZ NOT NULL,
            started_at TIMESTAMPTZ NOT NULL,
            expires_at TIMESTAMPTZ NOT NULL,
            verified_at TIMESTAMPTZ,
            available_until TIMESTAMPTZ
        );",
    )
    .execute(&mut *tx)
    .await?;

    // One replaceable capability per source/replica/manifest offset bounds row
    // growth. Registration/enrollment IDs are fences, not cascading references.
    // Store validated claims, never the reusable execution JWT itself.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS hcode_artifact_read_leases (
            lease_id UUID PRIMARY KEY,
            source_id UUID NOT NULL REFERENCES hcode_artifact_sources(source_id) ON DELETE CASCADE,
            registration_id UUID NOT NULL,
            enrollment_id UUID NOT NULL,
            artifact_row_id UUID NOT NULL REFERENCES general_compute_artifacts(id) ON DELETE CASCADE,
            replica_row_id UUID NOT NULL REFERENCES managed_consensus_replicas(id) ON DELETE CASCADE,
            owner_user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            offset_bytes BIGINT NOT NULL CHECK (offset_bytes >= 0),
            execution_claims JSONB NOT NULL,
            scope JSONB NOT NULL,
            overlay_ipv4 VARCHAR(15) NOT NULL,
            expires_at TIMESTAMPTZ NOT NULL,
            UNIQUE (source_id, replica_row_id, offset_bytes)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ledger_entries (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL,
            payer_user VARCHAR(255) NOT NULL,
            provider_worker_id VARCHAR(255),
            provider_user VARCHAR(255),
            kind VARCHAR(64) NOT NULL,
            amount_cpt BIGINT NOT NULL,
            currency VARCHAR(16) NOT NULL DEFAULT 'CPT',
            status VARCHAR(32) NOT NULL,
            idempotency_key TEXT NOT NULL UNIQUE,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE ledger_entries
         ALTER COLUMN idempotency_key TYPE TEXT
             USING idempotency_key::text;",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS worker_reputation (
            worker_id VARCHAR(255) PRIMARY KEY,
            successful_tasks BIGINT NOT NULL DEFAULT 0,
            failed_tasks BIGINT NOT NULL DEFAULT 0,
            score INTEGER NOT NULL DEFAULT 100,
            banned BOOLEAN NOT NULL DEFAULT false,
            last_attested_at TIMESTAMPTZ,
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS task_attestations (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL,
            worker_id VARCHAR(255) NOT NULL,
            verifier_worker_id VARCHAR(255),
            verdict VARCHAR(32) NOT NULL,
            confidence INTEGER NOT NULL DEFAULT 0,
            details TEXT,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS artifacts (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL,
            artifact_key VARCHAR(255) NOT NULL UNIQUE,
            checksum_sha1 VARCHAR(64) NOT NULL,
            size_bytes BIGINT NOT NULL DEFAULT 0,
            storage_path TEXT NOT NULL,
            status VARCHAR(32) NOT NULL DEFAULT 'ready',
            resume_supported BOOLEAN NOT NULL DEFAULT true,
            dedup_hit BOOLEAN NOT NULL DEFAULT false,
            expires_at TIMESTAMPTZ,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS admin_audit_logs (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            admin_user VARCHAR(255) NOT NULL,
            action VARCHAR(64) NOT NULL,
            target_type VARCHAR(64) NOT NULL,
            target_id VARCHAR(255) NOT NULL DEFAULT '',
            detail JSONB NOT NULL DEFAULT '{}'::jsonb,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS cache_alert_anomalies (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            severity VARCHAR(16) NOT NULL,
            cache_hit_rate DOUBLE PRECISION NOT NULL DEFAULT 0,
            low_threshold DOUBLE PRECISION NOT NULL DEFAULT 0,
            high_threshold DOUBLE PRECISION NOT NULL DEFAULT 0,
            message TEXT NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_tasks_owner ON tasks(owner);")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_tasks_owner_created_at ON tasks(owner, created_at DESC);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks(status);")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_tasks_pending_priority_created_at
         ON tasks(priority DESC, created_at ASC)
         WHERE status IN ('PENDING', 'QUEUED');",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_tasks_assigned_timeout
         ON tasks(last_update, priority DESC, created_at ASC)
         WHERE status = 'ASSIGNED';",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_tasks_billing_pending ON tasks (status)
         WHERE billing_settled = false",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_tasks_worker_id ON tasks(worker_id);")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_general_compute_results_worker_id
         ON general_compute_results(worker_id);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_tasks_torrent_source_worker_completed
         ON tasks(torrent_source, worker_id, completed_at DESC)
         WHERE status = 'COMPLETED' AND torrent_source IS NOT NULL AND worker_id IS NOT NULL;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_worker_nodes_status ON worker_nodes(status);")
        .execute(&mut *tx)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_worker_nodes_username ON worker_nodes(username);")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_enrollment_credentials_owner
         ON enrollment_credentials(owner, expires_at);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_client_identities_owner
         ON client_identities(owner, role);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_vpn_peers_worker_id ON vpn_peers(worker_id);")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_ledger_entries_task_id ON ledger_entries(task_id);",
    )
    .execute(&mut *tx)
    .await?;
    // A provider's earnings; see `earnings.rs` in node-manager.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_ledger_entries_provider_time
         ON ledger_entries (provider_user, created_at DESC) INCLUDE (kind, amount_cpt)
         WHERE status = 'settled' AND provider_user IS NOT NULL
           AND kind LIKE '%provider_credit%'",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_ledger_entries_worker_time
         ON ledger_entries (provider_worker_id, created_at DESC) INCLUDE (kind, amount_cpt)
         WHERE status = 'settled' AND provider_user IS NULL
           AND kind LIKE '%provider_credit%'",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_task_attestations_task_id ON task_attestations(task_id);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_artifacts_task_id ON artifacts(task_id);")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_admin_audit_logs_created_at ON admin_audit_logs(created_at DESC);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_cache_alert_anomalies_created_at ON cache_alert_anomalies(created_at DESC);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query("ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS gpu_name VARCHAR(255);")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS vram_mb BIGINT NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS storage_total_gb BIGINT NOT NULL DEFAULT 0;")
        .execute(&mut *tx)
        .await?;
    sqlx::query("ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS storage_available_gb BIGINT NOT NULL DEFAULT 0;")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS provider_enabled BOOLEAN NOT NULL DEFAULT true;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS cpu_cores_limit INTEGER NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS memory_gb_limit INTEGER NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS gpu_memory_gb_limit INTEGER NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS storage_gb_limit BIGINT NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS min_cpt_per_hour BIGINT NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS general_compute_capabilities_json TEXT;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS managed_dsl_capabilities_json TEXT;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS admission_mode VARCHAR(32) NOT NULL DEFAULT 'private_static';",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS dynamic_capabilities_json TEXT;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS dynamic_capabilities_digest VARCHAR(71);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS dynamic_admission_ready BOOLEAN NOT NULL DEFAULT false;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS dynamic_readiness_reason VARCHAR(255);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS dynamic_observed_at TIMESTAMPTZ;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS benchmark_report_json TEXT;")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "ALTER TABLE worker_nodes ADD COLUMN IF NOT EXISTS resource_observation_json TEXT;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS req_storage_gb BIGINT NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE tasks ADD COLUMN IF NOT EXISTS runtime TEXT;")
        .execute(&mut *tx)
        .await?;
    sqlx::query("ALTER TABLE tasks ADD COLUMN IF NOT EXISTS task_source TEXT;")
        .execute(&mut *tx)
        .await?;
    sqlx::query("ALTER TABLE tasks ADD COLUMN IF NOT EXISTS general_compute_manifest_json BYTEA;")
        .execute(&mut *tx)
        .await?;
    sqlx::query("ALTER TABLE tasks ADD COLUMN IF NOT EXISTS managed_dsl_backend_id VARCHAR(255);")
        .execute(&mut *tx)
        .await?;
    sqlx::query("ALTER TABLE tasks ADD COLUMN IF NOT EXISTS managed_gpu_manifest_json BYTEA;")
        .execute(&mut *tx)
        .await?;
    // Inline files leave the manifest once the task has ended.
    sqlx::query(
        "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS manifest_stripped BOOLEAN NOT NULL DEFAULT FALSE;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_tasks_unstripped_manifests ON tasks (completed_at)
         WHERE general_compute_manifest_json IS NOT NULL AND NOT manifest_stripped;",
    )
    .execute(&mut *tx)
    .await?;
    // The condition is the one `strip_programs` asks for.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_tasks_unstripped_programs ON tasks (completed_at)
         WHERE runtime = 'wasm-wasi-v1' AND task_source NOT LIKE 'sha256:%';",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS managed_dsl_semantics_manifest_sha256 VARCHAR(71);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS managed_executed_ops BIGINT NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE tasks ADD COLUMN IF NOT EXISTS managed_output_bytes BIGINT NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE tasks ADD COLUMN IF NOT EXISTS managed_receipt_json TEXT;")
        .execute(&mut *tx)
        .await?;
    sqlx::query("ALTER TABLE tasks ADD COLUMN IF NOT EXISTS execution_observation_json TEXT;")
        .execute(&mut *tx)
        .await?;

    // Old results are bound to the old runtime and semantic identity. Check
    // every round, including older rounds no longer selected by the task.
    // Schema creation and these checks share the migration transaction.
    let old_cpu_blocking: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM managed_consensus_attempts a
            JOIN tasks t ON t.task_id = a.task_id
            WHERE UPPER(BTRIM(t.runtime)) = 'MANAGED-FUNCTION-V1'
              AND (
                  a.state IN ('pending', 'dispatching', 'running', 'stop_pending',
                              'cancel_pending', 'quorum_stop_pending', 'shadow_stop_pending')
                  OR EXISTS (
                      SELECT 1 FROM managed_consensus_worker_reservations r
                      WHERE r.attempt_id = a.id AND r.state = 'active'
                  )
              )
        )",
    )
    .fetch_one(&mut *tx)
    .await?;
    if old_cpu_blocking {
        anyhow::bail!(
            "hcode migration blocked: managed-function-v1 has unfinished consensus rounds or worker reservations; drain and settle them with the old Nodepool before upgrading"
        );
    }
    // A typed GPU request cannot be renamed without invalidating its digest.
    // Missing-manifest rows still follow the existing quarantine below.
    let old_gpu_blocking: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM tasks
            WHERE UPPER(BTRIM(runtime)) = 'MANAGED-FUNCTION-GPU-V1'
              AND UPPER(status) NOT IN ('COMPLETED', 'FAILED', 'CANCELLED', 'OBSERVED')
              AND COALESCE(OCTET_LENGTH(managed_gpu_manifest_json), 0) > 0
        )",
    )
    .fetch_one(&mut *tx)
    .await?;
    if old_gpu_blocking {
        anyhow::bail!(
            "hcode migration blocked: managed-function-gpu-v1 has unfinished typed requests; drain or cancel them with the old Nodepool before upgrading"
        );
    }

    sqlx::query(
        "INSERT INTO managed_gpu_attempt_quarantines (
             task_id, attempt_generation, worker_id, reason
         )
         SELECT t.task_id,
                GREATEST(COALESCE(t.retry_count::BIGINT, 0) + 1, 1),
                t.worker_id,
                CASE
                    WHEN COALESCE(OCTET_LENGTH(t.managed_gpu_manifest_json), 0) = 0
                        THEN 'active managed GPU task has no persisted request manifest'
                    WHEN t.worker_id IS NULL
                        THEN 'active managed GPU task has no assigned Worker identity'
                    ELSE 'active managed GPU task has no matching immutable attempt binding'
                END
         FROM tasks t
         WHERE UPPER(BTRIM(COALESCE(t.runtime, ''))) = 'MANAGED-FUNCTION-GPU-V1'
           AND UPPER(t.status) IN ('ASSIGNED', 'RUNNING')
           AND (
               COALESCE(OCTET_LENGTH(t.managed_gpu_manifest_json), 0) = 0
               OR t.worker_id IS NULL
               OR NOT EXISTS (
                   SELECT 1
                   FROM managed_gpu_attempt_bindings b
                   WHERE b.task_id = t.task_id
                     AND b.attempt_generation = GREATEST(COALESCE(t.retry_count::BIGINT, 0) + 1, 1)
                     AND b.worker_id = t.worker_id
               )
           )
         ON CONFLICT (task_id, attempt_generation) DO NOTHING;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE tasks t
         SET status = 'FAILED',
             status_message = CASE
                 WHEN COALESCE(OCTET_LENGTH(t.managed_gpu_manifest_json), 0) = 0
                     THEN 'Managed GPU attempt quarantined: request manifest is unavailable'
                 WHEN t.worker_id IS NULL
                     THEN 'Managed GPU attempt quarantined: assigned Worker identity is unavailable'
                 ELSE 'Managed GPU attempt quarantined: immutable attempt binding is unavailable'
             END,
             output = NULL,
             result_torrent = NULL,
             torrent_source = NULL,
             expected_btih = NULL,
             billing_settled = FALSE,
             billed_amount = 0,
             managed_executed_ops = 0,
             managed_output_bytes = 0,
             managed_receipt_json = NULL,
             cpu_usage = 0,
             memory_usage = 0,
             gpu_usage = 0,
             gpu_memory_usage = 0,
             cpu_time_ms = 0,
             wall_time_ms = 0,
             peak_memory_mb = 0,
             download_bytes = 0,
             cache_hits = 0,
             worker_id = NULL,
             worker_ip = NULL,
             last_update = NOW(),
             completed_at = COALESCE(t.completed_at, NOW())
         WHERE UPPER(BTRIM(COALESCE(t.runtime, ''))) = 'MANAGED-FUNCTION-GPU-V1'
           AND UPPER(t.status) IN ('ASSIGNED', 'RUNNING')
           AND (
               COALESCE(OCTET_LENGTH(t.managed_gpu_manifest_json), 0) = 0
               OR t.worker_id IS NULL
               OR NOT EXISTS (
                   SELECT 1
                   FROM managed_gpu_attempt_bindings b
                   WHERE b.task_id = t.task_id
                     AND b.attempt_generation = GREATEST(COALESCE(t.retry_count::BIGINT, 0) + 1, 1)
                     AND b.worker_id = t.worker_id
               )
           );",
    )
    .execute(&mut *tx)
    .await?;

    // Rename drained CPU tasks without rewriting execution evidence or v0 rows.
    sqlx::query(
        "UPDATE tasks
         SET runtime = 'hcode'
         WHERE UPPER(BTRIM(runtime)) = 'MANAGED-FUNCTION-V1';",
    )
    .execute(&mut *tx)
    .await?;

    // Rename the consensus billing/cost model versions, but only for holds
    // that are still `held`. Settled and released holds are immutable history
    // and keep their original identifiers. Each predicate is restricted to
    // the exact legacy value so already-migrated rows are left alone.
    sqlx::query(
        "UPDATE managed_consensus_usage_holds
         SET billing_version = 'hcode-billing-v1'
         WHERE state = 'held'
           AND billing_version = 'managed-function-v1-billing-v1';",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE managed_consensus_usage_holds
         SET billing_version = 'hcode-billing-v2-total-budget'
         WHERE state = 'held'
           AND billing_version = 'managed-function-v1-billing-v2-total-budget';",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE managed_consensus_usage_holds
         SET cost_model_version = 'hcode-execution-cpt-v1'
         WHERE state = 'held'
           AND cost_model_version = 'managed-function-v1-execution-cpt-v1';",
    )
    .execute(&mut *tx)
    .await?;

    // Website accounts: email verification, the welcome grant state, and single-use tokens for
    // email verification and password reset.
    sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS email VARCHAR(320);")
        .execute(&mut *tx)
        .await?;
    sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS email_verified_at TIMESTAMPTZ;")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "ALTER TABLE users ADD COLUMN IF NOT EXISTS welcome_grant_status VARCHAR(32) NOT NULL DEFAULT 'none';",
    )
    .execute(&mut *tx)
    .await?;
    // Set when the password changes. A token issued before this moment is refused (see auth::validate_session).
    sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS password_changed_at TIMESTAMPTZ;")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS users_verified_email_key
         ON users (LOWER(email)) WHERE email_verified_at IS NOT NULL;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS account_tokens (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            purpose VARCHAR(32) NOT NULL,
            token_hash VARCHAR(64) NOT NULL UNIQUE,
            expires_at TIMESTAMPTZ NOT NULL,
            used_at TIMESTAMPTZ,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS account_tokens_user_purpose_idx
         ON account_tokens (user_id, purpose);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS email_claim_expires_at TIMESTAMPTZ;")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "ALTER TABLE users ADD COLUMN IF NOT EXISTS username_reminder_requested_at TIMESTAMPTZ;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE account_tokens ADD COLUMN IF NOT EXISTS email_address VARCHAR(320);")
        .execute(&mut *tx)
        .await?;
    // Existing reservations retain their original deadline; restarting never extends it.
    sqlx::query(
        "UPDATE users SET email_claim_expires_at = created_at + INTERVAL '24 hours'
         WHERE email IS NOT NULL AND email_verified_at IS NULL AND email_claim_expires_at IS NULL",
    )
    .execute(&mut *tx)
    .await?;
    // Preserve verified ownership, otherwise keep the oldest reservation. Only the
    // duplicate email association is removed; accounts, balances and assets survive.
    sqlx::query(
        "WITH ranked AS (
            SELECT id, ROW_NUMBER() OVER (PARTITION BY LOWER(email)
                ORDER BY (email_verified_at IS NOT NULL) DESC, created_at, id) AS position
            FROM users WHERE email IS NOT NULL
         ), detached AS (
            UPDATE users SET email = NULL, email_claim_expires_at = NULL
            WHERE id IN (SELECT id FROM ranked WHERE position > 1)
              AND email_verified_at IS NULL RETURNING id
         ) UPDATE account_tokens SET used_at = NOW()
           WHERE user_id IN (SELECT id FROM detached) AND purpose = 'email_verification' AND used_at IS NULL",
    ).execute(&mut *tx).await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS users_email_key ON users (LOWER(email)) WHERE email IS NOT NULL",
    ).execute(&mut *tx).await?;
    sqlx::query(
        "UPDATE account_tokens t SET email_address = u.email FROM users u
         WHERE t.user_id = u.id AND t.purpose = 'email_verification' AND t.email_address IS NULL AND t.used_at IS NULL",
    ).execute(&mut *tx).await?;

    // API tokens hold only the SHA-256 digest of the token. The plain value is returned once, at creation.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS api_tokens (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            name VARCHAR(64) NOT NULL,
            token_prefix VARCHAR(16) NOT NULL,
            token_hash VARCHAR(64) NOT NULL UNIQUE,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            expires_at TIMESTAMPTZ NOT NULL,
            last_used_at TIMESTAMPTZ,
            revoked_at TIMESTAMPTZ
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS api_tokens_user_idx ON api_tokens (user_id);")
        .execute(&mut *tx)
        .await?;

    // The time of the account's last allowance claim. Null until the first claim.
    sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS last_allowance_at TIMESTAMPTZ;")
        .execute(&mut *tx)
        .await?;

    // Server-side jobs. A job owns its items; each item becomes one task when Nodepool submits it. The
    // runner advances jobs in transactions that lock the job row, so two Nodepool processes cannot submit the
    // same item twice.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS jobs (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            owner VARCHAR(255) NOT NULL,
            name VARCHAR(128) NOT NULL DEFAULT '',
            state VARCHAR(16) NOT NULL,
            note VARCHAR(255) NOT NULL DEFAULT '',
            source TEXT NOT NULL,
            per_item_max_cpt BIGINT NOT NULL,
            job_max_cpt BIGINT NOT NULL,
            replica_count INTEGER NOT NULL,
            cpu_score INTEGER NOT NULL DEFAULT 0,
            gpu_score INTEGER NOT NULL DEFAULT 0,
            memory_gb BIGINT NOT NULL DEFAULT 0,
            gpu_memory_gb BIGINT NOT NULL DEFAULT 0,
            storage_gb BIGINT NOT NULL DEFAULT 0,
            host_count INTEGER NOT NULL DEFAULT 1,
            item_count INTEGER NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            finished_at TIMESTAMPTZ
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS jobs_owner_created_idx ON jobs (owner, created_at DESC);",
    )
    .execute(&mut *tx)
    .await?;
    // The runner picks active jobs by when it last visited them, not by when they last changed. An idle job
    // therefore cannot keep the front of the order and starve the jobs behind it.
    sqlx::query(
        "ALTER TABLE jobs ADD COLUMN IF NOT EXISTS last_scanned_at TIMESTAMPTZ NOT NULL
             DEFAULT TIMESTAMPTZ '1970-01-01 00:00:00+00';",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DROP INDEX IF EXISTS jobs_active_idx;")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS jobs_scan_idx ON jobs (last_scanned_at, id)
         WHERE state IN ('running', 'cancelling');",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS job_items (
            job_id UUID NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
            item_index INTEGER NOT NULL,
            task_id VARCHAR(255) NOT NULL UNIQUE,
            input_json TEXT NOT NULL,
            state VARCHAR(16) NOT NULL,
            billed_cpt BIGINT NOT NULL DEFAULT 0,
            output TEXT NOT NULL DEFAULT '',
            status_message TEXT NOT NULL DEFAULT '',
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (job_id, item_index)
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE jobs ADD COLUMN IF NOT EXISTS reduce_source TEXT;")
        .execute(&mut *tx)
        .await?;
    // Pipeline nodes are job items with their own program, cap and dependencies.
    sqlx::query(
        "ALTER TABLE job_items
         ADD COLUMN IF NOT EXISTS node_id VARCHAR(64) NOT NULL DEFAULT '',
         ADD COLUMN IF NOT EXISTS node_source TEXT,
         ADD COLUMN IF NOT EXISTS node_input TEXT,
         ADD COLUMN IF NOT EXISTS node_max_cpt BIGINT,
         ADD COLUMN IF NOT EXISTS depends_on INTEGER[] NOT NULL DEFAULT '{}',
         ADD COLUMN IF NOT EXISTS node_runtime TEXT,
         ADD COLUMN IF NOT EXISTS node_dsl_backend TEXT,
         ADD COLUMN IF NOT EXISTS node_dsl_semantics TEXT,
         ADD COLUMN IF NOT EXISTS node_template BYTEA,
         ADD COLUMN IF NOT EXISTS node_manifest BYTEA,
         ADD COLUMN IF NOT EXISTS node_manifest_sha256 TEXT;",
    )
    .execute(&mut *tx)
    .await?;
    // Tensors on their way from one pipeline node to the next. A row lives until every dependent has its copy.
    sqlx::query(
        "ALTER TABLE job_items ADD COLUMN IF NOT EXISTS takes_files BOOLEAN NOT NULL DEFAULT false;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS pipeline_files (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            job_id UUID NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
            item_index INTEGER NOT NULL,
            name VARCHAR(64) NOT NULL,
            sha256 VARCHAR(71) NOT NULL,
            size_bytes BIGINT NOT NULL CHECK (size_bytes > 0),
            holders TEXT[] NOT NULL,
            bytes BYTEA,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            UNIQUE (job_id, item_index, name)
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS job_items_state_idx ON job_items (job_id, state);")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS job_items_unstripped_programs_idx ON job_items (task_id)
         WHERE node_runtime = 'wasm-wasi-v1' AND node_source NOT LIKE 'sha256:%';",
    )
    .execute(&mut *tx)
    .await?;

    // The system account holds the CPT pool. '!no-login' is not a valid bcrypt hash, so it can
    // never authenticate. ON CONFLICT keeps an existing balance across restarts.
    sqlx::query(
        "INSERT INTO users (username, password_hash, balance, is_active)
         VALUES ('system', '!no-login', 1000000000, true)
         ON CONFLICT (username) DO NOTHING;",
    )
    .execute(&mut *tx)
    .await?;

    // LLM signed model catalog, worker model state, prepaid block quotas, inference ledger,
    // private compute mesh device metadata.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS llm_model_catalogs (
            generation BIGINT PRIMARY KEY,
            catalog_json BYTEA NOT NULL,
            signature_hex VARCHAR(128) NOT NULL,
            published_by VARCHAR(255) NOT NULL,
            published_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS llm_worker_models (
            worker_id VARCHAR(255) NOT NULL,
            owner VARCHAR(255) NOT NULL,
            model_id VARCHAR(128) NOT NULL,
            state VARCHAR(32) NOT NULL DEFAULT 'loaded',
            seeding_eligible BOOLEAN NOT NULL DEFAULT FALSE,
            start_layer INTEGER NOT NULL DEFAULT 0,
            end_layer INTEGER NOT NULL DEFAULT 0,
            total_layers INTEGER NOT NULL DEFAULT 0,
            rtt_ms DOUBLE PRECISION NOT NULL DEFAULT 50.0,
            tokens_per_sec DOUBLE PRECISION NOT NULL DEFAULT 15.0,
            hardware_type VARCHAR(16) NOT NULL DEFAULT 'cpu',
            trust_tier VARCHAR(32) NOT NULL DEFAULT 'tier1_public',
            lan_endpoint VARCHAR(128) NOT NULL DEFAULT '',
            artifact_format VARCHAR(32) NOT NULL DEFAULT 'gguf',
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (worker_id, model_id)
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS llm_worker_models_model_state_idx
         ON llm_worker_models (model_id, state, updated_at DESC);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "ALTER TABLE llm_worker_models
         ADD COLUMN IF NOT EXISTS max_concurrent INTEGER NOT NULL DEFAULT 1 CHECK (max_concurrent >= 1);",
    )
    .execute(&mut *tx)
    .await?;
    // The Workers of an account that share a model none of them can hold alone. `assigned_*` is what Nodepool told a
    // Worker to hold, `ready_*` what it has loaded.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS llm_layer_workers (
            worker_id VARCHAR(255) PRIMARY KEY,
            owner VARCHAR(255) NOT NULL,
            model_id VARCHAR(128) NOT NULL,
            total_layers INTEGER NOT NULL,
            free_bytes BIGINT NOT NULL,
            endpoint VARCHAR(128) NOT NULL,
            max_concurrent INTEGER NOT NULL,
            assigned_start INTEGER NOT NULL DEFAULT 0,
            assigned_end INTEGER NOT NULL DEFAULT 0,
            assigned_context INTEGER NOT NULL DEFAULT 0,
            assigned_sequences INTEGER NOT NULL DEFAULT 0,
            ready_start INTEGER NOT NULL DEFAULT 0,
            ready_end INTEGER NOT NULL DEFAULT 0,
            ready_context INTEGER NOT NULL DEFAULT 0,
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS llm_layer_workers_owner_model_idx
         ON llm_layer_workers (owner, model_id);",
    )
    .execute(&mut *tx)
    .await?;
    // Which certified tasks are re-run, and what the re-run showed.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS managed_spot_checks (
            task_id VARCHAR(255) PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
            sampled BOOLEAN NOT NULL,
            verifier VARCHAR(255),
            claimed_at TIMESTAMPTZ,
            verdict VARCHAR(16) CHECK (verdict IN ('verified', 'mismatch', 'unverified')),
            checked_at TIMESTAMPTZ,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;
    // The execution identity of the reservation in progress, which authorizes the verifier's input reads.
    sqlx::query(
        "ALTER TABLE managed_spot_checks
         ADD COLUMN IF NOT EXISTS execution_id VARCHAR(255),
         ADD COLUMN IF NOT EXISTS worker_attempt_id VARCHAR(255),
         ADD COLUMN IF NOT EXISTS round_id VARCHAR(255),
         ADD COLUMN IF NOT EXISTS replica_id VARCHAR(255),
         ADD COLUMN IF NOT EXISTS request_digest VARCHAR(71),
         ADD COLUMN IF NOT EXISTS attempts INTEGER NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DROP INDEX IF EXISTS idx_managed_spot_checks_due")
        .execute(&mut *tx)
        .await?;
    // Each of these is read every few seconds, or for every replica, and must not grow with the history.
    for index in [
        "idx_tasks_consensus_attempt ON tasks (managed_consensus_attempt_id)
         WHERE managed_consensus_attempt_id IS NOT NULL",
        "idx_managed_consensus_replicas_task ON managed_consensus_replicas (task_id)",
        "idx_managed_consensus_certificates_created ON managed_consensus_certificates (created_at)",
        "idx_managed_spot_checks_queue ON managed_spot_checks (attempts, created_at, task_id)
         WHERE sampled AND verdict IS NULL",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE INDEX IF NOT EXISTS {index}"
        )))
        .execute(&mut *tx)
        .await?;
    }
    // Consent to serve other accounts. A row from a Worker that never sent it stays private.
    sqlx::query(
        "ALTER TABLE llm_worker_models
         ADD COLUMN IF NOT EXISTS accepts_public BOOLEAN NOT NULL DEFAULT FALSE;",
    )
    .execute(&mut *tx)
    .await?;
    // What a Worker runs a model with: the backend module, the GGUF quantization, the output limit its memory
    // allows, and the window each slot holds. Reported by the Worker; the output limit caps each request.
    sqlx::query(
        "ALTER TABLE llm_worker_models
         ADD COLUMN IF NOT EXISTS backend_id VARCHAR(64) NOT NULL DEFAULT '',
         ADD COLUMN IF NOT EXISTS quantization VARCHAR(16) NOT NULL DEFAULT '',
         ADD COLUMN IF NOT EXISTS max_output_tokens INTEGER NOT NULL DEFAULT 0 CHECK (max_output_tokens >= 0),
         ADD COLUMN IF NOT EXISTS context_size INTEGER NOT NULL DEFAULT 0 CHECK (context_size >= 0);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS llm_block_quotas (
            owner VARCHAR(255) NOT NULL,
            model_id VARCHAR(128) NOT NULL,
            input_available_tokens BIGINT NOT NULL DEFAULT 0 CHECK (input_available_tokens >= 0),
            output_available_tokens BIGINT NOT NULL DEFAULT 0 CHECK (output_available_tokens >= 0),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (owner, model_id)
        );",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS llm_inference_requests (
            request_id VARCHAR(128) PRIMARY KEY,
            owner VARCHAR(255) NOT NULL,
            model_id VARCHAR(128) NOT NULL,
            worker_id VARCHAR(255) NOT NULL DEFAULT '',
            worker_owner VARCHAR(255) NOT NULL DEFAULT '',
            route_mode VARCHAR(32) NOT NULL DEFAULT 'auto',
            trust_tier VARCHAR(32) NOT NULL DEFAULT 'tier1_public',
            execution_mode VARCHAR(32) NOT NULL DEFAULT 'single',
            reserved_input_tokens BIGINT NOT NULL,
            reserved_output_tokens BIGINT NOT NULL,
            input_blocks_charged BIGINT NOT NULL DEFAULT 0,
            output_blocks_charged BIGINT NOT NULL DEFAULT 0,
            charged_cpt BIGINT NOT NULL DEFAULT 0,
            actual_input_tokens BIGINT NOT NULL DEFAULT 0,
            actual_output_tokens BIGINT NOT NULL DEFAULT 0,
            status VARCHAR(32) NOT NULL DEFAULT 'admitted',
            status_message TEXT NOT NULL DEFAULT '',
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            settled_at TIMESTAMPTZ
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS llm_inference_requests_owner_idx
         ON llm_inference_requests (owner, created_at DESC);",
    )
    .execute(&mut *tx)
    .await?;
    // Every model status report counts the last week's successful requests.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS llm_inference_requests_admitted_idx
         ON llm_inference_requests (created_at) WHERE status = 'admitted';",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS llm_inference_requests_settled_idx
         ON llm_inference_requests (created_at) WHERE status = 'settled';",
    )
    .execute(&mut *tx)
    .await?;
    // Prices are pinned at admission: a later catalog does not change what a request pays.
    sqlx::query(
        "ALTER TABLE llm_inference_requests
         ADD COLUMN IF NOT EXISTS input_cpt_per_million BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS output_cpt_per_million BIGINT NOT NULL DEFAULT 0,
         ADD COLUMN IF NOT EXISTS provider_micro_cpt BIGINT NOT NULL DEFAULT 0;",
    )
    .execute(&mut *tx)
    .await?;
    // What each provider is owed below one CPT, in millionths.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS llm_provider_accruals (
            provider_user VARCHAR(255) PRIMARY KEY,
            micro_cpt BIGINT NOT NULL DEFAULT 0 CHECK (micro_cpt >= 0)
        );",
    )
    .execute(&mut *tx)
    .await?;
    // Which Workers sent model files to other accounts.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS llm_model_uploads (
            id BIGSERIAL PRIMARY KEY,
            infohash VARCHAR(40) NOT NULL,
            uploader_worker VARCHAR(255) NOT NULL,
            downloader_owner VARCHAR(255) NOT NULL,
            bytes BIGINT NOT NULL CHECK (bytes > 0),
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS llm_model_uploads_uploader_idx
         ON llm_model_uploads (uploader_worker, created_at);",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS llm_model_uploads_downloader_idx
         ON llm_model_uploads (downloader_owner, infohash);",
    )
    .execute(&mut *tx)
    .await?;
    // What a verifier Worker made of sampled answers. The prompts and answers themselves are not kept.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS llm_answer_checks (
            request_id VARCHAR(160) PRIMARY KEY,
            model_id VARCHAR(128) NOT NULL,
            worker_id VARCHAR(255) NOT NULL,
            quantization VARCHAR(16) NOT NULL DEFAULT '',
            verifier VARCHAR(255) NOT NULL DEFAULT '',
            verifier_quantization VARCHAR(16) NOT NULL DEFAULT '',
            verdict VARCHAR(16) NOT NULL CHECK (verdict IN ('consistent', 'suspicious', 'unverified')),
            reason TEXT NOT NULL DEFAULT '',
            mean_excess_gap DOUBLE PRECISION NOT NULL DEFAULT 0,
            scored_tokens INTEGER NOT NULL DEFAULT 0,
            answer_tokens INTEGER NOT NULL DEFAULT 0,
            claimed_tokens INTEGER NOT NULL DEFAULT 0,
            checked_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS llm_answer_checks_time_idx
         ON llm_answer_checks (checked_at DESC);",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS worker_device_metadata (
            worker_id VARCHAR(255) PRIMARY KEY,
            owner VARCHAR(255) NOT NULL,
            alias VARCHAR(128) NOT NULL DEFAULT '',
            tags_json TEXT NOT NULL DEFAULT '[]',
            device_role VARCHAR(32) NOT NULL DEFAULT 'worker',
            trust_tier VARCHAR(32) NOT NULL DEFAULT 'tier1_public',
            overflow_policy VARCHAR(40) NOT NULL DEFAULT 'prefer_private_then_public',
            lan_endpoint VARCHAR(128) NOT NULL DEFAULT '',
            paused BOOLEAN NOT NULL DEFAULT FALSE,
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS worker_device_metadata_owner_idx
         ON worker_device_metadata (owner);",
    )
    .execute(&mut *tx)
    .await?;

    // Sealed task outputs kept on storage Workers. Nodepool holds only digests,
    // placement and billing state, never keys or content.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS output_objects (
            id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
            task_id VARCHAR(255) NOT NULL,
            name VARCHAR(64) NOT NULL,
            owner VARCHAR(255) NOT NULL,
            sealed_sha256 VARCHAR(71) NOT NULL,
            sealed_size BIGINT NOT NULL,
            charged_cpt BIGINT NOT NULL,
            refunded_cpt BIGINT NOT NULL DEFAULT 0,
            cpt_per_mib_day BIGINT NOT NULL,
            state VARCHAR(16) NOT NULL DEFAULT 'active',
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            expires_at TIMESTAMPTZ NOT NULL,
            UNIQUE (task_id, name)
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS output_shards (
            object_id UUID NOT NULL REFERENCES output_objects(id) ON DELETE CASCADE,
            shard_index SMALLINT NOT NULL,
            worker_id VARCHAR(255) NOT NULL,
            sha256 VARCHAR(71) NOT NULL,
            size_bytes BIGINT NOT NULL,
            state VARCHAR(16) NOT NULL DEFAULT 'assigned',
            PRIMARY KEY (object_id, shard_index),
            UNIQUE (object_id, worker_id)
        );",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_output_shards_worker ON output_shards(worker_id);")
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "ALTER TABLE output_objects ADD COLUMN IF NOT EXISTS holders TEXT NOT NULL DEFAULT '[]';",
    )
    .execute(&mut *tx)
    .await?;
    for statement in [
        "CREATE TABLE IF NOT EXISTS task_output_keys (
            task_id VARCHAR(255) NOT NULL,
            owner VARCHAR(255) NOT NULL,
            recipient_key BYTEA NOT NULL,
            salt BYTEA NOT NULL,
            retention_secs BIGINT NOT NULL,
            placed_at TIMESTAMPTZ,
            PRIMARY KEY (task_id, owner)
        )",
        "CREATE TABLE IF NOT EXISTS output_shard_staging (
            object_id UUID NOT NULL REFERENCES output_objects(id) ON DELETE CASCADE,
            shard_index SMALLINT NOT NULL,
            bytes BYTEA NOT NULL,
            expires_at TIMESTAMPTZ NOT NULL,
            PRIMARY KEY (object_id, shard_index)
        )",
        "CREATE TABLE IF NOT EXISTS output_fetch_requests (
            object_id UUID PRIMARY KEY REFERENCES output_objects(id) ON DELETE CASCADE,
            expires_at TIMESTAMPTZ NOT NULL
        )",
    ] {
        sqlx::query(statement).execute(&mut *tx).await?;
    }

    sqlx::query("ALTER TABLE task_output_keys ADD COLUMN IF NOT EXISTS problem TEXT;")
        .execute(&mut *tx)
        .await?;

    for statement in [
        "ALTER TABLE output_objects ADD COLUMN IF NOT EXISTS audited_at TIMESTAMPTZ",
        "ALTER TABLE output_objects ADD COLUMN IF NOT EXISTS settled BOOLEAN NOT NULL DEFAULT false",
        "ALTER TABLE output_shards ADD COLUMN IF NOT EXISTS verified_at TIMESTAMPTZ",
    ] {
        sqlx::query(statement).execute(&mut *tx).await?;
    }

    tracing::info!("Database migrations completed successfully");
    tx.commit().await?;
    Ok(())
}

pub async fn seed_default_user(pool: &PgPool) -> Result<()> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE username = $1)")
        .bind("testuser")
        .fetch_one(pool)
        .await?;

    if !exists {
        create_user(pool, "testuser", "testpass123", 1000).await?;
        tracing::info!("Seeded default test user: testuser");
    }

    Ok(())
}

pub async fn create_user(
    pool: &PgPool,
    username: &str,
    password: &str,
    balance: i64,
) -> Result<()> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE username = $1)")
        .bind(username)
        .fetch_one(pool)
        .await?;
    if exists {
        anyhow::bail!("username already exists");
    }

    let hash = bcrypt::hash(password, 12)?;
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, $3)")
        .bind(username)
        .bind(&hash)
        .bind(balance)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    /// Managed-function-v1 -> hcode rename identities, mirroring the values
    /// used by the production task-scheduler so the fixtures exercise the real
    /// verification paths.
    const OLD_CPU_RUNTIME: &str = "managed-function-v1";
    const OLD_GPU_RUNTIME: &str = "managed-function-gpu-v1";
    const NEW_CPU_RUNTIME: &str = "hcode";
    const OLD_BILLING_V1: &str = "managed-function-v1-billing-v1";
    const OLD_BILLING_V2: &str = "managed-function-v1-billing-v2-total-budget";
    const NEW_BILLING_V1: &str = "hcode-billing-v1";
    const NEW_BILLING_V2: &str = "hcode-billing-v2-total-budget";
    const OLD_COST: &str = "managed-function-v1-execution-cpt-v1";
    const NEW_COST: &str = "hcode-execution-cpt-v1";
    const V0_RUNTIME: &str = "managed-function-v0";

    /// Connect to an isolated schema, panicking (rather than silently
    /// skipping) when the test database is required but unavailable.
    async fn isolated_fixture(test_name: &str) -> IsolatedTestPool {
        create_isolated_test_pool(test_name)
            .await
            .expect("a dedicated test database must be available")
    }

    #[tokio::test]
    async fn email_claim_migration_preserves_accounts_and_retires_duplicate_proofs() {
        let fixture = isolated_fixture("email_claim_migration").await;
        let pool = &fixture.pool;
        run_migrations(pool).await.unwrap();
        sqlx::query("DROP INDEX users_email_key")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance, email, email_verified_at, created_at) VALUES
                ('verified-owner', 'hash', 100, 'shared@example.test', NOW(), NOW()),
                ('duplicate-owner', 'hash', 250, 'SHARED@example.test', NULL, NOW() - INTERVAL '2 days'),
                ('oldest-owner', 'hash', 300, 'waiting@example.test', NULL, NOW() - INTERVAL '2 hours'),
                ('newer-owner', 'hash', 400, 'WAITING@example.test', NULL, NOW())",
        ).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO account_tokens (user_id, purpose, token_hash, expires_at)
             SELECT id, 'email_verification', repeat('a', 64), NOW() + INTERVAL '1 day'
             FROM users WHERE username = 'duplicate-owner'",
        )
        .execute(pool)
        .await
        .unwrap();
        run_migrations(pool).await.unwrap();
        let rows: Vec<(String, Option<String>, i64)> = sqlx::query_as(
            "SELECT username, email, balance FROM users WHERE username <> 'system' ORDER BY username",
        ).fetch_all(pool).await.unwrap();
        assert_eq!(
            rows,
            vec![
                ("duplicate-owner".into(), None, 250),
                ("newer-owner".into(), None, 400),
                (
                    "oldest-owner".into(),
                    Some("waiting@example.test".into()),
                    300
                ),
                (
                    "verified-owner".into(),
                    Some("shared@example.test".into()),
                    100
                ),
            ]
        );
        let retired: bool = sqlx::query_scalar(
            "SELECT used_at IS NOT NULL FROM account_tokens WHERE token_hash = repeat('a', 64)",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(retired);
        let expiry: String = sqlx::query_scalar(
            "SELECT email_claim_expires_at::text FROM users WHERE username = 'oldest-owner'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        run_migrations(pool).await.unwrap();
        let repeated: String = sqlx::query_scalar(
            "SELECT email_claim_expires_at::text FROM users WHERE username = 'oldest-owner'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(expiry, repeated);
        assert!(sqlx::query("INSERT INTO users (username, password_hash, email) VALUES ('collision', 'hash', 'SHARED@example.test')")
            .execute(pool).await.is_err());
        fixture.cleanup().await.unwrap();
    }

    async fn create_migration_probe_schema(pool: &PgPool) {
        run_migrations(pool)
            .await
            .expect("initial schema migration must succeed");
    }

    async fn insert_task_with_runtime(
        pool: &PgPool,
        task_id: &str,
        runtime: &str,
        status: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO tasks (id, task_id, owner, status, runtime)
             VALUES ($1, $2, 'guard-owner', $3, $4)",
        )
        .bind(id)
        .bind(task_id)
        .bind(status)
        .bind(runtime)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    async fn insert_gpu_task_with_manifest(pool: &PgPool, task_id: &str, status: &str) {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO tasks
                (id, task_id, owner, status, runtime, managed_gpu_manifest_json)
             VALUES ($1, $2, 'gpu-owner', $3, $4, $5)",
        )
        .bind(id)
        .bind(task_id)
        .bind(status)
        .bind(OLD_GPU_RUNTIME)
        .bind(vec![1_u8, 2, 3, 4])
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_attempt(pool: &PgPool, task_id: &str, round: &str, state: &str) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO managed_consensus_attempts
                (id, task_id, execution_id, round_id, request_digest,
                 replica_count, quorum, mode, state, deadline)
             VALUES ($1, $2, 'exec', $3, 'sha256:round', 2, 2, 'enforce', $4,
                     NOW() + INTERVAL '1 hour')",
        )
        .bind(id)
        .bind(task_id)
        .bind(round)
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    /// Bind the current attempt and optionally seed its usage hold.
    async fn bind_attempt(
        pool: &PgPool,
        task_id: &str,
        attempt_id: &Uuid,
        hold_state: Option<(&str, &str, &str)>,
    ) {
        sqlx::query("UPDATE tasks SET managed_consensus_attempt_id = $1 WHERE task_id = $2")
            .bind(attempt_id)
            .bind(task_id)
            .execute(pool)
            .await
            .unwrap();
        if let Some((state, billing, cost)) = hold_state {
            insert_hold(pool, task_id, attempt_id, state, billing, cost).await;
        }
    }

    async fn insert_hold(
        pool: &PgPool,
        task_id: &str,
        attempt_id: &Uuid,
        state: &str,
        billing_version: &str,
        cost_model_version: &str,
    ) {
        // reserved_usage_cpt=24, fee=2, held_total=26 satisfies the 10% fee
        // invariant the production settlement path enforces.
        sqlx::query(
            "INSERT INTO managed_consensus_usage_holds
                (id, task_id, attempt_id, owner, max_cpt, replica_count,
                 reserved_usage_cpt, reserved_fee_cpt, held_total_cpt,
                 state, terminal_outcome, billing_version, cost_model_version,
                 settlement_basis)
             VALUES ($1, $2, $3, 'guard-owner', 12, 2, 24, 2, 26,
                     $4, 'no_quorum', $5, $6, 'accepted-replica-executed-ops')",
        )
        .bind(Uuid::new_v4())
        .bind(task_id)
        .bind(attempt_id)
        .bind(state)
        .bind(billing_version)
        .bind(cost_model_version)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn runtime_of(pool: &PgPool, task_id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT runtime FROM tasks WHERE task_id = $1")
            .bind(task_id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    /// Read one hold row by attempt, in a given state.
    async fn hold_version(
        pool: &PgPool,
        attempt_id: &Uuid,
        state: &str,
    ) -> Option<(String, String)> {
        sqlx::query_as(
            "SELECT billing_version, cost_model_version
             FROM managed_consensus_usage_holds
             WHERE attempt_id = $1 AND state = $2",
        )
        .bind(attempt_id)
        .bind(state)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn hcode_migration_removes_blocking_rounds_then_renames_and_is_idempotent() {
        let fixture = isolated_fixture("database_hcode_full").await;
        create_migration_probe_schema(&fixture.pool).await;

        // --- Old CPU rounds that must be drained first (in flight). ---
        let active_task =
            insert_task_with_runtime(&fixture.pool, "cpu-active", OLD_CPU_RUNTIME, "RUNNING").await;
        let active_attempt =
            insert_attempt(&fixture.pool, "cpu-active", "round-a", "dispatching").await;
        bind_attempt(
            &fixture.pool,
            "cpu-active",
            &active_attempt,
            Some(("held", OLD_BILLING_V1, OLD_COST)),
        )
        .await;

        insert_task_with_runtime(&fixture.pool, "cpu-stop-pending", OLD_CPU_RUNTIME, "FAILED")
            .await;
        let stop_attempt =
            insert_attempt(&fixture.pool, "cpu-stop-pending", "round-b", "stop_pending").await;
        bind_attempt(
            &fixture.pool,
            "cpu-stop-pending",
            &stop_attempt,
            Some(("held", OLD_BILLING_V2, OLD_COST)),
        )
        .await;

        insert_gpu_task_with_manifest(&fixture.pool, "gpu-active", "RUNNING").await;

        // --- Fully-settled old CPU history the migration may relabel. ---
        insert_task_with_runtime(&fixture.pool, "cpu-settled", OLD_CPU_RUNTIME, "COMPLETED").await;
        let settled_attempt =
            insert_attempt(&fixture.pool, "cpu-settled", "round-c", "no_quorum").await;
        bind_attempt(
            &fixture.pool,
            "cpu-settled",
            &settled_attempt,
            Some(("held", OLD_BILLING_V1, OLD_COST)),
        )
        .await;

        // --- Frozen v0 history that must never be touched. ---
        insert_task_with_runtime(&fixture.pool, "cpu-v0", V0_RUNTIME, "COMPLETED").await;
        let v0_attempt = insert_attempt(&fixture.pool, "cpu-v0", "round-v0", "no_quorum").await;
        bind_attempt(&fixture.pool, "cpu-v0", &v0_attempt, None).await;

        // First pass: the in-flight rounds are present, so the guard rejects.
        let first = run_migrations_inner(&fixture.pool).await;
        assert!(
            first.is_err(),
            "migration must be fail-closed while old CPU/GPU rounds are in flight"
        );

        // Drain the in-flight rounds (as the old binary would): move the
        // active round to a terminal state, clear the stop-pending round, and
        // complete the GPU task.
        sqlx::query(
            "UPDATE managed_consensus_attempts
             SET state = 'no_quorum' WHERE task_id = 'cpu-active' AND state = 'dispatching'",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE managed_consensus_attempts
             SET state = 'cancelled'
             WHERE task_id = 'cpu-stop-pending' AND state = 'stop_pending'",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE tasks SET status = 'FAILED' WHERE task_id = 'gpu-active'")
            .execute(&fixture.pool)
            .await
            .unwrap();

        // Second pass: nothing is in flight, so the rename proceeds.
        run_migrations(&fixture.pool).await.unwrap();

        assert_eq!(
            runtime_of(&fixture.pool, "cpu-active").await.as_deref(),
            Some(NEW_CPU_RUNTIME)
        );
        assert_eq!(
            runtime_of(&fixture.pool, "cpu-stop-pending")
                .await
                .as_deref(),
            Some(NEW_CPU_RUNTIME)
        );
        assert_eq!(
            runtime_of(&fixture.pool, "cpu-settled").await.as_deref(),
            Some(NEW_CPU_RUNTIME)
        );
        assert_eq!(
            runtime_of(&fixture.pool, "cpu-v0").await.as_deref(),
            Some(V0_RUNTIME),
            "frozen v0 runtime must not be renamed"
        );
        // Terminal old-GPU task keeps its identity.
        assert_eq!(
            runtime_of(&fixture.pool, "gpu-active").await.as_deref(),
            Some(OLD_GPU_RUNTIME)
        );
        // The settled round's held metadata was relabelled.
        assert_eq!(
            hold_version(&fixture.pool, &settled_attempt, "held").await,
            Some((NEW_BILLING_V1.to_string(), NEW_COST.to_string()))
        );

        // Third pass: idempotent, no further changes.
        run_migrations(&fixture.pool).await.unwrap();
        assert_eq!(
            runtime_of(&fixture.pool, "cpu-settled").await.as_deref(),
            Some(NEW_CPU_RUNTIME)
        );

        let _ = active_task;
        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn hcode_migration_is_idempotent_when_nothing_is_in_flight() {
        let fixture = isolated_fixture("database_hcode_idempotent").await;
        create_migration_probe_schema(&fixture.pool).await;

        // One fully-settled old CPU round (terminal task + terminal attempt).
        insert_task_with_runtime(&fixture.pool, "done", OLD_CPU_RUNTIME, "COMPLETED").await;
        let attempt = insert_attempt(&fixture.pool, "done", "round", "no_quorum").await;
        bind_attempt(&fixture.pool, "done", &attempt, None).await;
        insert_hold(
            &fixture.pool,
            "done",
            &attempt,
            "held",
            OLD_BILLING_V1,
            OLD_COST,
        )
        .await;

        run_migrations(&fixture.pool).await.unwrap();
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM managed_consensus_usage_holds")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();

        // Second run: nothing left to rename.
        run_migrations(&fixture.pool).await.unwrap();
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM managed_consensus_usage_holds")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
        assert_eq!(before, after, "second migration must not alter hold rows");

        assert_eq!(
            runtime_of(&fixture.pool, "done").await.as_deref(),
            Some(NEW_CPU_RUNTIME)
        );
        // The held row kept its new identity after the no-op second run.
        assert_eq!(
            hold_version(&fixture.pool, &attempt, "held").await,
            Some((NEW_BILLING_V1.to_string(), NEW_COST.to_string()))
        );

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn hcode_migration_blocks_on_active_cpu_round() {
        let fixture = isolated_fixture("database_hcode_guard_active").await;
        create_migration_probe_schema(&fixture.pool).await;

        let task =
            insert_task_with_runtime(&fixture.pool, "cpu-active", OLD_CPU_RUNTIME, "RUNNING").await;
        let attempt = insert_attempt(&fixture.pool, "cpu-active", "round-a", "running").await;
        bind_attempt(
            &fixture.pool,
            "cpu-active",
            &attempt,
            Some(("held", OLD_BILLING_V1, OLD_COST)),
        )
        .await;

        let error = run_migrations_inner(&fixture.pool)
            .await
            .expect_err("active old CPU round must block the migration");
        assert!(
            error.to_string().contains("managed-function-v1"),
            "clear error: {error}"
        );

        // Fail-closed: no partial rename of the task runtime or hold metadata.
        assert_eq!(
            runtime_of(&fixture.pool, "cpu-active").await.as_deref(),
            Some(OLD_CPU_RUNTIME)
        );
        assert_eq!(
            hold_version(&fixture.pool, &attempt, "held").await,
            Some((OLD_BILLING_V1.to_string(), OLD_COST.to_string())),
            "hold metadata must not be renamed on a rolled-back migration"
        );
        let _ = task;

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn hcode_migration_blocks_on_stop_pending_cpu_round() {
        let fixture = isolated_fixture("database_hcode_guard_stop_pending").await;
        create_migration_probe_schema(&fixture.pool).await;

        // Terminal task whose stop report / settlement has not finished.
        insert_task_with_runtime(&fixture.pool, "cpu-terminal", OLD_CPU_RUNTIME, "CANCELLED").await;
        let attempt =
            insert_attempt(&fixture.pool, "cpu-terminal", "round-x", "stop_pending").await;
        bind_attempt(
            &fixture.pool,
            "cpu-terminal",
            &attempt,
            Some(("held", OLD_BILLING_V2, OLD_COST)),
        )
        .await;

        let error = run_migrations_inner(&fixture.pool)
            .await
            .expect_err("stop-pending round must block the migration");
        assert!(
            error.to_string().contains("managed-function-v1"),
            "clear error: {error}"
        );

        // No partial updates.
        assert_eq!(
            hold_version(&fixture.pool, &attempt, "held").await,
            Some((OLD_BILLING_V2.to_string(), OLD_COST.to_string()))
        );

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn hcode_migration_checks_all_rounds_and_outstanding_worker_reservations() {
        let fixture = isolated_fixture("database_hcode_all_rounds").await;
        create_migration_probe_schema(&fixture.pool).await;
        let old_runtime = format!("  {}  ", OLD_CPU_RUNTIME.to_uppercase());
        insert_task_with_runtime(&fixture.pool, "old-round", &old_runtime, "RUNNING").await;
        let current = insert_attempt(&fixture.pool, "old-round", "current", "no_quorum").await;
        bind_attempt(&fixture.pool, "old-round", &current, None).await;
        let older = insert_attempt(&fixture.pool, "old-round", "older", "pending").await;

        for task_status in ["RUNNING", "COMPLETED"] {
            sqlx::query("UPDATE tasks SET status = $1 WHERE task_id = 'old-round'")
                .bind(task_status)
                .execute(&fixture.pool)
                .await
                .unwrap();
            for state in [
                "pending",
                "dispatching",
                "running",
                "stop_pending",
                "cancel_pending",
                "quorum_stop_pending",
                "shadow_stop_pending",
            ] {
                sqlx::query("UPDATE managed_consensus_attempts SET state = $1 WHERE id = $2")
                    .bind(state)
                    .bind(older)
                    .execute(&fixture.pool)
                    .await
                    .unwrap();
                let error = run_migrations_inner(&fixture.pool).await.unwrap_err();
                assert!(
                    error.to_string().contains("unfinished consensus rounds"),
                    "{error}"
                );
                assert_eq!(
                    runtime_of(&fixture.pool, "old-round").await.as_deref(),
                    Some(old_runtime.as_str())
                );
            }
        }
        sqlx::query("UPDATE managed_consensus_attempts SET state = 'no_quorum' WHERE id = $1")
            .bind(older)
            .execute(&fixture.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO managed_consensus_worker_reservations (attempt_id, worker_id) VALUES ($1, 'still-stopping')")
            .bind(older).execute(&fixture.pool).await.unwrap();
        assert!(run_migrations_inner(&fixture.pool)
            .await
            .unwrap_err()
            .to_string()
            .contains("worker reservations"));
        sqlx::query("UPDATE managed_consensus_worker_reservations SET state = 'released', released_at = NOW() WHERE attempt_id = $1")
            .bind(older).execute(&fixture.pool).await.unwrap();
        run_migrations(&fixture.pool).await.unwrap();
        assert_eq!(
            runtime_of(&fixture.pool, "old-round").await.as_deref(),
            Some(NEW_CPU_RUNTIME)
        );
        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn hcode_migration_blocks_on_active_gpu_with_manifest() {
        let fixture = isolated_fixture("database_hcode_guard_gpu").await;
        create_migration_probe_schema(&fixture.pool).await;

        insert_gpu_task_with_manifest(&fixture.pool, "gpu-active", "ASSIGNED").await;

        let error = run_migrations_inner(&fixture.pool)
            .await
            .expect_err("active GPU task with a manifest must block the migration");
        assert!(
            error.to_string().contains("managed-function-gpu-v1"),
            "clear error: {error}"
        );

        // Fail-closed: the GPU task keeps its identity and manifest.
        assert_eq!(
            runtime_of(&fixture.pool, "gpu-active").await.as_deref(),
            Some(OLD_GPU_RUNTIME)
        );

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn hcode_migration_relabels_held_metadata_but_preserves_terminal_history() {
        let fixture = isolated_fixture("database_hcode_settled_immutable").await;
        create_migration_probe_schema(&fixture.pool).await;

        // Terminal round: all attempts are settled/terminal so the guard passes.
        // Each attempt carries a single hold in a distinct state so we can
        // prove only `held` is relabelled.
        insert_task_with_runtime(&fixture.pool, "done", OLD_CPU_RUNTIME, "COMPLETED").await;

        let held_attempt = insert_attempt(&fixture.pool, "done", "r-held", "no_quorum").await;
        bind_attempt(
            &fixture.pool,
            "done",
            &held_attempt,
            Some(("held", OLD_BILLING_V1, OLD_COST)),
        )
        .await;

        let held_v2_attempt = insert_attempt(&fixture.pool, "done", "r-held-v2", "no_quorum").await;
        insert_hold(
            &fixture.pool,
            "done",
            &held_v2_attempt,
            "held",
            OLD_BILLING_V2,
            OLD_COST,
        )
        .await;
        let unknown_attempt = insert_attempt(&fixture.pool, "done", "r-unknown", "no_quorum").await;
        insert_hold(
            &fixture.pool,
            "done",
            &unknown_attempt,
            "held",
            "other-billing",
            "other-cost",
        )
        .await;

        let settled_attempt = insert_attempt(&fixture.pool, "done", "r-settled", "no_quorum").await;
        bind_attempt(
            &fixture.pool,
            "done",
            &settled_attempt,
            Some(("settled", OLD_BILLING_V2, OLD_COST)),
        )
        .await;

        let released_attempt =
            insert_attempt(&fixture.pool, "done", "r-released", "cancelled").await;
        bind_attempt(
            &fixture.pool,
            "done",
            &released_attempt,
            Some(("released", OLD_BILLING_V1, OLD_COST)),
        )
        .await;

        let evidence_query =
            "SELECT row_to_json(a)::TEXT FROM managed_consensus_attempts a ORDER BY id";
        let amounts_query = "SELECT (to_jsonb(h) - 'billing_version' - 'cost_model_version')::TEXT FROM managed_consensus_usage_holds h ORDER BY id";
        let evidence_before: Vec<String> = sqlx::query_scalar(evidence_query)
            .fetch_all(&fixture.pool)
            .await
            .unwrap();
        let amounts_before: Vec<String> = sqlx::query_scalar(amounts_query)
            .fetch_all(&fixture.pool)
            .await
            .unwrap();
        run_migrations(&fixture.pool).await.unwrap();
        run_migrations(&fixture.pool).await.unwrap();
        let evidence_after: Vec<String> = sqlx::query_scalar(evidence_query)
            .fetch_all(&fixture.pool)
            .await
            .unwrap();
        let amounts_after: Vec<String> = sqlx::query_scalar(amounts_query)
            .fetch_all(&fixture.pool)
            .await
            .unwrap();
        assert_eq!(evidence_before, evidence_after);
        assert_eq!(amounts_before, amounts_after);
        assert_eq!(
            hold_version(&fixture.pool, &held_v2_attempt, "held").await,
            Some((NEW_BILLING_V2.to_string(), NEW_COST.to_string()))
        );
        assert_eq!(
            hold_version(&fixture.pool, &unknown_attempt, "held").await,
            Some(("other-billing".to_string(), "other-cost".to_string()))
        );

        assert_eq!(
            hold_version(&fixture.pool, &held_attempt, "held").await,
            Some((NEW_BILLING_V1.to_string(), NEW_COST.to_string())),
            "held metadata is relabelled"
        );
        assert_eq!(
            hold_version(&fixture.pool, &settled_attempt, "settled").await,
            Some((OLD_BILLING_V2.to_string(), OLD_COST.to_string())),
            "settled history is immutable"
        );
        assert_eq!(
            hold_version(&fixture.pool, &released_attempt, "released").await,
            Some((OLD_BILLING_V1.to_string(), OLD_COST.to_string())),
            "released history is immutable"
        );
        assert_eq!(
            runtime_of(&fixture.pool, "done").await.as_deref(),
            Some(NEW_CPU_RUNTIME)
        );

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn test_migration_idempotent() {
        let db_url = std::env::var("HIVEMIND_TEST_DATABASE_URL").unwrap_or_else(|_| {
            "postgres://hivemind:replace-with-a-test-password@localhost:5432/hivemind_test".into()
        });
        let pool = match PgPoolOptions::new()
            .max_connections(1)
            .connect(&db_url)
            .await
        {
            Ok(p) => p,
            Err(error) => {
                panic_if_required_test_database(&error, "connection");
                tracing::warn!("Skipping DB test");
                return;
            }
        };
        run_migrations(&pool).await.unwrap();
        run_migrations(&pool).await.unwrap();
    }

    #[tokio::test]
    async fn managed_gpu_migrations_enforce_identity_width_and_generation_constraints() {
        let fixture = match create_isolated_test_pool("database_gpu_invariants").await {
            Ok(fixture) => fixture,
            Err(_) => {
                tracing::warn!("Skipping DB test");
                return;
            }
        };

        run_migrations(&fixture.pool).await.unwrap();

        for column in ["execution_id", "attempt_id", "idempotency_key"] {
            let length: Option<i32> = sqlx::query_scalar(
                "SELECT character_maximum_length
                 FROM information_schema.columns
                 WHERE table_schema = current_schema()
                   AND table_name = 'managed_gpu_settlements'
                   AND column_name = $1",
            )
            .bind(column)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
            assert_eq!(length, Some(256), "managed GPU column {column} width");
        }
        let result_attempt_length: Option<i32> = sqlx::query_scalar(
            "SELECT character_maximum_length
             FROM information_schema.columns
             WHERE table_schema = current_schema()
               AND table_name = 'managed_gpu_results'
               AND column_name = 'attempt_id'",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(result_attempt_length, Some(256));

        let ledger_type: String = sqlx::query_scalar(
            "SELECT data_type
             FROM information_schema.columns
             WHERE table_schema = current_schema()
               AND table_name = 'ledger_entries'
               AND column_name = 'idempotency_key'",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(ledger_type, "text");

        for (table, constraint) in [
            (
                "managed_gpu_results",
                "managed_gpu_results_attempt_generation_positive",
            ),
            (
                "managed_gpu_settlements",
                "managed_gpu_settlements_attempt_generation_positive",
            ),
            (
                "managed_gpu_attempt_bindings",
                "managed_gpu_attempt_bindings_attempt_generation_positive",
            ),
        ] {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1
                    FROM pg_constraint c
                    JOIN pg_class t ON t.oid = c.conrelid
                    JOIN pg_namespace n ON n.oid = t.relnamespace
                    WHERE n.nspname = current_schema()
                      AND t.relname = $1
                      AND c.conname = $2
                )",
            )
            .bind(table)
            .bind(constraint)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
            assert!(exists, "missing generation constraint {table}.{constraint}");
        }

        sqlx::query("INSERT INTO tasks (task_id, owner) VALUES ($1, $2)")
            .bind("gpu-boundary-task")
            .bind("boundary-owner")
            .execute(&fixture.pool)
            .await
            .unwrap();
        let attempt_id = "a".repeat(256);
        sqlx::query(
            "INSERT INTO managed_gpu_results
                (task_id, attempt_id, attempt_generation, worker_id, result_json)
             VALUES ($1, $2, 1, $3, $4)",
        )
        .bind("gpu-boundary-task")
        .bind(&attempt_id)
        .bind("gpu-worker")
        .bind(Vec::<u8>::new())
        .execute(&fixture.pool)
        .await
        .unwrap();

        let invalid_generation = sqlx::query(
            "INSERT INTO managed_gpu_results
                (task_id, attempt_id, attempt_generation, worker_id, result_json)
             VALUES ($1, $2, 0, $3, $4)",
        )
        .bind("gpu-boundary-task")
        .bind("invalid-generation")
        .bind("gpu-worker")
        .bind(Vec::<u8>::new())
        .execute(&fixture.pool)
        .await;
        assert!(invalid_generation.is_err());

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn migration_rolls_back_on_incomplete_managed_gpu_identity() {
        let fixture = match create_isolated_test_pool("database_migration_rollback").await {
            Ok(fixture) => fixture,
            Err(_) => {
                tracing::warn!("Skipping DB test");
                return;
            }
        };

        sqlx::query(
            "CREATE TABLE tasks (
                id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
                task_id VARCHAR(255) NOT NULL UNIQUE,
                owner VARCHAR(255) NOT NULL
            );",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE managed_gpu_settlements (
                task_id VARCHAR(255) PRIMARY KEY REFERENCES tasks(task_id),
                worker_id VARCHAR(255) NOT NULL,
                execution_id VARCHAR(255),
                attempt_id VARCHAR(255),
                idempotency_key VARCHAR(255),
                request_digest VARCHAR(71) NOT NULL,
                billing_version VARCHAR(64) NOT NULL,
                cost_model_version VARCHAR(64) NOT NULL,
                usage_claim_json BYTEA NOT NULL,
                evidence_level VARCHAR(32) NOT NULL,
                settlement_basis VARCHAR(64) NOT NULL,
                amount_cpt BIGINT NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            );",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO tasks (task_id, owner) VALUES ('rollback-task', 'owner')")
            .execute(&fixture.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO managed_gpu_settlements
                (task_id, worker_id, execution_id, attempt_id, idempotency_key,
                 request_digest, billing_version, cost_model_version,
                 usage_claim_json, evidence_level, settlement_basis, amount_cpt)
             VALUES ('rollback-task', 'worker', NULL, 'attempt', 'idempotency',
                     'sha256:request', 'billing-v1', 'cost-v1', $1,
                     'unverified', 'fixed-reservation', 10)",
        )
        .bind(Vec::<u8>::new())
        .execute(&fixture.pool)
        .await
        .unwrap();

        assert!(run_migrations_inner(&fixture.pool).await.is_err());

        let quarantine_table_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1
                FROM information_schema.tables
                WHERE table_schema = current_schema()
                  AND table_name = 'managed_gpu_attempt_quarantines'
            )",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(
            !quarantine_table_exists,
            "failed migration must roll back all DDL"
        );
        let generation_column_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1
                FROM information_schema.columns
                WHERE table_schema = current_schema()
                  AND table_name = 'managed_gpu_settlements'
                  AND column_name = 'attempt_generation'
            )",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(
            !generation_column_exists,
            "failed migration must roll back ALTER TABLE"
        );

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn managed_gpu_legacy_upgrade_is_bounded_and_quarantines_unbound_tasks() {
        let fixture = match create_isolated_test_pool("database_gpu_legacy_upgrade").await {
            Ok(fixture) => fixture,
            Err(_) => {
                tracing::warn!("Skipping DB test");
                return;
            }
        };
        let legacy_task_id = "t".repeat(255);

        sqlx::query(
            "CREATE TABLE tasks (
                id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
                task_id VARCHAR(255) NOT NULL UNIQUE,
                owner VARCHAR(255) NOT NULL,
                worker_id VARCHAR(255),
                worker_ip VARCHAR(45),
                status VARCHAR(20) NOT NULL DEFAULT 'PENDING',
                status_message TEXT,
                output TEXT,
                result_torrent TEXT,
                torrent_source TEXT,
                runtime TEXT,
                task_source TEXT,
                general_compute_manifest_json BYTEA,
                managed_gpu_manifest_json BYTEA,
                managed_dsl_backend_id VARCHAR(255),
                managed_dsl_semantics_manifest_sha256 VARCHAR(71),
                expected_btih VARCHAR(64),
                cpu_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
                memory_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
                gpu_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
                gpu_memory_usage DOUBLE PRECISION NOT NULL DEFAULT 0,
                req_cpu_score INTEGER NOT NULL DEFAULT 0,
                req_gpu_score INTEGER NOT NULL DEFAULT 0,
                req_memory_gb INTEGER NOT NULL DEFAULT 0,
                req_gpu_memory_gb INTEGER NOT NULL DEFAULT 0,
                req_storage_gb BIGINT NOT NULL DEFAULT 0,
                host_count INTEGER NOT NULL DEFAULT 1,
                max_cpt BIGINT NOT NULL DEFAULT 0,
                billing_settled BOOLEAN NOT NULL DEFAULT false,
                billed_amount BIGINT NOT NULL DEFAULT 0,
                managed_executed_ops BIGINT NOT NULL DEFAULT 0,
                managed_output_bytes BIGINT NOT NULL DEFAULT 0,
                managed_receipt_json TEXT,
                retry_count INTEGER NOT NULL DEFAULT 0,
                max_retries INTEGER NOT NULL DEFAULT 3,
                deadline TIMESTAMPTZ,
                deterministic BOOLEAN NOT NULL DEFAULT false,
                side_effects BOOLEAN NOT NULL DEFAULT false,
                priority INTEGER NOT NULL DEFAULT 0,
                cpu_time_ms BIGINT NOT NULL DEFAULT 0,
                wall_time_ms BIGINT NOT NULL DEFAULT 0,
                peak_memory_mb BIGINT NOT NULL DEFAULT 0,
                download_bytes BIGINT NOT NULL DEFAULT 0,
                cache_hits BIGINT NOT NULL DEFAULT 0,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                last_update TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                completed_at TIMESTAMPTZ
            );",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE managed_gpu_results (
                task_id VARCHAR(255) PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
                worker_id VARCHAR(255) NOT NULL,
                result_json BYTEA NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            );",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE managed_gpu_attempt_bindings (
                task_id VARCHAR(255) NOT NULL REFERENCES tasks(task_id),
                attempt_generation BIGINT NOT NULL,
                worker_id VARCHAR(255) NOT NULL,
                capability_snapshot_json BYTEA NOT NULL,
                selected_gpu_json BYTEA NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (task_id, attempt_generation)
            );",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE ledger_entries (
                id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
                task_id VARCHAR(255) NOT NULL,
                payer_user VARCHAR(255) NOT NULL,
                provider_worker_id VARCHAR(255),
                provider_user VARCHAR(255),
                kind VARCHAR(64) NOT NULL,
                amount_cpt BIGINT NOT NULL,
                currency VARCHAR(16) NOT NULL DEFAULT 'CPT',
                status VARCHAR(32) NOT NULL,
                idempotency_key VARCHAR(255) NOT NULL UNIQUE,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            );",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tasks
                (task_id, owner, worker_id, worker_ip, status, runtime,
                 output, result_torrent, torrent_source, expected_btih,
                 billing_settled, billed_amount, managed_executed_ops,
                 managed_output_bytes, managed_receipt_json, gpu_usage,
                 gpu_memory_usage, wall_time_ms)
             VALUES ($1, 'legacy-owner', 'legacy-worker', '10.0.0.2', 'RUNNING',
                     ' managed-function-gpu-v1 ', 'stale output', 'stale torrent',
                     'legacy source', 'stale-btih', true, 77, 9, 123,
                     'stale receipt', 4.5, 128, 900)",
        )
        .bind(&legacy_task_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO managed_gpu_results (task_id, worker_id, result_json)
             VALUES ($1, 'legacy-worker', $2)",
        )
        .bind(&legacy_task_id)
        .bind(Vec::<u8>::new())
        .execute(&fixture.pool)
        .await
        .unwrap();

        let zero_manifest_task_id = "gpu-zero-manifest";
        sqlx::query(
            "INSERT INTO tasks
                (task_id, owner, worker_id, status, runtime, managed_gpu_manifest_json)
             VALUES ($1, 'gpu-owner', 'zero-worker', 'ASSIGNED',
                     'MANAGED-FUNCTION-GPU-V1', $2)",
        )
        .bind(zero_manifest_task_id)
        .bind(Vec::<u8>::new())
        .execute(&fixture.pool)
        .await
        .unwrap();

        let mismatched_binding_task_id = "gpu-mismatched-binding";
        sqlx::query(
            "INSERT INTO tasks
                (task_id, owner, worker_id, status, runtime, managed_gpu_manifest_json)
             VALUES ($1, 'gpu-owner', 'current-worker', 'RUNNING',
                     '  MANAGED-FUNCTION-GPU-V1  ', $2)",
        )
        .bind(mismatched_binding_task_id)
        .bind(vec![1_u8, 2, 3])
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO managed_gpu_attempt_bindings
                (task_id, attempt_generation, worker_id,
                 capability_snapshot_json, selected_gpu_json)
             VALUES ($1, 1, 'stale-worker', $2, $3)",
        )
        .bind(mismatched_binding_task_id)
        .bind(vec![4_u8])
        .bind(vec![5_u8])
        .execute(&fixture.pool)
        .await
        .unwrap();

        let error = run_migrations_inner(&fixture.pool).await.unwrap_err();
        assert!(error.to_string().contains("unfinished typed requests"));
        let original_status: String =
            sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1")
                .bind(&legacy_task_id)
                .fetch_one(&fixture.pool)
                .await
                .unwrap();
        assert_eq!(
            original_status, "RUNNING",
            "a blocked migration must not partially quarantine rows"
        );

        // The old Nodepool must terminate typed requests before this upgrade.
        sqlx::query("UPDATE tasks SET status = 'CANCELLED' WHERE task_id = $1")
            .bind(mismatched_binding_task_id)
            .execute(&fixture.pool)
            .await
            .unwrap();
        run_migrations(&fixture.pool).await.unwrap();

        let (attempt_id, generation): (String, i64) = sqlx::query_as(
            "SELECT attempt_id, attempt_generation
             FROM managed_gpu_results
             WHERE task_id = $1",
        )
        .bind(&legacy_task_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(attempt_id.starts_with("legacy-"));
        assert_eq!(attempt_id.len(), 39, "long legacy IDs use the hash form");
        assert_eq!(generation, 1);

        type LegacyTaskState = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            bool,
            i64,
            i64,
            i64,
            Option<String>,
            f64,
            f64,
            i64,
        );
        let (
            status,
            worker_id,
            output,
            result_torrent,
            torrent_source,
            expected_btih,
            billing_settled,
            billed_amount,
            managed_executed_ops,
            managed_output_bytes,
            managed_receipt_json,
            gpu_usage,
            gpu_memory_usage,
            wall_time_ms,
        ): LegacyTaskState = sqlx::query_as(
            "SELECT status, worker_id, output, result_torrent, torrent_source,
                    expected_btih, billing_settled, billed_amount,
                    managed_executed_ops, managed_output_bytes,
                    managed_receipt_json, gpu_usage, gpu_memory_usage, wall_time_ms
             FROM tasks
             WHERE task_id = $1",
        )
        .bind(&legacy_task_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(status, "FAILED");
        assert!(worker_id.is_none());
        assert!(output.is_none());
        assert!(result_torrent.is_none());
        assert!(torrent_source.is_none());
        assert!(expected_btih.is_none());
        assert!(!billing_settled);
        assert_eq!(billed_amount, 0);
        assert_eq!(managed_executed_ops, 0);
        assert_eq!(managed_output_bytes, 0);
        assert!(managed_receipt_json.is_none());
        assert_eq!(gpu_usage, 0.0);
        assert_eq!(gpu_memory_usage, 0.0);
        assert_eq!(wall_time_ms, 0);

        let quarantine_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)
             FROM managed_gpu_attempt_quarantines
             WHERE task_id = $1 AND attempt_generation = 1",
        )
        .bind(&legacy_task_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(quarantine_count, 1);

        let (zero_status, zero_worker_id, zero_status_message): (
            String,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT status, worker_id, status_message
             FROM tasks
             WHERE task_id = $1",
        )
        .bind(zero_manifest_task_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(zero_status, "FAILED");
        assert!(zero_worker_id.is_none());
        assert_eq!(
            zero_status_message.as_deref(),
            Some("Managed GPU attempt quarantined: request manifest is unavailable")
        );
        let zero_reason: String = sqlx::query_scalar(
            "SELECT reason
             FROM managed_gpu_attempt_quarantines
             WHERE task_id = $1 AND attempt_generation = 1",
        )
        .bind(zero_manifest_task_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(
            zero_reason,
            "active managed GPU task has no persisted request manifest"
        );

        let (mismatched_status, mismatched_worker_id): (String, Option<String>) = sqlx::query_as(
            "SELECT status, worker_id
                 FROM tasks
                 WHERE task_id = $1",
        )
        .bind(mismatched_binding_task_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(mismatched_status, "CANCELLED");
        assert_eq!(mismatched_worker_id.as_deref(), Some("current-worker"));
        let mismatch_quarantines: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)
             FROM managed_gpu_attempt_quarantines
             WHERE task_id = $1 AND attempt_generation = 1",
        )
        .bind(mismatched_binding_task_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(
            mismatch_quarantines, 0,
            "terminal typed history is not quarantined"
        );
        let manifest: Vec<u8> =
            sqlx::query_scalar("SELECT managed_gpu_manifest_json FROM tasks WHERE task_id = $1")
                .bind(mismatched_binding_task_id)
                .fetch_one(&fixture.pool)
                .await
                .unwrap();
        assert_eq!(manifest, vec![1_u8, 2, 3]);

        sqlx::query("DELETE FROM tasks WHERE task_id = $1")
            .bind(mismatched_binding_task_id)
            .execute(&fixture.pool)
            .await
            .unwrap();
        let binding_count_after_task_delete: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)
             FROM managed_gpu_attempt_bindings
             WHERE task_id = $1",
        )
        .bind(mismatched_binding_task_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(binding_count_after_task_delete, 0);

        run_migrations(&fixture.pool).await.unwrap();
        let quarantine_count_after_retry: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)
             FROM managed_gpu_attempt_quarantines
             WHERE task_id = $1 AND attempt_generation = 1",
        )
        .bind(&legacy_task_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(quarantine_count_after_retry, 1);

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_migrations_are_serialized_and_idempotent() {
        let fixture = match create_isolated_test_pool("database_concurrent_migrations").await {
            Ok(fixture) => fixture,
            Err(_) => {
                tracing::warn!("Skipping DB test");
                return;
            }
        };

        let first_pool = fixture.pool.clone();
        let second_pool = fixture.pool.clone();
        let (first, second) =
            tokio::join!(run_migrations(&first_pool), run_migrations(&second_pool),);
        first.unwrap();
        second.unwrap();

        let users_table_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1
                FROM information_schema.tables
                WHERE table_schema = current_schema()
                  AND table_name = 'users'
            )",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(users_table_exists);

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn task_migrations_add_columns_needed_by_task_model() {
        let fixture = match create_isolated_test_pool("database_task_columns").await {
            Ok(fixture) => fixture,
            Err(_) => {
                tracing::warn!("Skipping DB test");
                return;
            }
        };

        sqlx::query(
            "CREATE TABLE tasks (
                id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
                task_id VARCHAR(255) NOT NULL UNIQUE,
                owner VARCHAR(255) NOT NULL
            );",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();

        run_migrations(&fixture.pool).await.unwrap();

        for column in [
            "status",
            "worker_id",
            "output",
            "result_torrent",
            "runtime",
            "managed_gpu_manifest_json",
            "cpu_usage",
            "gpu_usage",
            "req_gpu_score",
            "billing_settled",
            "managed_output_bytes",
            "retry_count",
            "priority",
            "wall_time_ms",
            "created_at",
            "last_update",
        ] {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1
                    FROM information_schema.columns
                    WHERE table_schema = current_schema()
                      AND table_name = 'tasks'
                      AND column_name = $1
                )",
            )
            .bind(column)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
            assert!(exists, "missing migrated task column {column}");
        }

        sqlx::query("INSERT INTO tasks (task_id, owner) VALUES ('minimal-task', 'owner')")
            .execute(&fixture.pool)
            .await
            .unwrap();
        let (status, cpu_usage): (String, f64) =
            sqlx::query_as("SELECT status, cpu_usage FROM tasks WHERE task_id = 'minimal-task'")
                .fetch_one(&fixture.pool)
                .await
                .unwrap();
        assert_eq!(status, "PENDING");
        assert_eq!(cpu_usage, 0.0);

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn isolated_test_pool_runs_migrations_in_unique_schema() {
        let fixture = match create_isolated_test_pool("database_schema_fixture").await {
            Ok(fixture) => fixture,
            Err(_) => {
                tracing::warn!("Skipping DB test");
                return;
            }
        };

        run_migrations(&fixture.pool).await.unwrap();

        let users_schema: String = sqlx::query_scalar("SELECT table_schema FROM information_schema.tables WHERE table_name = 'users' AND table_schema = $1")
            .bind(fixture.schema_name())
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
        assert_eq!(users_schema, fixture.schema_name());

        for table_name in ["enrollment_credentials", "client_identities"] {
            let table_exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM information_schema.tables
                    WHERE table_schema = $1 AND table_name = $2
                )",
            )
            .bind(fixture.schema_name())
            .bind(table_name)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
            assert!(table_exists, "missing enrollment table {table_name}");
        }
        let enrollment_columns: Vec<String> = sqlx::query_scalar(
            "SELECT column_name
             FROM information_schema.columns
             WHERE table_schema = $1 AND table_name = 'enrollment_credentials'",
        )
        .bind(fixture.schema_name())
        .fetch_all(&fixture.pool)
        .await
        .unwrap();
        for column in [
            "credential_id",
            "owner",
            "role",
            "client_instance_id",
            "token_sha256",
            "expires_at",
            "redeemed_at",
            "redeemed_identity_id",
        ] {
            assert!(enrollment_columns.iter().any(|value| value == column));
        }
        let enrollment_indexes: Vec<String> = sqlx::query_scalar(
            "SELECT indexname FROM pg_indexes
             WHERE schemaname = $1 AND tablename = 'enrollment_credentials'",
        )
        .bind(fixture.schema_name())
        .fetch_all(&fixture.pool)
        .await
        .unwrap();
        assert!(enrollment_indexes
            .iter()
            .any(|value| value == "idx_enrollment_credentials_owner"));
        let identity_indexes: Vec<String> = sqlx::query_scalar(
            "SELECT indexname FROM pg_indexes
             WHERE schemaname = $1 AND tablename = 'client_identities'",
        )
        .bind(fixture.schema_name())
        .fetch_all(&fixture.pool)
        .await
        .unwrap();
        assert!(identity_indexes
            .iter()
            .any(|value| value == "idx_client_identities_owner"));

        let public_fixture_users_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1
                FROM information_schema.tables
                WHERE table_schema = 'public'
                  AND table_name = 'database_schema_fixture_public_probe'
            )",
        )
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(!public_fixture_users_exists);

        sqlx::query("CREATE TABLE database_schema_fixture_public_probe (id INTEGER)")
            .execute(&fixture.pool)
            .await
            .unwrap();
        let probe_schema: String = sqlx::query_scalar(
            "SELECT table_schema
             FROM information_schema.tables
             WHERE table_schema = $1
               AND table_name = 'database_schema_fixture_public_probe'",
        )
        .bind(fixture.schema_name())
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(probe_schema, fixture.schema_name());

        let schema_name = fixture.schema_name().to_string();
        fixture.cleanup().await.unwrap();

        let db_url = std::env::var("HIVEMIND_TEST_DATABASE_URL").unwrap_or_else(|_| {
            "postgres://hivemind:replace-with-a-test-password@localhost:5432/hivemind_test".into()
        });
        let admin_pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&db_url)
            .await
            .unwrap();
        let schema_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM information_schema.schemata WHERE schema_name = $1)",
        )
        .bind(&schema_name)
        .fetch_one(&admin_pool)
        .await
        .unwrap();
        assert!(!schema_exists);
    }

    #[tokio::test]
    async fn task_migrations_create_hot_path_indexes() {
        let fixture = match create_isolated_test_pool("database_task_indexes").await {
            Ok(fixture) => fixture,
            Err(_) => {
                tracing::warn!("Skipping DB test");
                return;
            }
        };

        run_migrations(&fixture.pool).await.unwrap();

        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT indexname
             FROM pg_indexes
             WHERE schemaname = $1
               AND tablename = 'tasks'",
        )
        .bind(fixture.schema_name())
        .fetch_all(&fixture.pool)
        .await
        .unwrap();

        assert!(indexes.contains(&"idx_tasks_owner_created_at".to_string()));
        assert!(indexes.contains(&"idx_tasks_pending_priority_created_at".to_string()));
        assert!(indexes.contains(&"idx_tasks_assigned_timeout".to_string()));
        assert!(indexes.contains(&"idx_tasks_torrent_source_worker_completed".to_string()));

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn task_migrations_create_general_compute_artifact_source_table() {
        let fixture =
            match create_isolated_test_pool("database_general_compute_artifact_sources").await {
                Ok(fixture) => fixture,
                Err(_) => {
                    tracing::warn!("Skipping DB test");
                    return;
                }
            };
        run_migrations(&fixture.pool).await.unwrap();
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = $1 AND table_name = 'general_compute_artifact_sources'
            )",
        )
        .bind(fixture.schema_name())
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(exists);
        let lifecycle_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = $1 AND table_name = 'general_compute_artifacts'
            )",
        )
        .bind(fixture.schema_name())
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(lifecycle_exists);
        let manifest_chunks_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = $1 AND table_name = 'general_compute_artifact_manifest_chunks'
            )",
        )
        .bind(fixture.schema_name())
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(manifest_chunks_exists);
        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn task_migrations_create_general_compute_transfer_lease_table() {
        let fixture =
            match create_isolated_test_pool("database_general_compute_transfer_leases").await {
                Ok(fixture) => fixture,
                Err(_) => {
                    tracing::warn!("Skipping DB test");
                    return;
                }
            };
        run_migrations(&fixture.pool).await.unwrap();

        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = $1 AND table_name = 'general_compute_transfer_leases'
            )",
        )
        .bind(fixture.schema_name())
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(exists, "Nodepool must persist transfer lease state");

        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT indexname FROM pg_indexes
             WHERE schemaname = $1 AND tablename = 'general_compute_transfer_leases'",
        )
        .bind(fixture.schema_name())
        .fetch_all(&fixture.pool)
        .await
        .unwrap();
        assert!(indexes.contains(&"idx_general_compute_transfer_leases_active_task".into()));
        assert!(indexes.contains(&"idx_general_compute_transfer_leases_identity".into()));

        let state_check: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1
                FROM pg_constraint c
                JOIN pg_class t ON t.oid = c.conrelid
                JOIN pg_namespace n ON n.oid = t.relnamespace
                WHERE n.nspname = $1
                  AND t.relname = 'general_compute_transfer_leases'
                  AND c.conname = 'general_compute_transfer_leases_state_check'
            )",
        )
        .bind(fixture.schema_name())
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(state_check, "lease state values must be constrained");

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn task_migrations_create_general_compute_settlement_table() {
        let fixture = match create_isolated_test_pool("database_general_compute_settlements").await
        {
            Ok(fixture) => fixture,
            Err(_) => {
                tracing::warn!("Skipping DB test");
                return;
            }
        };
        run_migrations(&fixture.pool).await.unwrap();

        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = $1 AND table_name = 'general_compute_settlements'
            )",
        )
        .bind(fixture.schema_name())
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert!(
            exists,
            "Nodepool must persist general-compute settlement provenance"
        );

        fixture.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn test_seed_default_user_inserts_bootstrap_account() {
        // Owns its schema and migrations rather than borrowing whatever another
        // test left in `public`: against a fresh database the shared-pool
        // version failed with `relation "users" does not exist`, and against a
        // dirty one it only passed when it happened to run second.
        let fixture = match create_isolated_test_pool("database_seed_default_user").await {
            Ok(fixture) => fixture,
            Err(_) => {
                tracing::warn!("Skipping DB test");
                return;
            }
        };
        run_migrations(&fixture.pool).await.unwrap();

        seed_default_user(&fixture.pool).await.unwrap();

        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE username = $1)")
                .bind("testuser")
                .fetch_one(&fixture.pool)
                .await
                .unwrap();
        assert!(exists);

        fixture.cleanup().await.unwrap();
    }
}
