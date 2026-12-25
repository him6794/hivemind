//! The layers of a model this Worker holds, and the service through which the account's other Workers push hidden
//! states through them.
//!
//! A request runs along a path of Workers. Each one takes the states from the Worker before it, computes its layers,
//! and hands the result straight to the next; the last one samples and sends the tokens straight back to the first.
//! Nodepool signs a token per Worker, range, and endpoint, so a Worker neither computes for nor connects to anyone
//! Nodepool did not name.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use hivemind_auth::worker_execution::{
    llm_layer_task_id, WorkerExecutionVerifier, WORKER_EXECUTION_ROLE,
};
use hivemind_llm_runtime::LayerEngine;
use hivemind_petals::process::{EngineClient, EngineError, EngineInfo, Forwarded};
use hivemind_proto::llm_layer_input::Input;
use hivemind_proto::llm_layer_service_client::LlmLayerServiceClient;
use hivemind_proto::llm_layer_service_server::LlmLayerService;
use hivemind_proto::{
    LlmLayerHop, LlmLayerInput, LlmLayerOpen, LlmLayerResult, LlmLayerResultsRequest,
    LlmLayerRunSummary, LlmLayerStates,
};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::Stream;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Response, Status, Streaming};

use crate::service::AdmissionCheck;

/// Names the Worker that broke a run, so the first Worker replaces that one.
pub const FAILED_WORKER_KEY: &str = "x-hivemind-failed-worker";
/// Tokens sent through the layers at once while reading the prompt. Later Workers start on one piece while earlier
/// ones compute the next.
pub const PROMPT_CHUNK: usize = 256;
/// Room for one prompt piece of the widest models.
pub const MAX_LAYER_MESSAGE_BYTES: usize = 32 << 20;
/// States that may wait between two Workers, which holds the first back when a later one is slower.
const IN_FLIGHT: usize = 4;
/// Workers one request may pass through.
const MAX_HOPS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A Worker that vanished without closing its connection is noticed after these two.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// A run whose sender says nothing for this long is dropped, and so is a result stream no run claims.
const IDLE_LIMIT: Duration = Duration::from_secs(180);

/// Turns an overlay `host:port` into an address this process can connect to.
pub type LayerDialer = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send>> + Send + Sync,
>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Layers loaded on this Worker.
pub struct HeldLayers {
    pub model_id: String,
    pub start: u32,
    pub end: u32,
    client: EngineClient,
    info: EngineInfo,
    /// The process behind `client`. It ends with the last request that uses it.
    _engine: Option<LayerEngine>,
    slots: Arc<Semaphore>,
    free: Arc<Mutex<Vec<u32>>>,
}

impl HeldLayers {
    #[must_use]
    pub fn new(model_id: String, start: u32, end: u32, engine: LayerEngine) -> Self {
        let (client, info) = (engine.client().clone(), engine.info().clone());
        Self {
            _engine: Some(engine),
            ..Self::connected(model_id, start, end, client, info)
        }
    }

    /// Layers behind an engine someone else keeps running.
    pub(crate) fn connected(
        model_id: String,
        start: u32,
        end: u32,
        client: EngineClient,
        info: EngineInfo,
    ) -> Self {
        let sequences = info.seqs;
        Self {
            model_id,
            start,
            end,
            client,
            info,
            _engine: None,
            slots: Arc::new(Semaphore::new(sequences as usize)),
            free: Arc::new(Mutex::new((0..sequences).collect())),
        }
    }

    #[must_use]
    pub fn client(&self) -> &EngineClient {
        &self.client
    }

    /// Tokens one request may hold.
    #[must_use]
    pub fn context_size(&self) -> u32 {
        self.info.ctx
    }

    /// Waits until no request uses the layers and admits no new one.
    pub async fn drain(&self) {
        if let Ok(all) = self.slots.acquire_many(self.info.seqs).await {
            all.forget();
        }
        self.slots.close();
    }

    /// Takes a place for one request, or refuses at once when all are taken.
    pub(crate) fn sequence(self: &Arc<Self>) -> Option<Sequence> {
        let permit = Arc::clone(&self.slots).try_acquire_owned().ok()?;
        let index = lock(&self.free).pop()?;
        Some(Sequence {
            layers: Arc::clone(self),
            index,
            permit: Some(permit),
        })
    }
}

/// One request's cache in the layers. Dropping it frees the cache, then the place.
pub(crate) struct Sequence {
    layers: Arc<HeldLayers>,
    index: u32,
    permit: Option<OwnedSemaphorePermit>,
}

impl Sequence {
    fn client(&self) -> &EngineClient {
        &self.layers.client
    }

    pub(crate) async fn open(
        &self,
        temperature: f32,
        top_p: f32,
        seed: u32,
    ) -> Result<(), EngineError> {
        self.client()
            .open(self.index, temperature, top_p, seed)
            .await
    }

    pub(crate) async fn forward(
        &self,
        position: u32,
        sample: bool,
        hidden: &[u8],
    ) -> Result<Forwarded, EngineError> {
        self.client()
            .forward(self.index, position, sample, hidden, self.layers.info.tail)
            .await
    }
}

impl Drop for Sequence {
    fn drop(&mut self) {
        let layers = Arc::clone(&self.layers);
        let index = self.index;
        let permit = self.permit.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = layers.client.close(index).await;
                lock(&layers.free).push(index);
                drop(permit);
            });
        }
    }
}

/// The layers this Worker holds now, if any.
#[derive(Clone, Default)]
pub struct LayerSlot(Arc<RwLock<Option<Arc<HeldLayers>>>>);

impl LayerSlot {
    #[must_use]
    pub fn get(&self) -> Option<Arc<HeldLayers>> {
        self.0
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn set(&self, layers: Option<Arc<HeldLayers>>) -> Option<Arc<HeldLayers>> {
        std::mem::replace(
            &mut *self.0.write().unwrap_or_else(|error| error.into_inner()),
            layers,
        )
    }
}

/// Checks that Nodepool named this Worker, range, and endpoint for the request.
pub(crate) fn check_hop(
    verifier: &WorkerExecutionVerifier,
    request_id: &str,
    model_id: &str,
    hop: &LlmLayerHop,
) -> Result<(), Status> {
    let claims = verifier
        .decode(&hop.token)
        .map_err(|_| Status::unauthenticated("invalid layer token"))?;
    let task_id = llm_layer_task_id(
        request_id,
        model_id,
        hop.start_layer,
        hop.end_layer,
        &hop.endpoint,
    );
    if claims.role.as_deref() != Some(WORKER_EXECUTION_ROLE)
        || claims.task_id.as_deref() != Some(task_id.as_str())
        || claims.worker_id.as_deref() != Some(hop.worker_id.as_str())
    {
        return Err(Status::permission_denied(
            "the layer token is not for this request and Worker",
        ));
    }
    Ok(())
}

/// Marks `status` with the Worker that caused it, unless a later Worker already did.
pub(crate) fn blame(mut status: Status, worker_id: &str) -> Status {
    if status.metadata().get(FAILED_WORKER_KEY).is_none() {
        if let Ok(value) = worker_id.parse() {
            status.metadata_mut().insert(FAILED_WORKER_KEY, value);
        }
    }
    status
}

/// The Worker a failed run names.
pub(crate) fn blamed(status: &Status) -> Option<String> {
    status
        .metadata()
        .get(FAILED_WORKER_KEY)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn engine_status(error: EngineError) -> Status {
    match error {
        EngineError::Refused(reason) => Status::failed_precondition(reason),
        other => Status::unavailable(other.to_string()),
    }
}

/// Connects to another Worker's layer service.
pub(crate) async fn connect(
    dialer: &LayerDialer,
    endpoint: &str,
) -> Result<LlmLayerServiceClient<Channel>, Status> {
    let attempt = async {
        let address = dialer(endpoint.to_owned()).await?;
        let channel = Endpoint::from_shared(format!("http://{address}"))?
            .connect_timeout(CONNECT_TIMEOUT)
            .http2_keep_alive_interval(KEEP_ALIVE_INTERVAL)
            .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
            .keep_alive_while_idle(true)
            .tcp_nodelay(true)
            .connect()
            .await?;
        anyhow::Ok(channel)
    };
    let channel = tokio::time::timeout(CONNECT_TIMEOUT * 2, attempt)
        .await
        .map_err(|_| Status::unavailable("the next Worker did not answer in time"))?
        .map_err(|error| {
            Status::unavailable(format!("the next Worker is not reachable: {error}"))
        })?;
    Ok(LlmLayerServiceClient::new(channel)
        .max_decoding_message_size(MAX_LAYER_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_LAYER_MESSAGE_BYTES))
}

/// A run handed to the next Worker.
pub(crate) struct Downstream {
    worker_id: String,
    states: Option<mpsc::Sender<LlmLayerInput>>,
    call: JoinHandle<Result<(), Status>>,
}

impl Downstream {
    /// Opens the run on the first Worker of `open.path`.
    pub(crate) async fn open(dialer: &LayerDialer, open: LlmLayerOpen) -> Result<Self, Status> {
        let next = open
            .path
            .first()
            .ok_or_else(|| Status::invalid_argument("the path has no next Worker"))?;
        let worker_id = next.worker_id.clone();
        let mut client = connect(dialer, &next.endpoint)
            .await
            .map_err(|status| blame(status, &worker_id))?;
        let (states, queue) = mpsc::channel(IN_FLIGHT);
        states
            .try_send(LlmLayerInput {
                input: Some(Input::Open(open)),
            })
            .map_err(|_| Status::internal("the run could not be opened"))?;
        let call =
            tokio::spawn(async move { client.run(ReceiverStream::new(queue)).await.map(drop) });
        Ok(Self {
            worker_id,
            states: Some(states),
            call,
        })
    }

    /// Passes states on. On failure `finish` says why.
    pub(crate) async fn send(&self, states: LlmLayerStates) -> bool {
        let Some(sender) = &self.states else {
            return false;
        };
        sender
            .send(LlmLayerInput {
                input: Some(Input::States(states)),
            })
            .await
            .is_ok()
    }

    /// Resolves when the call ends before it was asked to.
    pub(crate) async fn failure(&mut self) -> Status {
        let outcome = (&mut self.call).await;
        self.states = None;
        blame(
            match outcome {
                Ok(Err(status)) => status,
                Ok(Ok(())) => Status::unavailable("the next Worker ended the run early"),
                Err(_) => Status::internal("the run to the next Worker was dropped"),
            },
            &self.worker_id,
        )
    }

    /// Tells the next Worker the run is over and waits for it.
    async fn finish(mut self) -> Result<(), Status> {
        self.states = None;
        match (&mut self.call).await {
            Ok(outcome) => outcome.map_err(|status| blame(status, &self.worker_id)),
            Err(_) => Err(Status::internal("the run to the next Worker was dropped")),
        }
    }
}

impl Drop for Downstream {
    fn drop(&mut self) {
        self.call.abort();
    }
}

/// Where the last Worker sends the tokens of a run, by request and run.
type ResultSinks =
    Arc<Mutex<HashMap<(String, String), mpsc::Sender<Result<LlmLayerResult, Status>>>>>;

/// Serves this Worker's layers to the account's other Workers.
pub struct LayerGrpcService {
    slot: LayerSlot,
    verifier: WorkerExecutionVerifier,
    worker_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    admission: AdmissionCheck,
    dialer: LayerDialer,
    sinks: ResultSinks,
}

impl LayerGrpcService {
    /// The service, checking callers against Nodepool's execution public key.
    pub fn from_public_key_pem(
        slot: LayerSlot,
        public_key_pem: &str,
        worker_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
        admission: AdmissionCheck,
        dialer: LayerDialer,
    ) -> anyhow::Result<Self> {
        let verifier = WorkerExecutionVerifier::from_pem(public_key_pem)?;
        Ok(Self::new(slot, verifier, worker_id, admission, dialer))
    }

    #[must_use]
    pub fn new(
        slot: LayerSlot,
        verifier: WorkerExecutionVerifier,
        worker_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
        admission: AdmissionCheck,
        dialer: LayerDialer,
    ) -> Self {
        Self {
            slot,
            verifier,
            worker_id,
            admission,
            dialer,
            sinks: ResultSinks::default(),
        }
    }

    /// Checks that the call is for this Worker and the layers it holds.
    fn authorize(
        &self,
        request_id: &str,
        model_id: &str,
        hop: &LlmLayerHop,
    ) -> Result<Arc<HeldLayers>, Status> {
        check_hop(&self.verifier, request_id, model_id, hop)?;
        if (self.worker_id)().as_deref() != Some(hop.worker_id.as_str()) {
            return Err(Status::permission_denied(
                "the layer token is for another Worker",
            ));
        }
        self.slot
            .get()
            .filter(|held| {
                held.model_id == model_id
                    && held.start == hop.start_layer
                    && held.end == hop.end_layer
            })
            .ok_or_else(|| Status::unavailable("this Worker no longer holds these layers"))
    }
}

/// Everything one Worker does for one run.
struct Run {
    sequence: Sequence,
    /// Where tokens go, on the last Worker.
    results: Option<mpsc::Sender<Result<LlmLayerResult, Status>>>,
    next: Option<Downstream>,
}

impl Run {
    async fn serve(mut self, mut input: Streaming<LlmLayerInput>) -> Result<(), Status> {
        loop {
            let message = match &mut self.next {
                Some(next) => tokio::select! {
                    message = receive(&mut input) => message?,
                    status = next.failure() => return Err(status),
                },
                None => receive(&mut input).await?,
            };
            let Some(states) = message else {
                break;
            };
            self.step(states).await?;
        }
        match self.next.take() {
            Some(next) => next.finish().await,
            None => Ok(()),
        }
    }

    async fn step(&mut self, states: LlmLayerStates) -> Result<(), Status> {
        let forwarded = self
            .sequence
            .forward(states.position, states.sample, &states.hidden)
            .await
            .map_err(engine_status)?;
        match (forwarded, &mut self.next, &self.results) {
            (Forwarded::Hidden(hidden), Some(next), _) => {
                let states = LlmLayerStates { hidden, ..states };
                if next.send(states).await {
                    Ok(())
                } else {
                    Err(next.failure().await)
                }
            }
            (Forwarded::Token(token), None, Some(results)) => results
                .send(Ok(LlmLayerResult { token }))
                .await
                .map_err(|_| Status::cancelled("nobody waits for the tokens")),
            (Forwarded::Accepted, None, Some(_)) => Ok(()),
            _ => Err(Status::failed_precondition(
                "the path does not match the layers of this Worker",
            )),
        }
    }
}

async fn receive(input: &mut Streaming<LlmLayerInput>) -> Result<Option<LlmLayerStates>, Status> {
    let message = tokio::time::timeout(IDLE_LIMIT, input.message())
        .await
        .map_err(|_| Status::deadline_exceeded("the run was idle for too long"))??;
    match message.map(|message| message.input) {
        None => Ok(None),
        Some(Some(Input::States(states))) => Ok(Some(states)),
        Some(_) => Err(Status::invalid_argument("expected hidden states")),
    }
}

#[tonic::async_trait]
impl LlmLayerService for LayerGrpcService {
    async fn run(
        &self,
        request: Request<Streaming<LlmLayerInput>>,
    ) -> Result<Response<LlmLayerRunSummary>, Status> {
        let mut input = request.into_inner();
        let first = tokio::time::timeout(CONNECT_TIMEOUT, input.message())
            .await
            .map_err(|_| Status::deadline_exceeded("the run was not opened"))??;
        let Some(Input::Open(mut open)) = first.and_then(|message| message.input) else {
            return Err(Status::invalid_argument("a run starts with its path"));
        };
        if open.path.is_empty() || open.path.len() > MAX_HOPS {
            return Err(Status::invalid_argument("the path has a bad length"));
        }
        let me = open.path.remove(0);
        let held = self.authorize(&open.request_id, &open.model_id, &me)?;
        let work = async {
            if !(self.admission)() {
                return Err(Status::resource_exhausted(
                    "this Worker is not accepting new work right now",
                ));
            }
            let sequence = held
                .sequence()
                .ok_or_else(|| Status::resource_exhausted("this Worker is busy"))?;
            sequence
                .open(open.temperature, open.top_p, open.seed)
                .await
                .map_err(engine_status)?;
            let (results, next) = match open.path.first() {
                None => {
                    let key = (open.request_id.clone(), open.run_id.clone());
                    let results = lock(&self.sinks).remove(&key).ok_or_else(|| {
                        Status::failed_precondition("nobody asked for the tokens of this run")
                    })?;
                    (Some(results), None)
                }
                Some(next) => {
                    // The path comes from another Worker, so where it leads is checked before connecting.
                    check_hop(&self.verifier, &open.request_id, &open.model_id, next)?;
                    if next.start_layer != me.end_layer {
                        return Err(Status::invalid_argument("the path skips layers"));
                    }
                    (None, Some(Downstream::open(&self.dialer, open).await?))
                }
            };
            Run {
                sequence,
                results,
                next,
            }
            .serve(input)
            .await
        };
        work.await
            .map(|()| Response::new(LlmLayerRunSummary {}))
            .map_err(|status| {
                // An idle or vanished sender is not this Worker's failure, but then nobody reads the answer.
                blame(status, &me.worker_id)
            })
    }

    type ResultsStream = Pin<Box<dyn Stream<Item = Result<LlmLayerResult, Status>> + Send>>;

    async fn results(
        &self,
        request: Request<LlmLayerResultsRequest>,
    ) -> Result<Response<Self::ResultsStream>, Status> {
        let request = request.into_inner();
        let hop = request
            .hop
            .ok_or_else(|| Status::invalid_argument("the Worker is not named"))?;
        let held = self.authorize(&request.request_id, &request.model_id, &hop)?;
        if !held.info.tail {
            return Err(Status::failed_precondition(
                "this Worker does not hold the last layer",
            ));
        }
        let (sender, receiver) = mpsc::channel(IN_FLIGHT);
        let key = (request.request_id, request.run_id);
        {
            let mut sinks = lock(&self.sinks);
            sinks.retain(|_, sink| !sink.is_closed());
            // Each needs a token from Nodepool; more than a few per sequence means runs that never came.
            if sinks.len() >= held.info.seqs as usize * 4 {
                return Err(Status::new(Code::ResourceExhausted, "this Worker is busy"));
            }
            sinks.insert(key.clone(), sender);
        }
        let sinks = Arc::clone(&self.sinks);
        tokio::spawn(async move {
            tokio::time::sleep(CONNECT_TIMEOUT * 4).await;
            lock(&sinks).remove(&key);
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
    }
}
