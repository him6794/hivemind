use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use hivemind_auth::AuthManager;
use hivemind_config::{HivemindConfig, ManagedConsensusConfig};
use hivemind_database::{postgres::IsolatedTestPool, DatabaseManager};
use hivemind_node_manager::account::{self, AccountSettings, MailTransport};
use hivemind_node_manager::grpc::{
    artifact_root_for_config, GrpcGeneralComputeArtifactService, GrpcMasterNodeService,
    GrpcNodeManagerService, GrpcUserService, NodepoolState,
};
use hivemind_node_manager::NodeManager;
use hivemind_proto::{
    general_compute_artifact_service_server::GeneralComputeArtifactServiceServer,
    master_node_service_server::MasterNodeServiceServer,
    node_manager_service_server::NodeManagerServiceServer, user_service_server::UserServiceServer,
    ResourceSpec,
};
use hivemind_task_scheduler::dispatcher::Dispatcher;
use hivemind_task_scheduler::TaskScheduler;
use tower::ServiceExt;

use crate::grpc_client::GrpcClient;

struct NodepoolTestFixture {
    client: Option<GrpcClient>,
    db: DatabaseManager,
    endpoint: String,
    shutdown: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<()>,
    schema: IsolatedTestPool,
}

impl NodepoolTestFixture {
    fn take_client(&mut self) -> Option<GrpcClient> {
        self.client.take()
    }

    fn api_config(&self) -> HivemindConfig {
        let mut config = HivemindConfig::for_test();
        config.server.nodepool_grpc_endpoint = Some(self.endpoint.clone());
        config
    }

    async fn cleanup(self) {
        let _ = self.shutdown.send(());
        let _ = self.server.await;
        self.schema.cleanup().await.ok();
    }
}

// Test-only nodepool fixture: spins up an in-process gRPC server against a throwaway test DB.
async fn nodepool_test_fixture() -> Option<NodepoolTestFixture> {
    nodepool_test_fixture_with_account(None).await
}

/// The same fixture with explicit account mail settings. `None` keeps the environment
/// defaults that `nodepool_test_fixture` has always used.
async fn nodepool_test_fixture_with_account(
    account_settings: Option<AccountSettings>,
) -> Option<NodepoolTestFixture> {
    let addr = reserve_loopback_addr()?;
    let endpoint = addr.to_string();
    let mut config = HivemindConfig::for_test();
    // The in-process nodepool is the test transport authority. Advertising its
    // reachable endpoint lets the production VPN gate validate local transport
    // without contacting an external Website API or Headscale instance.
    config.server.nodepool_grpc_endpoint = Some(endpoint.clone());
    let fixture =
        hivemind_database::postgres::create_isolated_test_pool("master_api_nodepool_fixture")
            .await
            .ok()?;
    hivemind_database::postgres::run_migrations(&fixture.pool)
        .await
        .ok()?;
    let db = DatabaseManager {
        pool: fixture.pool.clone(),
    };

    let auth = AuthManager::new(&db, &config.auth.jwt_secret, config.auth.token_expiry_hours);
    let scheduler = TaskScheduler::new(db.clone(), auth.clone());
    let node_manager = Arc::new(NodeManager::new(&config, db.clone()));
    let state = Arc::new(NodepoolState {
        auth,
        worker_execution_private_key_pem: config.auth.worker_execution_private_key_pem.clone(),
        worker_execution_public_key_pem: config.auth.worker_execution_public_key_pem.clone(),
        managed_consensus_rollout_mode: config.managed_consensus.rollout_mode,
        managed_consensus_replica_count: config.managed_consensus.replica_count,
        managed_consensus_quorum: config.managed_consensus.quorum,
        managed_consensus_max_replicas: config.managed_consensus.max_replicas,
        managed_consensus_timeout_secs: config.managed_consensus.timeout_secs,
        node_manager,
        session_registry: hivemind_client_core::SessionRegistry::shared(Default::default()),
        dispatcher: None,
        scheduler,
        artifact_root: artifact_root_for_config(&config),
    });

    let user_service = match account_settings {
        Some(settings) => GrpcUserService::new(state.clone()).with_account_settings(settings),
        None => GrpcUserService::new(state.clone()),
    };
    let user_svc = UserServiceServer::new(user_service);
    let node_svc = NodeManagerServiceServer::new(GrpcNodeManagerService::new(state.clone()));
    let artifact_svc = GeneralComputeArtifactServiceServer::new(
        GrpcGeneralComputeArtifactService::new(state.clone()),
    );
    let job_svc = hivemind_proto::job_service_server::JobServiceServer::new(
        hivemind_node_manager::jobs::GrpcJobService::new(state.clone()),
    );
    let output_svc = hivemind_proto::output_storage_service_server::OutputStorageServiceServer::new(
        hivemind_node_manager::grpc::GrpcOutputStorageService::new(state.clone()),
    );
    let master_svc = MasterNodeServiceServer::new(GrpcMasterNodeService::new(state));

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(user_svc)
            .add_service(node_svc)
            .add_service(artifact_svc)
            .add_service(master_svc)
            .add_service(job_svc)
            .add_service(output_svc)
            .serve_with_shutdown(addr, async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    for _ in 0..30 {
        if let Ok(client) = GrpcClient::connect(&endpoint).await {
            return Some(NodepoolTestFixture {
                client: Some(client),
                db,
                endpoint,
                shutdown: shutdown_tx,
                server,
                schema: fixture,
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    None
}

fn reserve_loopback_addr() -> Option<SocketAddr> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
    let addr = listener.local_addr().ok()?;
    drop(listener);
    Some(addr)
}

/// Run a single router test with no VPN bootstrap and no inherited auth key.
/// A child process avoids racing tests that also consult environment variables.
pub(crate) fn isolated_local_mode(test_name: &str) -> bool {
    const CHILD: &str = "HIVEMIND_DRY_RUN_AUTH_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD, "1")
        .env("HIVEMIND_DISABLE_WEBSITE_VPN", "1")
        .env_remove("MASTER_VPN_AUTHKEY")
        .env_remove("MASTER_VPN_AUTH_KEY")
        .env_remove("TS_AUTHKEY")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    true
}

async fn dry_run_request(app: axum::Router, token: &str) -> (StatusCode, serde_json::Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks/dry-run")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::from(
                    serde_json::json!({ "task_source": "42;", "torrent": "{}" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap();
    (status, body)
}

fn assert_dry_run_not_executed(value: &serde_json::Value) {
    assert_eq!(value["success"], false);
    assert_eq!(value["output"], "");
    assert_eq!(value["output_bytes"], 0);
    assert!(value["usage_units"].is_null());
    assert!(value["quote"].is_null());
    assert!(value["error"].is_null());
}

#[tokio::test]
async fn dry_run_authorization_uses_live_nodepool_sessions() {
    if isolated_local_mode("integration_tests::dry_run_authorization_uses_live_nodepool_sessions") {
        return;
    }
    let mut fixture = nodepool_test_fixture()
        .await
        .expect("isolated test database required for dry-run authentication");
    let mut client = fixture.take_client().unwrap();
    let password = "dry-run-integration-password";
    for username in ["dry-run-alice", "dry-run-bob"] {
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, 0)")
            .bind(username)
            .bind(bcrypt::hash(password, 4).unwrap())
            .execute(&fixture.db.pool)
            .await
            .unwrap();
    }
    let alice = client.login("dry-run-alice", password).await.unwrap();
    let bob = client.login("dry-run-bob", password).await.unwrap();
    assert!(alice.success && bob.success);
    let api = client
        .create_api_token(&alice.token, "dry-run", 1)
        .await
        .unwrap();
    assert!(api.success);
    let mut config = fixture.api_config();
    let nodepool_secret = config.auth.jwt_secret.clone();
    // The Master deliberately does not know Nodepool's signing secret.
    config.auth.jwt_secret = "master-is-not-the-token-authority".into();
    let master_secret = config.auth.jwt_secret.clone();
    let app = crate::routes::create_router(crate::handlers::AppState {
        file_host: None,
        grpc_client: client.clone(),
        config,
        task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
            crate::handlers::TaskSubmitRateLimiter::new(),
        )),
    });

    // Authenticated dry runs work at zero balance, without reserving funds.
    for token in [&alice.token, &bob.token, &api.api_token] {
        let (status, value) = dry_run_request(app.clone(), token).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["success"], true);
        assert_eq!(value["output"], "42");
        assert!(value["usage_units"].as_u64().unwrap() > 0);
        assert!(value["quote"].is_object());
    }

    let payload = jsonwebtoken::dangerous::insecure_decode::<serde_json::Value>(&alice.token)
        .unwrap()
        .claims;
    let forged = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &payload,
        &jsonwebtoken::EncodingKey::from_secret(master_secret.as_bytes()),
    )
    .unwrap();
    let mut crossed_payload = payload;
    let bob_payload = jsonwebtoken::dangerous::insecure_decode::<serde_json::Value>(&bob.token)
        .unwrap()
        .claims;
    crossed_payload["sub"] = bob_payload["sub"].clone();
    crossed_payload["user_id"] = bob_payload["user_id"].clone();
    // Even an authority-signed JWT must not pair Bob's identity with Alice's session.
    let crossed = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &crossed_payload,
        &jsonwebtoken::EncodingKey::from_secret(nodepool_secret.as_bytes()),
    )
    .unwrap();
    for (case, token) in [
        ("unknown API token", "hmk_forged_not_a_real_token"),
        ("Master-signed JWT", forged.as_str()),
        ("cross-account session", crossed.as_str()),
    ] {
        let (status, value) = dry_run_request(app.clone(), token).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{case}: {value}");
        assert_dry_run_not_executed(&value);
        assert!(!value.to_string().contains(token));
    }

    // Revocation is checked again on the same router, not cached after success.
    assert!(
        client
            .revoke_api_token(&alice.token, &api.token_id)
            .await
            .unwrap()
            .success
    );
    let (status, value) = dry_run_request(app.clone(), &api.api_token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_dry_run_not_executed(&value);
    sqlx::query("UPDATE account_sessions SET revoked_at = NOW() WHERE username = $1")
        .bind("dry-run-alice")
        .execute(&fixture.db.pool)
        .await
        .unwrap();
    let (status, value) = dry_run_request(app.clone(), &alice.token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_dry_run_not_executed(&value);

    let bob_api = client
        .create_api_token(&bob.token, "inactive-owner", 1)
        .await
        .unwrap();
    assert!(bob_api.success);
    sqlx::query("UPDATE users SET is_active = false WHERE username = $1")
        .bind("dry-run-bob")
        .execute(&fixture.db.pool)
        .await
        .unwrap();
    for token in [&bob.token, &bob_api.api_token] {
        let (status, value) = dry_run_request(app.clone(), token).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_dry_run_not_executed(&value);
    }
    // A dry run must not reserve or spend funds on the caller's account.
    let balances: Vec<i64> = sqlx::query_scalar(
        "SELECT balance FROM users WHERE username = ANY($1::text[]) ORDER BY username",
    )
    .bind(&["dry-run-alice".to_string(), "dry-run-bob".to_string()])
    .fetch_all(&fixture.db.pool)
    .await
    .unwrap();
    assert_eq!(balances, vec![0, 0]);
    let task_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks")
        .fetch_one(&fixture.db.pool)
        .await
        .unwrap();
    assert_eq!(task_count, 0);

    // A previously authorized caller cannot reuse that decision during an outage.
    sqlx::query("UPDATE users SET is_active = true WHERE username = $1")
        .bind("dry-run-bob")
        .execute(&fixture.db.pool)
        .await
        .unwrap();
    assert_eq!(
        dry_run_request(app.clone(), &bob.token).await.0,
        StatusCode::OK
    );
    fixture.cleanup().await;
    let (status, value) = dry_run_request(app, &bob.token).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_dry_run_not_executed(&value);
}

#[tokio::test]
async fn task_list_http_filter_reaches_old_owned_tasks_and_rejects_invalid_ids() {
    let mut fixture = nodepool_test_fixture()
        .await
        .expect("isolated test database required");
    let mut client = fixture.take_client().unwrap();
    let username = "http-task-owner";
    let password = "integration-pass-example";
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, 0)")
        .bind(username)
        .bind(bcrypt::hash(password, 4).unwrap())
        .execute(&fixture.db.pool)
        .await
        .unwrap();
    let login = client.login(username, password).await.unwrap();
    assert!(login.success);
    let token = login.token;
    sqlx::query(
        "INSERT INTO tasks (task_id, owner, status, output, billed_amount, created_at)
         VALUES ('old-task', $1, 'COMPLETED', '42', 7, NOW() - INTERVAL '1 day'),
                ('other-task', 'another-owner', 'COMPLETED', 'private', 9, NOW())",
    )
    .bind(username)
    .execute(&fixture.db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tasks (task_id, owner)
         SELECT 'new-task-' || n, $1 FROM generate_series(1, 101) AS n",
    )
    .bind(username)
    .execute(&fixture.db.pool)
    .await
    .unwrap();

    let app = crate::routes::create_router(crate::handlers::AppState {
        file_host: None,
        grpc_client: client,
        config: fixture.api_config(),
        task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
            crate::handlers::TaskSubmitRateLimiter::new(),
        )),
    });
    for (uri, expected_count) in [
        ("/api/tasks", 100),
        (
            "/api/tasks?task_ids=old-task%2Cother-task%2Cmissing-task",
            1,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["success"], true);
        let tasks = value["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), expected_count);
        assert!(tasks.iter().all(|task| task["owner"] == username));
        if expected_count == 1 {
            assert_eq!(tasks[0]["task_id"], "old-task");
            assert_eq!(tasks[0]["output"], "42");
            assert_eq!(tasks[0]["billed_amount"], 7);
        } else {
            assert!(!tasks.iter().any(|task| task["task_id"] == "old-task"));
        }
    }
    for ids in [
        "".to_owned(),
        "..%2Fsecret".to_owned(),
        vec!["old-task"; 101].join(","),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/tasks?task_ids={ids}"))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    fixture.cleanup().await;
}

#[tokio::test]
async fn grpc_client_talks_to_nodepool_test_fixture_for_provider_flow() {
    let mut fixture = match nodepool_test_fixture().await {
        Some(fixture) => fixture,
        None => return,
    };
    let mut client = match fixture.take_client() {
        Some(client) => client,
        None => return,
    };
    let db = fixture.db.clone();
    let _endpoint = fixture.endpoint.clone();

    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        schema.starts_with("hm_test_"),
        "expected isolated test schema, got {schema}"
    );

    let unique = uuid::Uuid::new_v4().to_string();
    let username = format!("it-user-{unique}");
    let password = "integration-pass-example";

    let hash = bcrypt::hash(password, 12).unwrap();
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, $3)")
        .bind(&username)
        .bind(&hash)
        .bind(1000i64)
        .execute(&db.pool)
        .await
        .unwrap();

    let login = client.login(&username, password).await.unwrap();
    assert!(login.success);
    let token = login.token;

    let quote = client
        .quote_task(&token, 200, 0, 4, 0, 10, 2)
        .await
        .unwrap();
    assert!(quote.success);
    assert!(quote.quoted_cpt > 0);
    assert_eq!(quote.currency, "CPT");

    let registered = client
        .register_worker_node(
            &username,
            &username,
            "127.0.0.1:50053",
            ResourceSpec {
                cpu_cores: 4,
                memory_mb: 16 * 1024,
                gpu_count: 0,
                gpu_name: String::new(),
                vram_mb: 0,
                cpu_score: 400,
                gpu_score: 0,
                storage_total_gb: 500,
                storage_available_gb: 250,
                score_suite: None,
            },
            "local",
            &token,
        )
        .await
        .unwrap();
    assert!(registered.success);

    let workers = client.list_workers(true, &token).await.unwrap();
    assert!(workers
        .workers
        .iter()
        .any(|worker| worker.worker_id == username));

    let updated = client
        .update_provider_worker_settings(&token, &username, true, 2, 8, 0, 100, 25)
        .await
        .unwrap();
    assert!(updated.success);
    let settings = updated.settings.unwrap();
    assert_eq!(settings.cpu_cores_limit, 2);
    assert_eq!(settings.memory_gb_limit, 8);
    assert_eq!(settings.min_cpt_per_hour, 25);

    let fetched = client
        .get_provider_worker_settings(&token, &username)
        .await
        .unwrap();
    assert!(fetched.success);
    assert_eq!(fetched.settings.unwrap().storage_gb_limit, 100);

    let earnings = client.get_provider_earnings(&token, 5).await.unwrap();
    assert!(earnings.success);
    assert_eq!(earnings.currency, "CPT");

    let removed = client.remove_worker(&username, &token).await.unwrap();
    assert!(removed.success);

    sqlx::query("DELETE FROM worker_reputation WHERE worker_id = $1")
        .bind(&username)
        .execute(&db.pool)
        .await
        .ok();
    fixture.cleanup().await;
}

#[tokio::test]
async fn master_http_artifact_chunk_proxy_persists_a_manifest_bound_source() {
    let mut fixture = match nodepool_test_fixture().await {
        Some(fixture) => fixture,
        None => return,
    };
    let mut client = match fixture.take_client() {
        Some(client) => client,
        None => return,
    };
    let db = fixture.db.clone();
    let unique = uuid::Uuid::new_v4().to_string();
    let username = format!("it-artifact-user-{unique}");
    let password = "integration-pass-example";

    let hash = bcrypt::hash(password, 12).unwrap();
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, $3)")
        .bind(&username)
        .bind(&hash)
        .bind(1000i64)
        .execute(&db.pool)
        .await
        .unwrap();
    let login = client.login(&username, password).await.unwrap();
    assert!(login.success);
    let token = login.token;

    let bytes = b"source";
    let digest = general_compute_runtime::sha256_digest(bytes);
    let mut manifest = general_compute_runtime::GeneralComputeRequest {
        execution_id: format!("execution-{unique}"),
        attempt_id: format!("attempt-{unique}"),
        idempotency_key: format!("idempotency-{unique}"),
        request_digest: String::new(),
        runtime_version: general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION.into(),
        guest_image_digest:
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        backend_id: "python-cpython-312".into(),
        entrypoint: "main".into(),
        source_artifact: general_compute_runtime::ArtifactManifest {
            artifact_id: "source".into(),
            role: general_compute_runtime::ArtifactRole::Source,
            size_bytes: bytes.len() as u64,
            mime_type: "text/plain".into(),
            sha256: digest.clone(),
            chunks: vec![general_compute_runtime::ArtifactChunk {
                offset: 0,
                size_bytes: bytes.len() as u64,
                sha256: digest.clone(),
            }],
            inline_bytes: None,
        },
        input_artifacts: vec![],
        execution_policy: general_compute_runtime::ExecutionPolicy::default(),
        determinism: general_compute_runtime::DeterminismPolicy::default(),
        billing_version: "billing-v1".into(),
        cost_model_version: "cost-v1".into(),
    };
    manifest.request_digest = manifest.canonical_request_digest();
    let manifest_json = serde_json::to_vec(&manifest).unwrap();
    let task_id = format!("it-artifact-task-{unique}");
    let created = client
        .upload_task(
            &task_id,
            "",
            ResourceSpec::default(),
            "local",
            1,
            &token,
            1,
            general_compute_runtime::GENERAL_COMPUTE_RUNTIME_VERSION,
            "",
            &manifest_json,
            "",
            "",
            &[],
            0,
            0,
            0,
            false,
            (Vec::new(), Vec::new(), 0),
        )
        .await
        .unwrap();
    assert!(created.success, "{}", created.status_message);

    let config = fixture.api_config();
    let state = crate::handlers::AppState {
        file_host: None,
        grpc_client: client,
        config,
        task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
            crate::handlers::TaskSubmitRateLimiter::new(),
        )),
    };
    let app = crate::routes::create_router(state);
    let body = serde_json::json!({
        "artifact_id": "source",
        "offset": 0,
        "size_bytes": bytes.len(),
        "sha256": digest,
        "bytes": bytes,
    });
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/tasks/{task_id}/general-compute/artifacts/chunk"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let persisted: (i64, String, Vec<u8>) = sqlx::query_as(
        "SELECT size_bytes, sha256, content
         FROM general_compute_artifact_chunks
         WHERE task_id = $1 AND artifact_id = 'source' AND offset_bytes = 0",
    )
    .bind(&task_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(persisted.0, bytes.len() as i64);
    assert_eq!(persisted.1, general_compute_runtime::sha256_digest(bytes));
    assert_eq!(persisted.2, bytes);

    sqlx::query("DELETE FROM users WHERE username = $1")
        .bind(&username)
        .execute(&db.pool)
        .await
        .ok();
    fixture.cleanup().await;
}

#[tokio::test]
async fn master_http_managed_gpu_submission_persists_manifest_without_legacy_torrent() {
    let mut fixture = match nodepool_test_fixture().await {
        Some(fixture) => fixture,
        None => return,
    };
    let mut client = match fixture.take_client() {
        Some(client) => client,
        None => return,
    };
    let db = fixture.db.clone();
    let unique = uuid::Uuid::new_v4().to_string();
    let username = format!("it-managed-gpu-user-{unique}");
    let password = "integration-pass-example";
    let task_id = format!("it-managed-gpu-task-{unique}");

    let hash = bcrypt::hash(password, 12).unwrap();
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, $3)")
        .bind(&username)
        .bind(&hash)
        .bind(1_000i64)
        .execute(&db.pool)
        .await
        .unwrap();
    let login = client.login(&username, password).await.unwrap();
    assert!(login.success);
    let token = login.token;

    let manifest = managed_gpu_request_for_http_test(&unique);
    let manifest_value = serde_json::to_value(&manifest).unwrap();
    let response = {
        let config = fixture.api_config();
        let state = crate::handlers::AppState {
            file_host: None,
            grpc_client: client,
            config,
            task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
                crate::handlers::TaskSubmitRateLimiter::new(),
            )),
        };
        let app = crate::routes::create_router(state);
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "task_id": task_id,
                        "runtime": general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION,
                        "managed_gpu_manifest_json": manifest_value,
                        "host_count": 1,
                        "max_cpt": manifest.reservation_cpt,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
    };
    assert_eq!(response.status(), StatusCode::CREATED);

    type PersistedManagedGpuTask = (
        Option<String>,
        Option<Vec<u8>>,
        Option<String>,
        Option<String>,
        Option<Vec<u8>>,
        Option<String>,
        i64,
    );
    let (
        runtime,
        persisted_manifest,
        torrent_source,
        task_source,
        general_manifest,
        result_torrent,
        max_cpt,
    ): PersistedManagedGpuTask = sqlx::query_as(
        "SELECT runtime, managed_gpu_manifest_json, torrent_source, task_source,
                    general_compute_manifest_json, result_torrent, max_cpt
             FROM tasks WHERE task_id = $1",
    )
    .bind(&task_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    assert_eq!(
        runtime.as_deref(),
        Some(general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            persisted_manifest
                .as_deref()
                .expect("managed GPU manifest must be persisted"),
        )
        .unwrap(),
        serde_json::to_value(&manifest).unwrap()
    );
    assert!(torrent_source.is_none());
    assert!(task_source.is_none());
    assert!(general_manifest.is_none());
    assert!(result_torrent.is_none());
    assert_eq!(max_cpt, manifest.reservation_cpt as i64);

    sqlx::query("DELETE FROM tasks WHERE task_id = $1")
        .bind(&task_id)
        .execute(&db.pool)
        .await
        .ok();
    sqlx::query("DELETE FROM users WHERE username = $1")
        .bind(&username)
        .execute(&db.pool)
        .await
        .ok();
    fixture.cleanup().await;
}

#[tokio::test]
async fn master_http_managed_gpu_result_returns_typed_json_without_legacy_torrent() {
    let mut fixture = match nodepool_test_fixture().await {
        Some(fixture) => fixture,
        None => return,
    };
    let mut client = match fixture.take_client() {
        Some(client) => client,
        None => return,
    };
    let db = fixture.db.clone();
    let unique = uuid::Uuid::new_v4().to_string();
    let username = format!("it-managed-gpu-result-user-{unique}");
    let password = "integration-pass-example";
    let task_id = format!("it-managed-gpu-result-task-{unique}");
    let worker_id = format!("it-managed-gpu-result-worker-{unique}");

    let hash = bcrypt::hash(password, 12).unwrap();
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, $3)")
        .bind(&username)
        .bind(&hash)
        .bind(1_000i64)
        .execute(&db.pool)
        .await
        .unwrap();
    let login = client.login(&username, password).await.unwrap();
    assert!(login.success);
    let token = login.token;

    let manifest = managed_gpu_request_for_http_test(&unique);
    let manifest_json = serde_json::to_vec(&manifest).unwrap();
    let submitted = client
        .upload_task(
            &task_id,
            "",
            ResourceSpec::default(),
            "local",
            1,
            &token,
            manifest.reservation_cpt as i64,
            general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION,
            "",
            &[],
            "",
            "",
            &manifest_json,
            0,
            0,
            0,
            false,
            (Vec::new(), Vec::new(), 0),
        )
        .await
        .unwrap();
    assert!(submitted.success, "{}", submitted.status_message);

    let capability = managed_gpu_capability_for_http_test(&manifest);
    let registration = managed_gpu_registration_for_http_test(&manifest, &capability);
    let result = managed_gpu_result_for_http_test(&manifest, &capability);
    sqlx::query(
        "UPDATE tasks
         SET worker_id = $1,
             status = 'COMPLETED',
             billing_settled = true,
             billed_amount = $2,
             result_torrent = NULL
         WHERE task_id = $3",
    )
    .bind(&worker_id)
    .bind(manifest.reservation_cpt as i64)
    .bind(&task_id)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO managed_gpu_attempt_bindings
            (task_id, attempt_generation, worker_id,
             capability_snapshot_json, selected_gpu_json)
         VALUES ($1, 1, $2, $3, $4)",
    )
    .bind(&task_id)
    .bind(&worker_id)
    .bind(serde_json::to_vec(&registration).unwrap())
    .bind(serde_json::to_vec(&capability).unwrap())
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO managed_gpu_results
            (task_id, attempt_id, attempt_generation, worker_id, result_json)
         VALUES ($1, $2, 1, $3, $4)",
    )
    .bind(&task_id)
    .bind(&manifest.attempt_id)
    .bind(&worker_id)
    .bind(serde_json::to_vec(&result).unwrap())
    .execute(&db.pool)
    .await
    .unwrap();

    let config = fixture.api_config();
    let state = crate::handlers::AppState {
        file_host: None,
        grpc_client: client,
        config,
        task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
            crate::handlers::TaskSubmitRateLimiter::new(),
        )),
    };
    let app = crate::routes::create_router(state);
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/tasks/{task_id}/result"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(
        response.into_body(),
        hivemind_proto::MANAGED_GPU_RESULT_MAX_BYTES + 1024,
    )
    .await
    .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["success"], true);
    assert_eq!(value["task_id"], task_id);
    assert_eq!(value["result_torrent"], "");
    assert_eq!(value["status_message"], "OK");
    assert_eq!(
        value["managed_gpu_result"]["runtime_version"],
        general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION
    );
    assert_eq!(value["managed_gpu_result"]["status"], "completed");
    assert_eq!(value["managed_gpu_result"]["output"], "[[4,6]]");
    assert!(value["managed_gpu_result"].is_object());

    sqlx::query("DELETE FROM tasks WHERE task_id = $1")
        .bind(&task_id)
        .execute(&db.pool)
        .await
        .ok();
    sqlx::query("DELETE FROM users WHERE username = $1")
        .bind(&username)
        .execute(&db.pool)
        .await
        .ok();
    fixture.cleanup().await;
}

fn managed_gpu_capability_for_http_test(
    request: &general_compute_runtime::managed_gpu::ManagedGpuRequest,
) -> general_compute_runtime::managed_gpu::ManagedGpuCapability {
    general_compute_runtime::managed_gpu::ManagedGpuCapability::new(
        "cuda-test-0",
        request.gpu_requirement.compute_capability.clone(),
        request.gpu_requirement.runtime_version.clone(),
        request.gpu_requirement.driver_abi.clone(),
        16 * 1024 * 1024 * 1024,
        32,
        request.guest_image_digest.clone(),
        0,
        "GPU-0123456789abcdef",
    )
    .unwrap()
}

fn managed_gpu_registration_for_http_test(
    request: &general_compute_runtime::managed_gpu::ManagedGpuRequest,
    capability: &general_compute_runtime::managed_gpu::ManagedGpuCapability,
) -> general_compute_runtime::TrustedWorkerCapabilityRegistration {
    general_compute_runtime::TrustedWorkerCapabilityRegistration {
        worker: general_compute_runtime::WorkerCapabilities {
            guest_image_digests: vec![request.guest_image_digest.clone()],
            capabilities: vec!["cuda".into()],
            max_threads: 4,
            gpu_available: true,
        },
        gpu_capabilities: vec![],
        managed_gpu_backends: vec![
            general_compute_runtime::managed_gpu::ManagedGpuBackendRegistration {
                backend_id: request.backend_id.clone(),
                runtime_version: general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION
                    .into(),
                semantics_manifest_sha256:
                    general_compute_runtime::managed_gpu::MANAGED_GPU_SEMANTICS_MANIFEST_SHA256
                        .into(),
                operation_registry_version:
                    general_compute_runtime::managed_gpu::MANAGED_GPU_OPERATION_REGISTRY_VERSION
                        .into(),
                guest_image_digest: request.guest_image_digest.clone(),
                billing_version: general_compute_runtime::managed_gpu::MANAGED_GPU_BILLING_VERSION
                    .into(),
                cost_model_version:
                    general_compute_runtime::managed_gpu::MANAGED_GPU_COST_MODEL_VERSION.into(),
                reservation_cpt: request.reservation_cpt,
                max_source_bytes: 256 * 1024,
                max_input_bytes: 16 * 1024 * 1024,
                max_output_bytes: 16 * 1024 * 1024,
                max_operations: 1_000_000,
                max_gpu_time_ms: 120_000,
                capabilities: vec![capability.clone()],
            },
        ],
        backends: vec![],
    }
}

fn managed_gpu_result_for_http_test(
    request: &general_compute_runtime::managed_gpu::ManagedGpuRequest,
    capability: &general_compute_runtime::managed_gpu::ManagedGpuCapability,
) -> general_compute_runtime::managed_gpu::ManagedGpuResult {
    let output = "[[4,6]]";
    general_compute_runtime::managed_gpu::ManagedGpuResult {
        protocol_version: general_compute_runtime::managed_gpu::MANAGED_GPU_RESULT_PROTOCOL_VERSION
            .into(),
        execution_id: request.execution_id.clone(),
        attempt_id: request.attempt_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        request_digest: request.request_digest.clone(),
        runtime_version: request.runtime_version.clone(),
        semantics_manifest_sha256: request.semantics_manifest_sha256.clone(),
        operation_registry_version: request.operation_registry_version.clone(),
        backend_id: request.backend_id.clone(),
        guest_image_digest: request.guest_image_digest.clone(),
        source_sha256: request.source_sha256(),
        input_sha256: request.input_sha256(),
        reservation_cpt: request.reservation_cpt,
        status: general_compute_runtime::managed_gpu::ManagedGpuStatus::Completed,
        exit_code: Some(0),
        error_code: None,
        output: output.into(),
        output_sha256: general_compute_runtime::sha256_digest(output.as_bytes()),
        selected_gpu: capability.clone(),
        usage: general_compute_runtime::managed_gpu::ManagedGpuUsage {
            source_bytes: request.source.len() as u64,
            input_bytes: request.input_json.len() as u64,
            output_bytes: output.len() as u64,
            executed_operations: 1,
            operation_cost_units: 10,
            wall_time_ms: 1,
            gpu_time_ms: 1,
            gpu_memory_bytes: 1024,
        },
        evidence: general_compute_runtime::managed_gpu::ManagedGpuEvidence::default(),
    }
}

fn managed_gpu_request_for_http_test(
    unique: &str,
) -> general_compute_runtime::managed_gpu::ManagedGpuRequest {
    let image_digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let requirement = general_compute_runtime::managed_gpu::ManagedGpuRequirement::new(
        "8.9",
        "12.4",
        "550",
        8 * 1024 * 1024 * 1024,
        1,
        image_digest,
    )
    .unwrap();
    let mut request = general_compute_runtime::managed_gpu::ManagedGpuRequest {
        protocol_version:
            general_compute_runtime::managed_gpu::MANAGED_GPU_REQUEST_PROTOCOL_VERSION.into(),
        execution_id: format!("gpu-execution-{unique}"),
        attempt_id: format!("gpu-attempt-{unique}"),
        idempotency_key: format!("gpu-idempotency-{unique}"),
        request_digest: String::new(),
        runtime_version: general_compute_runtime::managed_gpu::MANAGED_GPU_RUNTIME_VERSION.into(),
        semantics_manifest_sha256:
            general_compute_runtime::managed_gpu::MANAGED_GPU_SEMANTICS_MANIFEST_SHA256.into(),
        operation_registry_version:
            general_compute_runtime::managed_gpu::MANAGED_GPU_OPERATION_REGISTRY_VERSION.into(),
        backend_id: "managed-cuda-test".into(),
        guest_image_digest: image_digest.into(),
        source: "gpu_add_f32([1.0], [2.0])".into(),
        input_json: "{}".into(),
        gpu_requirement: requirement,
        limits: general_compute_runtime::managed_gpu::ManagedGpuLimits::default(),
        reservation_cpt: 1_000,
        billing_version: general_compute_runtime::managed_gpu::MANAGED_GPU_BILLING_VERSION.into(),
        cost_model_version: general_compute_runtime::managed_gpu::MANAGED_GPU_COST_MODEL_VERSION
            .into(),
        settlement_basis: general_compute_runtime::managed_gpu::MANAGED_GPU_SETTLEMENT_BASIS.into(),
    };
    request.request_digest = request.canonical_request_digest();
    request
}

#[tokio::test]
async fn worker_path_routes_reject_unsafe_worker_ids_before_grpc() {
    let mut fixture = match nodepool_test_fixture().await {
        Some(fixture) => fixture,
        None => return,
    };
    let mut client = match fixture.take_client() {
        Some(client) => client,
        None => return,
    };
    let db = fixture.db.clone();

    let unique = uuid::Uuid::new_v4().to_string();
    let username = format!("it-worker-path-user-{unique}");
    let password = "integration-pass-example";

    let hash = bcrypt::hash(password, 12).unwrap();
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, $3)")
        .bind(&username)
        .bind(&hash)
        .bind(1000i64)
        .execute(&db.pool)
        .await
        .unwrap();

    let login = client.login(&username, password).await.unwrap();
    assert!(login.success);
    let token = login.token;

    let config = fixture.api_config();
    let state = crate::handlers::AppState {
        file_host: None,
        grpc_client: client,
        config,
        task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
            crate::handlers::TaskSubmitRateLimiter::new(),
        )),
    };
    let app = crate::routes::create_router(state);

    let unsafe_worker_id = "worker..path";
    let cases = [
        (
            "GET",
            format!("/api/provider/workers/{unsafe_worker_id}/settings"),
            None,
        ),
        (
            "PUT",
            format!("/api/provider/workers/{unsafe_worker_id}/settings"),
            Some(
                r#"{"enabled":true,"cpu_cores_limit":1,"memory_gb_limit":1,"gpu_memory_gb_limit":0,"storage_gb_limit":1,"min_cpt_per_hour":1}"#,
            ),
        ),
        (
            "GET",
            format!("/api/provider/workers/{unsafe_worker_id}/trust"),
            None,
        ),
        (
            "PUT",
            format!("/api/admin/workers/{unsafe_worker_id}/trust-control"),
            Some(r#"{"banned":false,"score":0}"#),
        ),
    ];

    for (method, uri, body) in cases {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response = app
            .clone()
            .oneshot(builder.body(Body::from(body.unwrap_or_default())).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{method}");
    }

    sqlx::query("DELETE FROM users WHERE username = $1")
        .bind(&username)
        .execute(&db.pool)
        .await
        .ok();
    fixture.cleanup().await;
}

#[tokio::test]
async fn task_path_routes_reject_unsafe_task_ids_before_grpc() {
    let mut fixture = match nodepool_test_fixture().await {
        Some(fixture) => fixture,
        None => return,
    };
    let mut client = match fixture.take_client() {
        Some(client) => client,
        None => return,
    };
    let db = fixture.db.clone();

    let unique = uuid::Uuid::new_v4().to_string();
    let username = format!("it-task-path-user-{unique}");
    let password = "integration-pass-example";

    let hash = bcrypt::hash(password, 12).unwrap();
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, $3)")
        .bind(&username)
        .bind(&hash)
        .bind(1000i64)
        .execute(&db.pool)
        .await
        .unwrap();

    let login = client.login(&username, password).await.unwrap();
    assert!(login.success);
    let token = login.token;

    let config = fixture.api_config();
    let state = crate::handlers::AppState {
        file_host: None,
        grpc_client: client,
        config,
        task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
            crate::handlers::TaskSubmitRateLimiter::new(),
        )),
    };
    let app = crate::routes::create_router(state);

    let unsafe_task_id = "task..path";
    let cases = [
        ("GET", format!("/api/tasks/{unsafe_task_id}/log")),
        ("GET", format!("/api/tasks/{unsafe_task_id}/result")),
        (
            "GET",
            format!("/api/tasks/{unsafe_task_id}/artifact/download"),
        ),
        ("POST", format!("/api/tasks/{unsafe_task_id}/stop")),
    ];

    for (method, uri) in cases {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{method}");
    }

    sqlx::query("DELETE FROM users WHERE username = $1")
        .bind(&username)
        .execute(&db.pool)
        .await
        .ok();
    fixture.cleanup().await;
}

#[tokio::test]
async fn task_submission_routes_reject_invalid_resource_values_before_grpc() {
    let mut fixture = match nodepool_test_fixture().await {
        Some(fixture) => fixture,
        None => return,
    };
    let mut client = match fixture.take_client() {
        Some(client) => client,
        None => return,
    };
    let db = fixture.db.clone();

    let unique = uuid::Uuid::new_v4().to_string();
    let username = format!("it-task-resource-user-{unique}");
    let password = "integration-pass-example";

    let hash = bcrypt::hash(password, 12).unwrap();
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, $3)")
        .bind(&username)
        .bind(&hash)
        .bind(1000i64)
        .execute(&db.pool)
        .await
        .unwrap();

    let login = client.login(&username, password).await.unwrap();
    assert!(login.success);
    let token = login.token;

    let config = fixture.api_config();
    let state = crate::handlers::AppState {
        file_host: None,
        grpc_client: client,
        config,
        task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
            crate::handlers::TaskSubmitRateLimiter::new(),
        )),
    };
    let app = crate::routes::create_router(state);

    let quote_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks/quote")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"task_id":"bad-resources","memory_gb":-1,"host_count":1}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(quote_response.status(), StatusCode::BAD_REQUEST);

    let create_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tasks")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"task_id":"bad-resources-{unique}","torrent":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567","cpu_score":-10,"host_count":0,"max_cpt":1000}}"#,
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_response.status(), StatusCode::BAD_REQUEST);

    sqlx::query("DELETE FROM users WHERE username = $1")
        .bind(&username)
        .execute(&db.pool)
        .await
        .ok();
    fixture.cleanup().await;
}

/// Reads the verification token from the newest outbox message that contains the link.
fn verification_token_from_outbox(outbox: &std::path::Path) -> String {
    const MARKER: &str = "/#/verify-email/";
    let mut paths: Vec<_> = std::fs::read_dir(outbox)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    for path in paths.iter().rev() {
        let content = std::fs::read_to_string(path).unwrap();
        if let Some(index) = content.find(MARKER) {
            return content[index + MARKER.len()..]
                .chars()
                .take_while(|c| c.is_ascii_hexdigit())
                .collect();
        }
    }
    panic!("no outbox message contains the verification link");
}

/// One request to the Master router. Returns the status and the JSON body (null when empty).
async fn master_json(
    app: axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let body = match body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = app.oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

/// The path a new requester takes: register, verify the email from the mail outbox, log in,
/// quote and submit the first template, and run one dispatch pass with no Workers online.
/// The task list must then say why the task has not started. Each step's time is printed.
#[tokio::test]
async fn requester_first_run_from_registration_to_a_task_that_says_why_it_waits() {
    let started = Instant::now();
    let outbox = std::env::temp_dir().join(format!("hivemind-first-run-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&outbox).unwrap();
    let mut fixture = nodepool_test_fixture_with_account(Some(AccountSettings {
        site_url: "http://localhost:3000".into(),
        mail: MailTransport::File(outbox.clone()),
    }))
    .await
    .expect("isolated test database required");
    let pool = fixture.db.pool.clone();
    let mut client = fixture.take_client().unwrap();
    let username = format!(
        "first-run-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    let password = "first-run-password";
    let mut timings: Vec<(&str, Duration)> = Vec::new();

    // 1. Register. The account exists with an unverified email and no credit.
    let step = Instant::now();
    let registration = client
        .register_user(&username, password, &format!("{username}@example.com"))
        .await
        .unwrap();
    timings.push(("register", step.elapsed()));
    assert!(registration.success, "{}", registration.status_message);
    let balance_before: i64 = sqlx::query_scalar("SELECT balance FROM users WHERE username = $1")
        .bind(&username)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(balance_before, 0);

    // 2. Verify with the link the mail outbox received. Verifying pays the welcome credit.
    let step = Instant::now();
    let verified = client
        .verify_email(&verification_token_from_outbox(&outbox))
        .await
        .unwrap();
    timings.push(("verify email", step.elapsed()));
    assert!(verified.success, "{}", verified.status_message);
    assert_eq!(verified.welcome_grant_status, "granted");

    // 3. Log in and check the welcome credit.
    let step = Instant::now();
    let login = client.login(&username, password).await.unwrap();
    assert!(login.success, "{}", login.status_message);
    let balance = client.get_balance(&username, &login.token).await.unwrap();
    timings.push(("login and balance", step.elapsed()));
    assert_eq!(balance.balance, account::WELCOME_GRANT_CPT);
    let token = login.token;

    let app = crate::routes::create_router(crate::handlers::AppState {
        file_host: None,
        grpc_client: client,
        config: fixture.api_config(),
        task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
            crate::handlers::TaskSubmitRateLimiter::new(),
        )),
    });

    // 4. Quote the first template, then submit it with the quoted cap.
    let source = "let total = 0;\nfor value in get(input, \"values\") {\n  let total = total + value;\n}\ntotal;";
    let input = r#"{"values": [10, 20, 30]}"#;
    let step = Instant::now();
    let (status, quote) = master_json(
        app.clone(),
        "POST",
        "/api/tasks/dry-run",
        &token,
        Some(serde_json::json!({ "task_source": source, "torrent": input })),
    )
    .await;
    timings.push(("dry run", step.elapsed()));
    assert_eq!(status, StatusCode::OK, "{quote}");
    assert_eq!(quote["success"], true, "{quote}");
    assert_eq!(quote["output"], "60");
    let max_cpt = quote["quote"]["required_max_cpt"].as_i64().unwrap();

    let task_id = format!("first-run-task-{}", uuid::Uuid::new_v4().simple());
    let step = Instant::now();
    let (status, submitted) = master_json(
        app.clone(),
        "POST",
        "/api/tasks",
        &token,
        Some(serde_json::json!({
            "task_id": task_id,
            "runtime": "hcode",
            "task_source": source,
            "torrent": input,
            "memory_gb": 1,
            "cpu_score": 1,
            "storage_gb": 1,
            "max_cpt": max_cpt,
        })),
    )
    .await;
    timings.push(("submit", step.elapsed()));
    assert!(status.is_success(), "submit returned {status}: {submitted}");

    // 5. One dispatch pass with no Workers online.
    let step = Instant::now();
    let dispatcher = Dispatcher::new(DatabaseManager { pool: pool.clone() }, 30, 0)
        .with_managed_consensus_config(&ManagedConsensusConfig::default());
    let dispatched = dispatcher
        .dispatch_pending_from_registered_workers_and_execute()
        .await
        .unwrap();
    timings.push(("dispatch pass", step.elapsed()));
    assert_eq!(dispatched, 0);

    // 6. The task list must say why nothing has started.
    let (status, listing) = master_json(app, "GET", "/api/tasks", &token, None).await;
    assert_eq!(status, StatusCode::OK);
    let task = listing["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["task_id"] == task_id)
        .unwrap_or_else(|| panic!("the task list lacks {task_id}: {listing}"));
    assert_eq!(task["status"], "PENDING");
    assert_eq!(task["dispatch_status"], "QUEUED");
    assert_eq!(
        task["status_message"],
        "Waiting for 3 Workers from different owners; 0 available now."
    );

    for (step, took) in &timings {
        println!("first run: {step:<20} {:>9.1} ms", took.as_secs_f64() * 1e3);
    }
    println!(
        "first run: {:<20} {:>9.1} ms",
        "total",
        started.elapsed().as_secs_f64() * 1e3
    );
    fixture.cleanup().await;
    let _ = std::fs::remove_dir_all(&outbox);
}

/// Inserts a verified-enough account and returns an HTTP router and its session token.
async fn router_for_new_user(
    fixture: &mut NodepoolTestFixture,
    username: &str,
    balance: i64,
) -> (axum::Router, String) {
    let password = "integration-pass-example";
    sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, $2, $3)")
        .bind(username)
        .bind(bcrypt::hash(password, 4).unwrap())
        .bind(balance)
        .execute(&fixture.db.pool)
        .await
        .unwrap();
    let mut client = fixture.take_client().unwrap();
    let login = client.login(username, password).await.unwrap();
    assert!(login.success, "{}", login.status_message);
    let app = crate::routes::create_router(crate::handlers::AppState {
        file_host: None,
        grpc_client: client,
        config: fixture.api_config(),
        task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
            crate::handlers::TaskSubmitRateLimiter::new(),
        )),
    });
    (app, login.token)
}

/// API tokens: create, list, use as a credential, revoke, and refuse unauthenticated callers.
#[tokio::test]
async fn api_token_routes_cover_the_whole_lifecycle() {
    let mut fixture = nodepool_test_fixture()
        .await
        .expect("isolated test database required");
    let (app, token) = router_for_new_user(&mut fixture, "token-owner", 100).await;

    let (status, created) = master_json(
        app.clone(),
        "POST",
        "/api/tokens",
        &token,
        Some(serde_json::json!({ "name": "ci", "expires_in_days": 30 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["success"], true);
    let token_id = created["token_id"].as_str().unwrap().to_owned();
    let api_token = created["api_token"].as_str().unwrap().to_owned();
    assert!(!api_token.is_empty());

    let (status, listed) = master_json(app.clone(), "GET", "/api/tokens", &token, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let entry = listed["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["token_id"] == token_id.as_str())
        .unwrap_or_else(|| panic!("the new token is not listed: {listed}"));
    assert_eq!(entry["name"], "ci");
    // The list never carries the secret itself.
    assert!(!listed.to_string().contains(&api_token));

    // The new credential works wherever a session token does.
    let (status, balance) = master_json(app.clone(), "GET", "/api/balance", &api_token, None).await;
    assert_eq!(status, StatusCode::OK, "{balance}");
    assert_eq!(balance["balance"], 100);

    let (status, revoked) = master_json(
        app.clone(),
        "DELETE",
        &format!("/api/tokens/{token_id}"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    let (status, again) = master_json(
        app.clone(),
        "DELETE",
        &format!("/api/tokens/{token_id}"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{again}");
    let (status, _) = master_json(app.clone(), "GET", "/api/balance", &api_token, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for (method, uri) in [
        ("GET", "/api/tokens"),
        ("POST", "/api/tokens"),
        ("GET", "/api/balance"),
    ] {
        let (status, _) = master_json(app.clone(), method, uri, "not-a-token", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
    fixture.cleanup().await;
}

/// Workers and jobs for an account with nothing yet: empty lists, and unknown ids are refused.
#[tokio::test]
async fn worker_and_job_routes_answer_for_an_account_with_no_activity() {
    let mut fixture = nodepool_test_fixture()
        .await
        .expect("isolated test database required");
    let (app, token) = router_for_new_user(&mut fixture, "idle-owner", 0).await;

    let (status, workers) = master_json(app.clone(), "GET", "/api/workers", &token, None).await;
    assert_eq!(status, StatusCode::OK, "{workers}");
    assert!(
        workers["workers"].as_array().is_none_or(Vec::is_empty),
        "{workers}"
    );

    let (status, jobs) = master_json(app.clone(), "GET", "/api/jobs", &token, None).await;
    assert_eq!(status, StatusCode::OK, "{jobs}");
    assert!(jobs["jobs"].as_array().is_none_or(Vec::is_empty), "{jobs}");

    for (method, uri) in [
        ("GET", "/api/jobs/no-such-job"),
        ("GET", "/api/jobs/no-such-job/items"),
        ("POST", "/api/jobs/no-such-job/cancel"),
    ] {
        let (status, body) = master_json(app.clone(), method, uri, &token, None).await;
        // Cancel reports a malformed id as a conflict; the reads use 404 or 400.
        assert!(
            matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST | StatusCode::CONFLICT
            ),
            "{method} {uri} answered {status}: {body}"
        );
        assert_eq!(body["success"], false, "{method} {uri}: {body}");
    }

    // A well-formed id nobody owns is refused the same way and never reaches a server error.
    let unknown = uuid::Uuid::new_v4();
    for (method, uri) in [
        ("GET", format!("/api/jobs/{unknown}")),
        ("GET", format!("/api/jobs/{unknown}/items")),
        ("POST", format!("/api/jobs/{unknown}/cancel")),
    ] {
        let (status, body) = master_json(app.clone(), method, &uri, &token, None).await;
        assert!(
            status.is_client_error(),
            "{method} {uri} answered {status}: {body}"
        );
        assert_eq!(body["success"], false, "{method} {uri}: {body}");
    }

    for (method, uri) in [
        ("GET", "/api/workers"),
        ("GET", "/api/jobs"),
        ("POST", "/api/jobs/x/cancel"),
    ] {
        let (status, _) = master_json(app.clone(), method, uri, "not-a-token", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
    fixture.cleanup().await;
}

/// Only the owner can reach a stored output over HTTP, shard by shard.
#[tokio::test]
async fn output_route_serves_shards_to_the_owner_only() {
    use hivemind_task_scheduler::output_storage::{OutputStorage, PlacementRequest, ShardDigest};
    use sha2::{Digest, Sha256};

    let mut fixture = nodepool_test_fixture()
        .await
        .expect("isolated test database required");
    let pool = fixture.db.pool.clone();
    let (app, token) = router_for_new_user(&mut fixture, "output-owner", 1000).await;
    sqlx::query("INSERT INTO tasks (task_id, owner) VALUES ('sealed-task', 'output-owner')")
        .execute(&pool)
        .await
        .unwrap();
    for n in 0..5 {
        sqlx::query(
            "INSERT INTO worker_nodes (worker_id, username, ip, storage_available_gb, registered_at)
             VALUES ($1, 'provider', '127.0.0.1', 10, NOW() - INTERVAL '2 days')",
        )
        .bind(format!("keeper-{n}"))
        .execute(&pool)
        .await
        .unwrap();
    }
    let shard = vec![9u8; 40];
    let digest = format!("sha256:{:x}", Sha256::digest(&shard));
    let storage = OutputStorage::new(pool.clone(), 40);
    let object = storage
        .place(&PlacementRequest {
            task_id: "sealed-task".into(),
            name: "weights".into(),
            sealed_sha256: digest.clone(),
            sealed_size: 120,
            shards: (0..5)
                .map(|_| ShardDigest {
                    sha256: digest.clone(),
                    size_bytes: 40,
                })
                .collect(),
            retention_secs: 3600,
            holders: vec!["computer".into()],
        })
        .await
        .unwrap();
    assert!(storage
        .put_shard("computer", object.id, 2, &shard)
        .await
        .unwrap());

    let uri = "/api/tasks/sealed-task/outputs/weights";
    let (status, info) = master_json(app.clone(), "GET", uri, &token, None).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["available_shards"], serde_json::json!([2]));
    let (status, got) =
        master_json(app.clone(), "GET", &format!("{uri}?shard=2"), &token, None).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["data_hex"], hex::encode(&shard));
    let (status, _) =
        master_json(app.clone(), "GET", &format!("{uri}?shard=9"), &token, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = master_json(app.clone(), "GET", uri, "not-a-token", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = master_json(
        app.clone(),
        "GET",
        "/api/tasks/sealed-task/outputs/other",
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    fixture.cleanup().await;
}
