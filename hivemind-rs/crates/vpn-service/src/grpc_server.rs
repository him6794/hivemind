#![allow(clippy::result_large_err)]

use hivemind_proto::{
    vpn_service_server::VpnService, GetTaskPeersRequest, GetTaskPeersResponse,
    IssueUserVpnConfigRequest, IssueUserVpnConfigResponse, JoinVpnRequest, JoinVpnResponse,
    LeaveVpnRequest, LeaveVpnResponse, PeerInfo as ProtoPeerInfo, UpdateVpnStatusRequest,
    UpdateVpnStatusResponse,
};
use std::sync::Arc;
use tonic::{Request, Response, Status};

use crate::wireguard_config::{get_platform_endpoint, get_platform_public_key};
use crate::VpnService as VpnSvc;

/// The text of an error for a client. Errors of the connection to Headscale carry its address.
fn client_text(what: &str, error: &anyhow::Error) -> String {
    hivemind_database::client_error::client_text_without(what, error, |cause| {
        cause.is::<reqwest::Error>()
    })
}

pub struct GrpcVpnService {
    vpn: Arc<VpnSvc>,
}

impl GrpcVpnService {
    pub fn new(vpn: Arc<VpnSvc>) -> Self {
        Self { vpn }
    }
}

#[tonic::async_trait]
impl VpnService for GrpcVpnService {
    async fn join_vpn(
        &self,
        request: Request<JoinVpnRequest>,
    ) -> Result<Response<JoinVpnResponse>, Status> {
        let req = request.into_inner();
        match self
            .vpn
            .join_vpn(&req.worker_id, &req.hostname, &req.auth_token)
            .await
        {
            Ok(peer) => {
                // Get platform WireGuard config for embedded client
                let config = &self.vpn.config;
                let wg_peer_public_key = get_platform_public_key(config);
                let wg_endpoint = get_platform_endpoint(config);
                let wg_allowed_ips = "100.64.0.0/10".to_string();

                Ok(Response::new(JoinVpnResponse {
                    success: true,
                    status_message: "Joined VPN".into(),
                    virtual_ip: peer.virtual_ip,
                    auth_key: peer.auth_key,
                    derp_map: String::new(),
                    wireguard_private_key: String::new(), // Client generates its own private key
                    wireguard_peer_public_key: wg_peer_public_key,
                    wireguard_endpoint: wg_endpoint,
                    wireguard_allowed_ips: wg_allowed_ips,
                }))
            }
            Err(e) => Ok(Response::new(JoinVpnResponse {
                success: false,
                status_message: client_text("join_vpn", &e),
                virtual_ip: String::new(),
                auth_key: String::new(),
                derp_map: String::new(),
                wireguard_private_key: String::new(),
                wireguard_peer_public_key: String::new(),
                wireguard_endpoint: String::new(),
                wireguard_allowed_ips: String::new(),
            })),
        }
    }

    async fn get_task_peers(
        &self,
        request: Request<GetTaskPeersRequest>,
    ) -> Result<Response<GetTaskPeersResponse>, Status> {
        let req = request.into_inner();
        match self
            .vpn
            .get_task_peers(&req.task_id, &req.worker_id, &req.auth_token)
            .await
        {
            Ok(peers) => {
                let infos: Vec<ProtoPeerInfo> = peers
                    .into_iter()
                    .map(|p| ProtoPeerInfo {
                        worker_id: p.worker_id,
                        virtual_ip: p.virtual_ip,
                        hostname: p.hostname,
                        online: p.online,
                        last_seen: p.last_seen,
                    })
                    .collect();
                Ok(Response::new(GetTaskPeersResponse {
                    success: true,
                    status_message: "OK".into(),
                    peers: infos,
                }))
            }
            Err(e) => Err(Status::internal(e.to_string())),
        }
    }

    async fn leave_vpn(
        &self,
        request: Request<LeaveVpnRequest>,
    ) -> Result<Response<LeaveVpnResponse>, Status> {
        let req = request.into_inner();
        match self.vpn.leave_vpn(&req.worker_id, &req.auth_token).await {
            Ok(_) => Ok(Response::new(LeaveVpnResponse {
                success: true,
                status_message: "Left VPN".into(),
            })),
            Err(e) => Ok(Response::new(LeaveVpnResponse {
                success: false,
                status_message: client_text("leave_vpn", &e),
            })),
        }
    }

    async fn update_vpn_status(
        &self,
        request: Request<UpdateVpnStatusRequest>,
    ) -> Result<Response<UpdateVpnStatusResponse>, Status> {
        let req = request.into_inner();
        match self
            .vpn
            .update_vpn_status(&req.worker_id, &req.virtual_ip, req.online, &req.auth_token)
            .await
        {
            Ok(_) => Ok(Response::new(UpdateVpnStatusResponse {
                success: true,
                status_message: "Status updated".into(),
            })),
            Err(e) => Ok(Response::new(UpdateVpnStatusResponse {
                success: false,
                status_message: client_text("update_vpn_status", &e),
            })),
        }
    }
    async fn issue_user_vpn_config(
        &self,
        request: Request<IssueUserVpnConfigRequest>,
    ) -> Result<Response<IssueUserVpnConfigResponse>, Status> {
        let req = request.into_inner();
        match self
            .vpn
            .issue_user_vpn_config_from_token(&req.token, &req.client_name)
            .await
        {
            Ok(cfg) => Ok(Response::new(IssueUserVpnConfigResponse {
                success: true,
                status_message: "VPN config issued".into(),
                login_server: cfg.login_server,
                auth_key: cfg.auth_key,
                virtual_ip: cfg.virtual_ip,
                client_id: cfg.client_id,
                config_text: cfg.config_text,
                expires_at: cfg.expires_at,
                wireguard_private_key: cfg.wireguard_private_key,
                wireguard_peer_public_key: cfg.wireguard_peer_public_key,
                wireguard_endpoint: cfg.wireguard_endpoint,
                wireguard_allowed_ips: cfg.wireguard_allowed_ips,
            })),
            Err(e) => Ok(Response::new(IssueUserVpnConfigResponse {
                success: false,
                status_message: client_text("issue_user_vpn_config", &e),
                login_server: String::new(),
                auth_key: String::new(),
                virtual_ip: String::new(),
                client_id: String::new(),
                config_text: String::new(),
                expires_at: String::new(),
                wireguard_private_key: String::new(),
                wireguard_peer_public_key: String::new(),
                wireguard_endpoint: String::new(),
                wireguard_allowed_ips: String::new(),
            })),
        }
    }
}
