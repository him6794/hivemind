//! What the OpenAI-compatible routes accept, and the shape of every refusal.
//!
//! An option that would change the answer is refused when it cannot be honoured. Options that
//! only tune it, and tools a model is free not to call, are left out silently, because editors
//! send them with every request.

use crate::openai::openai_error_response;
use axum::{
    body::to_bytes,
    extract::Request,
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::Value;

const MAX_ERROR_BYTES: usize = 64 * 1024;

/// The options beyond those a Worker understands, read only to refuse what cannot be done.
#[derive(Debug, Default, Deserialize)]
pub struct OtherOptions {
    n: Option<u32>,
    best_of: Option<u32>,
    echo: Option<bool>,
    suffix: Option<String>,
    /// `true` for chat, a number for completions.
    logprobs: Option<Value>,
    response_format: Option<Value>,
    tool_choice: Option<Value>,
    function_call: Option<Value>,
}

impl OtherOptions {
    /// The first option that cannot be honoured, with the reason.
    pub fn unsupported(&self) -> Option<(&'static str, &'static str)> {
        let kind = |value: &Option<Value>| {
            value.as_ref().map(|value| {
                value
                    .get("type")
                    .unwrap_or(value)
                    .as_str()
                    .unwrap_or("other")
                    .to_owned()
            })
        };
        let must_call = |value: &Option<Value>| {
            value.is_some() && !matches!(kind(value).as_deref(), Some("auto" | "none"))
        };
        if self.n.is_some_and(|n| n != 1) || self.best_of.is_some_and(|n| n > 1) {
            Some((
                "n",
                "One answer is given per request; send several requests.",
            ))
        } else if self.echo == Some(true) {
            Some(("echo", "The prompt cannot be repeated in the answer."))
        } else if self.suffix.as_deref().is_some_and(|s| !s.is_empty()) {
            Some(("suffix", "Text cannot be inserted before a suffix."))
        } else if self
            .logprobs
            .as_ref()
            .is_some_and(|v| !matches!(v, Value::Bool(false) | Value::Null))
        {
            Some(("logprobs", "Token probabilities are not available."))
        } else if self.response_format.is_some()
            && kind(&self.response_format).as_deref() != Some("text")
        {
            Some((
                "response_format",
                "Only text answers are available; ask for JSON in the prompt.",
            ))
        } else if must_call(&self.tool_choice) || must_call(&self.function_call) {
            Some(("tool_choice", "Models cannot be made to call a tool."))
        } else {
            None
        }
    }
}

/// `prompt` is one text, or a list holding one text.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Prompt {
    Text(String),
    List(Vec<Value>),
}

impl Prompt {
    pub fn into_text(self) -> Option<String> {
        match self {
            Self::Text(text) => Some(text),
            Self::List(mut list) if list.len() == 1 => match list.remove(0) {
                Value::String(text) => Some(text),
                _ => None,
            },
            Self::List(_) => None,
        }
    }
}

pub fn refusal(option: &str, reason: &str) -> Response {
    openai_error_response(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        "unsupported_parameter",
        format!("`{option}` is not supported: {reason}"),
    )
}

/// Gives every failure on these routes the error object OpenAI clients read, including the ones
/// from before a handler runs: a missing token, a body that is not valid JSON, a wrong method.
pub async fn openai_errors(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    let status = response.status();
    if !status.is_client_error() && !status.is_server_error() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = to_bytes(body, MAX_ERROR_BYTES).await.unwrap_or_default();
    let json = serde_json::from_slice::<Value>(&bytes).ok();
    if json.as_ref().is_some_and(|json| json["error"].is_object()) {
        return (parts, bytes).into_response();
    }
    let told = json
        .as_ref()
        .and_then(|json| json["message"].as_str().or(json["status_message"].as_str()))
        .map(str::to_owned)
        .or_else(|| {
            json.is_none()
                .then(|| String::from_utf8_lossy(&bytes).into_owned())
        })
        .filter(|text| !text.trim().is_empty());
    // The JSON reader answers 422 for a wrong field; OpenAI clients expect 400.
    let status = match status {
        StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
        other => other,
    };
    let (kind, code, usual) = match status {
        StatusCode::UNAUTHORIZED => (
            "authentication_error",
            "invalid_api_key",
            "Send a valid API token as `Authorization: Bearer …`.",
        ),
        StatusCode::METHOD_NOT_ALLOWED => (
            "invalid_request_error",
            "method_not_allowed",
            "This address does not take that HTTP method.",
        ),
        status if status.is_client_error() => (
            "invalid_request_error",
            "invalid_request",
            "The request could not be read.",
        ),
        _ => (
            "service_unavailable",
            "upstream_unavailable",
            "The network cannot be reached at the moment.",
        ),
    };
    let reply = openai_error_response(status, kind, code, told.as_deref().unwrap_or(usual));
    // Headers such as `Allow` and `Retry-After` stay; those of the old body do not.
    parts.headers.remove("content-type");
    parts.headers.remove("content-length");
    let (mut new_parts, new_body) = reply.into_parts();
    new_parts.headers.extend(parts.headers);
    Response::from_parts(new_parts, new_body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grpc_client::GrpcClient;
    use crate::handlers::{AppState, TaskSubmitRateLimiter};
    use axum::body::Body;
    use std::sync::Arc;
    use tower::ServiceExt;

    #[test]
    fn options_are_refused_only_when_the_answer_would_be_wrong() {
        let refused = |json: &str| {
            serde_json::from_str::<OtherOptions>(json)
                .unwrap()
                .unsupported()
                .map(|(option, _)| option)
        };
        for fine in [
            "{}",
            r#"{"n":1,"logprobs":false,"response_format":{"type":"text"},"tool_choice":"auto"}"#,
            r#"{"n":null,"logprobs":null,"response_format":null,"tool_choice":null,"suffix":""}"#,
            r#"{"tools":[{"type":"function"}],"tool_choice":"none","seed":1,"user":"x"}"#,
        ] {
            assert_eq!(refused(fine), None, "{fine}");
        }
        for (json, option) in [
            (r#"{"n":2}"#, "n"),
            (r#"{"best_of":3}"#, "n"),
            (r#"{"echo":true}"#, "echo"),
            (r#"{"suffix":"x"}"#, "suffix"),
            (r#"{"logprobs":true}"#, "logprobs"),
            (r#"{"logprobs":2}"#, "logprobs"),
            (
                r#"{"response_format":{"type":"json_object"}}"#,
                "response_format",
            ),
            (r#"{"tool_choice":"required"}"#, "tool_choice"),
            (
                r#"{"tool_choice":{"type":"function","function":{"name":"f"}}}"#,
                "tool_choice",
            ),
            (r#"{"function_call":{"name":"f"}}"#, "tool_choice"),
        ] {
            assert_eq!(refused(json), Some(option), "{json}");
        }
    }

    #[test]
    fn a_prompt_is_one_text() {
        let text = |json: &str| serde_json::from_str::<Prompt>(json).unwrap().into_text();
        assert_eq!(text(r#""a""#).as_deref(), Some("a"));
        assert_eq!(text(r#"["a"]"#).as_deref(), Some("a"));
        assert_eq!(text(r#"["a","b"]"#), None);
        assert_eq!(text("[1,2]"), None);
        assert_eq!(text("[]"), None);
    }

    #[tokio::test]
    async fn every_failure_is_an_openai_error_object() {
        let state = AppState {
            file_host: None,
            grpc_client: GrpcClient::new("127.0.0.1:9"),
            config: hivemind_config::HivemindConfig::for_test(),
            task_submit_limiter: Arc::new(tokio::sync::Mutex::new(TaskSubmitRateLimiter::new())),
        };
        let chat = "/v1/chat/completions";
        let whole = crate::routes::create_router(state.clone());
        // With a token the real router would ask the sign-in website, so those cases start behind it.
        let signed_in = crate::routes::openai_routes()
            .layer(axum::Extension(crate::middleware::RawToken("hmk_x".into())))
            .layer(axum::middleware::from_fn(openai_errors))
            .with_state(state);
        for (method, uri, has_token, body, status, code) in [
            ("POST", chat, false, "{}", 401, "invalid_api_key"),
            ("GET", "/v1/models", false, "", 401, "invalid_api_key"),
            ("POST", chat, true, "{", 400, "invalid_request"),
            (
                "POST",
                chat,
                true,
                r#"{"model":"m"}"#,
                400,
                "invalid_request",
            ),
            (
                "POST",
                chat,
                true,
                r#"{"model":"m","messages":[{"role":"user","content":"a"}],"n":2}"#,
                400,
                "unsupported_parameter",
            ),
            (
                "POST",
                "/v1/completions",
                true,
                r#"{"model":"m","prompt":["a","b"]}"#,
                400,
                "unsupported_parameter",
            ),
            ("GET", chat, true, "", 405, "method_not_allowed"),
            ("GET", "/v1/models/m", true, "", 503, "upstream_unavailable"),
        ] {
            let request = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let app = if has_token { &signed_in } else { &whole };
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status().as_u16(), status, "{method} {uri} {body}");
            let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
            let json: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["error"]["code"], code, "{method} {uri} {json}");
            assert!(!json["error"]["message"].as_str().unwrap().is_empty());
        }
    }
}
