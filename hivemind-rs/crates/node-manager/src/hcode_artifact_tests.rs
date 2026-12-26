mod hcode_artifacts {
    use super::*;
    use general_compute_runtime::{
        hcode_artifacts::TensorInputEnvelope, sha256_digest, ArtifactChunk, ArtifactManifest,
        ArtifactRole,
    };
    use hivemind_auth::worker_execution::{WorkerExecutionIdentity, WorkerExecutionSigner};
    use hivemind_proto::{
        general_compute_artifact_service_client::GeneralComputeArtifactServiceClient,
        general_compute_artifact_service_server::GeneralComputeArtifactServiceServer,
        HcodeArtifactChunkDownload,
    };

    #[test]
    fn tensor_artifact_admission_rejects_malformed_envelopes() {
        for input in [
            "not-json",
            r#"{"$hcode_tensor_inputs":1,"input":null,"artifacts":[]}"#,
        ] {
            assert!(validate_task_input_contract("hcode", input, &[], &[]).is_err());
        }
        assert!(validate_task_input_contract("hcode", "[1,2]", &[], &[]).is_ok());
    }

    #[tokio::test]
    async fn tensor_artifact_rpc_requires_owner_upload_and_signed_live_replica_download() {
        let Some((master, seed_task, other_token, owner)) = test_service().await else {
            return;
        };
        let db = &master.state.scheduler.database().pool;
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(db)
        .await
        .unwrap();
        let bytes = b"immutable tensor bytes";
        let mut task = make_task(&format!("tensor-{seed_task}"), &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input;".into());
        task.torrent_source = Some(
            TensorInputEnvelope {
                protocol: 1,
                input: serde_json::json!([1, 2]),
                artifacts: vec![ArtifactManifest {
                    artifact_id: "model".into(),
                    role: ArtifactRole::Input,
                    size_bytes: bytes.len() as u64,
                    mime_type: "application/x-safetensors".into(),
                    sha256: sha256_digest(bytes),
                    inline_bytes: None,
                    chunks: vec![ArtifactChunk {
                        offset: 0,
                        size_bytes: bytes.len() as u64,
                        sha256: sha256_digest(bytes),
                    }],
                }],
            }
            .to_input_json()
            .unwrap(),
        );
        let task = master.state.scheduler.create_task(&task).await.unwrap();
        let service = GrpcGeneralComputeArtifactService::new(master.state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(GeneralComputeArtifactServiceServer::new(service))
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(listener),
                    async {
                        let _ = stopped.await;
                    },
                )
                .await
                .unwrap();
        });
        let mut client = GeneralComputeArtifactServiceClient::connect(endpoint)
            .await
            .unwrap();
        let owner_token = token_for(&master.state.auth, &owner);
        let upload = |token: String| GeneralComputeArtifactChunkUpload {
            token,
            task_id: task.task_id.clone(),
            artifact_id: "model".into(),
            offset: 0,
            size_bytes: bytes.len() as i64,
            sha256: sha256_digest(bytes),
            bytes: bytes.to_vec(),
        };
        assert_eq!(
            client
                .upload_chunk(upload(other_token))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        assert!(
            client
                .upload_chunk(upload(owner_token.clone()))
                .await
                .unwrap()
                .into_inner()
                .success
        );
        assert!(
            client
                .upload_chunk(upload(owner_token.clone()))
                .await
                .unwrap()
                .into_inner()
                .success
        );
        let mut conflicting = upload(owner_token.clone());
        conflicting.bytes[0] ^= 1;
        conflicting.sha256 = sha256_digest(&conflicting.bytes);
        assert_eq!(
            client.upload_chunk(conflicting).await.unwrap_err().code(),
            tonic::Code::InvalidArgument
        );

        let attempt: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO managed_consensus_attempts
             (task_id, execution_id, round_id, request_digest, replica_count, quorum, mode, state, deadline)
             VALUES ($1, 'tensor-exec', 'tensor-round', 'tensor-digest', 3, 2, 'enforce', 'running', NOW() + INTERVAL '60 seconds') RETURNING id"
        ).bind(&task.task_id).fetch_one(db).await.unwrap();
        sqlx::query(
            "INSERT INTO managed_consensus_replicas
             (task_id, attempt_id, replica_id, worker_id, worker_ip, provider_user, execution_id, worker_attempt_id, request_digest, state)
             VALUES ($1, $2, 'tensor-replica', 'tensor-worker', '127.0.0.1', 'provider', 'tensor-exec', 'tensor-attempt', 'tensor-digest', 'running')"
        ).bind(&task.task_id).bind(attempt).execute(db).await.unwrap();
        sqlx::query("UPDATE tasks SET status = 'RUNNING', managed_consensus_attempt_id = $2 WHERE task_id = $1")
            .bind(&task.task_id).bind(attempt).execute(db).await.unwrap();
        let signer =
            WorkerExecutionSigner::from_pem(&master.state.worker_execution_private_key_pem)
                .unwrap();
        let claims = Claims {
            sub: owner.clone(),
            user_id: owner.clone(),
            role: Some("worker-execution".into()),
            task_id: Some(task.task_id.clone()),
            worker_id: Some("tensor-worker".into()),
            iat: Utc::now().timestamp() as usize,
            exp: (Utc::now().timestamp() + 300) as usize,
        };
        let identity = WorkerExecutionIdentity {
            execution_id: "tensor-exec".into(),
            attempt_id: "tensor-attempt".into(),
            idempotency_key: format!("managed-consensus-v1:{}", task.id.simple()),
            request_digest: "tensor-digest".into(),
            transfer_generation: 1,
        };
        let sign = |claims: &Claims, identity: &WorkerExecutionIdentity| {
            signer
                .encode_consensus_claims(claims, identity, "tensor-round", "tensor-replica", 1)
                .unwrap()
        };
        let token = sign(&claims, &identity);
        let download = |token: String| HcodeArtifactChunkDownload {
            token,
            task_id: task.task_id.clone(),
            artifact_id: "model".into(),
            offset: 0,
        };
        assert_eq!(
            client
                .download_hcode_chunk(download(token.clone()))
                .await
                .unwrap()
                .into_inner()
                .bytes,
            bytes
        );
        for invalid in ["forged".to_string(), owner_token.clone()] {
            assert_eq!(
                client
                    .download_hcode_chunk(download(invalid))
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::Unauthenticated
            );
        }
        let mut wrong_task = download(token.clone());
        wrong_task.task_id = seed_task.clone();
        assert_eq!(
            client
                .download_hcode_chunk(wrong_task)
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        for change in 0..4 {
            let mut bad_claims = claims.clone();
            let mut bad_identity = identity.clone();
            match change {
                0 => bad_claims.sub = "other-owner".into(),
                1 => bad_claims.role = Some("user".into()),
                2 => bad_claims.worker_id = Some("other-worker".into()),
                _ => bad_identity.attempt_id = "old-attempt".into(),
            }
            assert_eq!(
                client
                    .download_hcode_chunk(download(sign(&bad_claims, &bad_identity)))
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::PermissionDenied
            );
        }
        let mut expired = claims.clone();
        expired.exp = (Utc::now().timestamp() - 120) as usize;
        assert_eq!(
            client
                .download_hcode_chunk(download(sign(&expired, &identity)))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
        sqlx::query("UPDATE managed_consensus_attempts SET state = 'stop_pending' WHERE id = $1")
            .bind(attempt)
            .execute(db)
            .await
            .unwrap();
        assert_eq!(
            client
                .download_hcode_chunk(download(token))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        sqlx::query("UPDATE tasks SET status = 'COMPLETED' WHERE task_id = $1")
            .bind(&task.task_id)
            .execute(db)
            .await
            .unwrap();
        assert_eq!(
            client
                .upload_chunk(upload(owner_token))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
        drop(client);
        stop.send(()).unwrap();
        server.await.unwrap();
        cleanup(&master.state.scheduler, &task.task_id, &owner).await;
    }

    #[tokio::test]
    async fn tensor_artifact_rpc_authorizes_metadata_only_for_a_signed_live_replica() {
        let Some((master, seed_task, _other_token, owner)) = test_service().await else {
            return;
        };
        let db = &master.state.scheduler.database().pool;
        sqlx::query(
            "INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)",
        )
        .bind(&owner)
        .execute(db)
        .await
        .unwrap();
        let bytes = b"immutable tensor bytes";
        let mut task = make_task(&format!("tensor-auth-{seed_task}"), &owner);
        task.runtime = Some("hcode".into());
        task.task_source = Some("return input;".into());
        task.torrent_source = Some(
            TensorInputEnvelope {
                protocol: 1,
                input: serde_json::json!([1, 2]),
                artifacts: vec![ArtifactManifest {
                    artifact_id: "model".into(),
                    role: ArtifactRole::Input,
                    size_bytes: bytes.len() as u64,
                    mime_type: "application/x-safetensors".into(),
                    sha256: sha256_digest(bytes),
                    inline_bytes: None,
                    chunks: vec![ArtifactChunk {
                        offset: 0,
                        size_bytes: bytes.len() as u64,
                        sha256: sha256_digest(bytes),
                    }],
                }],
            }
            .to_input_json()
            .unwrap(),
        );
        let task = master.state.scheduler.create_task(&task).await.unwrap();
        let service = GrpcGeneralComputeArtifactService::new(master.state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(GeneralComputeArtifactServiceServer::new(service))
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(listener),
                    async {
                        let _ = stopped.await;
                    },
                )
                .await
                .unwrap();
        });
        let mut client = GeneralComputeArtifactServiceClient::connect(endpoint)
            .await
            .unwrap();
        let owner_token = token_for(&master.state.auth, &owner);

        let attempt: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO managed_consensus_attempts
             (task_id, execution_id, round_id, request_digest, replica_count, quorum, mode, state, deadline)
             VALUES ($1, 'tensor-exec', 'tensor-round', 'tensor-digest', 3, 2, 'enforce', 'running', NOW() + INTERVAL '60 seconds') RETURNING id"
        )
        .bind(&task.task_id)
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO managed_consensus_replicas
             (task_id, attempt_id, replica_id, worker_id, worker_ip, provider_user, execution_id, worker_attempt_id, request_digest, state)
             VALUES ($1, $2, 'tensor-replica', 'tensor-worker', '127.0.0.1', 'provider', 'tensor-exec', 'tensor-attempt', 'tensor-digest', 'running')"
        )
        .bind(&task.task_id)
        .bind(attempt)
        .execute(db)
        .await
        .unwrap();
        sqlx::query("UPDATE tasks SET status = 'RUNNING', managed_consensus_attempt_id = $2 WHERE task_id = $1")
            .bind(&task.task_id)
            .bind(attempt)
            .execute(db)
            .await
            .unwrap();

        let signer =
            WorkerExecutionSigner::from_pem(&master.state.worker_execution_private_key_pem)
                .unwrap();
        let base_claims = Claims {
            sub: owner.clone(),
            user_id: owner.clone(),
            role: Some("worker-execution".into()),
            task_id: Some(task.task_id.clone()),
            worker_id: Some("tensor-worker".into()),
            iat: Utc::now().timestamp() as usize,
            exp: (Utc::now().timestamp() + 300) as usize,
        };
        let base_identity = WorkerExecutionIdentity {
            execution_id: "tensor-exec".into(),
            attempt_id: "tensor-attempt".into(),
            idempotency_key: format!("managed-consensus-v1:{}", task.id.simple()),
            request_digest: "tensor-digest".into(),
            transfer_generation: 1,
        };
        let sign = |claims: &Claims,
                    identity: &WorkerExecutionIdentity,
                    round: &str,
                    replica: &str,
                    protocol: u16| {
            signer
                .encode_consensus_claims(claims, identity, round, replica, protocol)
                .unwrap()
        };
        let request_for = |token: String| HcodeArtifactChunkDownload {
            token,
            task_id: task.task_id.clone(),
            artifact_id: "model".into(),
            offset: 0,
        };

        // The live gate requires a complete, available artifact, so upload the
        // single chunk before authorizing.
        let upload = |token: String| GeneralComputeArtifactChunkUpload {
            token,
            task_id: task.task_id.clone(),
            artifact_id: "model".into(),
            offset: 0,
            size_bytes: bytes.len() as i64,
            sha256: sha256_digest(bytes),
            bytes: bytes.to_vec(),
        };
        assert!(
            client
                .upload_chunk(upload(owner_token.clone()))
                .await
                .unwrap()
                .into_inner()
                .success
        );

        // A live, correctly bound replica is authorized with metadata that matches
        // the pinned immutable manifest and carries no bytes.
        let authorized = client
            .authorize_hcode_chunk(request_for(sign(
                &base_claims,
                &base_identity,
                "tensor-round",
                "tensor-replica",
                1,
            )))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(authorized.artifact_sha256, sha256_digest(bytes));
        assert_eq!(authorized.artifact_size_bytes, bytes.len() as i64);
        assert_eq!(authorized.chunk_sha256, sha256_digest(bytes));
        assert_eq!(authorized.chunk_size_bytes, bytes.len() as i64);

        // Deleting the chunk content keeps the metadata authorization valid but
        // removes the bytes, proving the two paths read different data.
        sqlx::query(
            "DELETE FROM general_compute_artifact_chunks WHERE task_id = $1 AND artifact_id = 'model'",
        )
        .bind(&task.task_id)
        .execute(db)
        .await
        .unwrap();
        let still = client
            .authorize_hcode_chunk(request_for(sign(
                &base_claims,
                &base_identity,
                "tensor-round",
                "tensor-replica",
                1,
            )))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(still, authorized);
        assert_eq!(
            client
                .download_hcode_chunk(request_for(sign(
                    &base_claims,
                    &base_identity,
                    "tensor-round",
                    "tensor-replica",
                    1
                )))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );

        // Restore bytes before testing denials on both endpoints, so a missing
        // content row cannot mask a broken authorization predicate.
        client
            .upload_chunk(upload(owner_token.clone()))
            .await
            .unwrap();
        assert_eq!(
            client
                .download_hcode_chunk(request_for(sign(
                    &base_claims,
                    &base_identity,
                    "tensor-round",
                    "tensor-replica",
                    1,
                )))
                .await
                .unwrap()
                .into_inner()
                .bytes,
            bytes
        );

        // Table-driven live-gate rejections against both RPCs.
        let wrong_task = HcodeArtifactChunkDownload {
            task_id: "other-task".into(),
            ..request_for(sign(
                &base_claims,
                &base_identity,
                "tensor-round",
                "tensor-replica",
                1,
            ))
        };
        assert_eq!(
            client
                .authorize_hcode_chunk(wrong_task)
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        for (name, claims, identity, round, replica, protocol) in [
            (
                "owner",
                Claims {
                    sub: "other-owner".into(),
                    ..base_claims.clone()
                },
                base_identity.clone(),
                "tensor-round",
                "tensor-replica",
                1u16,
            ),
            (
                "worker",
                Claims {
                    worker_id: Some("other-worker".into()),
                    ..base_claims.clone()
                },
                base_identity.clone(),
                "tensor-round",
                "tensor-replica",
                1u16,
            ),
            (
                "execution",
                base_claims.clone(),
                WorkerExecutionIdentity {
                    execution_id: "old-execution".into(),
                    ..base_identity.clone()
                },
                "tensor-round",
                "tensor-replica",
                1u16,
            ),
            (
                "attempt",
                base_claims.clone(),
                WorkerExecutionIdentity {
                    attempt_id: "old-attempt".into(),
                    ..base_identity.clone()
                },
                "tensor-round",
                "tensor-replica",
                1u16,
            ),
            (
                "idempotency",
                base_claims.clone(),
                WorkerExecutionIdentity {
                    idempotency_key: "old-key".into(),
                    ..base_identity.clone()
                },
                "tensor-round",
                "tensor-replica",
                1u16,
            ),
            (
                "request",
                base_claims.clone(),
                WorkerExecutionIdentity {
                    request_digest: "other".into(),
                    ..base_identity.clone()
                },
                "tensor-round",
                "tensor-replica",
                1u16,
            ),
            (
                "round",
                base_claims.clone(),
                base_identity.clone(),
                "other-round",
                "tensor-replica",
                1u16,
            ),
            (
                "replica",
                base_claims.clone(),
                base_identity.clone(),
                "tensor-round",
                "other-replica",
                1u16,
            ),
            (
                "protocol",
                base_claims.clone(),
                base_identity.clone(),
                "tensor-round",
                "tensor-replica",
                2u16,
            ),
            (
                "generation",
                base_claims.clone(),
                WorkerExecutionIdentity {
                    transfer_generation: 2,
                    ..base_identity.clone()
                },
                "tensor-round",
                "tensor-replica",
                1u16,
            ),
            (
                "role",
                Claims {
                    role: Some("user".into()),
                    ..base_claims.clone()
                },
                base_identity.clone(),
                "tensor-round",
                "tensor-replica",
                1u16,
            ),
        ] {
            let request = request_for(sign(&claims, &identity, round, replica, protocol));
            assert_eq!(
                client
                    .authorize_hcode_chunk(request.clone())
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::PermissionDenied,
                "authorization should deny {name}"
            );
            assert_eq!(
                client
                    .download_hcode_chunk(request)
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::PermissionDenied,
                "download should deny {name}"
            );
        }
        let valid = request_for(sign(
            &base_claims,
            &base_identity,
            "tensor-round",
            "tensor-replica",
            1,
        ));
        for request in [
            HcodeArtifactChunkDownload {
                task_id: "../task".into(),
                ..valid.clone()
            },
            HcodeArtifactChunkDownload {
                artifact_id: "../model".into(),
                ..valid.clone()
            },
            HcodeArtifactChunkDownload {
                offset: -1,
                ..valid.clone()
            },
            HcodeArtifactChunkDownload {
                token: "x".repeat(hivemind_proto::HCODE_ARTIFACT_EXECUTION_TOKEN_MAX_BYTES + 1),
                ..valid.clone()
            },
        ] {
            assert_eq!(
                client
                    .authorize_hcode_chunk(request.clone())
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::InvalidArgument
            );
            assert_eq!(
                client
                    .download_hcode_chunk(request)
                    .await
                    .unwrap_err()
                    .code(),
                tonic::Code::InvalidArgument
            );
        }
        // A session JWT and a forged token are not execution tokens.
        assert_eq!(
            client
                .authorize_hcode_chunk(request_for(owner_token))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
        assert_eq!(
            client
                .authorize_hcode_chunk(request_for("forged".into()))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
        // An expired execution token is not authenticated.
        let expired = Claims {
            exp: (Utc::now().timestamp() - 120) as usize,
            ..base_claims.clone()
        };
        assert_eq!(
            client
                .authorize_hcode_chunk(request_for(sign(
                    &expired,
                    &base_identity,
                    "tensor-round",
                    "tensor-replica",
                    1
                )))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
        // Artifact expiry, a stopped attempt, and a terminal task each drop the
        // live assignment and deny the metadata authorization.
        sqlx::query(
            "UPDATE general_compute_artifacts SET expires_at = NOW() - INTERVAL '1 second' WHERE task_id = $1",
        )
        .bind(&task.task_id)
        .execute(db)
        .await
        .unwrap();
        assert_eq!(
            client
                .authorize_hcode_chunk(request_for(sign(
                    &base_claims,
                    &base_identity,
                    "tensor-round",
                    "tensor-replica",
                    1
                )))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        sqlx::query(
            "UPDATE general_compute_artifacts SET expires_at = NOW() + INTERVAL '1 day' WHERE task_id = $1",
        )
        .bind(&task.task_id)
        .execute(db)
        .await
        .unwrap();
        sqlx::query("UPDATE managed_consensus_attempts SET state = 'stop_pending' WHERE id = $1")
            .bind(attempt)
            .execute(db)
            .await
            .unwrap();
        assert_eq!(
            client
                .authorize_hcode_chunk(request_for(sign(
                    &base_claims,
                    &base_identity,
                    "tensor-round",
                    "tensor-replica",
                    1
                )))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        sqlx::query("UPDATE managed_consensus_attempts SET state = 'running' WHERE id = $1")
            .bind(attempt)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("UPDATE tasks SET status = 'COMPLETED' WHERE task_id = $1")
            .bind(&task.task_id)
            .execute(db)
            .await
            .unwrap();
        assert_eq!(
            client
                .authorize_hcode_chunk(request_for(sign(
                    &base_claims,
                    &base_identity,
                    "tensor-round",
                    "tensor-replica",
                    1
                )))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        drop(client);
        stop.send(()).unwrap();
        server.await.unwrap();
        cleanup(&master.state.scheduler, &task.task_id, &owner).await;
    }

    fn p2p_upload(token: String, task_id: String, runtime: &str, torrent: String, p2p: bool) -> UploadTaskRequest {
        UploadTaskRequest {
            output_recipient_key: Vec::new(),
            output_retention_secs: 0,
            output_salt: Vec::new(),
            task_id,
            torrent,
            requirements: Some(ProtoResourceSpec {
                cpu_cores: 1,
                memory_mb: 1024,
                gpu_count: 0,
                gpu_name: String::new(),
                vram_mb: 0,
                cpu_score: 100,
                gpu_score: 0,
                storage_total_gb: 1,
                storage_available_gb: 1,
                score_suite: None,
            }),
            location: String::new(),
            host_count: 1,
            token,
            max_cpt: 100,
            runtime: runtime.into(),
            task_source: "return input;".into(),
            package_data: Default::default(),
            package_filename: String::new(),
            general_compute_manifest_json: Vec::new(),
            managed_dsl_backend_id: String::new(),
            managed_dsl_semantics_manifest_sha256: String::new(),
            managed_gpu_manifest_json: Vec::new(),
            managed_consensus_version: 0,
            managed_replica_count: 0,
            managed_quorum: 0,
            p2p_artifacts: p2p,
        }
    }

    #[tokio::test]
    async fn p2p_artifacts_are_selected_at_admission_and_need_tensor_artifacts() {
        let Some((master, seed_task, _other, owner)) = test_service().await else {
            return;
        };
        let db = &master.state.scheduler.database().pool;
        sqlx::query("INSERT INTO users (username, password_hash, balance) VALUES ($1, 'hash', 1000)")
            .bind(&owner).execute(db).await.unwrap();
        let owner_token = token_for(&master.state.auth, &owner);
        let bytes = b"p2p tensor bytes";
        let envelope = TensorInputEnvelope {
            protocol: 1,
            input: serde_json::json!([1, 2]),
            artifacts: vec![ArtifactManifest {
                artifact_id: "model".into(),
                role: ArtifactRole::Input,
                size_bytes: bytes.len() as u64,
                mime_type: "application/x-safetensors".into(),
                sha256: sha256_digest(bytes),
                inline_bytes: None,
                chunks: vec![ArtifactChunk { offset: 0, size_bytes: bytes.len() as u64, sha256: sha256_digest(bytes) }],
            }],
        }
        .to_input_json()
        .unwrap();

        // Without tensor artifacts there is nothing a peer could serve.
        let plain = master
            .upload_task(Request::new(p2p_upload(owner_token.clone(), format!("p2p-plain-{seed_task}"), "hcode", "[1,2]".into(), true)))
            .await.unwrap().into_inner();
        assert!(!plain.success);
        assert!(plain.status_message.contains("p2p_artifacts"), "{}", plain.status_message);
        assert!(master.state.scheduler.get_task(&format!("p2p-plain-{seed_task}")).await.unwrap().is_none());

        let central_id = format!("p2p-central-{seed_task}");
        let central = master
            .upload_task(Request::new(p2p_upload(owner_token.clone(), central_id.clone(), "hcode", envelope.clone(), false)))
            .await.unwrap().into_inner();
        let p2p_id = format!("p2p-on-{seed_task}");
        let p2p = master
            .upload_task(Request::new(p2p_upload(owner_token, p2p_id.clone(), "hcode", envelope, true)))
            .await.unwrap().into_inner();
        let mode = |id: String| {
            let pool = db.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT transport_mode FROM general_compute_artifacts WHERE task_id = $1")
                    .bind(id).fetch_optional(&pool).await.unwrap()
            }
        };
        assert!(central.success, "{}", central.status_message);
        assert!(p2p.success, "{}", p2p.status_message);
        assert_eq!(mode(central_id).await.as_deref(), Some("central"));
        assert_eq!(mode(p2p_id).await.as_deref(), Some("p2p"));
    }
}
