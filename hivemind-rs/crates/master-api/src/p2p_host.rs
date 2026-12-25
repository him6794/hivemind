//! Hosting of submitted input files on this Master, over its own overlay session.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Result};
use hivemind_artifact_peer::host::{Overlay, OverlaySession, OwnerHost, DEFAULT_QUOTA_BYTES};
use hivemind_client_runtime::{current_vpn_session, expose_overlay_tcp_port, ClientRole};
use hivemind_config::HivemindConfig;

use crate::grpc_client::GrpcClient;

/// Overrides where hosted files are kept.
const DIR_ENV: &str = "HIVEMIND_MASTER_FILES_DIR";
/// Overrides how much disk they may use, in GiB.
const QUOTA_ENV: &str = "HIVEMIND_MASTER_FILES_MAX_GB";

struct MasterOverlay {
    grpc: GrpcClient,
}

#[tonic::async_trait]
impl Overlay for MasterOverlay {
    async fn session(&self) -> Option<OverlaySession> {
        let session = current_vpn_session(ClientRole::Master).await?;
        let nodepool = session.bridge_endpoint()?;
        Some(OverlaySession {
            // The bridge port is new for every session.
            id: format!("{:p}/{nodepool}", Arc::as_ptr(&session)),
            nodepool,
            client_label: hivemind_client_runtime::client_name(ClientRole::Master).ok()?,
        })
    }

    async fn expose(&self, overlay_port: u16, local_port: u16) -> Result<()> {
        expose_overlay_tcp_port(ClientRole::Master, overlay_port, local_port).await
    }

    async fn upload(
        &self,
        token: &str,
        task_id: &str,
        artifact_id: &str,
        offset: u64,
        sha256: &str,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let size = i64::try_from(bytes.len())?;
        let response = self
            .grpc
            .clone()
            .upload_general_compute_artifact_chunk(
                token,
                task_id,
                artifact_id,
                i64::try_from(offset)?,
                size,
                sha256,
                bytes,
            )
            .await?;
        if !response.success {
            bail!("Nodepool refused the chunk: {}", response.status_message);
        }
        Ok(())
    }
}

/// Opens the store and starts serving. None when this build or configuration cannot host files,
/// in which case submissions use Nodepool's temporary staging.
pub async fn start(config: &HivemindConfig, grpc: &GrpcClient) -> Option<Arc<OwnerHost>> {
    let root = match std::env::var_os(DIR_ENV).filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => hivemind_client_runtime::client_state_root().join("master-files"),
    };
    let quota = std::env::var(QUOTA_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(DEFAULT_QUOTA_BYTES, |gib| gib.saturating_mul(1 << 30));
    let key = config.auth.worker_execution_public_key_pem.clone();
    let overlay = Arc::new(MasterOverlay { grpc: grpc.clone() });
    let opened =
        tokio::task::spawn_blocking(move || OwnerHost::open(root, quota, &key, overlay)).await;
    let host = match opened {
        Ok(Ok(host)) => Arc::new(host),
        Ok(Err(error)) => {
            tracing::warn!(%error, "this Master cannot host task files; they will be staged on Nodepool");
            return None;
        }
        Err(error) => {
            tracing::warn!(%error, "this Master cannot host task files; they will be staged on Nodepool");
            return None;
        }
    };
    let runner = host.clone();
    tokio::spawn(async move {
        if let Err(error) = runner.run().await {
            tracing::error!(%error, "task file hosting stopped");
        }
    });
    Some(host)
}
