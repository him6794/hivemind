mod tensor_artifact_execution {
    use super::*;
    use crate::grpc_server::{TransferLeaseAuthority, TransferLeaseAuthorityError};
    use general_compute_runtime::{
        hcode_artifacts::{TensorInputEnvelope, CHUNK_BYTES},
        sha256_digest, ArtifactChunk,
    };

    struct Source {
        bytes: Vec<u8>,
        corrupt: bool,
        pending: bool,
    }

    #[tonic::async_trait]
    impl TransferLeaseAuthority for Source {
        async fn validate(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: i64,
            _: &str,
            _: &str,
        ) -> Result<(), TransferLeaseAuthorityError> {
            Ok(())
        }
        async fn download_hcode_chunk(
            &self,
            token: &str,
            task: &str,
            artifact: &str,
            offset: u64,
        ) -> Result<Vec<u8>, TransferLeaseAuthorityError> {
            assert_eq!(token, "attempt-token");
            assert_eq!(task, "sandbox-gate-test");
            assert_eq!(artifact, "model");
            if self.pending {
                return std::future::pending().await;
            }
            let start = offset as usize;
            let end = (start + CHUNK_BYTES).min(self.bytes.len());
            let mut bytes = self.bytes[start..end].to_vec();
            if self.corrupt {
                bytes[0] ^= 1;
            }
            Ok(bytes)
        }
    }

    fn model_bytes() -> Vec<u8> {
        let header = r#"{"weights":{"dtype":"F32","shape":[300000],"data_offsets":[0,1200000]}}"#;
        let mut bytes = (header.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(header.as_bytes());
        bytes.resize(bytes.len() + 1_200_000 - 16, 0);
        for value in [1.0_f32, 2.0, 3.0, 4.0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    fn fixture(corrupt: bool, pending: bool) -> (Task, crate::HcodeArtifactAccess) {
        let bytes = model_bytes();
        let artifact = ArtifactManifest {
            artifact_id: "model".into(),
            role: ArtifactRole::Input,
            size_bytes: bytes.len() as u64,
            mime_type: "application/x-safetensors".into(),
            sha256: sha256_digest(&bytes),
            inline_bytes: None,
            chunks: bytes
                .chunks(CHUNK_BYTES)
                .enumerate()
                .map(|(i, part)| ArtifactChunk {
                    offset: (i * CHUNK_BYTES) as u64,
                    size_bytes: part.len() as u64,
                    sha256: sha256_digest(part),
                })
                .collect(),
        };
        let envelope = TensorInputEnvelope {
            protocol: 1,
            input: serde_json::json!([1.0, 2.0]),
            artifacts: vec![artifact],
        };
        let mut task = test_task_with_source(envelope.to_input_json().unwrap());
        task.runtime = Some("hcode".into());
        task.max_cpt = 1000;
        task.task_source = Some(r#"return tolist(matmul(load_tensor_slice("model", "weights", 299996, [2,2]), tensor(input)));"#.into());
        (
            task,
            crate::HcodeArtifactAccess {
                token: "attempt-token".into(),
                authority: Arc::new(Source {
                    bytes,
                    corrupt,
                    pending,
                }),
                p2p: None,
            },
        )
    }

    /// A Worker that is told to use peers must never ask Nodepool for bytes.
    struct NoNodepoolBytes;

    #[tonic::async_trait]
    impl TransferLeaseAuthority for NoNodepoolBytes {
        async fn validate(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: i64,
            _: &str,
            _: &str,
        ) -> Result<(), TransferLeaseAuthorityError> {
            Ok(())
        }
        async fn download_hcode_chunk(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: u64,
        ) -> Result<Vec<u8>, TransferLeaseAuthorityError> {
            panic!("a p2p task must not read Nodepool bytes");
        }
    }

    struct MemoryControl {
        manifest: ArtifactManifest,
        live: bool,
        /// Whether Nodepool still authorizes the chunk for this assignment.
        authorize: bool,
    }

    #[tonic::async_trait]
    impl crate::hcode_p2p::P2pControlPlane for MemoryControl {
        async fn list_sources(
            &self,
            request: hivemind_proto::HcodeArtifactChunkDownload,
        ) -> Result<Vec<hivemind_proto::HcodeSourceAvailability>, String> {
            if !self.live {
                return Ok(Vec::new());
            }
            let now = chrono::Utc::now().timestamp_millis();
            Ok(vec![hivemind_proto::HcodeSourceAvailability {
                source: Some(hivemind_proto::HcodeSourceRegistration {
                    source_id: "source-0".into(),
                    registration_id: "registration-1".into(),
                    task_id: request.task_id,
                    artifact_id: self.manifest.artifact_id.clone(),
                    artifact_sha256: self.manifest.sha256.clone(),
                    artifact_size_bytes: self.manifest.size_bytes as i64,
                    overlay_ipv4: "100.64.0.1".into(),
                    port: crate::hcode_p2p::HCODE_SOURCE_PORT,
                    expires_at_unix_ms: now + 60_000,
                    state: "registered_pending".into(),
                }),
                checked_at_unix_ms: now,
                available_until_unix_ms: now + 30_000,
                sampled_offset: 0,
            }])
        }

        async fn authorize_chunk(
            &self,
            request: hivemind_proto::HcodeArtifactChunkDownload,
        ) -> Result<hivemind_proto::HcodeArtifactChunkAuthorization, String> {
            if !self.authorize {
                return Err("PermissionDenied".into());
            }
            let meta = self
                .manifest
                .chunks
                .iter()
                .find(|meta| meta.offset == request.offset as u64)
                .ok_or_else(|| "unknown offset".to_owned())?;
            Ok(hivemind_proto::HcodeArtifactChunkAuthorization {
                artifact_sha256: self.manifest.sha256.clone(),
                artifact_size_bytes: self.manifest.size_bytes as i64,
                chunk_sha256: meta.sha256.clone(),
                chunk_size_bytes: meta.size_bytes as i64,
            })
        }

        async fn issue_lease(
            &self,
            request: hivemind_proto::IssueHcodeReadLeaseRequest,
        ) -> Result<hivemind_proto::HcodeArtifactReadLease, String> {
            let chunk = request.chunk.ok_or_else(|| "missing chunk".to_owned())?;
            let offset = chunk.offset as u64;
            let meta = self
                .manifest
                .chunks
                .iter()
                .find(|meta| meta.offset == offset)
                .ok_or_else(|| "unknown offset".to_owned())?;
            let now = chrono::Utc::now().timestamp_millis();
            Ok(hivemind_proto::HcodeArtifactReadLease {
                token: format!("lease:{offset}"),
                overlay_ipv4: "100.64.0.1".into(),
                port: crate::hcode_p2p::HCODE_SOURCE_PORT,
                authorization: Some(hivemind_proto::HcodePeerReadAuthorization {
                    source_id: request.source_id,
                    registration_id: "registration-1".into(),
                    task_id: chunk.task_id,
                    artifact_id: chunk.artifact_id,
                    offset,
                    chunk: Some(hivemind_proto::HcodeArtifactChunkAuthorization {
                        artifact_sha256: self.manifest.sha256.clone(),
                        artifact_size_bytes: self.manifest.size_bytes as i64,
                        chunk_sha256: meta.sha256.clone(),
                        chunk_size_bytes: meta.size_bytes as i64,
                    }),
                    expires_at_unix_ms: now + 60_000,
                }),
            })
        }
    }

    struct MemoryPeer(Vec<u8>, Arc<std::sync::atomic::AtomicUsize>);

    #[tonic::async_trait]
    impl crate::hcode_p2p::P2pPeerReader for MemoryPeer {
        async fn read_chunk(
            &self,
            _overlay_ipv4: &str,
            _port: u32,
            _source_id: &str,
            read_token: &str,
        ) -> Result<Vec<u8>, String> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let offset: usize = read_token.trim_start_matches("lease:").parse().map_err(|_| "token")?;
            Ok(self.0[offset..(offset + CHUNK_BYTES).min(self.0.len())].to_vec())
        }
    }

    fn p2p_fixture(live: bool) -> (Task, crate::HcodeArtifactAccess) {
        let (task, access, _) = p2p_cached_fixture(live, true, None);
        (task, access)
    }

    fn p2p_cached_fixture(
        live: bool,
        authorize: bool,
        cache: Option<Arc<crate::hcode_cache::ChunkCache>>,
    ) -> (Task, crate::HcodeArtifactAccess, Arc<std::sync::atomic::AtomicUsize>) {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (task, _) = fixture(false, false);
        let envelope = general_compute_runtime::hcode_artifacts::parse_input(
            task.torrent_source.as_deref().unwrap(),
        )
        .unwrap()
        .unwrap();
        let access = crate::HcodeArtifactAccess {
            token: "attempt-token".into(),
            authority: Arc::new(NoNodepoolBytes),
            p2p: Some(crate::P2pAccess {
                control: Arc::new(MemoryControl {
                    manifest: envelope.artifacts[0].clone(),
                    live,
                    authorize,
                }),
                peers: Arc::new(MemoryPeer(model_bytes(), reads.clone())),
                cache,
            }),
        };
        (task, access, reads)
    }

    fn open_cache(dir: &std::path::Path) -> Arc<crate::hcode_cache::ChunkCache> {
        Arc::new(
            crate::hcode_cache::ChunkCache::open(dir, 64 * CHUNK_BYTES as u64, std::time::Duration::from_secs(3600))
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn a_second_run_is_served_from_the_cache_after_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let cache = open_cache(dir.path());
        let (task, access, reads) = p2p_cached_fixture(true, true, Some(cache.clone()));
        let (_s, receiver) = watch::channel(false);
        let first = run_hcode_artifact_task(task, receiver, access).await.unwrap();
        assert_eq!(first.output.as_deref(), Some("[5.0,11.0]"));
        let after_first = reads.load(std::sync::atomic::Ordering::SeqCst);
        assert!(after_first > 0 && cache.stats().entries > 0);

        let (task, access, reads) = p2p_cached_fixture(true, true, Some(cache));
        let (_s, receiver) = watch::channel(false);
        let second = run_hcode_artifact_task(task, receiver, access).await.unwrap();
        assert_eq!(second.output.as_deref(), Some("[5.0,11.0]"));
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0, "no peer read on a cache hit");
    }

    #[tokio::test]
    async fn cached_bytes_are_not_used_when_the_current_assignment_is_not_authorized() {
        let dir = tempfile::tempdir().unwrap();
        let cache = open_cache(dir.path());
        let (task, access, _) = p2p_cached_fixture(true, true, Some(cache.clone()));
        let (_s, receiver) = watch::channel(false);
        run_hcode_artifact_task(task, receiver, access).await.unwrap();
        assert!(cache.stats().entries > 0);

        // Nodepool refuses the chunk and no source is live: the warm cache must not rescue it.
        let (task, access, reads) = p2p_cached_fixture(false, false, Some(cache));
        let (_s, receiver) = watch::channel(false);
        let error = run_hcode_artifact_task(task, receiver, access).await.unwrap_err();
        assert!(error.to_string().contains("peer download failed"), "{error}");
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_corrupted_cache_entry_is_dropped_and_refetched_from_a_peer() {
        let dir = tempfile::tempdir().unwrap();
        let cache = open_cache(dir.path());
        let (task, access, _) = p2p_cached_fixture(true, true, Some(cache.clone()));
        let (_s, receiver) = watch::channel(false);
        run_hcode_artifact_task(task, receiver, access).await.unwrap();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let path = entry.unwrap().path();
            let mut bytes = std::fs::read(&path).unwrap();
            bytes[0] ^= 0xff;
            std::fs::write(&path, bytes).unwrap();
        }
        let (task, access, reads) = p2p_cached_fixture(true, true, Some(cache.clone()));
        let (_s, receiver) = watch::channel(false);
        let result = run_hcode_artifact_task(task, receiver, access).await.unwrap();
        assert_eq!(result.output.as_deref(), Some("[5.0,11.0]"));
        assert!(reads.load(std::sync::atomic::Ordering::SeqCst) > 0, "the damaged chunks came from a peer");
        assert!(cache.stats().quarantined > 0);
    }

    #[tokio::test]
    async fn p2p_task_runs_from_peer_sources_without_asking_nodepool_for_bytes() {
        let (task, access) = p2p_fixture(true);
        let (_sender, receiver) = watch::channel(false);
        let result = run_hcode_artifact_task(task, receiver, access).await.unwrap();
        assert!(result.success);
        assert_eq!(result.output.as_deref(), Some("[5.0,11.0]"));
    }

    #[tokio::test]
    async fn p2p_task_without_a_live_source_fails_instead_of_falling_back() {
        let (task, access) = p2p_fixture(false);
        let (_sender, receiver) = watch::channel(false);
        let error = run_hcode_artifact_task(task, receiver, access).await.unwrap_err();
        assert!(error.to_string().contains("peer download failed"), "{error}");
    }

    #[tokio::test]
    async fn worker_tensor_input_over_one_mib_runs_inference_and_preserves_receipt() {
        let (task, access) = fixture(false, false);
        let (_sender, receiver) = watch::channel(false);
        let result = run_hcode_artifact_task(task, receiver, access)
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(result.output.as_deref(), Some("[5.0,11.0]"));
        assert!(result.managed_executed_ops > 0);
        assert!(result
            .managed_receipt_json
            .unwrap()
            .contains(MANAGED_DSL_V1_SEMANTICS_MANIFEST_SHA256));
    }

    #[tokio::test]
    async fn worker_tensor_input_rejects_corruption_and_cancels_a_blocked_transfer() {
        let (task, access) = fixture(true, false);
        let (_sender, receiver) = watch::channel(false);
        assert!(run_hcode_artifact_task(task, receiver, access)
            .await
            .unwrap_err()
            .to_string()
            .contains("does not match"));
        let (task, access) = fixture(false, true);
        let (_sender, receiver) = watch::channel(true);
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            run_hcode_artifact_task(task, receiver, access),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains("stopped"));
    }

    struct RpcSource(Arc<dyn TransferLeaseAuthority>);

    #[tonic::async_trait]
    impl hivemind_proto::general_compute_artifact_service_server::GeneralComputeArtifactService
        for RpcSource
    {
        async fn upload_chunk(
            &self,
            _: tonic::Request<hivemind_proto::GeneralComputeArtifactChunkUpload>,
        ) -> Result<
            tonic::Response<hivemind_proto::GeneralComputeArtifactChunkUploadResponse>,
            tonic::Status,
        > {
            Err(tonic::Status::unimplemented("download-only test source"))
        }
        async fn download_hcode_chunk(
            &self,
            request: tonic::Request<hivemind_proto::HcodeArtifactChunkDownload>,
        ) -> Result<
            tonic::Response<hivemind_proto::HcodeArtifactChunkDownloadResponse>,
            tonic::Status,
        > {
            let request = request.into_inner();
            let bytes = self
                .0
                .download_hcode_chunk(
                    &request.token,
                    &request.task_id,
                    &request.artifact_id,
                    request.offset as u64,
                )
                .await
                .map_err(|error| tonic::Status::internal(format!("{error:?}")))?;
            Ok(tonic::Response::new(
                hivemind_proto::HcodeArtifactChunkDownloadResponse { bytes },
            ))
        }
        async fn authorize_hcode_chunk(
            &self,
            _: tonic::Request<hivemind_proto::HcodeArtifactChunkDownload>,
        ) -> Result<tonic::Response<hivemind_proto::HcodeArtifactChunkAuthorization>, tonic::Status>
        {
            Err(tonic::Status::unimplemented("download-only test source"))
        }
        async fn list_task_outputs(
            &self,
            _: tonic::Request<hivemind_proto::ListTaskOutputsRequest>,
        ) -> Result<tonic::Response<hivemind_proto::ListTaskOutputsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("download-only test source"))
        }
    }

    #[tokio::test]
    async fn worker_tensor_artifact_rpc_client_accepts_full_size_chunks() {
        use hivemind_proto::general_compute_artifact_service_server::GeneralComputeArtifactServiceServer;
        let (task, access) = fixture(false, false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = crate::grpc_server::NodepoolTransferLeaseAuthority::new(format!(
            "http://{}",
            listener.local_addr().unwrap()
        ));
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(GeneralComputeArtifactServiceServer::new(RpcSource(
                    access.authority,
                )))
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(listener),
                    async {
                        let _ = stopped.await;
                    },
                )
                .await
                .unwrap();
        });
        let (_sender, receiver) = watch::channel(false);
        let result = run_hcode_artifact_task(
            task,
            receiver,
            crate::HcodeArtifactAccess {
                token: "attempt-token".into(),
                authority,
                p2p: None,
            },
        )
        .await
        .unwrap();
        assert!(result.success);
        assert_eq!(result.output.as_deref(), Some("[5.0,11.0]"));
        stop.send(()).unwrap();
        server.await.unwrap();
    }

    #[test]
    fn tensor_envelope_cannot_execute_without_prepared_bytes() {
        let (task, _) = fixture(false, false);
        assert!(
            execute_managed_function_task(&task, Instant::now(), &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("not prepared")
        );
    }
}
