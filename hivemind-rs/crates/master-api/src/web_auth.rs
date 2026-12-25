//! Browser sign-in for the Master app, through the official website.
//!
//! The Master UI starts an attempt, opens the website's `/authorize-master` page, and polls
//! `/api/auth/status`. The website sends the browser back to this Master's loopback callback with a
//! one-time code. The Master trades the code and its PKCE verifier for the account token at the
//! website, server to server, and hands the token to the UI once. The token never passes through
//! the browser's address bar. The Worker app uses the same flow in its control API.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use axum::{
    extract::{rejection::QueryRejection, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use hivemind_client_runtime::web_auth_slot::{
    self as slot, CallbackDecision, WebAuthSlot, WebAuthStatus,
};
use hivemind_client_runtime::{self as client_runtime, ClientRole};
use hivemind_config::HivemindConfig;
use serde::{Deserialize, Serialize};

/// Stable code the Master UI reads when this Master is not connected to the website.
pub const WEBSITE_SIGN_IN_DISABLED_CODE: &str = "website_sign_in_disabled";

const CALLBACK_PAGE_TITLE: &str = "Hivemind Master";
const SIGN_IN_DONE_TEXT: &str = "授權完成。可以回到 Master 視窗，並關閉此頁面。";
const SIGN_IN_NOT_FOUND_MESSAGE: &str =
    "This sign-in link is invalid or was already used. Return to the Master window and start again.";

#[derive(Clone)]
pub struct MasterWebAuthState {
    slot: Arc<Mutex<WebAuthSlot>>,
    config: HivemindConfig,
}

impl MasterWebAuthState {
    fn slot(&self) -> MutexGuard<'_, WebAuthSlot> {
        self.slot.lock().unwrap_or_else(|err| err.into_inner())
    }
}

/// The sign-in routes. They sit outside the bearer-token middleware, because the browser has no
/// token until the flow completes. They carry their own state, so `AppState` does not change.
pub fn router(config: HivemindConfig) -> Router {
    let state = MasterWebAuthState {
        slot: Arc::new(Mutex::new(WebAuthSlot::default())),
        config,
    };
    Router::new()
        .route("/api/auth/start", post(start))
        .route("/api/auth/status", get(status))
        .route("/api/auth/callback", get(callback))
        .with_state(state)
}

#[derive(Serialize)]
struct StartResponse {
    success: bool,
    message: &'static str,
    authorize_url: String,
    /// Sent back as the bearer token of `/api/auth/status`.
    status_key: String,
}

#[derive(Serialize)]
struct ErrorResponse {
    success: bool,
    message: &'static str,
    /// A stable code the UI can act on. Omitted for errors the UI only shows as text.
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
}

#[derive(Serialize)]
struct StatusResponse {
    success: bool,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl StatusResponse {
    fn new(state: &'static str) -> Self {
        Self {
            success: true,
            state,
            username: None,
            token: None,
            message: None,
        }
    }
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Starts a browser sign-in and returns the website page the user opens.
async fn start(State(state): State<MasterWebAuthState>) -> Response {
    let Some(website_base) = client_runtime::website_api_base(&state.config, ClientRole::Master)
    else {
        return disabled_response();
    };
    let Some(port) = slot::control_callback_port(&state.config.server.master_http_addr) else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "The Master HTTP port is not valid for website sign-in.",
        );
    };
    let (authorize_url, status_key) = {
        let mut slot = state.slot();
        let url = begin_attempt(&mut slot, Instant::now(), &website_base, port);
        (url, slot.status_key().to_owned())
    };
    Json(StartResponse {
        success: true,
        message: "Continue the sign-in in your browser.",
        authorize_url,
        status_key,
    })
    .into_response()
}

/// Starts an attempt and returns the website page to open. Only the slot and the clock are used
/// here, so the URL shape can be tested without reading the environment.
fn begin_attempt(slot: &mut WebAuthSlot, now: Instant, website_base: &str, port: u16) -> String {
    let attempt_state = client_runtime::web_auth_random_token(24);
    let code_verifier = client_runtime::web_auth_random_token(32);
    let code_challenge = client_runtime::web_auth_code_challenge(&code_verifier);
    let authorize_url = slot::authorize_url(
        website_base,
        slot::AUTHORIZE_MASTER_PAGE,
        &slot::loopback_redirect_uri(port),
        &attempt_state,
        &code_challenge,
    );
    slot.begin(now, attempt_state, code_verifier);
    authorize_url
}

/// Receives the browser redirect from the website. The response is HTML because the browser
/// navigates here directly.
async fn callback(
    State(state): State<MasterWebAuthState>,
    query: Result<Query<CallbackQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return html_page(StatusCode::BAD_REQUEST, SIGN_IN_NOT_FOUND_MESSAGE);
    };
    let decision = state.slot().accept_callback(
        Instant::now(),
        query.state.as_deref().unwrap_or_default(),
        query.code.as_deref(),
        query.error.is_some(),
    );
    let exchange = match decision {
        CallbackDecision::NoMatch => {
            return html_page(StatusCode::BAD_REQUEST, SIGN_IN_NOT_FOUND_MESSAGE);
        }
        CallbackDecision::Failed { message } => {
            return html_page(StatusCode::BAD_REQUEST, message);
        }
        CallbackDecision::Exchange(exchange) => exchange,
    };
    // The lock is released before the network exchange starts.
    let authorization = match client_runtime::website_api_base(&state.config, ClientRole::Master) {
        Some(base) => match client_runtime::website_exchange_master_code(
            &base,
            &exchange.code,
            &exchange.code_verifier,
        )
        .await
        {
            Ok(authorization) => Some(authorization),
            Err(err) => {
                tracing::warn!("Master browser sign-in code exchange failed: {err}");
                None
            }
        },
        None => None,
    };
    let succeeded = authorization.is_some();
    let applied = state
        .slot()
        .finish_exchange(exchange.attempt_id, authorization);
    match (applied, succeeded) {
        (false, _) => html_page(StatusCode::BAD_REQUEST, SIGN_IN_NOT_FOUND_MESSAGE),
        (true, true) => html_page(StatusCode::OK, SIGN_IN_DONE_TEXT),
        (true, false) => html_page(StatusCode::BAD_GATEWAY, slot::WEB_AUTH_FAILED_MESSAGE),
    }
}

/// Reports the sign-in state to the UI. An authorized token is returned once; the next read
/// reports the slot as idle. The response is never cached, because it can carry a token.
///
/// Only the page that started the sign-in has the key. Anyone else sees an idle slot.
async fn status(State(state): State<MasterWebAuthState>, headers: HeaderMap) -> Response {
    let key = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "))
        .unwrap_or_default();
    let body = match state.slot().poll_status(Instant::now(), key) {
        WebAuthStatus::Idle => StatusResponse::new("idle"),
        WebAuthStatus::Pending => StatusResponse::new("pending"),
        WebAuthStatus::Authorized { token, username } => StatusResponse {
            username: Some(username),
            token: Some(token),
            ..StatusResponse::new("authorized")
        },
        WebAuthStatus::Failed { message } => StatusResponse {
            message: Some(message),
            ..StatusResponse::new("failed")
        },
    };
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn disabled_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse {
            success: false,
            message: "Website sign-in is disabled.",
            code: Some(WEBSITE_SIGN_IN_DISABLED_CODE),
        }),
    )
        .into_response()
}

fn error_response(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        Json(ErrorResponse {
            success: false,
            message,
            code: None,
        }),
    )
        .into_response()
}

fn html_page(status: StatusCode, message: &str) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
        ],
        slot::callback_page_html(CALLBACK_PAGE_TITLE, message),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body should be readable");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn begin_attempt_points_the_browser_at_the_master_page_with_a_loopback_callback() {
        let mut slot = WebAuthSlot::default();
        let now = Instant::now();
        let url = begin_attempt(&mut slot, now, "https://hivemind.example", 8082);
        assert!(url.starts_with(
            "https://hivemind.example/authorize-master?redirect_uri=http%3A%2F%2F127.0.0.1%3A8082%2Fapi%2Fauth%2Fcallback&state="
        ));
        assert!(url.contains("&code_challenge="));
        let key = slot.status_key().to_owned();
        assert_eq!(slot.poll_status(now, &key), WebAuthStatus::Pending);
    }

    #[tokio::test]
    async fn disabled_answer_carries_the_code_the_ui_reads() {
        let response = disabled_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value =
            serde_json::from_str(&body_text(response).await).expect("body should be JSON");
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], WEBSITE_SIGN_IN_DISABLED_CODE);
    }

    #[tokio::test]
    async fn status_is_idle_and_uncacheable_before_any_attempt() {
        let app = router(HivemindConfig::for_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/auth/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let body: serde_json::Value =
            serde_json::from_str(&body_text(response).await).expect("body should be JSON");
        assert_eq!(body["state"], "idle");
        assert!(body.get("token").is_none());
    }

    #[tokio::test]
    async fn callback_with_an_unknown_state_is_refused_without_echoing_the_code() {
        let app = router(HivemindConfig::for_test());
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/auth/callback?code=code-secret&state=forged-state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let page = body_text(response).await;
        assert!(page.contains("Return to the Master window"));
        assert!(!page.contains("code-secret"));
    }
}
