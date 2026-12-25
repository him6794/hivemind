use super::handlers::AppState;
use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use hivemind_models::Claims;
use jsonwebtoken::{
    dangerous::insecure_decode,
    errors::{new_error, ErrorKind},
};

/// Wraps the raw JWT token so handlers can forward it via gRPC.
#[derive(Clone)]
pub struct RawToken(pub String);

fn vpn_gate_response(state: hivemind_client_runtime::VpnBootstrapState) -> Response {
    let (status, message) = match state {
        hivemind_client_runtime::VpnBootstrapState::ReauthenticationRequired => (
            StatusCode::UNAUTHORIZED,
            "Authentication expired; sign in again.",
        ),
        hivemind_client_runtime::VpnBootstrapState::RetryableFailure => (
            StatusCode::BAD_GATEWAY,
            "VPN/Nodepool is unavailable; retry enrollment.",
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            "VPN/Nodepool is not ready; retry enrollment.",
        ),
    };

    (
        status,
        Json(serde_json::json!({
            "success": false,
            "state": state.as_str(),
            "message": message,
        })),
    )
        .into_response()
}

pub async fn auth_middleware(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let auth_header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    match auth_header.as_deref().and_then(bearer_token) {
        Some(token) => {
            let token = token.to_string();
            match bearer_claims(&token) {
                Ok(claims) => {
                    // Master is a user-deployed requestor client: it must not require
                    // the platform JWT signing secret. Local claim extraction is only
                    // for request routing / rate-limiting; nodepool remains the
                    // authority and validates the forwarded bearer token.
                    request.extensions_mut().insert(claims);
                    if let Some(host) = &state.file_host {
                        let owner = request
                            .extensions()
                            .get::<Claims>()
                            .map(|claims| claims.sub.clone())
                            .unwrap_or_default();
                        host.note_token(&owner, &token);
                    }
                    let gate_token = token.clone();
                    request.extensions_mut().insert(RawToken(token));
                    if !matches!(
                        request.uri().path(),
                        "/api/vpn/bootstrap" | "/api/vpn/status"
                    ) {
                        let require_external_overlay =
                            hivemind_client_runtime::external_overlay_required(
                                &state.config,
                                hivemind_client_runtime::ClientRole::Master,
                            );
                        match hivemind_client_runtime::ensure_user_vpn_for_token(
                            &state.config,
                            hivemind_client_runtime::ClientRole::Master,
                            &gate_token,
                        )
                        .await
                        {
                            Ok(Some(endpoint)) => state.grpc_client.set_endpoint(endpoint).await,
                            Ok(None) if require_external_overlay => {
                                let vpn_status = hivemind_client_runtime::current_vpn_status(
                                    hivemind_client_runtime::ClientRole::Master,
                                );
                                return Ok(vpn_gate_response(vpn_status.state));
                            }
                            Ok(None) => {}
                            Err(err) => {
                                let vpn_status = hivemind_client_runtime::current_vpn_status(
                                    hivemind_client_runtime::ClientRole::Master,
                                );
                                tracing::warn!(
                                    "Master VPN readiness gate failed (state={}): {}",
                                    vpn_status.state.as_str(),
                                    err
                                );
                                return Ok(vpn_gate_response(vpn_status.state));
                            }
                        }
                    }
                    Ok(next.run(request).await)
                }
                Err(e) => {
                    tracing::warn!("JWT claim extraction failed: {}", e);
                    Err(StatusCode::UNAUTHORIZED)
                }
            }
        }
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

/// The bearer part of an Authorization header, or none if the header is not a
/// well-formed bearer.
pub(crate) fn bearer_token(value: &str) -> Option<&str> {
    let mut parts = value.split_whitespace();
    let scheme = parts.next()?;
    let token = parts.next()?;
    if parts.next().is_some() || !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    (!token.is_empty()).then_some(token)
}

/// How long the Master will wait for Nodepool to answer an authorization check.
/// A caller that cannot be confirmed within this bound is not run.
const NODEPOOL_AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Nodepool authorization for a request the Master would otherwise run locally.
///
/// The Master signs no tokens, so a caller is who Nodepool says it is. The check fails
/// closed: a request Nodepool refuses, or cannot answer within a bound, is not run. A live
/// Nodepool that rejects the caller is "not you" (401); an unreachable or slow Nodepool is
/// retryable (503).
pub(crate) async fn nodepool_authorized(state: &AppState, token: &str) -> Result<(), StatusCode> {
    let mut grpc = state.grpc_client.clone();
    // Identity comes from the token alone; an empty username never overrides it.
    let call = tokio::time::timeout(NODEPOOL_AUTH_TIMEOUT, grpc.get_balance("", token));
    match call.await {
        // Nodepool did not answer in time: fail closed, retryable.
        Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
        // A live Nodepool answered and accepted the token.
        Ok(Ok(_)) => Ok(()),
        Ok(Err(status)) => match status.code() {
            tonic::Code::Unauthenticated
            | tonic::Code::NotFound
            | tonic::Code::PermissionDenied => Err(StatusCode::UNAUTHORIZED),
            _ => Err(StatusCode::SERVICE_UNAVAILABLE),
        },
    }
}

/// The route gate for a locally executed endpoint: it asks Nodepool to authorize the bearer
/// token before the request may run. A refused or unanswered authorization returns a dry-run
/// shaped rejection so the caller can tell the run did not happen.
pub(crate) async fn nodepool_authorization_gate(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token)
        .map(str::to_string);
    let Some(token) = token else {
        return next.run(request).await;
    };
    match nodepool_authorized(&state, &token).await {
        Ok(()) => next.run(request).await,
        Err(status) => {
            let body =
                super::dry_run::DryRunResponse::rejected(if status == StatusCode::UNAUTHORIZED {
                    "Sign in again, then try again"
                } else {
                    "The service is deciding who you are; try again"
                });
            (status, Json(body)).into_response()
        }
    }
}

/// The claims a bearer token gives the Master for routing and rate limiting.
///
/// A JWT is decoded locally. An API token is opaque here: the Master keeps no account name for it, so its
/// claims carry an empty subject, and Nodepool resolves the account on every call.
pub fn bearer_claims(token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
    if token.starts_with(hivemind_models::API_TOKEN_PREFIX) {
        return Ok(Claims {
            sub: String::new(),
            user_id: String::new(),
            role: None,
            task_id: None,
            worker_id: None,
            exp: 0,
            iat: 0,
        });
    }
    decode_user_claims(token)
}

/// Decode user claims without the platform signing secret.
///
/// Signature verification intentionally stays with nodepool. Master only needs
/// structural claims (subject / expiry) so it can forward the raw token.
pub fn decode_user_claims(token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
    let claims = insecure_decode::<Claims>(token)?.claims;
    let now = Utc::now().timestamp().max(0) as u64;
    if (claims.exp as u64) < now.saturating_sub(60) {
        return Err(new_error(ErrorKind::ExpiredSignature));
    }
    Ok(claims)
}

/// Combined extractor: both JWT claims and raw token for gRPC forwarding.
pub struct AuthUser {
    pub claims: Claims,
    pub token: String,
}

#[axum::async_trait]
impl<S> axum::extract::FromRequestParts<S> for AuthUser
where
    S: Send + Sync,
{
    type Rejection = StatusCode;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let claims = parts.extensions.get::<Claims>().cloned();
        let token = parts.extensions.get::<RawToken>().map(|t| t.0.clone());

        match (claims, token) {
            (Some(claims), Some(token)) => Ok(AuthUser { claims, token }),
            _ => Err(StatusCode::UNAUTHORIZED),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{bearer_token, decode_user_claims, vpn_gate_response};
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use chrono::Utc;
    use hivemind_models::Claims;
    use jsonwebtoken::{encode, EncodingKey, Header};

    fn sample_token(secret: &str, subject: &str, exp_offset_secs: i64) -> String {
        let now = Utc::now().timestamp();
        let claims = Claims {
            sub: subject.into(),
            user_id: "user-1".into(),
            role: None,
            task_id: None,
            worker_id: None,
            exp: (now + exp_offset_secs) as usize,
            iat: now as usize,
        };
        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap()
    }

    #[test]
    fn bearer_token_accepts_case_and_whitespace_variants() {
        assert_eq!(bearer_token("Bearer abc"), Some("abc"));
        assert_eq!(bearer_token("bearer   abc"), Some("abc"));
        assert_eq!(bearer_token("BEARER\tabc"), Some("abc"));
        assert_eq!(bearer_token("Basic abc"), None);
        assert_eq!(bearer_token("Bearer abc extra"), None);
        assert_eq!(bearer_token("Bearer"), None);
    }

    #[tokio::test]
    async fn vpn_gate_failures_are_structured_and_non_secret() {
        let response =
            vpn_gate_response(hivemind_client_runtime::VpnBootstrapState::RetryableFailure);
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["success"], false);
        assert_eq!(value["state"], "retryable_failure");
        assert!(value.get("auth_key").is_none());
        assert!(!value.to_string().contains("tskey-auth"));
        assert!(!value.to_string().contains("HEADSCALE_API_KEY"));
    }

    #[test]
    fn master_decodes_claims_without_platform_signing_secret() {
        let token = sample_token(
            "platform-signing-secret-not-shared-with-master",
            "alice",
            3600,
        );
        let claims = decode_user_claims(&token).unwrap();
        assert_eq!(claims.sub, "alice");
        assert_eq!(claims.user_id, "user-1");
    }

    #[test]
    fn master_rejects_expired_claims_even_without_signature_check() {
        // jsonwebtoken default leeway is 60s; expire well beyond that.
        let token = sample_token("any-secret", "bob", -120);
        let err = decode_user_claims(&token).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("expired"));
    }
}

#[cfg(test)]
mod api_token_gate_tests {
    use super::{auth_middleware, bearer_claims, AppState};
    use crate::grpc_client::GrpcClient;
    use crate::handlers::TaskSubmitRateLimiter;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::{middleware, routing::get, Router};
    use std::sync::Arc;
    use tower::ServiceExt;

    fn state() -> AppState {
        AppState {
            file_host: None,
            grpc_client: GrpcClient::new("127.0.0.1:50051"),
            config: hivemind_config::HivemindConfig::default(),
            task_submit_limiter: Arc::new(tokio::sync::Mutex::new(TaskSubmitRateLimiter::new())),
        }
    }

    #[test]
    fn an_api_token_is_opaque_to_the_master_and_a_garbage_token_is_not() {
        let claims = bearer_claims("hmk_0123456789abcdef").unwrap();
        assert!(claims.sub.is_empty());
        assert!(claims.user_id.is_empty());
        assert!(bearer_claims("not-a-jwt").is_err());
    }

    #[tokio::test]
    async fn an_api_token_reaches_the_handler_and_a_garbage_token_does_not() {
        // The status route is one the gate skips, so the test does not depend on a reachable website.
        let app = Router::new()
            .route("/api/vpn/status", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn_with_state(state(), auth_middleware))
            .with_state(state());
        let call = |token: &str| {
            Request::builder()
                .uri("/api/vpn/status")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap()
        };
        let accepted = app
            .clone()
            .oneshot(call("hmk_0123456789abcdef"))
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::OK);
        let refused = app.oneshot(call("garbage")).await.unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn token_routes_refuse_a_request_without_a_bearer() {
        let app = crate::routes::create_router(state());
        for (method, uri) in [
            ("POST", "/api/tokens"),
            ("GET", "/api/tokens"),
            ("DELETE", "/api/tokens/00000000-0000-0000-0000-000000000000"),
            ("POST", "/api/jobs"),
            ("GET", "/api/jobs"),
            ("GET", "/api/jobs/00000000-0000-0000-0000-000000000000"),
            (
                "GET",
                "/api/jobs/00000000-0000-0000-0000-000000000000/items",
            ),
            (
                "POST",
                "/api/jobs/00000000-0000-0000-0000-000000000000/cancel",
            ),
            ("POST", "/api/allowance/claim"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri}"
            );
        }
    }
}

#[cfg(test)]
mod rate_limit_key_tests {
    use crate::handlers::rate_limit_key;
    use hivemind_models::Claims;

    fn claims(sub: &str) -> Claims {
        Claims {
            sub: sub.into(),
            user_id: String::new(),
            role: None,
            task_id: None,
            worker_id: None,
            exp: 0,
            iat: 0,
        }
    }

    #[test]
    fn a_jwt_caller_is_limited_by_its_account_and_an_api_token_by_its_own_digest() {
        assert_eq!(rate_limit_key(&claims("alice"), "jwt"), "alice");

        let first = rate_limit_key(&claims(""), "hmk_first");
        let second = rate_limit_key(&claims(""), "hmk_second");
        assert!(first.starts_with("api-token:"));
        assert_eq!(first.len(), "api-token:".len() + 64);
        assert_ne!(first, second);
        assert_eq!(first, rate_limit_key(&claims(""), "hmk_first"));
        assert!(
            !first.contains("hmk_first"),
            "the key must not contain the token"
        );
    }
}
