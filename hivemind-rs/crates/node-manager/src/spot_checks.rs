//! The administrator's view of spot checks and answer checks. `hivemind_task_scheduler::spot_checks` and
//! `llm_control::answer_checks` run them.

// The helpers return the gRPC status their callers send, as the other services in this crate do.
#![allow(clippy::result_large_err)]

use crate::grpc::{is_admin, NodepoolState};
use hivemind_proto::spot_check_service_server::SpotCheckService;
use hivemind_proto::{
    ListAnswerChecksRequest, ListAnswerChecksResponse, ListSpotChecksRequest,
    ListSpotChecksResponse, SpotCheckEntry,
};
use sqlx::{PgPool, Row};
use std::sync::Arc;
use tonic::{Request, Response, Status};

fn internal(error: impl std::fmt::Display) -> Status {
    Status::internal(error.to_string())
}

/// Checked tasks, newest first.
pub async fn list(pool: &PgPool, limit: u32) -> Result<Vec<SpotCheckEntry>, Status> {
    let rows = sqlx::query(
        "SELECT task_id, COALESCE(verdict, 'pending') AS verdict, COALESCE(verifier, '') AS verifier,
                COALESCE(EXTRACT(EPOCH FROM checked_at)::bigint, 0) AS checked_at
         FROM managed_spot_checks WHERE sampled
         ORDER BY created_at DESC, task_id LIMIT $1",
    )
    .bind(i64::from(limit.clamp(1, 500)))
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    Ok(rows
        .into_iter()
        .map(|row| SpotCheckEntry {
            task_id: row.get("task_id"),
            verdict: row.get("verdict"),
            verifier: row.get("verifier"),
            checked_at_unix: row.get("checked_at"),
        })
        .collect())
}

/// The administrator-only gRPC surface for spot checks.
pub struct GrpcSpotCheckService {
    state: Arc<NodepoolState>,
}

impl GrpcSpotCheckService {
    pub fn new(state: Arc<NodepoolState>) -> Self {
        Self { state }
    }

    async fn admin(&self, token: &str) -> Result<String, Status> {
        let claims = self
            .state
            .auth
            .validate_session(token)
            .await
            .map_err(|_| Status::unauthenticated("Invalid token"))?;
        if !is_admin(&claims.sub) {
            return Err(Status::permission_denied("administrators only"));
        }
        Ok(claims.sub)
    }

    fn pool(&self) -> &PgPool {
        &self.state.scheduler.database().pool
    }
}

#[tonic::async_trait]
impl SpotCheckService for GrpcSpotCheckService {
    async fn list_spot_checks(
        &self,
        request: Request<ListSpotChecksRequest>,
    ) -> Result<Response<ListSpotChecksResponse>, Status> {
        let req = request.into_inner();
        self.admin(&req.token).await?;
        Ok(Response::new(ListSpotChecksResponse {
            checks: list(self.pool(), req.limit).await?,
        }))
    }

    async fn list_answer_checks(
        &self,
        request: Request<ListAnswerChecksRequest>,
    ) -> Result<Response<ListAnswerChecksResponse>, Status> {
        let req = request.into_inner();
        self.admin(&req.token).await?;
        let (checks, workers) = crate::llm_control::answer_checks::list(self.pool(), req.limit)
            .await
            .map_err(internal)?;
        Ok(Response::new(ListAnswerChecksResponse { checks, workers }))
    }
}
