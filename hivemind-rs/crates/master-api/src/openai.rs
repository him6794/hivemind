//! OpenAI-compatible HTTP API (`/v1/models`, `/v1/chat/completions`, `/v1/completions`),
//! multi-device management (`/api/devices`), and public network status (`/api/network/status`).

use crate::handlers::AppState;
use crate::middleware::RawToken;
use crate::openai_request::{refusal, OtherOptions, Prompt};
use axum::{
    extract::{Extension, Path, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use hivemind_proto::{
    LlmChatMessage, LlmInferChunk, LlmInferRequest, LlmRoutingOptions, UpdateDeviceMetadataRequest,
};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;
use uuid::Uuid;

// =============================================================================
// OpenAI Request / Response Types & Error Mapping
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct OpenAiChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<MessageContent>,
}

/// Editors and chat front ends send either plain text or a list of typed parts.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Deserialize)]
pub struct ContentPart {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub text: String,
}

impl MessageContent {
    /// The text of the message, or the kind of the first part that is not text.
    fn into_text(self) -> Result<String, String> {
        match self {
            Self::Text(text) => Ok(text),
            Self::Parts(parts) => {
                let mut texts = Vec::with_capacity(parts.len());
                for part in parts {
                    if part.kind != "text" {
                        return Err(part.kind);
                    }
                    texts.push(part.text);
                }
                Ok(texts.join("\n"))
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ChatCompletionsRequest {
    pub model: String,
    pub messages: Vec<OpenAiChatMessage>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// The newer name of `max_tokens`; it wins when both are sent.
    #[serde(default)]
    pub max_completion_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub stop: Option<StopParam>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(flatten)]
    pub other: OtherOptions,
}

#[derive(Debug, Deserialize)]
pub struct LegacyCompletionsRequest {
    pub model: String,
    pub prompt: Prompt,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub stop: Option<StopParam>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(flatten)]
    pub other: OtherOptions,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum StopParam {
    Single(String),
    Multiple(Vec<String>),
}

impl StopParam {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::Single(s) => vec![s],
            Self::Multiple(v) => v,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct OpenAiErrorBody {
    pub error: OpenAiErrorDetail,
}

#[derive(Debug, Serialize)]
pub struct OpenAiErrorDetail {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: String,
    pub code: String,
}

pub fn openai_error_response(
    status: StatusCode,
    error_type: &str,
    code: &str,
    message: impl Into<String>,
) -> Response {
    (
        status,
        Json(OpenAiErrorBody {
            error: OpenAiErrorDetail {
                message: message.into(),
                error_type: error_type.to_owned(),
                code: code.to_owned(),
            },
        }),
    )
        .into_response()
}

fn is_insufficient_balance(status: &tonic::Status) -> bool {
    status.message().starts_with("insufficient CPT balance")
}

pub fn map_grpc_status_to_openai_error(status: &tonic::Status) -> Response {
    let (http_status, error_type, code) = match status.code() {
        tonic::Code::InvalidArgument => (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request",
        ),
        tonic::Code::Unauthenticated => (
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_api_key",
        ),
        tonic::Code::PermissionDenied => (
            StatusCode::FORBIDDEN,
            "permission_error",
            "permission_denied",
        ),
        tonic::Code::NotFound => (StatusCode::NOT_FOUND, "not_found_error", "model_not_found"),
        // Every Worker is busy: worth trying again, unlike an account without enough CPT.
        tonic::Code::ResourceExhausted => (
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limit_exceeded",
        ),
        tonic::Code::FailedPrecondition if is_insufficient_balance(status) => (
            StatusCode::PAYMENT_REQUIRED,
            "insufficient_quota",
            "insufficient_quota",
        ),
        tonic::Code::FailedPrecondition => (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "failed_precondition",
        ),
        tonic::Code::Unavailable | tonic::Code::DeadlineExceeded => (
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            "upstream_unavailable",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "internal_error",
        ),
    };
    openai_error_response(http_status, error_type, code, status.message())
}

// =============================================================================
// X-Hivemind-* Routing & Privacy Disclosure Headers
// =============================================================================

pub fn parse_routing_headers(headers: &HeaderMap) -> LlmRoutingOptions {
    let get = |name: &str| -> String {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };

    let target_worker_ids = get("x-hivemind-target-workers")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();

    let own_devices_only = matches!(
        get("x-hivemind-own-devices-only")
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );

    LlmRoutingOptions {
        route_mode: get("x-hivemind-route-mode"),
        target_worker_id: get("x-hivemind-target-worker"),
        target_worker_ids,
        device_tag: get("x-hivemind-device-tag"),
        hardware_type: get("x-hivemind-hardware"),
        own_devices_only,
        trust_tier: get("x-hivemind-trust-tier"),
        overflow_policy: get("x-hivemind-overflow-policy"),
    }
}

fn attach_disclosure_headers(
    headers: &mut HeaderMap,
    data_privacy: &str,
    trust_tier: &str,
    execution_mode: &str,
    worker_id: &str,
    lan_direct: bool,
) {
    let insert = |map: &mut HeaderMap, name: &'static str, value: &str| {
        if !value.is_empty() {
            if let Ok(val) = HeaderValue::from_str(value) {
                map.insert(HeaderName::from_static(name), val);
            }
        }
    };
    insert(
        headers,
        "x-hivemind-data-privacy",
        if data_privacy.is_empty() {
            "public-unencrypted-to-worker"
        } else {
            data_privacy
        },
    );
    insert(headers, "x-hivemind-trust-tier", trust_tier);
    insert(headers, "x-hivemind-execution-mode", execution_mode);
    insert(headers, "x-hivemind-worker-id", worker_id);
    insert(
        headers,
        "x-hivemind-lan-direct",
        if lan_direct { "true" } else { "false" },
    );
}

/// Sets one response header when the value is not empty and is a valid header value.
fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if !value.is_empty() {
        if let Ok(val) = HeaderValue::from_str(value) {
            headers.insert(HeaderName::from_static(name), val);
        }
    }
}

fn unix_now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn format_chat_sse_chunk(chunk: &LlmInferChunk, created: i64) -> serde_json::Value {
    let finish_reason = if chunk.done {
        Some(if chunk.finish_reason.is_empty() {
            "stop".to_owned()
        } else {
            chunk.finish_reason.clone()
        })
    } else {
        None
    };

    let delta = if chunk.delta_content.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::json!({ "content": chunk.delta_content })
    };

    let mut payload = serde_json::json!({
        "id": format!("chatcmpl-{}", chunk.request_id),
        "object": "chat.completion.chunk",
        "created": created,
        "model": chunk.model_id,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }],
        "hivemind_worker_id": chunk.worker_id,
        "hivemind_trust_tier": chunk.trust_tier,
        "hivemind_data_privacy": chunk.data_privacy,
    });

    add_usage(&mut payload, chunk);
    payload
}

/// The last chunk says what the answer used.
fn add_usage(payload: &mut serde_json::Value, chunk: &LlmInferChunk) {
    if chunk.done && (chunk.prompt_tokens > 0 || chunk.completion_tokens > 0) {
        payload["usage"] = serde_json::json!({
            "prompt_tokens": chunk.prompt_tokens,
            "completion_tokens": chunk.completion_tokens,
            "total_tokens": chunk.prompt_tokens + chunk.completion_tokens,
        });
    }
}

pub fn format_legacy_sse_chunk(chunk: &LlmInferChunk, created: i64) -> serde_json::Value {
    let finish_reason = if chunk.done {
        Some(if chunk.finish_reason.is_empty() {
            "stop".to_owned()
        } else {
            chunk.finish_reason.clone()
        })
    } else {
        None
    };
    let mut payload = serde_json::json!({
        "id": format!("cmpl-{}", chunk.request_id),
        "object": "text_completion",
        "created": created,
        "model": chunk.model_id,
        "choices": [{
            "index": 0,
            "text": chunk.delta_content,
            "finish_reason": finish_reason,
        }],
        "hivemind_worker_id": chunk.worker_id,
    });
    add_usage(&mut payload, chunk);
    payload
}

/// How fast an answer arrived at this Master, network included.
struct StreamTiming {
    asked: Instant,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl StreamTiming {
    fn new(asked: Instant) -> Self {
        Self {
            asked,
            first: None,
            last: None,
        }
    }

    fn text_arrived(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    /// `None` before any text. The rate leaves out the first token, which the wait for the prompt belongs to.
    fn summary(&self, completion_tokens: u32) -> Option<serde_json::Value> {
        let (first, last) = (self.first?, self.last?);
        let seconds = last.duration_since(first).as_secs_f64();
        let rate = (completion_tokens > 1 && seconds > 0.0)
            .then(|| (f64::from(completion_tokens - 1) / seconds * 10.0).round() / 10.0);
        Some(serde_json::json!({
            "time_to_first_token_ms": first.duration_since(self.asked).as_millis() as u64,
            "tokens_per_second": rate,
        }))
    }
}

fn stream_error(message: &str, code: &str) -> Event {
    let body = serde_json::json!({
        "error": { "message": message, "type": "stream_error", "code": code }
    });
    Event::default().data(body.to_string())
}

/// Passes an answer on as server-sent events. A failure is an `error` event, never a silent end.
async fn relay_sse<S>(
    mut answer: S,
    tx: mpsc::Sender<Result<Event, Infallible>>,
    format: fn(&LlmInferChunk, i64) -> serde_json::Value,
    asked: Instant,
) where
    S: tokio_stream::Stream<Item = Result<LlmInferChunk, tonic::Status>> + Unpin,
{
    let created = unix_now_secs();
    let mut timing = StreamTiming::new(asked);
    let mut begun = false;
    loop {
        // Dropping the answer stops the Worker, so a client that left does not pay for the rest.
        let item = tokio::select! {
            item = answer.next() => item,
            () = tx.closed() => return,
        };
        let chunk = match item {
            Some(Ok(chunk)) if chunk.error_message.is_empty() => chunk,
            Some(Ok(chunk)) => {
                let _ = tx
                    .send(Ok(stream_error(&chunk.error_message, "upstream_error")))
                    .await;
                return;
            }
            Some(Err(status)) => {
                let code = if is_insufficient_balance(&status) {
                    "insufficient_quota"
                } else {
                    "grpc_stream_error"
                };
                let _ = tx.send(Ok(stream_error(status.message(), code))).await;
                return;
            }
            None => {
                let message = "The answer ended before it was complete.";
                let _ = tx.send(Ok(stream_error(message, "incomplete"))).await;
                return;
            }
        };
        if !chunk.delta_content.is_empty() {
            timing.text_arrived(Instant::now());
        }
        let mut json = format(&chunk, created);
        // The first piece of a chat answer says who speaks.
        if !std::mem::replace(&mut begun, true) {
            if let Some(delta) = json["choices"][0]["delta"].as_object_mut() {
                delta.insert("role".into(), "assistant".into());
            }
        }
        if chunk.done {
            if let Some(summary) = timing.summary(chunk.completion_tokens) {
                json["hivemind_timing"] = summary;
            }
        }
        if tx
            .send(Ok(Event::default().data(json.to_string())))
            .await
            .is_err()
        {
            return;
        }
        if chunk.done {
            let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
            return;
        }
    }
}

fn sse_response(
    answer: tonic::Streaming<LlmInferChunk>,
    routing: &LlmRoutingOptions,
    format: fn(&LlmInferChunk, i64) -> serde_json::Value,
    asked: Instant,
) -> Response {
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(relay_sse(answer, tx, format, asked));
    let mut resp = Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    let private =
        routing.own_devices_only || routing.trust_tier.eq_ignore_ascii_case("tier0_private");
    attach_disclosure_headers(
        resp.headers_mut(),
        if private {
            "private-tier0"
        } else {
            "public-unencrypted-to-worker"
        },
        if routing.trust_tier.is_empty() {
            "tier1_public"
        } else {
            &routing.trust_tier
        },
        "stream",
        "",
        false,
    );
    resp
}

// =============================================================================
// HTTP Handlers
// =============================================================================

fn model_json(m: hivemind_proto::OnlineModelInfo, now: i64) -> serde_json::Value {
    serde_json::json!({
        "id": m.model_id,
        "object": "model",
        "created": now,
        "owned_by": "hivemind",
        "display_name": m.display_name,
        "quantization": m.quantization,
        "artifact_format": m.artifact_format,
        "context_length": m.context_length,
        "max_output_tokens": m.max_output_tokens,
        "input_cpt_per_million": m.input_cpt_per_million,
        "output_cpt_per_million": m.output_cpt_per_million,
        "online_workers": m.online_single_workers,
        "distributed_layer_replicas": m.distributed_layer_replicas,
        "distributed_complete": m.distributed_complete,
        "available_hardware": m.available_hardware,
        "available_formats": m.available_formats,
    })
}

pub async fn list_models(
    State(state): State<AppState>,
    Extension(RawToken(token)): Extension<RawToken>,
    headers: HeaderMap,
) -> Response {
    let routing = parse_routing_headers(&headers);
    let mut grpc = state.grpc_client.clone();
    match grpc
        .list_online_models(&token, routing.own_devices_only)
        .await
    {
        Ok(resp) => {
            let now = unix_now_secs();
            // Only models a Worker can serve right now are listed, so a client never picks a model routing cannot reach.
            let data = resp
                .models
                .into_iter()
                .filter(|m| m.online_single_workers > 0)
                .map(|m| model_json(m, now))
                .collect::<Vec<_>>();
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "object": "list",
                    "data": data,
                })),
            )
                .into_response()
        }
        Err(status) => map_grpc_status_to_openai_error(&status),
    }
}

/// One model by its id, in the form `list_models` gives.
pub async fn get_model(
    State(state): State<AppState>,
    Extension(RawToken(token)): Extension<RawToken>,
    Path(model_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let own_devices_only = parse_routing_headers(&headers).own_devices_only;
    let mut grpc = state.grpc_client.clone();
    match grpc.list_online_models(&token, own_devices_only).await {
        Ok(resp) => match resp
            .models
            .into_iter()
            .find(|m| m.model_id == model_id && m.online_single_workers > 0)
        {
            Some(model) => Json(model_json(model, unix_now_secs())).into_response(),
            None => openai_error_response(
                StatusCode::NOT_FOUND,
                "not_found_error",
                "model_not_found",
                format!("No Worker offers the model `{model_id}` at the moment."),
            ),
        },
        Err(status) => map_grpc_status_to_openai_error(&status),
    }
}

pub async fn chat_completions(
    State(state): State<AppState>,
    Extension(RawToken(token)): Extension<RawToken>,
    headers: HeaderMap,
    Json(body): Json<ChatCompletionsRequest>,
) -> Response {
    if body.model.trim().is_empty() {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing_model",
            "Field `model` must not be empty.",
        );
    }
    if body.messages.is_empty() {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing_messages",
            "Field `messages` must contain at least one message.",
        );
    }

    if let Some((option, reason)) = body.other.unsupported() {
        return refusal(option, reason);
    }
    let stream = body.stream.unwrap_or(false);

    let mut messages = Vec::with_capacity(body.messages.len());
    for message in body.messages {
        let content = match message.content.map(MessageContent::into_text) {
            None => String::new(),
            Some(Ok(text)) => text,
            Some(Err(kind)) => {
                return openai_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "unsupported_content",
                    format!("Message parts of type `{kind}` are not supported; send text."),
                )
            }
        };
        messages.push(LlmChatMessage {
            // The newer name of the system role; model templates know only the older one.
            role: if message.role == "developer" {
                "system".to_owned()
            } else {
                message.role
            },
            content,
        });
    }

    let request_id = Uuid::new_v4().to_string();
    let routing = parse_routing_headers(&headers);
    let rpc_req = LlmInferRequest {
        token,
        request_id: request_id.clone(),
        model_id: body.model.clone(),
        messages,
        prompt: String::new(),
        max_tokens: body
            .max_completion_tokens
            .or(body.max_tokens)
            .unwrap_or(512),
        temperature: body.temperature.unwrap_or(0.7),
        top_p: body.top_p.unwrap_or(0.95),
        stop: body.stop.map(StopParam::into_vec).unwrap_or_default(),
        stream,
        routing: Some(routing.clone()),
    };

    let mut grpc = state.grpc_client.clone();
    let created = unix_now_secs();
    let asked = Instant::now();

    if stream {
        match grpc.llm_infer_stream(rpc_req).await {
            Ok(stream) => sse_response(stream, &routing, format_chat_sse_chunk, asked),
            Err(status) => map_grpc_status_to_openai_error(&status),
        }
    } else {
        match grpc.llm_infer(rpc_req).await {
            Ok(res) => {
                let mut resp = (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "id": format!("chatcmpl-{}", res.request_id),
                        "object": "chat.completion",
                        "created": created,
                        "model": res.model_id,
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": res.content,
                            },
                            "finish_reason": if res.finish_reason.is_empty() { "stop" } else { &res.finish_reason },
                        }],
                        "usage": {
                            "prompt_tokens": res.prompt_tokens,
                            "completion_tokens": res.completion_tokens,
                            "total_tokens": res.prompt_tokens + res.completion_tokens,
                        },
                        "hivemind": {
                            "charged_cpt": res.charged_cpt,
                            "worker_id": res.worker_id,
                            "worker_chain": res.worker_chain,
                            "execution_mode": res.execution_mode,
                            "trust_tier": res.trust_tier,
                            "data_privacy": res.data_privacy,
                            "lan_direct": res.lan_direct,
                            "quantization": res.quantization,
                            "backend_id": res.backend_id,
                            "max_output_tokens": res.max_output_tokens,
                        }
                    })),
                )
                    .into_response();
                attach_disclosure_headers(
                    resp.headers_mut(),
                    &res.data_privacy,
                    &res.trust_tier,
                    &res.execution_mode,
                    &res.worker_id,
                    res.lan_direct,
                );
                insert_header(
                    resp.headers_mut(),
                    "x-hivemind-quantization",
                    &res.quantization,
                );
                resp
            }
            Err(status) => map_grpc_status_to_openai_error(&status),
        }
    }
}

pub async fn legacy_completions(
    State(state): State<AppState>,
    Extension(RawToken(token)): Extension<RawToken>,
    headers: HeaderMap,
    Json(body): Json<LegacyCompletionsRequest>,
) -> Response {
    if body.model.trim().is_empty() {
        return openai_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing_model",
            "Field `model` must not be empty.",
        );
    }

    if let Some((option, reason)) = body.other.unsupported() {
        return refusal(option, reason);
    }
    let stream = body.stream.unwrap_or(false);
    let Some(prompt) = body.prompt.into_text() else {
        return refusal(
            "prompt",
            "Send one text; several prompts need several requests.",
        );
    };

    let request_id = Uuid::new_v4().to_string();
    let routing = parse_routing_headers(&headers);
    let rpc_req = LlmInferRequest {
        token,
        request_id,
        model_id: body.model,
        messages: Vec::new(),
        prompt,
        max_tokens: body.max_tokens.unwrap_or(512),
        temperature: body.temperature.unwrap_or(0.7),
        top_p: body.top_p.unwrap_or(0.95),
        stop: body.stop.map(StopParam::into_vec).unwrap_or_default(),
        stream,
        routing: Some(routing.clone()),
    };

    let mut grpc = state.grpc_client.clone();
    let created = unix_now_secs();
    let asked = Instant::now();

    if stream {
        match grpc.llm_infer_stream(rpc_req).await {
            Ok(stream) => sse_response(stream, &routing, format_legacy_sse_chunk, asked),
            Err(status) => map_grpc_status_to_openai_error(&status),
        }
    } else {
        match grpc.llm_infer(rpc_req).await {
            Ok(res) => {
                let mut resp = (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "id": format!("cmpl-{}", res.request_id),
                        "object": "text_completion",
                        "created": created,
                        "model": res.model_id,
                        "choices": [{
                            "index": 0,
                            "text": res.content,
                            "finish_reason": if res.finish_reason.is_empty() { "stop" } else { &res.finish_reason },
                        }],
                        "usage": {
                            "prompt_tokens": res.prompt_tokens,
                            "completion_tokens": res.completion_tokens,
                            "total_tokens": res.prompt_tokens + res.completion_tokens,
                        }
                    })),
                )
                    .into_response();
                attach_disclosure_headers(
                    resp.headers_mut(),
                    &res.data_privacy,
                    &res.trust_tier,
                    &res.execution_mode,
                    &res.worker_id,
                    res.lan_direct,
                );
                resp
            }
            Err(status) => map_grpc_status_to_openai_error(&status),
        }
    }
}

// =============================================================================
// Multi-Device Metadata & Public Network Status Endpoints
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct UpdateDeviceMetadataBody {
    #[serde(default)]
    pub alias: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub trust_tier: String,
    #[serde(default)]
    pub overflow_policy: String,
    #[serde(default)]
    pub lan_endpoint: String,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub remove_device: bool,
}

pub async fn list_account_devices(
    State(state): State<AppState>,
    Extension(RawToken(token)): Extension<RawToken>,
) -> Response {
    let mut grpc = state.grpc_client.clone();
    match grpc.list_account_devices(&token).await {
        Ok(resp) => {
            let devices = resp
                .devices
                .into_iter()
                .map(|d| {
                    serde_json::json!({
                        "worker_id": d.worker_id,
                        "owner": d.owner,
                        "alias": d.alias,
                        "tags": d.tags,
                        "role": d.role,
                        "status": d.status,
                        "trust_tier": d.trust_tier,
                        "overflow_policy": d.overflow_policy,
                        "lan_endpoint": d.lan_endpoint,
                        "paused": d.paused,
                        "hardware_type": d.hardware_type,
                        "loaded_models": d.loaded_models,
                    })
                })
                .collect::<Vec<_>>();
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "success": resp.success,
                    "devices": devices,
                })),
            )
                .into_response()
        }
        Err(status) => map_grpc_status_to_openai_error(&status),
    }
}

pub async fn update_device_metadata(
    State(state): State<AppState>,
    Extension(RawToken(token)): Extension<RawToken>,
    Path(worker_id): Path<String>,
    Json(body): Json<UpdateDeviceMetadataBody>,
) -> Response {
    let mut grpc = state.grpc_client.clone();
    let req = UpdateDeviceMetadataRequest {
        token,
        worker_id,
        alias: body.alias,
        tags: body.tags,
        role: body.role,
        trust_tier: body.trust_tier,
        overflow_policy: body.overflow_policy,
        lan_endpoint: body.lan_endpoint,
        paused: body.paused,
        remove_device: body.remove_device,
    };
    match grpc.update_device_metadata(req).await {
        Ok(resp) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "success": resp.success,
                "status_message": resp.status_message,
            })),
        )
            .into_response(),
        Err(status) => map_grpc_status_to_openai_error(&status),
    }
}

pub async fn get_public_network_status(State(state): State<AppState>) -> Response {
    let mut grpc = state.grpc_client.clone();
    match grpc.get_public_network_status().await {
        Ok(resp) => {
            let models = resp
                .models
                .into_iter()
                .map(|m| {
                    serde_json::json!({
                        "model_id": m.model_id,
                        "display_name": m.display_name,
                        "online_workers": m.online_workers,
                        "min_layer_replicas": m.min_layer_replicas,
                        "layer_coverage_complete": m.layer_coverage_complete,
                        "avg_ttft_ms": m.avg_ttft_ms,
                    })
                })
                .collect::<Vec<_>>();
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "success": resp.success,
                    "total_online_devices": resp.total_online_devices,
                    "private_pool_devices": resp.private_pool_devices,
                    "public_pool_devices": resp.public_pool_devices,
                    "avg_latency_ms": resp.avg_latency_ms,
                    "success_rate": resp.success_rate,
                    "models": models,
                    "updated_at": resp.updated_at,
                })),
            )
                .into_response()
        }
        Err(status) => map_grpc_status_to_openai_error(&status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grpc_client::GrpcClient;
    use crate::handlers::TaskSubmitRateLimiter;
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::Arc;
    use tower::ServiceExt;

    #[test]
    fn parse_routing_headers_extracts_all_hivemind_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-hivemind-route-mode", HeaderValue::from_static("manual"));
        headers.insert(
            "x-hivemind-target-worker",
            HeaderValue::from_static("w-gpu-0"),
        );
        headers.insert(
            "x-hivemind-target-workers",
            HeaderValue::from_static("w-1, w-2 , w-3"),
        );
        headers.insert("x-hivemind-device-tag", HeaderValue::from_static("studio"));
        headers.insert("x-hivemind-hardware", HeaderValue::from_static("gpu"));
        headers.insert(
            "x-hivemind-own-devices-only",
            HeaderValue::from_static("true"),
        );
        headers.insert(
            "x-hivemind-trust-tier",
            HeaderValue::from_static("tier0_private"),
        );
        headers.insert(
            "x-hivemind-overflow-policy",
            HeaderValue::from_static("strict_private"),
        );

        let parsed = parse_routing_headers(&headers);
        assert_eq!(parsed.route_mode, "manual");
        assert_eq!(parsed.target_worker_id, "w-gpu-0");
        assert_eq!(parsed.target_worker_ids, vec!["w-1", "w-2", "w-3"]);
        assert_eq!(parsed.device_tag, "studio");
        assert_eq!(parsed.hardware_type, "gpu");
        assert!(parsed.own_devices_only);
        assert_eq!(parsed.trust_tier, "tier0_private");
        assert_eq!(parsed.overflow_policy, "strict_private");
    }

    #[test]
    fn sse_chunk_formatter_emits_openai_delta_and_usage_on_done() {
        let chunk = LlmInferChunk {
            request_id: "req-42".to_owned(),
            model_id: "qwen2.5-7b".to_owned(),
            delta_content: "Hello".to_owned(),
            done: false,
            finish_reason: String::new(),
            prompt_tokens: 0,
            completion_tokens: 0,
            charged_cpt: 0,
            worker_id: "w-1".to_owned(),
            worker_chain: vec![],
            execution_mode: "single".to_owned(),
            trust_tier: "tier0_private".to_owned(),
            data_privacy: "private-tier0".to_owned(),
            lan_direct: true,
            error_message: String::new(),
        };
        let v = format_chat_sse_chunk(&chunk, 1_700_000_000);
        assert_eq!(v["object"], "chat.completion.chunk");
        assert_eq!(v["choices"][0]["delta"]["content"], "Hello");
        assert!(v["choices"][0]["finish_reason"].is_null());

        let done_chunk = LlmInferChunk {
            delta_content: String::new(),
            done: true,
            finish_reason: "stop".to_owned(),
            prompt_tokens: 12,
            completion_tokens: 34,
            ..chunk
        };
        let vd = format_chat_sse_chunk(&done_chunk, 1_700_000_000);
        assert_eq!(vd["choices"][0]["finish_reason"], "stop");
        assert_eq!(vd["usage"]["total_tokens"], 46);
    }

    async fn relayed(items: Vec<Result<LlmInferChunk, tonic::Status>>) -> String {
        let (tx, rx) = mpsc::channel(32);
        relay_sse(
            tokio_stream::iter(items),
            tx,
            format_chat_sse_chunk,
            Instant::now(),
        )
        .await;
        let body = Sse::new(ReceiverStream::new(rx))
            .into_response()
            .into_body();
        String::from_utf8(axum::body::to_bytes(body, 1 << 20).await.unwrap().to_vec()).unwrap()
    }

    fn piece(text: &str) -> LlmInferChunk {
        LlmInferChunk {
            delta_content: text.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_streamed_answer_never_ends_silently() {
        let done = Ok(LlmInferChunk {
            done: true,
            prompt_tokens: 3,
            completion_tokens: 2,
            ..Default::default()
        });
        let whole = relayed(vec![Ok(piece("a")), Ok(piece("b")), done]).await;
        assert_eq!(whole.matches("\"role\":\"assistant\"").count(), 1);
        assert!(whole.contains("time_to_first_token_ms") && whole.contains("tokens_per_second"));
        assert!(whole.contains("\"total_tokens\":5") && whole.trim_end().ends_with("[DONE]"));

        let cut = relayed(vec![Ok(piece("a"))]).await;
        assert!(cut.contains("\"code\":\"incomplete\"") && !cut.contains("[DONE]"));
        let broke = tonic::Status::failed_precondition("insufficient CPT balance: 1");
        let refused = relayed(vec![Err(broke)]).await;
        assert!(refused.contains("\"code\":\"insufficient_quota\""));
    }

    #[tokio::test]
    async fn an_answer_nobody_reads_is_dropped_at_once() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let silent = tokio_stream::pending::<Result<LlmInferChunk, tonic::Status>>();
        let relay = relay_sse(silent, tx, format_chat_sse_chunk, Instant::now());
        tokio::time::timeout(std::time::Duration::from_secs(5), relay)
            .await
            .expect("the relay stops when the client is gone");
    }

    #[test]
    fn the_token_rate_leaves_out_the_wait_for_the_first_token() {
        let asked = Instant::now();
        let at = |ms| asked + std::time::Duration::from_millis(ms);
        let mut timing = StreamTiming::new(asked);
        assert!(timing.summary(5).is_none());
        timing.text_arrived(at(4000));
        assert!(timing.summary(1).unwrap()["tokens_per_second"].is_null());
        timing.text_arrived(at(6000));
        let summary = timing.summary(21).unwrap();
        assert_eq!(summary["time_to_first_token_ms"], 4000);
        assert_eq!(summary["tokens_per_second"], 10.0);
    }

    #[test]
    fn message_content_is_text_or_text_parts() {
        let text = |json: &str| {
            serde_json::from_str::<OpenAiChatMessage>(json)
                .unwrap()
                .content
                .map(MessageContent::into_text)
        };
        assert_eq!(
            text(r#"{"role":"user","content":"a"}"#),
            Some(Ok("a".into()))
        );
        assert_eq!(text(r#"{"role":"assistant","content":null}"#), None);
        assert_eq!(
            text(
                r#"{"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}"#
            ),
            Some(Ok("a\nb".into()))
        );
        assert_eq!(
            text(r#"{"role":"user","content":[{"type":"image_url","image_url":{"url":"x"}}]}"#),
            Some(Err("image_url".into()))
        );
    }

    #[test]
    fn an_empty_balance_and_busy_workers_are_different_errors() {
        let status = |status: tonic::Status| map_grpc_status_to_openai_error(&status).status();
        assert_eq!(
            status(tonic::Status::failed_precondition(
                "insufficient CPT balance: need 5"
            )),
            StatusCode::PAYMENT_REQUIRED
        );
        assert_eq!(
            status(tonic::Status::failed_precondition(
                "no model catalog published"
            )),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(tonic::Status::resource_exhausted("busy")),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn openai_chat_rejects_empty_model_with_openai_error_schema() {
        let state = AppState {
            file_host: None,
            grpc_client: GrpcClient::new("127.0.0.1:50051"),
            config: hivemind_config::HivemindConfig::for_test(),
            task_submit_limiter: Arc::new(tokio::sync::Mutex::new(TaskSubmitRateLimiter::new())),
        };
        let app = axum::Router::new()
            .route(
                "/v1/chat/completions",
                axum::routing::post(chat_completions),
            )
            .with_state(state);

        let req = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(RawToken("hmk_test_api_key_123".into()))
            .body(Body::from(
                r#"{"model":"","messages":[{"role":"user","content":"hi"}]}"#,
            ))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"]["type"], "invalid_request_error");
        assert_eq!(json["error"]["code"], "missing_model");
    }

    #[tokio::test]
    async fn openai_routes_require_bearer_auth() {
        let config = hivemind_config::HivemindConfig::for_test();
        let app = crate::routes::create_router(AppState {
            file_host: None,
            grpc_client: GrpcClient::new("127.0.0.1:50051"),
            config,
            task_submit_limiter: Arc::new(tokio::sync::Mutex::new(TaskSubmitRateLimiter::new())),
        });
        for (method, uri) in [("GET", "/v1/models"), ("POST", "/v1/chat/completions")] {
            let resp = app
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
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }
}
