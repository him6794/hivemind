//! Browser sign-in for the Worker and the Master app: PKCE values and the one-time code exchange.
//!
//! An authorization attempt holds a random `state` and a PKCE `code_verifier`.
//! The browser returns a one-time code to the app's loopback callback, and the
//! app trades that code plus the verifier for the account token. The exchange
//! runs server to server, so the token never passes through the browser.
//! The attempt slot that holds these values lives in `web_auth_slot`.

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;

/// The website route that redeems a Worker's one-time code.
const WORKER_EXCHANGE_PATH: &str = "/api/worker-exchange";
/// The website route that redeems a Master's one-time code.
const MASTER_EXCHANGE_PATH: &str = "/api/master-exchange";

/// Account token and username from a completed browser authorization.
#[derive(Clone, PartialEq, Eq)]
pub struct WebAuthorization {
    pub token: String,
    pub username: String,
}

impl fmt::Debug for WebAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebAuthorization")
            .field("token", &"<redacted>")
            .field("username", &self.username)
            .finish()
    }
}

#[derive(Deserialize)]
struct ExchangeResponse {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    username: Option<String>,
}

/// Returns `bytes` bytes from the OS random source as unpadded base64url.
///
/// `web_auth_random_token(24)` gives a 32-character state, and
/// `web_auth_random_token(32)` gives a 43-character PKCE verifier.
pub fn web_auth_random_token(bytes: usize) -> String {
    let mut buffer = vec![0_u8; bytes];
    OsRng.fill_bytes(&mut buffer);
    URL_SAFE_NO_PAD.encode(buffer)
}

/// The S256 PKCE code challenge for `verifier` (RFC 7636, section 4.2).
pub fn web_auth_code_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Exchanges a Worker's one-time code and verifier for the account token.
///
/// `base` is the origin returned by `website_api_base`. Errors carry the HTTP
/// status only. The response body can contain the token, so it is never
/// included in an error message.
pub async fn website_exchange_worker_code(
    base: &str,
    code: &str,
    verifier: &str,
) -> Result<WebAuthorization> {
    exchange_code(base, WORKER_EXCHANGE_PATH, code, verifier).await
}

/// Exchanges a Master's one-time code and verifier for the account token.
/// The same rules as `website_exchange_worker_code` apply.
pub async fn website_exchange_master_code(
    base: &str,
    code: &str,
    verifier: &str,
) -> Result<WebAuthorization> {
    exchange_code(base, MASTER_EXCHANGE_PATH, code, verifier).await
}

async fn exchange_code(
    base: &str,
    exchange_path: &str,
    code: &str,
    verifier: &str,
) -> Result<WebAuthorization> {
    exchange_code_with(
        &crate::website_http_client()?,
        base,
        exchange_path,
        code,
        verifier,
    )
    .await
}

async fn exchange_code_with(
    client: &reqwest::Client,
    base: &str,
    exchange_path: &str,
    code: &str,
    verifier: &str,
) -> Result<WebAuthorization> {
    let response = client
        .post(format!("{base}{exchange_path}"))
        .json(&serde_json::json!({ "code": code, "code_verifier": verifier }))
        .send()
        .await
        .context("website-api sign-in exchange request failed")?;
    let status = response.status();
    let body = response
        .bytes()
        .await
        .context("website-api sign-in exchange response could not be read")?;
    if !status.is_success() {
        bail!(
            "website-api sign-in exchange returned HTTP {}",
            status.as_u16()
        );
    }
    let parsed: ExchangeResponse = serde_json::from_slice(&body)
        .map_err(|_| anyhow!("website-api sign-in exchange returned an unreadable body"))?;
    match (parsed.success, parsed.token, parsed.username) {
        (true, Some(token), Some(username)) if !token.is_empty() && !username.is_empty() => {
            Ok(WebAuthorization { token, username })
        }
        _ => bail!(
            "website-api sign-in exchange was rejected (HTTP {})",
            status.as_u16()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn code_challenge_matches_rfc7636_appendix_b_vector() {
        assert_eq!(
            web_auth_code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_have_contract_lengths_and_base64url_alphabet() {
        let state = web_auth_random_token(24);
        let verifier = web_auth_random_token(32);
        assert_eq!(state.len(), 32);
        assert_eq!(verifier.len(), 43);
        for value in [&state, &verifier] {
            assert!(value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'));
        }
        assert_ne!(verifier, web_auth_random_token(32));
    }

    #[test]
    fn authorization_debug_output_redacts_the_token() {
        let authorization = WebAuthorization {
            token: "account-token-value".into(),
            username: "alice".into(),
        };
        let rendered = format!("{authorization:?}");
        assert!(!rendered.contains("account-token-value"));
        assert!(rendered.contains("alice"));
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("test HTTP client should build")
    }

    /// True once the buffered bytes hold the full headers and the declared body.
    fn request_is_complete(received: &[u8]) -> bool {
        let Some(header_end) = received.windows(4).position(|window| window == b"\r\n\r\n") else {
            return false;
        };
        let headers = String::from_utf8_lossy(&received[..header_end]).to_ascii_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        received.len() >= header_end + 4 + content_length
    }

    /// Answers one request on a loopback listener and returns the raw request.
    async fn serve_one_response(
        status_line: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback listener should bind");
        let base = format!(
            "http://{}",
            listener
                .local_addr()
                .expect("loopback listener should report an address")
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("exchange should connect");
            let mut received = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request_is_complete(&received) {
                let read = socket
                    .read(&mut chunk)
                    .await
                    .expect("request should be readable");
                if read == 0 {
                    break;
                }
                received.extend_from_slice(&chunk[..read]);
            }
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("response should be writable");
            String::from_utf8_lossy(&received).into_owned()
        });
        (base, server)
    }

    #[tokio::test]
    async fn exchange_posts_code_and_verifier_and_returns_the_account() {
        let (base, server) = serve_one_response(
            "200 OK",
            r#"{"success":true,"token":"account-token-value","username":"alice"}"#,
        )
        .await;
        let authorization = exchange_code_with(
            &test_client(),
            &base,
            WORKER_EXCHANGE_PATH,
            "one-time-code",
            "verifier-value",
        )
        .await
        .expect("successful exchange should return the account");
        assert_eq!(authorization.token, "account-token-value");
        assert_eq!(authorization.username, "alice");
        let request = server.await.expect("server task should finish");
        assert!(request.starts_with("POST /api/worker-exchange "));
        assert!(request.contains(r#""code":"one-time-code""#));
        assert!(request.contains(r#""code_verifier":"verifier-value""#));
    }

    #[tokio::test]
    async fn master_exchange_uses_the_master_route() {
        let (base, server) = serve_one_response(
            "200 OK",
            r#"{"success":true,"token":"account-token-value","username":"alice"}"#,
        )
        .await;
        exchange_code_with(
            &test_client(),
            &base,
            MASTER_EXCHANGE_PATH,
            "one-time-code",
            "verifier-value",
        )
        .await
        .expect("successful exchange should return the account");
        let request = server.await.expect("server task should finish");
        assert!(request.starts_with("POST /api/master-exchange "));
    }

    #[tokio::test]
    async fn exchange_error_names_the_status_but_not_the_body() {
        let (base, server) = serve_one_response(
            "503 Service Unavailable",
            r#"{"success":false,"message":"detail-that-must-not-leak"}"#,
        )
        .await;
        let error = exchange_code_with(
            &test_client(),
            &base,
            WORKER_EXCHANGE_PATH,
            "code",
            "verifier",
        )
        .await
        .expect_err("non-2xx exchange must fail");
        let text = format!("{error:#}");
        assert!(text.contains("503"));
        assert!(!text.contains("detail-that-must-not-leak"));
        server.await.expect("server task should finish");
    }

    #[tokio::test]
    async fn exchange_rejects_unsuccessful_or_incomplete_bodies() {
        for body in [
            r#"{"success":false,"message":"no"}"#,
            r#"{"success":true,"username":"alice"}"#,
            r#"{"success":true,"token":"account-token-value","username":""}"#,
        ] {
            let (base, server) = serve_one_response("200 OK", body).await;
            let outcome = exchange_code_with(
                &test_client(),
                &base,
                WORKER_EXCHANGE_PATH,
                "code",
                "verifier",
            )
            .await;
            assert!(
                outcome.is_err(),
                "unsuccessful or incomplete body must be rejected"
            );
            server.await.expect("server task should finish");
        }
    }
}
