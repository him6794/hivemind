//! The gRPC surface a Worker exposes to Nodepool for the models it hosts.

#![allow(clippy::result_large_err)]

use crate::host::{seed_for, HostError, InferInput, LlmHost, SamplingParams, StreamEvent};
use crate::layer_run::{LayerEvent, LayerRequest, LayerRunner};
use crate::layers::{LayerDialer, LayerSlot};
use hivemind_auth::worker_execution::{
    llm_infer_task_id, llm_score_task_id, WorkerExecutionVerifier, WORKER_EXECUTION_ROLE,
};
use hivemind_llm_runtime::{
    ChatMessage, MAX_CHAT_MESSAGES, MAX_NEW_TOKENS, MAX_STOP_SEQUENCES, MAX_STOP_SEQUENCE_BYTES,
};
use hivemind_proto::worker_llm_service_server::WorkerLlmService;
use hivemind_proto::{
    LlmChatMessage, LlmScoredToken, LlmTokenLogprob, WorkerLlmInferChunk, WorkerLlmInferRequest,
    WorkerLlmInferResponse, WorkerLlmScoreRequest, WorkerLlmScoreResponse,
};
use std::pin::Pin;
use std::sync::Arc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use tonic::{Request, Response, Status};

const MAX_REQUEST_ID_BYTES: usize = 128;

/// Serves `WorkerLlmService`. Every call must carry a Nodepool-issued token bound to its
/// request id and to this Worker.
/// Answers whether this Worker takes new inference work right now (its sharing settings and resource
/// limits). A refused request gets `ResourceExhausted`, which Nodepool treats as "try another Worker".
pub type AdmissionCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// Reports the Worker ID this Worker registered under, or `None` before any registration.
pub type WorkerIdentitySource = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The host, once the Worker has started it. The gRPC surface is up before the models are, so the host is
/// set when it is ready; until then inference is refused as unavailable.
pub type HostSlot = Arc<std::sync::OnceLock<Arc<LlmHost>>>;

/// A slot that already holds `host`.
#[must_use]
pub fn ready_host_slot(host: Arc<LlmHost>) -> HostSlot {
    let slot = Arc::new(std::sync::OnceLock::new());
    let _ = slot.set(host);
    slot
}

pub struct WorkerLlmGrpcService {
    host: HostSlot,
    verifier: WorkerExecutionVerifier,
    worker_id: String,
    admission: Option<AdmissionCheck>,
    identity: Option<WorkerIdentitySource>,
    /// The layers this Worker holds of a shared model, and how it reaches the Workers with the others.
    layers: Option<(LayerSlot, LayerDialer)>,
}

impl WorkerLlmGrpcService {
    #[must_use]
    pub fn new(host: HostSlot, verifier: WorkerExecutionVerifier, worker_id: String) -> Self {
        Self {
            host,
            verifier,
            worker_id,
            admission: None,
            identity: None,
            layers: None,
        }
    }

    /// Serves models shared with the account's other Workers too, from the layers in `slot`.
    #[must_use]
    pub fn with_layers(mut self, slot: LayerSlot, dialer: LayerDialer) -> Self {
        self.layers = Some((slot, dialer));
        self
    }

    /// Starts an answer whose later layers are on other Workers.
    async fn run_shared(
        &self,
        req: WorkerLlmInferRequest,
        input: InferInput,
        sampling: SamplingParams,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<LayerEvent, HostError>>, Status> {
        let (slot, dialer) = self
            .layers
            .as_ref()
            .ok_or_else(|| Status::unavailable("this worker does not share models"))?;
        let held = slot
            .get()
            .filter(|held| held.model_id == req.model_id && held.start == 0)
            .ok_or_else(|| {
                Status::unavailable("this worker no longer holds the first layers of this model")
            })?;
        let runner = LayerRunner {
            held,
            dialer: Arc::clone(dialer),
            verifier: self.verifier.clone(),
        };
        let request = LayerRequest {
            request_id: req.request_id,
            worker_id: self.current_worker_id(),
            hops: req.layer_hops,
            seed: seed_for(sampling.temperature),
            sampling,
            resume: req.resume_tokens,
        };
        runner.start(input, request).await.map_err(host_status)
    }

    /// Asks `check` before each new request. Without it every authorized request is admitted.
    #[must_use]
    pub fn with_admission(mut self, check: AdmissionCheck) -> Self {
        self.admission = Some(check);
        self
    }

    /// Takes the Worker ID from `source` once the Worker has registered. Nodepool routes inference to the ID
    /// a Worker registered under, so tokens and responses must name that ID, not the one given at startup.
    #[must_use]
    pub fn with_identity_source(mut self, source: WorkerIdentitySource) -> Self {
        self.identity = Some(source);
        self
    }

    /// The Worker ID that tokens must name and responses carry: the registered one when known.
    fn current_worker_id(&self) -> String {
        self.identity
            .as_ref()
            .and_then(|source| source())
            .unwrap_or_else(|| self.worker_id.clone())
    }

    fn admit(&self) -> Result<(), Status> {
        match &self.admission {
            Some(check) if !check() => Err(Status::resource_exhausted(
                "this Worker is not accepting new work right now",
            )),
            _ => Ok(()),
        }
    }

    /// Builds the service from the Worker execution public key PEM.
    pub fn from_public_key_pem(
        host: HostSlot,
        public_key_pem: &str,
        worker_id: String,
    ) -> anyhow::Result<Self> {
        let verifier = WorkerExecutionVerifier::from_pem(public_key_pem)?;
        Ok(Self::new(host, verifier, worker_id))
    }

    /// The started host. Inference waits for it: a Worker still loading its models answers unavailable, and
    /// Nodepool moves the request to another Worker.
    fn host(&self) -> Result<&Arc<LlmHost>, Status> {
        self.host
            .get()
            .ok_or_else(|| Status::unavailable("this worker is still loading its models"))
    }

    /// Accepts only a worker-execution token for this request id and this Worker.
    fn authorize(&self, token: &str, request_id: &str) -> Result<(), Status> {
        self.authorize_task(token, &llm_infer_task_id(request_id))
    }

    fn authorize_task(&self, token: &str, task_id: &str) -> Result<(), Status> {
        let claims = self
            .verifier
            .decode(token)
            .map_err(|_| Status::unauthenticated("invalid worker execution token"))?;
        if claims.role.as_deref() != Some(WORKER_EXECUTION_ROLE) {
            return Err(Status::permission_denied("worker execution token required"));
        }
        if claims.task_id.as_deref() != Some(task_id) {
            return Err(Status::permission_denied(
                "token is not bound to this request",
            ));
        }
        let worker_id = self.current_worker_id();
        if claims.worker_id.as_deref() != Some(worker_id.as_str()) {
            return Err(Status::permission_denied(
                "token is bound to another worker",
            ));
        }
        Ok(())
    }

    /// Checks the token and the request fields, and returns the input and sampling controls to run.
    fn authorized_input(
        &self,
        req: &WorkerLlmInferRequest,
    ) -> Result<(InferInput, SamplingParams), Status> {
        validate_request_id(&req.request_id)?;
        self.authorize(&req.token, &req.request_id)?;
        if req.model_id.trim().is_empty() {
            return Err(Status::invalid_argument("model_id is required"));
        }
        if req.max_tokens == 0 || req.max_tokens > MAX_NEW_TOKENS {
            return Err(Status::invalid_argument(format!(
                "max_tokens must be from 1 to {MAX_NEW_TOKENS}"
            )));
        }
        if !req.temperature.is_finite() || !(0.0..=2.0).contains(&req.temperature) {
            return Err(Status::invalid_argument("temperature must be from 0 to 2"));
        }
        let top_p = if req.top_p == 0.0 {
            None
        } else if !req.top_p.is_finite() || req.top_p < 0.0 || req.top_p > 1.0 {
            return Err(Status::invalid_argument("top_p must be in (0, 1]"));
        } else {
            Some(req.top_p)
        };
        if req.stop.len() > MAX_STOP_SEQUENCES {
            return Err(Status::invalid_argument(format!(
                "at most {MAX_STOP_SEQUENCES} stop sequences are allowed"
            )));
        }
        let mut stop = Vec::with_capacity(req.stop.len());
        for seq in &req.stop {
            if seq.is_empty() {
                continue;
            }
            if seq.len() > MAX_STOP_SEQUENCE_BYTES {
                return Err(Status::invalid_argument(format!(
                    "each stop sequence must be at most {MAX_STOP_SEQUENCE_BYTES} bytes"
                )));
            }
            stop.push(seq.clone());
        }
        let input = parse_input(&req.messages, &req.prompt)?;
        let sampling = SamplingParams {
            max_new_tokens: req.max_tokens,
            temperature: req.temperature,
            top_p,
            stop,
        };
        Ok((input, sampling))
    }
}

#[tonic::async_trait]
impl WorkerLlmService for WorkerLlmGrpcService {
    async fn infer(
        &self,
        request: Request<WorkerLlmInferRequest>,
    ) -> Result<Response<WorkerLlmInferResponse>, Status> {
        let req = request.into_inner();
        let (input, sampling) = self.authorized_input(&req)?;
        self.admit()?;
        if !req.layer_hops.is_empty() {
            let (request_id, model_id) = (req.request_id.clone(), req.model_id.clone());
            let mut events = self.run_shared(req, input, sampling).await?;
            let mut content = String::new();
            while let Some(event) = events.recv().await {
                match event.map_err(host_status)? {
                    LayerEvent::Delta { text, .. } => content.push_str(&text),
                    LayerEvent::Done {
                        text,
                        prompt_tokens,
                        completion_tokens,
                        stop_type,
                        workers,
                    } => {
                        content.push_str(&text);
                        return Ok(Response::new(WorkerLlmInferResponse {
                            success: true,
                            status_message: "ok".to_owned(),
                            request_id,
                            model_id,
                            content,
                            finish_reason: finish_reason(stop_type).to_owned(),
                            prompt_tokens: count(prompt_tokens),
                            completion_tokens: count(completion_tokens),
                            worker_id: self.current_worker_id(),
                            worker_chain: workers,
                            ..Default::default()
                        }));
                    }
                }
            }
            return Err(Status::unavailable("the answer ended early"));
        }
        let host = self.host()?;
        check_output_limit(host, &req.model_id, sampling.max_new_tokens)?;
        let (quantization, backend_id) = host.model_identity(&req.model_id).unwrap_or_default();
        let output = host
            .infer(&req.model_id, input, sampling)
            .await
            .map_err(host_status)?;
        Ok(Response::new(WorkerLlmInferResponse {
            success: true,
            status_message: "ok".to_owned(),
            request_id: req.request_id,
            model_id: req.model_id,
            content: output.content,
            finish_reason: finish_reason(&output.stop_type).to_owned(),
            prompt_tokens: count(output.prompt_tokens),
            completion_tokens: count(output.completion_tokens),
            worker_id: self.current_worker_id(),
            quantization,
            backend_id,
            worker_chain: Vec::new(),
        }))
    }

    async fn score(
        &self,
        request: Request<WorkerLlmScoreRequest>,
    ) -> Result<Response<WorkerLlmScoreResponse>, Status> {
        let req = request.into_inner();
        validate_request_id(&req.check_id)?;
        self.authorize_task(&req.token, &llm_score_task_id(&req.check_id))?;
        let input = parse_input(&req.messages, &req.prompt)?;
        self.admit()?;
        let scored = self
            .host()?
            .score(&req.model_id, input, req.answer, req.max_tokens, req.offset)
            .await
            .map_err(host_status)?;
        Ok(Response::new(WorkerLlmScoreResponse {
            answer_tokens: count(scored.answer_tokens),
            tokens: scored
                .tokens
                .into_iter()
                .map(|step| LlmScoredToken {
                    token: step.token,
                    top: step
                        .top
                        .into_iter()
                        .map(|entry| LlmTokenLogprob {
                            token: entry.token,
                            logprob: entry.logprob,
                        })
                        .collect(),
                })
                .collect(),
        }))
    }

    type InferStreamStream =
        Pin<Box<dyn Stream<Item = Result<WorkerLlmInferChunk, Status>> + Send>>;

    async fn infer_stream(
        &self,
        request: Request<WorkerLlmInferRequest>,
    ) -> Result<Response<Self::InferStreamStream>, Status> {
        let req = request.into_inner();
        let (input, sampling) = self.authorized_input(&req)?;
        self.admit()?;
        if !req.layer_hops.is_empty() {
            let worker_id = self.current_worker_id();
            let events = self.run_shared(req, input, sampling).await?;
            let chunks = ReceiverStream::new(events).map(move |event| match event {
                Ok(LayerEvent::Delta { text, token }) => Ok(WorkerLlmInferChunk {
                    delta_content: text,
                    tokens: vec![token],
                    worker_id: worker_id.clone(),
                    ..Default::default()
                }),
                Ok(LayerEvent::Done {
                    text,
                    prompt_tokens,
                    completion_tokens,
                    stop_type,
                    workers,
                }) => Ok(WorkerLlmInferChunk {
                    delta_content: text,
                    done: true,
                    finish_reason: finish_reason(stop_type).to_owned(),
                    prompt_tokens: count(prompt_tokens),
                    completion_tokens: count(completion_tokens),
                    worker_id: worker_id.clone(),
                    worker_chain: workers,
                    ..Default::default()
                }),
                Err(error) => Err(host_status(error)),
            });
            return Ok(Response::new(Box::pin(chunks)));
        }
        let host = self.host()?;
        check_output_limit(host, &req.model_id, sampling.max_new_tokens)?;
        let events = Arc::clone(host)
            .infer_stream(&req.model_id, input, sampling)
            .await
            .map_err(host_status)?;
        let worker_id = self.current_worker_id();
        let chunks = ReceiverStream::new(events).map(move |event| match event {
            Ok(StreamEvent::Delta(text)) => Ok(WorkerLlmInferChunk {
                delta_content: text,
                done: false,
                finish_reason: String::new(),
                prompt_tokens: 0,
                completion_tokens: 0,
                worker_id: worker_id.clone(),
                worker_chain: Vec::new(),
                tokens: Vec::new(),
            }),
            Ok(StreamEvent::Done {
                prompt_tokens,
                completion_tokens,
                stop_type,
            }) => Ok(WorkerLlmInferChunk {
                delta_content: String::new(),
                done: true,
                finish_reason: finish_reason(&stop_type).to_owned(),
                prompt_tokens: count(prompt_tokens),
                completion_tokens: count(completion_tokens),
                worker_id: worker_id.clone(),
                worker_chain: Vec::new(),
                tokens: Vec::new(),
            }),
            Err(error) => Err(host_status(error)),
        });
        Ok(Response::new(Box::pin(chunks)))
    }
}

fn validate_request_id(request_id: &str) -> Result<(), Status> {
    let well_formed = !request_id.is_empty()
        && request_id.len() <= MAX_REQUEST_ID_BYTES
        && request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if well_formed {
        Ok(())
    } else {
        Err(Status::invalid_argument(
            "request_id must be 1 to 128 letters, digits, dots, dashes, or underscores",
        ))
    }
}

fn parse_input(messages: &[LlmChatMessage], prompt: &str) -> Result<InferInput, Status> {
    match (messages.is_empty(), prompt.is_empty()) {
        (false, true) => {
            if messages.len() > MAX_CHAT_MESSAGES {
                return Err(Status::invalid_argument("too many chat messages"));
            }
            Ok(InferInput::Messages(
                messages
                    .iter()
                    .map(|message| ChatMessage {
                        role: message.role.clone(),
                        content: message.content.clone(),
                    })
                    .collect(),
            ))
        }
        (true, false) => Ok(InferInput::Prompt(prompt.to_owned())),
        _ => Err(Status::invalid_argument(
            "send either chat messages or a prompt, not both and not neither",
        )),
    }
}

/// Refuses a request for more output than this model may produce on this computer. The limit comes from the
/// memory the host could plan for the model, so it can be below the protocol maximum.
fn check_output_limit(host: &LlmHost, model_id: &str, requested: u32) -> Result<(), Status> {
    let cap = host.max_output_tokens(model_id).ok_or_else(|| {
        Status::not_found(format!("model `{model_id}` is not hosted by this worker"))
    })?;
    if requested > cap {
        return Err(Status::invalid_argument(format!(
            "max_tokens must be from 1 to {cap} for this model on this computer"
        )));
    }
    Ok(())
}

/// The finish reason clients see: `length` when the token limit stopped the answer.
fn finish_reason(stop_type: &str) -> &'static str {
    if stop_type == "limit" {
        "length"
    } else {
        "stop"
    }
}

fn count(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn host_status(error: HostError) -> Status {
    match error {
        HostError::NotHosted(model_id) => {
            Status::not_found(format!("model `{model_id}` is not hosted by this worker"))
        }
        HostError::Busy => Status::resource_exhausted("this worker is busy"),
        HostError::InvalidRequest(reason) => Status::invalid_argument(reason),
        HostError::InsufficientMemory(_) => {
            Status::unavailable("this worker has no memory for the model right now")
        }
        HostError::Module(_) | HostError::Task(_) => {
            tracing::warn!(error = %error, "the model server failed on this worker");
            Status::unavailable("model server is not responding")
        }
        other => {
            tracing::error!(error = %other, "LLM inference failed on this worker");
            Status::internal("inference failed on this worker")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::pkcs8::{EncodePrivateKey, EncodePublicKey};
    use hivemind_auth::worker_execution::WorkerExecutionSigner;
    use hivemind_models::Claims;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tonic::Code;

    fn key_pair(seed: u8) -> (String, String) {
        let signing = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let private_pem = signing
            .to_pkcs8_pem(Default::default())
            .expect("private key encodes")
            .to_string();
        let public_pem = signing
            .verifying_key()
            .to_public_key_pem(Default::default())
            .expect("public key encodes");
        (private_pem, public_pem)
    }

    fn token(private_pem: &str, role: &str, task_id: &str, worker_id: &str, offset: i64) -> String {
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after 1970")
                .as_secs(),
        )
        .expect("time fits");
        WorkerExecutionSigner::from_pem(private_pem)
            .expect("signer loads")
            .encode_claims(&Claims {
                sub: "test".to_owned(),
                user_id: "test".to_owned(),
                role: Some(role.to_owned()),
                task_id: Some(task_id.to_owned()),
                worker_id: Some(worker_id.to_owned()),
                exp: usize::try_from(now + offset).expect("expiry fits"),
                iat: usize::try_from(now).expect("issued fits"),
            })
            .expect("token encodes")
    }

    #[test]
    fn tokens_name_the_registered_identity_once_one_is_known() {
        let (private_pem, public_pem) = key_pair(9);
        let registered: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let source: WorkerIdentitySource = {
            let registered = Arc::clone(&registered);
            Arc::new(move || registered.lock().expect("lock").clone())
        };
        let svc = service(&public_pem).with_identity_source(source);
        let task = llm_infer_task_id("req-1");

        // Before any registration the identity given at construction still applies.
        let startup = token(&private_pem, WORKER_EXECUTION_ROLE, &task, "worker-1", 60);
        assert!(svc.authorize(&startup, "req-1").is_ok());

        // After the UI registration under the owner name, only that name is accepted.
        *registered.lock().expect("lock") = Some("smoke-owner".to_owned());
        let owner = token(
            &private_pem,
            WORKER_EXECUTION_ROLE,
            &task,
            "smoke-owner",
            60,
        );
        assert!(svc.authorize(&owner, "req-1").is_ok());
        let stale = token(&private_pem, WORKER_EXECUTION_ROLE, &task, "worker-1", 60);
        let refused = svc
            .authorize(&stale, "req-1")
            .expect_err("the startup identity is no longer the registered one");
        assert_eq!(refused.code(), Code::PermissionDenied);
    }

    #[tokio::test]
    async fn scoring_needs_its_own_token_and_a_hosted_model() {
        let (private_pem, public_pem) = key_pair(5);
        let svc = service(&public_pem);
        let ask = |task: String| WorkerLlmScoreRequest {
            token: token(&private_pem, WORKER_EXECUTION_ROLE, &task, "worker-1", 60),
            check_id: "check-1".to_owned(),
            model_id: "model-a".to_owned(),
            prompt: "p".to_owned(),
            answer: "a".to_owned(),
            max_tokens: 8,
            ..Default::default()
        };
        let inference = ask(llm_infer_task_id("check-1"));
        let refused = svc.score(Request::new(inference)).await.unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied);
        let allowed = ask(llm_score_task_id("check-1"));
        let missing = svc.score(Request::new(allowed)).await.unwrap_err();
        assert_eq!(missing.code(), Code::NotFound);
    }

    #[test]
    fn a_refusing_admission_check_turns_new_work_away() {
        let (_, public_pem) = key_pair(7);
        let refusing = service(&public_pem).with_admission(Arc::new(|| false));
        let refused = refusing.admit().expect_err("the check refuses new work");
        assert_eq!(refused.code(), Code::ResourceExhausted);

        let open = service(&public_pem).with_admission(Arc::new(|| true));
        assert!(open.admit().is_ok());
        assert!(
            service(&public_pem).admit().is_ok(),
            "a service without a check admits every request"
        );
    }

    fn service(public_pem: &str) -> WorkerLlmGrpcService {
        WorkerLlmGrpcService::new(
            ready_host_slot(Arc::new(LlmHost::empty_for_test())),
            WorkerExecutionVerifier::from_pem(public_pem).expect("verifier loads"),
            "worker-1".to_owned(),
        )
    }

    fn request(prompt: &str) -> WorkerLlmInferRequest {
        WorkerLlmInferRequest {
            token: String::new(),
            request_id: "req-1".to_owned(),
            model_id: "model-a".to_owned(),
            messages: Vec::new(),
            prompt: prompt.to_owned(),
            max_tokens: 16,
            temperature: 0.0,
            top_p: 0.0,
            stop: Vec::new(),
            layer_hops: Vec::new(),
            resume_tokens: Vec::new(),
        }
    }

    #[test]
    fn authorize_accepts_only_a_token_for_this_request_and_worker() {
        let (private_pem, public_pem) = key_pair(3);
        let svc = service(&public_pem);
        let task = llm_infer_task_id("req-1");
        let good = token(&private_pem, WORKER_EXECUTION_ROLE, &task, "worker-1", 60);
        assert!(svc.authorize(&good, "req-1").is_ok());

        assert_eq!(
            svc.authorize(&good, "req-2").unwrap_err().code(),
            Code::PermissionDenied,
            "a token for one request does not authorize another"
        );
        let other_worker = token(&private_pem, WORKER_EXECUTION_ROLE, &task, "worker-2", 60);
        assert_eq!(
            svc.authorize(&other_worker, "req-1").unwrap_err().code(),
            Code::PermissionDenied
        );
        let user_role = token(&private_pem, "user", &task, "worker-1", 60);
        assert_eq!(
            svc.authorize(&user_role, "req-1").unwrap_err().code(),
            Code::PermissionDenied
        );
        let task_token = token(
            &private_pem,
            WORKER_EXECUTION_ROLE,
            "task-42",
            "worker-1",
            60,
        );
        assert_eq!(
            svc.authorize(&task_token, "req-1").unwrap_err().code(),
            Code::PermissionDenied,
            "an execution token for a task cannot run inference"
        );
        let expired = token(&private_pem, WORKER_EXECUTION_ROLE, &task, "worker-1", -600);
        assert_eq!(
            svc.authorize(&expired, "req-1").unwrap_err().code(),
            Code::Unauthenticated
        );
        let (other_private, _) = key_pair(4);
        let forged = token(&other_private, WORKER_EXECUTION_ROLE, &task, "worker-1", 60);
        assert_eq!(
            svc.authorize(&forged, "req-1").unwrap_err().code(),
            Code::Unauthenticated
        );
    }

    #[test]
    fn request_ids_are_limited_to_safe_characters() {
        assert!(validate_request_id("llm-2f1c.9_x").is_ok());
        assert!(validate_request_id("").is_err());
        assert!(validate_request_id("has space").is_err());
        assert!(validate_request_id("slash/inside").is_err());
        assert!(validate_request_id(&"a".repeat(MAX_REQUEST_ID_BYTES + 1)).is_err());
    }

    #[test]
    fn exactly_one_of_messages_or_prompt_is_accepted() {
        assert!(matches!(
            parse_input(&[], "hello"),
            Ok(InferInput::Prompt(_))
        ));
        let mut both = request("hello");
        both.messages.push(hivemind_proto::LlmChatMessage {
            role: "user".to_owned(),
            content: "hi".to_owned(),
        });
        assert_eq!(
            parse_input(&both.messages, &both.prompt)
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
        let neither = request("");
        assert_eq!(
            parse_input(&neither.messages, &neither.prompt)
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
    }

    #[test]
    fn server_refusals_map_to_client_errors_and_outages_to_unavailable() {
        assert_eq!(
            host_status(HostError::NotHosted("m".to_owned())).code(),
            Code::NotFound
        );
        assert_eq!(host_status(HostError::Busy).code(), Code::ResourceExhausted);
        assert_eq!(
            host_status(HostError::InvalidRequest(
                "the prompt is too long".to_owned()
            ))
            .code(),
            Code::InvalidArgument
        );
        assert_eq!(
            host_status(HostError::Module("the engine stopped".to_owned())).code(),
            Code::Unavailable,
            "an engine that stopped lets Nodepool try another Worker"
        );
        assert_eq!(
            host_status(HostError::InsufficientMemory("too big".to_owned())).code(),
            Code::Unavailable
        );
        assert_eq!(host_status(HostError::NotConfigured).code(), Code::Internal);
    }

    #[test]
    fn a_worker_still_loading_its_models_answers_unavailable() {
        let (_, public_pem) = key_pair(11);
        let svc = WorkerLlmGrpcService::new(
            Arc::new(std::sync::OnceLock::new()),
            WorkerExecutionVerifier::from_pem(&public_pem).expect("verifier loads"),
            "worker-1".to_owned(),
        );
        assert_eq!(
            svc.host().err().map(|status| status.code()),
            Some(Code::Unavailable)
        );
    }

    #[test]
    fn a_request_for_a_model_that_is_not_hosted_is_refused_before_inference() {
        let host = LlmHost::empty_for_test();
        assert_eq!(
            check_output_limit(&host, "model-a", 16).unwrap_err().code(),
            Code::NotFound,
            "a model that is not hosted cannot be asked for anything"
        );
    }

    #[test]
    fn authorized_input_rejects_invalid_top_p() {
        let (private_pem, public_pem) = key_pair(9);
        let svc = service(&public_pem);
        let task = llm_infer_task_id("req-1");
        let tok = token(&private_pem, WORKER_EXECUTION_ROLE, &task, "worker-1", 60);

        let mut bad_high = request("hello");
        bad_high.token = tok.clone();
        bad_high.top_p = 1.5;
        assert_eq!(
            svc.authorized_input(&bad_high).unwrap_err().code(),
            Code::InvalidArgument
        );

        let mut bad_neg = request("hello");
        bad_neg.token = tok.clone();
        bad_neg.top_p = -0.1;
        assert_eq!(
            svc.authorized_input(&bad_neg).unwrap_err().code(),
            Code::InvalidArgument
        );

        let mut too_many_stops = request("hello");
        too_many_stops.token = tok.clone();
        too_many_stops.stop = vec!["s".to_owned(); MAX_STOP_SEQUENCES + 1];
        assert_eq!(
            svc.authorized_input(&too_many_stops).unwrap_err().code(),
            Code::InvalidArgument
        );

        let mut valid = request("hello");
        valid.token = tok.clone();
        valid.top_p = 0.85;
        valid.stop = vec!["END".to_owned(), String::new(), "###".to_owned()];
        let (_, sampling) = svc.authorized_input(&valid).expect("valid sampling");
        assert_eq!(sampling.top_p, Some(0.85));
        assert_eq!(sampling.stop, vec!["END".to_owned(), "###".to_owned()]);

        let mut default_top_p = request("hello");
        default_top_p.token = tok;
        default_top_p.top_p = 0.0;
        let (_, default_sampling) = svc
            .authorized_input(&default_top_p)
            .expect("unset top_p accepted");
        assert_eq!(default_sampling.top_p, None);
    }
    #[test]
    fn a_length_stop_reports_length_and_anything_else_reports_stop() {
        assert_eq!(finish_reason("limit"), "length");
        assert_eq!(finish_reason("eos"), "stop");
        assert_eq!(finish_reason(""), "stop");
    }
}
