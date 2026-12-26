//! Client for a running `layer-engine` process (see `native/layer-engine`).
//!
//! It only needs the process's stdin and stdout, so the same client serves an engine in a container, in an
//! AppContainer, or directly on a development host. Calls may run at the same time: the engine batches forward
//! requests of different sequences that wait together.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

/// The engine refuses longer frames, and so does this client.
const MAX_FRAME: usize = 256 << 20;
/// Requests that may wait for the engine's stdin before callers do.
const QUEUE: usize = 64;

const INFO: u8 = 1;
const RENDER: u8 = 2;
const TOKENIZE: u8 = 3;
const EMBED: u8 = 4;
const PIECE: u8 = 5;
const OPEN: u8 = 6;
const FORWARD: u8 = 7;
const CLOSE: u8 = 8;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    /// The process ended or broke the protocol. Every sequence is gone.
    #[error("the layer engine stopped")]
    Stopped,
    /// The engine refused this request and keeps running.
    #[error("the layer engine refused the request: {0}")]
    Refused(String),
    #[error("the layer engine sent an answer that makes no sense")]
    BadAnswer,
    #[error("the request is too large for the layer engine")]
    TooLarge,
}

/// What a running engine holds.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EngineInfo {
    /// Values in the hidden state of one token.
    pub hidden: u32,
    pub head: bool,
    pub layers: bool,
    /// Whether it holds the last layer and samples tokens.
    pub tail: bool,
    pub seqs: u32,
    /// Tokens each sequence may hold.
    pub ctx: u32,
    /// Tokens one forward request may carry.
    pub batch: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChatTurn {
    pub role: String,
    pub content: String,
}

/// The text of one token, as raw bytes because a character may span tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenPiece {
    pub end_of_answer: bool,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Forwarded {
    /// Little-endian f32 values for the next part, one row per token.
    Hidden(Vec<u8>),
    /// The token the last part sampled.
    Token(i32),
    /// The last part took the states and was not asked to sample.
    Accepted,
}

type Answer = Result<Vec<u8>, EngineError>;

#[derive(Default)]
struct Pending {
    next_id: u32,
    waiting: HashMap<u32, oneshot::Sender<Answer>>,
    stopped: bool,
}

/// Cheap to clone. The engine ends when its stdin closes, which happens once every clone is dropped.
#[derive(Clone)]
pub struct EngineClient {
    requests: mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<Pending>>,
}

fn lock(pending: &Mutex<Pending>) -> MutexGuard<'_, Pending> {
    pending.lock().unwrap_or_else(|error| error.into_inner())
}

/// Fails every waiting call, and every later one.
fn stop(pending: &Mutex<Pending>) {
    let waiting = {
        let mut pending = lock(pending);
        pending.stopped = true;
        std::mem::take(&mut pending.waiting)
    };
    for (_, sender) in waiting {
        let _ = sender.send(Err(EngineError::Stopped));
    }
}

impl EngineClient {
    /// Starts talking to an engine through its stdin and stdout.
    pub fn new(
        mut stdin: impl AsyncWrite + Unpin + Send + 'static,
        mut stdout: impl AsyncRead + Unpin + Send + 'static,
    ) -> Self {
        let (requests, mut queue) = mpsc::channel::<Vec<u8>>(QUEUE);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let writer_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            while let Some(frame) = queue.recv().await {
                if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
                    stop(&writer_pending);
                    return;
                }
            }
            let _ = stdin.shutdown().await;
        });
        let reader_pending = Arc::clone(&pending);
        tokio::spawn(async move {
            while let Some((id, answer)) = read_answer(&mut stdout).await {
                let Some(sender) = lock(&reader_pending).waiting.remove(&id) else {
                    break;
                };
                // The caller may have gone away; its answer is dropped.
                let _ = sender.send(answer);
            }
            stop(&reader_pending);
        });
        Self { requests, pending }
    }

    #[must_use]
    pub fn is_stopped(&self) -> bool {
        lock(&self.pending).stopped
    }

    async fn call(&self, op: u8, parts: &[&[u8]]) -> Answer {
        let length = 5 + parts.iter().map(|part| part.len()).sum::<usize>();
        if length > MAX_FRAME {
            return Err(EngineError::TooLarge);
        }
        // Waiting for room before taking an id keeps the order of ids and frames the same.
        let permit = self
            .requests
            .reserve()
            .await
            .map_err(|_| EngineError::Stopped)?;
        let (sender, receiver) = oneshot::channel();
        let id = {
            let mut pending = lock(&self.pending);
            if pending.stopped {
                return Err(EngineError::Stopped);
            }
            let id = pending.next_id;
            pending.next_id = id.wrapping_add(1);
            pending.waiting.insert(id, sender);
            id
        };
        let mut frame = Vec::with_capacity(4 + length);
        frame.extend_from_slice(&u32::try_from(length).unwrap_or(u32::MAX).to_le_bytes());
        frame.extend_from_slice(&id.to_le_bytes());
        frame.push(op);
        for part in parts {
            frame.extend_from_slice(part);
        }
        permit.send(frame);
        receiver.await.unwrap_or(Err(EngineError::Stopped))
    }

    pub async fn info(&self) -> Result<EngineInfo, EngineError> {
        let answer = self.call(INFO, &[]).await?;
        serde_json::from_slice(&answer).map_err(|_| EngineError::BadAnswer)
    }

    /// The prompt the model's own chat template makes of a conversation.
    pub async fn render(&self, turns: &[ChatTurn]) -> Result<String, EngineError> {
        let body = serde_json::to_vec(turns).map_err(|_| EngineError::BadAnswer)?;
        let answer = self.call(RENDER, &[&body]).await?;
        String::from_utf8(answer).map_err(|_| EngineError::BadAnswer)
    }

    pub async fn tokenize(&self, text: &str) -> Result<Vec<i32>, EngineError> {
        let answer = self.call(TOKENIZE, &[text.as_bytes()]).await?;
        if answer.len() % 4 != 0 {
            return Err(EngineError::BadAnswer);
        }
        Ok(answer
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| i32::from_le_bytes(*word))
            .collect())
    }

    /// The hidden states that enter the first layer.
    pub async fn embed(&self, tokens: &[i32]) -> Result<Vec<u8>, EngineError> {
        let body: Vec<u8> = tokens
            .iter()
            .flat_map(|token| token.to_le_bytes())
            .collect();
        self.call(EMBED, &[&body]).await
    }

    pub async fn piece(&self, token: i32) -> Result<TokenPiece, EngineError> {
        let answer = self.call(PIECE, &[&token.to_le_bytes()]).await?;
        let (end, bytes) = answer.split_first().ok_or(EngineError::BadAnswer)?;
        Ok(TokenPiece {
            end_of_answer: *end != 0,
            bytes: bytes.to_vec(),
        })
    }

    /// Starts a sequence, dropping what it held.
    pub async fn open(
        &self,
        seq: u32,
        temperature: f32,
        top_p: f32,
        seed: u32,
    ) -> Result<(), EngineError> {
        let words = [
            seq.to_le_bytes(),
            temperature.to_le_bytes(),
            top_p.to_le_bytes(),
            seed.to_le_bytes(),
        ];
        self.call(OPEN, &[words.as_flattened()]).await.map(drop)
    }

    /// Pushes the states of the tokens from `position` on through the layers. `tail` is what `info` said.
    pub async fn forward(
        &self,
        seq: u32,
        position: u32,
        sample: bool,
        hidden: &[u8],
        tail: bool,
    ) -> Result<Forwarded, EngineError> {
        let answer = self
            .call(
                FORWARD,
                &[
                    &seq.to_le_bytes(),
                    &position.to_le_bytes(),
                    &[u8::from(sample)],
                    hidden,
                ],
            )
            .await?;
        match (tail, sample) {
            (false, _) if answer.len() == hidden.len() => Ok(Forwarded::Hidden(answer)),
            (true, false) if answer.is_empty() => Ok(Forwarded::Accepted),
            (true, true) => <[u8; 4]>::try_from(answer.as_slice())
                .map(|word| Forwarded::Token(i32::from_le_bytes(word)))
                .map_err(|_| EngineError::BadAnswer),
            _ => Err(EngineError::BadAnswer),
        }
    }

    pub async fn close(&self, seq: u32) -> Result<(), EngineError> {
        self.call(CLOSE, &[&seq.to_le_bytes()]).await.map(drop)
    }
}

/// One answer, or nothing once the engine is gone or stops making sense.
async fn read_answer(stdout: &mut (impl AsyncRead + Unpin)) -> Option<(u32, Answer)> {
    let length = stdout.read_u32_le().await.ok()? as usize;
    if !(5..=MAX_FRAME).contains(&length) {
        return None;
    }
    let id = stdout.read_u32_le().await.ok()?;
    let status = stdout.read_u8().await.ok()?;
    let mut payload = vec![0; length - 5];
    stdout.read_exact(&mut payload).await.ok()?;
    let answer = match status {
        0 => Ok(payload),
        1 => Err(EngineError::Refused(
            String::from_utf8_lossy(&payload).into_owned(),
        )),
        _ => return None,
    };
    Some((id, answer))
}

#[cfg(test)]
mod tests;
