use super::handlers::AppState;
use super::middleware as mw;
use axum::{
    extract::DefaultBodyLimit,
    http::{header, HeaderValue, Method},
    middleware,
    routing::{delete, get, post, put},
    Router,
};
use tower_http::cors::{AllowOrigin, CorsLayer};

/// A job's inputs travel in one request: up to 16 MiB of values, plus the JSON around them.
pub const JOB_CREATE_BODY_MAX_BYTES: usize = 32 * 1024 * 1024;

pub fn create_router(state: AppState) -> Router {
    let cors = build_cors_layer(&state.config.server.master_cors_allowed_origins);
    // Browser sign-in keeps its own state: the browser holds no token until the flow completes.
    let web_auth = super::web_auth::router(state.config.clone());

    let public = Router::new()
        .route("/health", get(super::handlers::health_check))
        .route("/api/register", post(super::handlers::register))
        .route("/api/login", post(super::handlers::login))
        .route(
            "/api/network/status",
            get(super::openai::get_public_network_status),
        );

    let protected = Router::new()
        .route("/api/vpn/bootstrap", post(super::handlers::bootstrap_vpn))
        .route("/api/vpn/status", get(super::handlers::vpn_status))
        .route("/api/balance", get(super::handlers::get_balance))
        .route("/api/logout", post(super::handlers::logout))
        .route(
            "/api/admin/billing/overview",
            get(super::handlers::get_admin_billing_overview),
        )
        .route(
            "/api/admin/artifacts/overview",
            get(super::handlers::get_admin_artifact_overview),
        )
        .route(
            "/api/admin/artifacts/cleanup",
            post(super::handlers::cleanup_admin_artifacts),
        )
        .route(
            "/api/admin/scheduling/cache-metrics",
            get(super::handlers::get_admin_scheduling_cache_metrics),
        )
        .route(
            "/api/admin/scheduling/cache-alert",
            get(super::handlers::get_admin_scheduling_cache_alert),
        )
        .route(
            "/api/admin/scheduling/cache-anomalies",
            get(super::handlers::list_admin_scheduling_cache_anomalies),
        )
        .route(
            "/api/provider/earnings",
            get(super::handlers::get_provider_earnings),
        )
        .route(
            "/api/provider/workers/:worker_id/settings",
            get(super::handlers::get_provider_worker_settings)
                .put(super::handlers::update_provider_worker_settings),
        )
        .route(
            "/api/provider/workers/:worker_id/trust",
            get(super::handlers::get_provider_worker_trust_profile),
        )
        .route(
            "/api/admin/workers/:worker_id/trust-control",
            put(super::handlers::update_worker_trust_control),
        )
        .route(
            "/api/admin/workers/trust",
            get(super::handlers::list_admin_worker_trust),
        )
        .route(
            "/api/admin/audit/logs",
            get(super::handlers::list_admin_audit_logs),
        )
        .route(
            "/api/tokens",
            post(super::handlers::create_api_token).get(super::handlers::list_api_tokens),
        )
        .route(
            "/api/tokens/:token_id",
            delete(super::handlers::revoke_api_token),
        )
        .route(
            "/api/jobs",
            post(super::handlers::create_job)
                .layer(DefaultBodyLimit::max(JOB_CREATE_BODY_MAX_BYTES)),
        )
        .route("/api/jobs", get(super::handlers::list_jobs))
        .route(
            "/api/allowance/claim",
            post(super::handlers::claim_allowance),
        )
        .route("/api/jobs/:job_id", get(super::handlers::get_job))
        .route(
            "/api/jobs/:job_id/items",
            get(super::handlers::list_job_items),
        )
        .route(
            "/api/jobs/:job_id/cancel",
            post(super::handlers::cancel_job),
        )
        .route(
            "/api/pipelines",
            post(super::handlers::create_pipeline)
                .layer(DefaultBodyLimit::max(JOB_CREATE_BODY_MAX_BYTES)),
        )
        .route(
            "/api/pipelines/:pipeline_id",
            get(super::handlers::get_pipeline),
        )
        .route(
            "/api/pipelines/:pipeline_id/cancel",
            post(super::handlers::cancel_job),
        )
        .route("/api/tasks/quote", post(super::handlers::quote_task))
        .route(
            "/api/tasks/dry-run",
            post(super::dry_run::dry_run_task)
                .layer(DefaultBodyLimit::max(super::dry_run::MAX_REQUEST_BYTES))
                .layer(middleware::from_fn_with_state(
                    state.clone(),
                    mw::nodepool_authorization_gate,
                )),
        )
        .route(
            "/api/tasks",
            post(super::handlers::create_task).layer(DefaultBodyLimit::max(
                hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES + 1024 * 1024,
            )),
        )
        .route(
            "/api/tasks/:task_id/general-compute/artifacts/chunk",
            post(super::handlers::upload_general_compute_artifact_chunk).layer(
                DefaultBodyLimit::max(
                    hivemind_proto::GENERAL_COMPUTE_CHUNK_RPC_MESSAGE_MAX_BYTES * 4,
                ),
            ),
        )
        .route("/api/tasks", get(super::handlers::list_tasks))
        .route("/api/workers", get(super::handlers::list_workers))
        .route(
            "/api/register-worker",
            post(super::handlers::register_worker),
        )
        .route("/api/remove-worker", post(super::handlers::remove_worker))
        .route(
            "/api/tasks/:task_id/log",
            get(super::handlers::get_task_log),
        )
        .route(
            "/api/tasks/:task_id/outputs",
            get(super::handlers::list_task_outputs),
        )
        .route(
            "/api/tasks/:task_id/outputs/:name",
            get(super::handlers::get_task_output),
        )
        .route(
            "/api/tasks/:task_id/result",
            get(super::handlers::get_task_result),
        )
        .route(
            "/api/tasks/:task_id/artifact/download",
            get(super::handlers::download_task_artifact),
        )
        .route("/api/tasks/:task_id/stop", post(super::handlers::stop_task))
        .route("/api/devices", get(super::openai::list_account_devices))
        .route(
            "/api/devices/:worker_id",
            put(super::openai::update_device_metadata),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            mw::auth_middleware,
        ));

    let openai = openai_routes()
        .layer(middleware::from_fn_with_state(
            state.clone(),
            mw::auth_middleware,
        ))
        .layer(middleware::from_fn(super::openai_request::openai_errors));

    Router::new()
        .merge(public)
        .merge(protected)
        .merge(openai)
        .layer(cors)
        .with_state(state)
        .merge(web_auth)
}

/// The OpenAI-compatible routes, before sign-in is checked.
pub(crate) fn openai_routes() -> Router<AppState> {
    Router::new()
        .route("/v1/models", get(super::openai::list_models))
        // A model id may contain slashes.
        .route("/v1/models/*model_id", get(super::openai::get_model))
        .route(
            "/v1/chat/completions",
            post(super::openai::chat_completions),
        )
        .route("/v1/completions", post(super::openai::legacy_completions))
}

pub fn build_cors_layer(allowed_origins: &[String]) -> CorsLayer {
    let origins = allowed_origins
        .iter()
        .filter_map(|origin| origin.parse::<HeaderValue>().ok())
        .collect::<Vec<_>>();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::HeaderName::from_static("x-hivemind-route-mode"),
            header::HeaderName::from_static("x-hivemind-target-worker"),
            header::HeaderName::from_static("x-hivemind-target-workers"),
            header::HeaderName::from_static("x-hivemind-device-tag"),
            header::HeaderName::from_static("x-hivemind-hardware"),
            header::HeaderName::from_static("x-hivemind-own-devices-only"),
            header::HeaderName::from_static("x-hivemind-trust-tier"),
            header::HeaderName::from_static("x-hivemind-overflow-policy"),
        ])
}

#[cfg(test)]
mod tests {
    use crate::grpc_client::GrpcClient;
    use crate::handlers::{AppState, TaskSubmitRateLimiter};
    use crate::middleware::RawToken;
    use axum::body::Body;
    use axum::extract::DefaultBodyLimit;
    use axum::http::{header, Request, StatusCode};
    use axum::{routing::get, Router};
    use hivemind_models::Claims;
    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn vpn_routes_reject_missing_bearer_before_bootstrap() {
        let config = hivemind_config::HivemindConfig::default();
        let app = super::create_router(AppState {
            file_host: None,
            grpc_client: GrpcClient::new("127.0.0.1:50051"),
            config,
            task_submit_limiter: Arc::new(tokio::sync::Mutex::new(TaskSubmitRateLimiter::new())),
        });

        for (method, path) in [("POST", "/api/vpn/bootstrap"), ("GET", "/api/vpn/status")] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }
    #[tokio::test]
    async fn cors_allows_only_configured_origins_without_wildcard() {
        let app = Router::new()
            .route("/health", get(|| async { StatusCode::OK }))
            .layer(super::build_cors_layer(&[
                "http://localhost:5173".to_string()
            ]));

        let allowed = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header(header::ORIGIN, "http://localhost:5173")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
        assert_eq!(
            allowed.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&"http://localhost:5173".parse().unwrap())
        );

        let rejected = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header(header::ORIGIN, "http://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::OK);
        assert!(rejected
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
    }

    fn authenticated_claims() -> Claims {
        Claims {
            sub: "route-size-test-user".into(),
            user_id: "route-size-test-user".into(),
            role: None,
            task_id: None,
            worker_id: None,
            exp: usize::MAX,
            iat: 0,
        }
    }

    fn task_route_app() -> Router {
        let state = AppState {
            file_host: None,
            grpc_client: GrpcClient::new("127.0.0.1:50051"),
            config: hivemind_config::HivemindConfig::default(),
            task_submit_limiter: Arc::new(tokio::sync::Mutex::new(TaskSubmitRateLimiter::new())),
        };
        Router::new()
            .route(
                "/api/tasks",
                axum::routing::post(super::super::handlers::create_task).layer(
                    DefaultBodyLimit::max(
                        hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES + 1024 * 1024,
                    ),
                ),
            )
            .with_state(state)
    }

    #[tokio::test]
    async fn task_route_rejects_body_over_route_limit_with_413() {
        let route_limit = hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES + 1024 * 1024;
        let response = task_route_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks")
                    .header(header::CONTENT_TYPE, "application/json")
                    .extension(authenticated_claims())
                    .extension(RawToken("route-test-token".into()))
                    .body(Body::from(vec![b'x'; route_limit + 1]))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn task_route_rejects_manifest_over_gpu_cap_before_nodepool_rpc() {
        let route_limit = hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES + 1024 * 1024;
        let body = serde_json::json!({
            "task_id": "route-managed-gpu-too-large",
            "runtime": general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION,
            "managed_gpu_manifest_json": {
                "padding": "x".repeat(hivemind_proto::MANAGED_GPU_MANIFEST_MAX_BYTES + 1)
            },
            "max_cpt": 1
        })
        .to_string();
        assert!(body.len() <= route_limit);

        let response = task_route_app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tasks")
                    .header(header::CONTENT_TYPE, "application/json")
                    .extension(authenticated_claims())
                    .extension(RawToken("route-test-token".into()))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body)
            .contains("hcode-gpu request manifest exceeds the byte limit"));
    }
}
