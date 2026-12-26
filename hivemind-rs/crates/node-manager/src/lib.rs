pub mod account;
pub mod allowance;
mod earnings;
pub mod expiry;
pub mod grpc;
pub mod hcode_probes;
pub mod hcode_reads;
pub mod hcode_sources;
pub mod heartbeat;
pub mod jobs;
pub mod llm_control;
pub mod llm_layers;
pub mod outbound_session;
pub mod pipeline_files;
pub mod pipeline_nodes;
pub mod public_errors;
pub mod service;
pub mod spot_checks;
pub mod worker_repository;

use anyhow::Result;
use hivemind_config::HivemindConfig;
use hivemind_database::DatabaseManager;
use hivemind_models::worker_address::WorkerAddressPolicy;
use hivemind_models::WorkerNode;
use std::collections::BTreeMap;

/// The Worker address policy for this configuration: strict overlay mode or local mode.
pub fn worker_address_policy_from_config(config: &HivemindConfig) -> WorkerAddressPolicy {
    WorkerAddressPolicy::from_settings(
        config.vpn.external_overlay_mode == hivemind_config::ExternalOverlayMode::Strict,
        &config.vpn.vpn_network,
    )
}

#[derive(Clone)]
pub struct NodeManager {
    repo: worker_repository::WorkerRepository,
    db: DatabaseManager,
    trusted_general_compute_capabilities:
        BTreeMap<String, hivemind_config::TrustedGeneralComputeWorkerRegistration>,
    trusted_managed_dsl_capabilities:
        BTreeMap<String, hivemind_config::TrustedManagedDslWorkerRegistration>,
    admission_mode: hivemind_config::WorkerAdmissionMode,
    worker_address_policy: WorkerAddressPolicy,
}

impl NodeManager {
    pub fn new(config: &HivemindConfig, db: DatabaseManager) -> Self {
        Self {
            repo: worker_repository::WorkerRepository::new(db.pool.clone()),
            db,
            trusted_general_compute_capabilities: config
                .general_compute
                .trusted_worker_capabilities
                .clone(),
            trusted_managed_dsl_capabilities: config
                .general_compute
                .trusted_managed_dsl_worker_capabilities
                .clone(),
            admission_mode: config.general_compute.admission_mode,
            worker_address_policy: worker_address_policy_from_config(config),
        }
    }

    pub fn admission_mode(&self) -> hivemind_config::WorkerAdmissionMode {
        self.admission_mode
    }

    /// Which Worker addresses Nodepool may dial, for registration and dispatch.
    pub fn worker_address_policy(&self) -> &WorkerAddressPolicy {
        &self.worker_address_policy
    }

    pub fn is_public_dynamic_admission(&self) -> bool {
        matches!(
            self.admission_mode,
            hivemind_config::WorkerAdmissionMode::PublicDynamic
        )
    }

    pub fn trusted_managed_dsl_capabilities_json_for_owner(
        &self,
        worker_id: &str,
        owner: &str,
        is_admin: bool,
    ) -> Result<Option<String>> {
        let Some(registered) = self.trusted_managed_dsl_capabilities.get(worker_id) else {
            return Ok(None);
        };
        if !is_admin && registered.owner != owner {
            anyhow::bail!(
                "managed DSL capability registration owner does not match authenticated owner"
            );
        }
        serde_json::to_string(&registered.registrations)
            .map(Some)
            .map_err(Into::into)
    }

    pub async fn register_worker(&self, worker: &WorkerNode) -> Result<WorkerNode> {
        self.repo.upsert(worker).await?;
        self.repo
            .replace_static_capabilities(
                &worker.worker_id,
                worker.general_compute_capabilities_json.as_deref(),
                worker.managed_dsl_capabilities_json.as_deref(),
            )
            .await
    }

    pub fn trusted_general_compute_capabilities_json_for_owner(
        &self,
        worker_id: &str,
        owner: &str,
        is_admin: bool,
    ) -> Result<Option<String>> {
        let Some(registered) = self.trusted_general_compute_capabilities.get(worker_id) else {
            return Ok(None);
        };
        if !is_admin && registered.owner != owner {
            anyhow::bail!(
                "worker capability registration owner does not match authenticated owner"
            );
        }
        serde_json::to_string(&registered.registration)
            .map(Some)
            .map_err(Into::into)
    }

    pub async fn register_worker_for_owner(
        &self,
        worker: &WorkerNode,
        owner: &str,
        is_admin: bool,
    ) -> Result<WorkerNode> {
        self.repo.upsert_for_owner(worker, owner, is_admin).await
    }
    pub async fn get_worker(&self, worker_id: &str) -> Result<Option<WorkerNode>> {
        self.repo.find_by_worker_id(worker_id).await
    }
    pub async fn list_active_workers(&self) -> Result<Vec<WorkerNode>> {
        self.repo.find_active().await
    }
    pub async fn list_workers(&self, include_offline: bool) -> Result<Vec<WorkerNode>> {
        self.repo.list(include_offline).await
    }
    pub async fn remove_worker(&self, worker_id: &str) -> Result<bool> {
        let count = self.repo.delete(worker_id).await?;
        Ok(count > 0)
    }

    pub async fn update_heartbeat(
        &self,
        worker_id: &str,
        status: &str,
        cpu_usage: f64,
        memory_usage: f64,
        gpu_usage: f64,
        gpu_memory_usage: f64,
    ) -> Result<()> {
        self.repo
            .update_heartbeat(
                worker_id,
                &self.admission_mode.to_string(),
                status,
                cpu_usage,
                memory_usage,
                gpu_usage,
                gpu_memory_usage,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_heartbeat_with_dynamic_capabilities(
        &self,
        worker_id: &str,
        status: &str,
        cpu_usage: f64,
        memory_usage: f64,
        gpu_usage: f64,
        gpu_memory_usage: f64,
        capabilities_json: &str,
        capabilities_digest: &str,
        ready: bool,
        readiness_reason: Option<&str>,
    ) -> Result<()> {
        self.repo
            .update_heartbeat_with_dynamic_capabilities(
                worker_id,
                &self.admission_mode.to_string(),
                status,
                cpu_usage,
                memory_usage,
                gpu_usage,
                gpu_memory_usage,
                capabilities_json,
                capabilities_digest,
                ready,
                readiness_reason,
            )
            .await
    }

    pub async fn update_dynamic_capabilities(
        &self,
        worker_id: &str,
        capabilities_json: &str,
        capabilities_digest: &str,
        ready: bool,
        readiness_reason: Option<&str>,
    ) -> Result<()> {
        if !self.is_public_dynamic_admission() {
            anyhow::bail!("dynamic capability observations require public admission mode");
        }
        self.repo
            .update_dynamic_capabilities(
                worker_id,
                capabilities_json,
                capabilities_digest,
                ready,
                readiness_reason,
            )
            .await
    }

    /// Persist a Nodepool-verified benchmark report delivered on a heartbeat.
    /// Returns `true` when a registered worker row was updated, so the caller
    /// can warn on a report that found no worker rather than dropping it.
    pub async fn update_worker_benchmark(
        &self,
        worker_id: &str,
        report_json: &str,
    ) -> Result<bool> {
        self.repo
            .update_benchmark_report(worker_id, report_json)
            .await
    }

    /// Persist a Nodepool-verified resource observation delivered on a
    /// heartbeat. This is a short-lived host snapshot, so it is refreshed on the
    /// beat and a beat without one leaves the prior value untouched.
    pub async fn update_worker_resource_observation(
        &self,
        worker_id: &str,
        observation_json: &str,
    ) -> Result<bool> {
        self.repo
            .update_resource_observation(worker_id, observation_json)
            .await
    }

    pub async fn client_instance_id_for_worker(
        &self,
        worker_id: &str,
        owner: &str,
    ) -> Result<Option<String>> {
        sqlx::query_scalar::<_, String>(
            "SELECT client_instance_id
             FROM client_identities
             WHERE worker_id = $1 AND owner = $2 AND role = 'worker'
             LIMIT 1",
        )
        .bind(worker_id)
        .bind(owner)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    pub async fn refresh_session_tasks(
        &self,
        worker_id: &str,
        task_attempts: &[hivemind_client_core::SessionTask],
    ) -> Result<()> {
        if task_attempts.is_empty() {
            return Ok(());
        }
        let mut tx = self.db.pool.begin().await?;
        for task in task_attempts {
            sqlx::query(
                "UPDATE tasks
                 SET last_update = NOW()
                 WHERE worker_id = $1
                   AND task_id = $2
                   AND retry_count = $3
                   AND status IN ('ASSIGNED', 'RUNNING')",
            )
            .bind(worker_id)
            .bind(&task.task_id)
            .bind(task.retry_count)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn mark_offline_stale(&self, stale_threshold_secs: u64) -> Result<u64> {
        self.repo.mark_offline_stale(stale_threshold_secs).await
    }
    pub fn database(&self) -> &DatabaseManager {
        &self.db
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use general_compute_runtime::{
        BackendRegistration, TrustedWorkerCapabilityRegistration, WorkerCapabilities,
    };

    #[tokio::test]
    async fn trusted_general_compute_capability_is_bound_to_its_operator_configured_owner() {
        let mut config = HivemindConfig::for_test();
        config.general_compute.trusted_worker_capabilities.insert(
            "worker-alpha".into(),
            hivemind_config::TrustedGeneralComputeWorkerRegistration {
                owner: "approved-owner".into(),
                registration: TrustedWorkerCapabilityRegistration {
                    worker: WorkerCapabilities {
                        guest_image_digests: vec![
                            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                                .into(),
                        ],
                        capabilities: vec!["cpu".into()],
                        max_threads: 4,
                        gpu_available: false,
                    },
                    gpu_capabilities: vec![],
                    managed_gpu_backends: vec![],
                    backends: vec![BackendRegistration {
                        backend_id: "python-cpython-312".into(),
                        execution_mode: general_compute_runtime::sandbox::BackendExecutionMode::ReferenceDirect,
                        guest_image_digest:
                            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                                .into(),
                        capabilities: vec!["cpu".into()],
                        max_threads: 4,
                        network_allowed: false,
                        filesystem_read_only: true,
                        gpu_allowed: false,
                    }],
                },
            },
        );
        let db = DatabaseManager {
            pool: sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://postgres:postgres@127.0.0.1/hivemind_test")
                .unwrap(),
        };
        let manager = NodeManager::new(&config, db);

        let rejected = manager.trusted_general_compute_capabilities_json_for_owner(
            "worker-alpha",
            "different-owner",
            false,
        );
        let approved = manager.trusted_general_compute_capabilities_json_for_owner(
            "worker-alpha",
            "approved-owner",
            false,
        );

        assert!(rejected.is_err());
        assert!(approved.unwrap().is_some());
    }
}
