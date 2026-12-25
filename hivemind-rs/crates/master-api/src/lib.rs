pub mod dry_run;
pub mod grpc_client;
pub mod handlers;
pub mod middleware;
pub mod openai;
mod openai_request;
pub mod p2p_host;
pub mod routes;
pub mod vpn_bootstrap;
pub mod web_auth;

#[cfg(test)]
mod integration_tests;

use anyhow::Result;
use axum::Router;
use hivemind_client_runtime as client_runtime;
use hivemind_config::HivemindConfig;
use std::sync::Arc;
use tower_http::services::ServeDir;

use crate::grpc_client::GrpcClient;

pub struct MasterApiServer {
    app: Router,
}

impl MasterApiServer {
    pub async fn new(nodepool_grpc_addr: String, config: HivemindConfig) -> Result<Self> {
        // Optional operator-provisioned VPN auth key bootstrap. Downloaded masters
        // typically skip this and auto-issue a preauth key via website-api on login.
        let effective_nodepool_addr =
            crate::vpn_bootstrap::ensure_master_vpn(&config, &nodepool_grpc_addr)
                .await?
                .unwrap_or(nodepool_grpc_addr);

        // Do not block UI startup on nodepool reachability in no-key mode. Remote
        // masters can still use login-driven VPN bootstrap before the overlay path exists.
        let grpc = GrpcClient::new(effective_nodepool_addr);
        // A restarted Master returns to the overlay by itself, so its files are served again and a
        // password sign-in finds Nodepool.
        let (rejoining, rejoin_config) = (grpc.clone(), config.clone());
        tokio::spawn(async move {
            vpn_bootstrap::rejoin_master_vpn(&rejoin_config, &rejoining).await;
        });
        let file_host = p2p_host::start(&config, &grpc).await;
        let state = handlers::AppState {
            file_host,
            grpc_client: grpc,
            config,
            task_submit_limiter: Arc::new(tokio::sync::Mutex::new(
                handlers::TaskSubmitRateLimiter::new(),
            )),
        };
        let app = routes::create_router(state);
        Ok(Self { app })
    }

    pub fn into_router(self) -> Router {
        self.app
    }

    pub async fn serve(self, addr: &str) -> Result<()> {
        self.serve_with_ui(addr, "./frontend/master-ui/dist").await
    }

    pub async fn serve_with_ui(self, addr: &str, ui_dir: &str) -> Result<()> {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let bound_addr = listener.local_addr()?;
        tracing::info!("Master API server listening on {}", bound_addr);
        tracing::info!("Master UI directory: {}", ui_dir);
        let ui_available = std::path::Path::new(ui_dir).join("index.html").is_file();
        tokio::spawn(async move {
            client_runtime::open_master_ui_when_ready(bound_addr, ui_available).await;
        });
        let app = if std::path::Path::new(ui_dir).is_dir() {
            self.app
                .fallback_service(ServeDir::new(ui_dir).append_index_html_on_directories(true))
        } else {
            self.app
        };
        axum::serve(listener, app)
            .await
            .map_err(|e| anyhow::anyhow!("Server error: {}", e))?;
        Ok(())
    }
}
