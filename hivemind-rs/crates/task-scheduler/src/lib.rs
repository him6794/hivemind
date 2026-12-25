pub mod dispatcher;
pub mod hcode_probes;
pub mod hcode_read_leases;
pub mod output_storage;
pub mod scheduler;
pub mod spot_checks;
pub mod task_repository;

use anyhow::Result;
use hivemind_auth::AuthManager;
use hivemind_database::DatabaseManager;
use hivemind_models::{Task, TaskStatus};
use std::sync::Arc;

pub struct TaskScheduler {
    repo: Arc<task_repository::TaskRepository>,
    auth: AuthManager,
    db: DatabaseManager,
}

pub struct BatchTaskReport<'a> {
    pub output: Option<&'a str>,
    pub cpu_time_ms: i64,
    pub wall_time_ms: i64,
    pub peak_memory_mb: i64,
    pub download_bytes: i64,
    pub cache_hits: i64,
}

impl Clone for TaskScheduler {
    fn clone(&self) -> Self {
        Self {
            repo: self.repo.clone(),
            auth: self.auth.clone(),
            db: self.db.clone(),
        }
    }
}

impl TaskScheduler {
    pub fn new(db: DatabaseManager, auth: AuthManager) -> Self {
        Self {
            repo: Arc::new(task_repository::TaskRepository::new(db.pool.clone())),
            auth,
            db,
        }
    }

    pub async fn create_task(&self, task: &Task) -> Result<Task> {
        self.repo.create(task).await
    }

    /// Marks the task's tensor artifacts p2p-only; see `TaskRepository`.
    pub async fn set_hcode_artifact_transport(&self, task_id: &str, p2p: bool) -> Result<u64> {
        self.repo.set_hcode_artifact_transport(task_id, p2p).await
    }

    pub async fn get_task(&self, task_id: &str) -> Result<Option<Task>> {
        self.repo.find_by_task_id(task_id).await
    }

    pub async fn set_managed_consensus_policy(
        &self,
        task_id: &str,
        protocol_version: u32,
        replica_count: u16,
        quorum: u16,
        mode: &str,
    ) -> Result<()> {
        self.repo
            .set_managed_consensus_policy(task_id, protocol_version, replica_count, quorum, mode)
            .await
    }

    pub async fn managed_consensus_stop_targets(
        &self,
        task_id: &str,
        expected_attempt_id: uuid::Uuid,
    ) -> Result<Vec<task_repository::ManagedConsensusStopTarget>> {
        self.repo
            .managed_consensus_stop_targets(task_id, expected_attempt_id)
            .await
    }

    pub async fn managed_consensus_attempt_for_task(
        &self,
        task_id: &str,
    ) -> Result<Option<task_repository::ManagedConsensusAttempt>> {
        self.repo.managed_consensus_attempt_for_task(task_id).await
    }

    pub async fn task_output_artifacts(
        &self,
        task_id: &str,
    ) -> Result<Vec<task_repository::TaskOutputArtifact>> {
        self.repo.task_output_artifacts(task_id).await
    }

    pub async fn managed_consensus_policy(
        &self,
        task_id: &str,
    ) -> Result<Option<task_repository::ManagedConsensusPolicy>> {
        self.repo.managed_consensus_policy(task_id).await
    }

    pub async fn managed_gpu_result_for_task(&self, task_id: &str) -> Result<Option<Vec<u8>>> {
        self.repo.managed_gpu_result_for_task(task_id).await
    }

    pub async fn general_compute_transfer_lease(
        &self,
        task_id: &str,
    ) -> Result<Option<task_repository::GeneralComputeTransferLease>> {
        self.repo.general_compute_transfer_lease(task_id).await
    }

    pub async fn put_general_compute_artifact_chunk(
        &self,
        task_id: &str,
        artifact_id: &str,
        offset: u64,
        size_bytes: u64,
        sha256: &str,
        content: &[u8],
    ) -> Result<()> {
        self.repo
            .put_general_compute_artifact_chunk(
                task_id,
                artifact_id,
                offset,
                size_bytes,
                sha256,
                content,
            )
            .await
    }

    pub async fn hcode_artifact_chunk_for_replica(
        &self,
        claims: &hivemind_auth::worker_execution::WorkerExecutionClaims,
        artifact_id: &str,
        offset: i64,
    ) -> Result<Option<Vec<u8>>> {
        self.repo
            .hcode_artifact_chunk_for_replica(claims, artifact_id, offset)
            .await
    }

    pub async fn authorize_hcode_artifact_chunk(
        &self,
        claims: &hivemind_auth::worker_execution::WorkerExecutionClaims,
        artifact_id: &str,
        offset: i64,
    ) -> Result<Option<task_repository::HcodeArtifactChunkAuthorization>> {
        self.repo
            .authorize_hcode_artifact_chunk(claims, artifact_id, offset)
            .await
    }

    pub async fn list_user_tasks(&self, owner: &str, task_ids: &[String]) -> Result<Vec<Task>> {
        if task_ids.is_empty() {
            self.repo.find_by_owner(owner).await
        } else {
            self.repo.find_owned_task_ids(owner, task_ids).await
        }
    }

    pub async fn update_task_status(
        &self,
        task_id: &str,
        status: TaskStatus,
        message: Option<&str>,
    ) -> Result<Task> {
        self.repo.update_status(task_id, status, message).await
    }

    pub async fn assign_task_to_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        worker_ip: &str,
    ) -> Result<Task> {
        self.repo
            .assign_to_worker(task_id, worker_id, worker_ip)
            .await
    }

    pub async fn claim_pending_for_worker(
        &self,
        worker_id: &str,
        worker_ip: &str,
        limit: i64,
    ) -> Result<Vec<Task>> {
        self.repo
            .claim_pending_for_worker(worker_id, worker_ip, limit)
            .await
    }

    pub async fn complete_task(
        &self,
        task_id: &str,
        result_torrent: Option<&str>,
        output: Option<&str>,
    ) -> Result<Task> {
        self.repo.complete(task_id, result_torrent, output).await
    }

    pub async fn fail_task(&self, task_id: &str, reason: &str) -> Result<Task> {
        self.repo.fail(task_id, reason).await
    }

    pub async fn complete_task_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        result_torrent: Option<&str>,
        output: Option<&str>,
    ) -> Result<Task> {
        self.repo
            .complete_for_worker(task_id, worker_id, result_torrent, output)
            .await
    }

    pub async fn complete_task_result_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        result_torrent: &str,
    ) -> Result<Task> {
        self.repo
            .complete_result_for_worker(task_id, worker_id, result_torrent)
            .await
    }

    pub async fn complete_task_result_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        result_torrent: &str,
    ) -> Result<Option<Task>> {
        self.repo
            .complete_result_for_worker_attempt(task_id, worker_id, retry_count, result_torrent)
            .await
    }

    pub async fn complete_task_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        result_torrent: Option<&str>,
        output: Option<&str>,
    ) -> Result<Option<Task>> {
        let Some(expected) = self
            .repo
            .find_worker_attempt_snapshot(task_id, worker_id, retry_count)
            .await?
        else {
            return Ok(None);
        };
        self.repo
            .complete_for_worker_snapshot(&expected, worker_id, result_torrent, output)
            .await
    }

    pub async fn record_task_output_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        output: &str,
    ) -> Result<Task> {
        self.repo
            .record_output_for_worker(task_id, worker_id, output)
            .await
    }

    pub async fn record_task_output_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        output: &str,
    ) -> Result<Option<Task>> {
        self.repo
            .record_output_for_worker_attempt(task_id, worker_id, retry_count, output)
            .await
    }

    pub async fn update_task_resource_usage_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        cpu: f64,
        memory: f64,
        gpu: f64,
        gpu_mem: f64,
    ) -> Result<()> {
        self.repo
            .update_resource_usage_for_worker(task_id, worker_id, cpu, memory, gpu, gpu_mem)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_task_resource_usage_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        cpu: f64,
        memory: f64,
        gpu: f64,
        gpu_mem: f64,
    ) -> Result<bool> {
        self.repo
            .update_resource_usage_for_worker_attempt(
                task_id,
                worker_id,
                retry_count,
                cpu,
                memory,
                gpu,
                gpu_mem,
            )
            .await
    }

    pub async fn record_execution_observation_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        observation_json: Option<&str>,
    ) -> Result<bool> {
        self.repo
            .record_execution_observation_for_worker_attempt(
                task_id,
                worker_id,
                retry_count,
                observation_json,
            )
            .await
    }

    pub async fn record_batch_task_report_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        report: BatchTaskReport<'_>,
    ) -> Result<Task> {
        self.repo
            .record_batch_report_for_worker(task_id, worker_id, report)
            .await
    }

    pub async fn record_batch_task_report_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        report: BatchTaskReport<'_>,
    ) -> Result<Option<Task>> {
        self.repo
            .record_batch_report_for_worker_attempt(task_id, worker_id, retry_count, report)
            .await
    }

    pub async fn fail_task_for_worker(
        &self,
        task_id: &str,
        worker_id: &str,
        reason: &str,
    ) -> Result<Task> {
        self.repo.fail_for_worker(task_id, worker_id, reason).await
    }

    pub async fn fail_task_for_worker_attempt(
        &self,
        task_id: &str,
        worker_id: &str,
        retry_count: i32,
        reason: &str,
    ) -> Result<Option<Task>> {
        self.repo
            .fail_for_worker_attempt(task_id, worker_id, retry_count, reason)
            .await
    }

    pub async fn cancel_task(&self, task_id: &str) -> Result<Task> {
        self.repo.cancel(task_id).await
    }

    pub async fn get_pending_tasks(&self) -> Result<Vec<Task>> {
        self.repo.find_pending().await
    }

    pub async fn find_suitable_worker(
        &self,
        task: &Task,
        workers: &[hivemind_models::WorkerNode],
    ) -> Option<hivemind_models::WorkerNode> {
        scheduler::find_best_worker(task, workers).await
    }

    pub fn database(&self) -> &DatabaseManager {
        &self.db
    }

    pub fn auth(&self) -> &AuthManager {
        &self.auth
    }
}
