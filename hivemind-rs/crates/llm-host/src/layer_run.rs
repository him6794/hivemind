//! Answers a request whose layers are spread over several Workers. Runs on the Worker that holds the first layers.
//!
//! The answer survives a lost Worker: the run starts again along a path without it, reading the prompt and the
//! tokens generated so far, and goes on with the next token. The caller sees neither a gap nor a repeat. When this
//! Worker itself is lost, Nodepool gives the tokens to another Worker with the first layers, which goes on the same way.

#![allow(clippy::result_large_err)]

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use hivemind_auth::worker_execution::WorkerExecutionVerifier;
use hivemind_petals::process::{ChatTurn, EngineError, Forwarded};
use hivemind_proto::{
    LlmLayerHop, LlmLayerOpen, LlmLayerResult, LlmLayerResultsRequest, LlmLayerStates,
};
use tokio::sync::mpsc;
use tonic::{Code, Status, Streaming};

use crate::host::{HostError, InferInput, SamplingParams};
use crate::layers::{
    blame, blamed, check_hop, connect, Downstream, HeldLayers, LayerDialer, PROMPT_CHUNK,
};

/// The longest wait for one token, prompt included.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(300);

/// One piece of an answer computed by several Workers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerEvent {
    /// A generated token and the text it shows, which is empty while the text may still change.
    Delta { text: String, token: i32 },
    Done {
        /// The text left to show. It comes with the end, so a lost Worker never leaves an answer complete but open.
        text: String,
        prompt_tokens: u64,
        completion_tokens: u64,
        /// `eos`, `word`, or `limit`, as the model server names them.
        stop_type: &'static str,
        /// The Workers whose layers computed the final answer, in order.
        workers: Vec<String>,
    },
}

/// What a request needs besides its text.
pub struct LayerRequest {
    pub request_id: String,
    pub worker_id: String,
    pub hops: Vec<LlmLayerHop>,
    pub sampling: SamplingParams,
    pub seed: u32,
    /// Tokens another Worker generated and whose text the caller has.
    pub resume: Vec<i32>,
}

pub struct LayerRunner {
    pub held: Arc<HeldLayers>,
    pub dialer: LayerDialer,
    pub verifier: WorkerExecutionVerifier,
}

/// Picks one Worker per range so that the ranges join from `from` to `total`, without the `failed` ones. Earlier hops
/// are preferred. Trying every branch matters because ranges of replaced plans may not join up.
fn choose_path(
    hops: &[LlmLayerHop],
    failed: &HashSet<String>,
    from: u32,
    total: u32,
) -> Option<Vec<LlmLayerHop>> {
    // Works from the last layer back: the best next hop for each layer a range may start at.
    let mut starts: Vec<u32> = hops.iter().map(|hop| hop.start_layer).collect();
    starts.sort_unstable();
    starts.dedup();
    let mut next = std::collections::HashMap::new();
    for start in starts.into_iter().rev() {
        let hop = hops.iter().find(|hop| {
            hop.start_layer == start
                && hop.end_layer > start
                && !failed.contains(&hop.worker_id)
                && (hop.end_layer == total || next.contains_key(&hop.end_layer))
        });
        if let Some(hop) = hop {
            next.insert(start, hop);
        }
    }
    let mut path = Vec::new();
    let mut at = from;
    while at != total {
        let hop = *next.get(&at)?;
        path.push(hop.clone());
        at = hop.end_layer;
    }
    Some(path)
}

/// Turns token bytes into text, holding back incomplete characters and what may become a stop sequence.
struct TextFilter {
    stop: Vec<String>,
    bytes: Vec<u8>,
    held: String,
}

impl TextFilter {
    fn new(stop: Vec<String>) -> Self {
        Self {
            stop,
            bytes: Vec::new(),
            held: String::new(),
        }
    }

    /// Adds a token's bytes. Returns the text that can be shown and whether a stop sequence ended the answer.
    fn push(&mut self, piece: &[u8]) -> (String, bool) {
        self.bytes.extend_from_slice(piece);
        self.decode(false);
        let found = self
            .stop
            .iter()
            .filter_map(|stop| self.held.find(stop.as_str()))
            .min();
        if let Some(at) = found {
            self.held.truncate(at);
            return (std::mem::take(&mut self.held), true);
        }
        let keep = self
            .stop
            .iter()
            .map(|stop| partial_suffix(&self.held, stop))
            .max()
            .unwrap_or(0);
        let rest = self.held.split_off(self.held.len() - keep);
        (std::mem::replace(&mut self.held, rest), false)
    }

    /// Whatever is still held back, once the answer is over.
    fn finish(&mut self) -> String {
        self.decode(true);
        std::mem::take(&mut self.held)
    }

    fn decode(&mut self, last: bool) {
        loop {
            match std::str::from_utf8(&self.bytes) {
                Ok(text) => {
                    self.held.push_str(text);
                    self.bytes.clear();
                    return;
                }
                Err(error) => {
                    let (good, bad) = self.bytes.split_at(error.valid_up_to());
                    self.held.push_str(&String::from_utf8_lossy(good));
                    let bad = bad.to_vec();
                    match error.error_len() {
                        Some(length) => {
                            self.held.push(char::REPLACEMENT_CHARACTER);
                            self.bytes = bad[length..].to_vec();
                        }
                        None if last => {
                            self.held.push(char::REPLACEMENT_CHARACTER);
                            self.bytes.clear();
                            return;
                        }
                        None => {
                            self.bytes = bad;
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// How many bytes at the end of `text` are a beginning of `stop`.
fn partial_suffix(text: &str, stop: &str) -> usize {
    stop.char_indices()
        .map(|(at, _)| at)
        .skip(1)
        .filter(|at| text.ends_with(&stop[..*at]))
        .max()
        .unwrap_or(0)
}

/// Why an attempt ended.
enum Failure {
    /// A Worker of the path is gone or refuses; another path may work.
    Hop(Status),
    /// Trying again would not help.
    Fatal(HostError),
}

impl From<EngineError> for Failure {
    fn from(error: EngineError) -> Self {
        Self::Fatal(engine_error(error))
    }
}

fn engine_error(error: EngineError) -> HostError {
    HostError::Module(error.to_string())
}

/// The answer so far, which outlives a failed attempt.
struct Answer {
    /// Prompt and generated tokens.
    tokens: Vec<i32>,
    prompt: usize,
    /// The most tokens to generate: what was asked for, or what the context leaves.
    limit: usize,
    filter: TextFilter,
}

impl Answer {
    fn generated(&self) -> usize {
        self.tokens.len() - self.prompt
    }
}

impl LayerRunner {
    /// Starts a streamed answer. A place in the layers is taken before this returns, so a busy Worker refuses the
    /// call instead of opening an empty stream.
    pub async fn start(
        self,
        input: InferInput,
        request: LayerRequest,
    ) -> Result<mpsc::Receiver<Result<LayerEvent, HostError>>, HostError> {
        for hop in &request.hops {
            check_hop(
                &self.verifier,
                &request.request_id,
                &self.held.model_id,
                hop,
            )
            .map_err(|_| HostError::InvalidRequest("a layer token is not valid".to_owned()))?;
        }
        let sequence = self.held.sequence().ok_or(HostError::Busy)?;
        let (events, receiver) = mpsc::channel(32);
        tokio::spawn(async move {
            let work = self.answer(input, request, sequence, &events);
            let outcome = tokio::select! {
                outcome = work => outcome,
                // The caller went away: dropping the work frees every Worker of the path.
                () = events.closed() => return,
            };
            if let Err(error) = outcome {
                let _ = events.send(Err(error)).await;
            }
        });
        Ok(receiver)
    }

    async fn answer(
        &self,
        input: InferInput,
        request: LayerRequest,
        sequence: crate::layers::Sequence,
        events: &mpsc::Sender<Result<LayerEvent, HostError>>,
    ) -> Result<(), HostError> {
        let head = self.held.client();
        let prompt = match input {
            InferInput::Prompt(prompt) => prompt,
            InferInput::Messages(messages) => {
                let turns: Vec<ChatTurn> = messages
                    .into_iter()
                    .map(|message| ChatTurn {
                        role: message.role,
                        content: message.content,
                    })
                    .collect();
                head.render(&turns).await.map_err(engine_error)?
            }
        };
        let tokens = head.tokenize(&prompt).await.map_err(engine_error)?;
        let room = self.held.context_size() as usize;
        if tokens.is_empty() {
            return Err(HostError::InvalidRequest("the prompt is empty".to_owned()));
        }
        if tokens.len() >= room {
            return Err(HostError::InvalidRequest(format!(
                "the prompt has {} tokens, and this model holds {room} here",
                tokens.len()
            )));
        }
        let limit = (request.sampling.max_new_tokens as usize).min(room - tokens.len());
        let mut answer = Answer {
            prompt: tokens.len(),
            tokens,
            limit,
            filter: TextFilter::new(request.sampling.stop.clone()),
        };
        if request.resume.len() >= limit && !request.resume.is_empty() {
            return Err(HostError::InvalidRequest(
                "there is nothing left to generate".to_owned(),
            ));
        }
        for token in &request.resume {
            // Brings the filter to where the other Worker left it. The caller has the text this returns.
            let piece = head.piece(*token).await.map_err(engine_error)?;
            if piece.end_of_answer || answer.filter.push(&piece.bytes).1 {
                return Err(HostError::InvalidRequest(
                    "the answer to go on with is already complete".to_owned(),
                ));
            }
            answer.tokens.push(*token);
        }
        let total = request
            .hops
            .iter()
            .map(|hop| hop.end_layer)
            .max()
            .unwrap_or(self.held.end);
        let mut failed = HashSet::new();
        let mut last_failure = None;
        loop {
            let Some(path) = choose_path(&request.hops, &failed, self.held.end, total) else {
                return Err(match last_failure {
                    Some(Code::ResourceExhausted) => HostError::Busy,
                    _ => HostError::Module(
                        "no Worker is left for some layers of this model".to_owned(),
                    ),
                });
            };
            match self
                .attempt(&request, &path, &sequence, &mut answer, events)
                .await
            {
                Ok(()) => return Ok(()),
                Err(Failure::Fatal(error)) => return Err(error),
                Err(Failure::Hop(status)) => {
                    // Each round drops one Worker of the path, so the rounds end.
                    let worker = blamed(&status)
                        .filter(|name| path.iter().any(|hop| hop.worker_id == *name))
                        .or_else(|| path.first().map(|hop| hop.worker_id.clone()));
                    let Some(worker) = worker else {
                        return Err(HostError::Module(status.message().to_owned()));
                    };
                    tracing::warn!(
                        request_id = %request.request_id,
                        worker_id = %worker,
                        reason = %status.message(),
                        generated = answer.generated(),
                        "a Worker left a shared model request, going on without it"
                    );
                    last_failure = Some(status.code());
                    failed.insert(worker);
                }
            }
        }
    }

    /// Runs along one path until the answer is complete or a Worker fails.
    async fn attempt(
        &self,
        request: &LayerRequest,
        path: &[LlmLayerHop],
        sequence: &crate::layers::Sequence,
        answer: &mut Answer,
        events: &mpsc::Sender<Result<LayerEvent, HostError>>,
    ) -> Result<(), Failure> {
        let sampling = &request.sampling;
        let top_p = sampling.top_p.unwrap_or(0.95);
        // A sampler that starts again must not repeat the random numbers it already used.
        let seed = request
            .seed
            .wrapping_add(u32::try_from(answer.generated()).unwrap_or(0));
        sequence.open(sampling.temperature, top_p, seed).await?;
        let (mut results, mut next) = match path.last() {
            None => (None, None),
            Some(last) => {
                let run_id = format!("{:016x}", rand::random::<u64>());
                let results = self.results(request, last, &run_id).await?;
                let next = Downstream::open(
                    &self.dialer,
                    LlmLayerOpen {
                        request_id: request.request_id.clone(),
                        run_id,
                        model_id: self.held.model_id.clone(),
                        path: path.to_vec(),
                        temperature: sampling.temperature,
                        top_p,
                        seed,
                    },
                )
                .await
                .map_err(Failure::Hop)?;
                (Some((results, last.worker_id.as_str())), Some(next))
            }
        };
        let head = self.held.client();
        let mut position = 0;
        loop {
            // The whole text so far on the first round, one token on every later one.
            let mut own_token = None;
            while position < answer.tokens.len() {
                let end = (position + PROMPT_CHUNK).min(answer.tokens.len());
                let sample = end == answer.tokens.len();
                let hidden = head.embed(&answer.tokens[position..end]).await?;
                let at = u32::try_from(position).unwrap_or(u32::MAX);
                match (sequence.forward(at, sample, &hidden).await?, &mut next) {
                    (Forwarded::Hidden(hidden), Some(next)) => {
                        let states = LlmLayerStates {
                            position: at,
                            sample,
                            hidden,
                        };
                        if !next.send(states).await {
                            return Err(Failure::Hop(next.failure().await));
                        }
                    }
                    (Forwarded::Token(token), None) => own_token = Some(token),
                    (Forwarded::Accepted, None) => {}
                    _ => {
                        return Err(Failure::Fatal(HostError::Module(
                            "the path does not match the layers of this Worker".to_owned(),
                        )))
                    }
                }
                position = end;
            }
            let token = match (&mut results, &mut next) {
                (Some((results, last)), Some(next)) => receive(results, last, next).await?,
                _ => own_token.ok_or_else(|| {
                    Failure::Fatal(HostError::Module("no token was sampled".to_owned()))
                })?,
            };
            let piece = head.piece(token).await?;
            answer.tokens.push(token);
            let (text, stopped) = if piece.end_of_answer {
                (String::new(), false)
            } else {
                answer.filter.push(&piece.bytes)
            };
            let stop_type = if piece.end_of_answer {
                Some("eos")
            } else if stopped {
                Some("word")
            } else if answer.generated() >= answer.limit {
                Some("limit")
            } else {
                None
            };
            let text = if stop_type.is_some() && !stopped {
                text + &answer.filter.finish()
            } else {
                text
            };
            if let Some(stop_type) = stop_type {
                let others = path.iter().map(|hop| hop.worker_id.clone());
                let done = LayerEvent::Done {
                    text,
                    prompt_tokens: answer.prompt as u64,
                    completion_tokens: answer.generated() as u64,
                    stop_type,
                    workers: std::iter::once(request.worker_id.clone())
                        .chain(others)
                        .collect(),
                };
                let _ = events.send(Ok(done)).await;
                return Ok(());
            }
            let _ = events.send(Ok(LayerEvent::Delta { text, token })).await;
        }
    }

    async fn results(
        &self,
        request: &LayerRequest,
        last: &LlmLayerHop,
        run_id: &str,
    ) -> Result<Streaming<LlmLayerResult>, Failure> {
        let ask = async {
            Ok(connect(&self.dialer, &last.endpoint)
                .await?
                .results(LlmLayerResultsRequest {
                    request_id: request.request_id.clone(),
                    run_id: run_id.to_owned(),
                    model_id: self.held.model_id.clone(),
                    hop: Some(last.clone()),
                })
                .await?
                .into_inner())
        };
        ask.await
            .map_err(|status: Status| Failure::Hop(blame(status, &last.worker_id)))
    }
}

/// The next token. When the path breaks, the run's own error is preferred because it names the Worker.
async fn receive(
    results: &mut Streaming<LlmLayerResult>,
    last: &str,
    next: &mut Downstream,
) -> Result<i32, Failure> {
    let status = tokio::select! {
        biased;
        message = results.message() => match message {
            Ok(Some(result)) => return Ok(result.token),
            Ok(None) => None,
            Err(status) => Some(status),
        },
        status = next.failure() => return Err(Failure::Hop(status)),
        () = tokio::time::sleep(TOKEN_TIMEOUT) => {
            return Err(Failure::Hop(Status::deadline_exceeded("no token arrived in time")));
        }
    };
    // The last Worker drops its results as it reports its own failure, so the report is a moment behind.
    match tokio::time::timeout(Duration::from_secs(2), next.failure()).await {
        Ok(status) => Err(Failure::Hop(status)),
        Err(_) => Err(Failure::Hop(blame(
            status.unwrap_or_else(|| Status::unavailable("the last Worker stopped answering")),
            last,
        ))),
    }
}

#[cfg(test)]
mod tests;
