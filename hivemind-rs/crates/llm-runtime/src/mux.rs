//! Carries many TCP connections over one byte stream, so a loopback server inside a sandbox can be reached
//! from outside it through a single anonymous pipe.
//!
//! The Worker side ([`run_proxy`]) accepts local TCP connections and opens one channel per connection. The
//! bridge side ([`run_bridge`], the `llm-sandbox-bridge` program that runs inside the sandbox) connects each
//! channel to its target on loopback. Bytes move in both directions. A FIN half-closes one direction, and a
//! RESET tears a channel down.
//!
//! A frame is `kind (1 byte) | channel id (u32, big-endian) | payload length (u32, big-endian) | payload`.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// The largest payload one frame carries.
pub const MAX_PAYLOAD: usize = 64 * 1024;
/// Channels open at once. A connection beyond this is closed at once.
pub const MAX_CHANNELS: usize = 64;

const HEADER_LEN: usize = 9;
const OUT_QUEUE: usize = 64;
const IN_QUEUE: usize = 16;

/// What a frame means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// The Worker opened a channel; the bridge connects it to its target.
    Open,
    /// Bytes for a channel.
    Data,
    /// The sender will send no more bytes on this channel.
    Fin,
    /// The channel is gone on the sender's side; tear it down.
    Reset,
}

impl FrameKind {
    fn code(self) -> u8 {
        match self {
            Self::Open => 1,
            Self::Data => 2,
            Self::Fin => 3,
            Self::Reset => 4,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Open),
            2 => Some(Self::Data),
            3 => Some(Self::Fin),
            4 => Some(Self::Reset),
            _ => None,
        }
    }
}

/// One frame on the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub id: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    fn control(kind: FrameKind, id: u32) -> Self {
        Self {
            kind,
            id,
            payload: Vec::new(),
        }
    }
}

/// Serializes one frame.
pub fn encode(frame: &Frame) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + frame.payload.len());
    out.push(frame.kind.code());
    out.extend_from_slice(&frame.id.to_be_bytes());
    // The payload length is bounded by MAX_PAYLOAD, which fits in u32.
    out.extend_from_slice(&(frame.payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&frame.payload);
    out
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Frame) -> io::Result<()> {
    writer.write_all(&encode(frame)).await?;
    writer.flush().await
}

/// Reads one frame. `Ok(None)` means the stream ended cleanly between two frames.
async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Frame>> {
    let mut header = [0u8; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        let read = reader.read(&mut header[filled..]).await?;
        if read == 0 {
            return if filled == 0 {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        filled += read;
    }
    let kind = FrameKind::from_code(header[0])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown frame kind"))?;
    let id = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
    let length = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if length > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame payload is larger than the limit",
        ));
    }
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload).await?;
    Ok(Some(Frame { kind, id, payload }))
}

/// What a channel receives from the other side.
enum Event {
    Data(Vec<u8>),
    Fin,
    Reset,
}

/// Open channels by id. The sender is how a received frame reaches its connection.
type Channels = Arc<Mutex<HashMap<u32, mpsc::Sender<Event>>>>;

fn lock(channels: &Channels) -> MutexGuard<'_, HashMap<u32, mpsc::Sender<Event>>> {
    // A poisoned table only means another task panicked while holding it. The map is still consistent.
    channels
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut frames: mpsc::Receiver<Frame>,
) -> io::Result<()> {
    while let Some(frame) = frames.recv().await {
        write_frame(&mut writer, &frame).await?;
    }
    Ok(())
}

/// Hands a received frame to its channel. Frames for unknown channels are dropped.
async fn dispatch(frame: Frame, channels: &Channels) {
    let sender = lock(channels).get(&frame.id).cloned();
    let Some(sender) = sender else {
        return;
    };
    let event = match frame.kind {
        FrameKind::Data => Event::Data(frame.payload),
        FrameKind::Fin => Event::Fin,
        FrameKind::Reset => {
            lock(channels).remove(&frame.id);
            Event::Reset
        }
        // Only the bridge handles Open. The proxy never expects one.
        FrameKind::Open => return,
    };
    let _ = sender.send(event).await;
}

/// Whether a channel's downstream side finished with the peer's FIN or was aborted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// The peer sent FIN. Keep reading upstream until the connection ends on its own.
    Finished,
    /// Reset, a failed write, or a closed table. Drop the connection now.
    Aborted,
}

/// Connection to channel: reads the TCP connection and sends its bytes as frames.
async fn relay_up(mut reader: OwnedReadHalf, id: u32, frames: mpsc::Sender<Frame>) {
    let mut buffer = vec![0u8; MAX_PAYLOAD];
    loop {
        let frame = match reader.read(&mut buffer).await {
            Ok(0) => Frame::control(FrameKind::Fin, id),
            Ok(read) => Frame {
                kind: FrameKind::Data,
                id,
                payload: buffer[..read].to_vec(),
            },
            Err(_) => Frame::control(FrameKind::Reset, id),
        };
        let last = frame.kind != FrameKind::Data;
        if frames.send(frame).await.is_err() || last {
            return;
        }
    }
}

/// Channel to connection: writes frames received for this channel into the TCP connection.
async fn relay_down(mut writer: OwnedWriteHalf, mut inbound: mpsc::Receiver<Event>) -> Side {
    while let Some(event) = inbound.recv().await {
        match event {
            Event::Data(bytes) => {
                if writer.write_all(&bytes).await.is_err() {
                    return Side::Aborted;
                }
            }
            Event::Fin => {
                let _ = writer.shutdown().await;
                return Side::Finished;
            }
            Event::Reset => return Side::Aborted,
        }
    }
    // The table was cleared, so the mux is shutting down.
    Side::Aborted
}

/// Runs one channel until both directions are done, or until it is reset.
async fn pump(
    stream: TcpStream,
    id: u32,
    inbound: mpsc::Receiver<Event>,
    frames: mpsc::Sender<Frame>,
    channels: Channels,
) {
    let (reader, writer) = stream.into_split();
    let upstream = tokio::spawn(relay_up(reader, id, frames.clone()));
    match relay_down(writer, inbound).await {
        Side::Aborted => {
            upstream.abort();
            // The peer must learn that the channel is gone. Otherwise its connection stays open, and a
            // generation that nobody reads keeps running.
            let _ = frames.send(Frame::control(FrameKind::Reset, id)).await;
        }
        Side::Finished => {
            let _ = upstream.await;
        }
    }
    lock(&channels).remove(&id);
}

async fn read_loop_proxy<R: AsyncRead + Unpin>(
    mut reader: R,
    channels: Channels,
) -> io::Result<()> {
    while let Some(frame) = read_frame(&mut reader).await? {
        dispatch(frame, &channels).await;
    }
    Ok(())
}

fn finish(joined: Result<io::Result<()>, tokio::task::JoinError>) -> io::Result<()> {
    match joined {
        Ok(result) => result,
        Err(error) => Err(io::Error::other(error)),
    }
}

/// Worker side. Accepts connections on `listener` and carries each one over the stream.
///
/// Returns when the listener fails, or when the stream ends or fails. Every open connection is closed then.
pub async fn run_proxy<R, W>(listener: TcpListener, reader: R, writer: W) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (frames, frame_queue) = mpsc::channel(OUT_QUEUE);
    let channels: Channels = Arc::default();
    let mut writer_task: JoinHandle<io::Result<()>> = tokio::spawn(write_loop(writer, frame_queue));
    let mut reader_task: JoinHandle<io::Result<()>> =
        tokio::spawn(read_loop_proxy(reader, channels.clone()));
    let mut next_id: u32 = 1;

    let outcome = loop {
        tokio::select! {
            accepted = listener.accept() => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => break Err(error),
                };
                let (inbound_tx, inbound_rx) = mpsc::channel(IN_QUEUE);
                let id = {
                    let mut table = lock(&channels);
                    if table.len() >= MAX_CHANNELS {
                        None
                    } else {
                        while table.contains_key(&next_id) || next_id == 0 {
                            next_id = next_id.wrapping_add(1);
                        }
                        table.insert(next_id, inbound_tx);
                        Some(next_id)
                    }
                };
                if let Some(id) = id {
                    if frames.send(Frame::control(FrameKind::Open, id)).await.is_err() {
                        break Err(io::Error::other("the stream to the bridge is closed"));
                    }
                    tokio::spawn(pump(stream, id, inbound_rx, frames.clone(), channels.clone()));
                } else {
                    drop(stream);
                }
            }
            joined = &mut reader_task => break finish(joined),
            joined = &mut writer_task => break finish(joined),
        }
    };

    lock(&channels).clear();
    reader_task.abort();
    writer_task.abort();
    outcome
}

/// Opens one channel's target and carries the channel over the stream. A failed connect sends a RESET.
async fn open_target(
    id: u32,
    target: SocketAddr,
    inbound: mpsc::Receiver<Event>,
    frames: mpsc::Sender<Frame>,
    channels: Channels,
) {
    match TcpStream::connect(target).await {
        Ok(stream) => pump(stream, id, inbound, frames, channels).await,
        Err(_) => {
            lock(&channels).remove(&id);
            let _ = frames.send(Frame::control(FrameKind::Reset, id)).await;
        }
    }
}

/// Bridge side. Connects each channel the Worker opens to `target`, and carries the bytes back.
///
/// Returns when the stream ends (the Worker went away) or fails.
pub async fn run_bridge<R, W>(reader: R, writer: W, target: SocketAddr) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (frames, frame_queue) = mpsc::channel(OUT_QUEUE);
    let channels: Channels = Arc::default();
    let writer_task: JoinHandle<io::Result<()>> = tokio::spawn(write_loop(writer, frame_queue));
    let mut reader = reader;

    let outcome = loop {
        match read_frame(&mut reader).await {
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
            Ok(Some(frame)) if frame.kind == FrameKind::Open => {
                let (inbound_tx, inbound_rx) = mpsc::channel(IN_QUEUE);
                let accepted = {
                    let mut table = lock(&channels);
                    if table.len() >= MAX_CHANNELS || table.contains_key(&frame.id) {
                        false
                    } else {
                        table.insert(frame.id, inbound_tx);
                        true
                    }
                };
                if accepted {
                    tokio::spawn(open_target(
                        frame.id,
                        target,
                        inbound_rx,
                        frames.clone(),
                        channels.clone(),
                    ));
                } else {
                    let _ = frames
                        .send(Frame::control(FrameKind::Reset, frame.id))
                        .await;
                }
            }
            Ok(Some(frame)) => dispatch(frame, &channels).await,
        }
    };

    lock(&channels).clear();
    writer_task.abort();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that answers one line with the line in upper case, then closes.
    async fn upper_case_server() -> SocketAddr {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut line = Vec::new();
                    let mut byte = [0u8; 1];
                    while stream.read(&mut byte).await.unwrap_or(0) == 1 {
                        line.push(byte[0]);
                        if byte[0] == b'\n' {
                            break;
                        }
                    }
                    let answer = String::from_utf8_lossy(&line).to_uppercase();
                    let _ = stream.write_all(answer.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        address
    }

    /// Joins a proxy and a bridge with an in-memory pipe, and returns the proxy's loopback address.
    async fn connected_pair(target: SocketAddr) -> SocketAddr {
        let (worker_end, bridge_end) = tokio::io::duplex(1 << 20);
        let (worker_read, worker_write) = tokio::io::split(worker_end);
        let (bridge_read, bridge_write) = tokio::io::split(bridge_end);
        tokio::spawn(run_bridge(bridge_read, bridge_write, target));
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind proxy");
        let address = listener.local_addr().expect("proxy address");
        tokio::spawn(run_proxy(listener, worker_read, worker_write));
        address
    }

    #[tokio::test]
    async fn a_frame_round_trips_through_its_encoding() {
        let frame = Frame {
            kind: FrameKind::Data,
            id: 0x0102_0304,
            payload: b"abc".to_vec(),
        };
        let bytes = encode(&frame);
        assert_eq!(bytes[0], FrameKind::Data.code());
        assert_eq!(&bytes[1..5], &[1, 2, 3, 4]);
        assert_eq!(&bytes[5..9], &[0, 0, 0, 3]);
        let mut reader = &bytes[..];
        let decoded = read_frame(&mut reader).await.expect("decode");
        assert_eq!(decoded, Some(frame));
        assert_eq!(read_frame(&mut reader).await.expect("end"), None);
    }

    #[tokio::test]
    async fn an_unknown_kind_or_an_oversized_payload_is_refused() {
        let mut unknown = &[9u8, 0, 0, 0, 1, 0, 0, 0, 0][..];
        assert!(read_frame(&mut unknown).await.is_err());

        let mut oversized = Vec::new();
        oversized.push(FrameKind::Data.code());
        oversized.extend_from_slice(&1u32.to_be_bytes());
        oversized.extend_from_slice(&((MAX_PAYLOAD as u32) + 1).to_be_bytes());
        let mut reader = &oversized[..];
        assert!(read_frame(&mut reader).await.is_err());
    }

    #[tokio::test]
    async fn bytes_move_both_ways_through_one_stream() {
        let target = upper_case_server().await;
        let proxy = connected_pair(target).await;
        let mut client = TcpStream::connect(proxy).await.expect("connect");
        client.write_all(b"hello\n").await.expect("write");
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.expect("read");
        assert_eq!(answer, b"HELLO\n");
    }

    #[tokio::test]
    async fn several_connections_are_carried_at_once() {
        let target = upper_case_server().await;
        let proxy = connected_pair(target).await;
        let mut tasks = Vec::new();
        for word in ["alpha", "beta", "gamma"] {
            tasks.push(tokio::spawn(async move {
                let mut client = TcpStream::connect(proxy).await.expect("connect");
                client
                    .write_all(format!("{word}\n").as_bytes())
                    .await
                    .expect("write");
                let mut answer = Vec::new();
                client.read_to_end(&mut answer).await.expect("read");
                (word, answer)
            }));
        }
        for task in tasks {
            let (word, answer) = task.await.expect("task");
            assert_eq!(answer, format!("{}\n", word.to_uppercase()).into_bytes());
        }
    }

    #[tokio::test]
    async fn a_target_that_is_not_listening_closes_the_client() {
        // Bind and drop a listener to get a loopback port with nothing behind it.
        let closed = {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bind");
            listener.local_addr().expect("address")
        };
        let proxy = connected_pair(closed).await;
        let mut client = TcpStream::connect(proxy).await.expect("connect");
        let mut answer = Vec::new();
        let _ = client.read_to_end(&mut answer).await;
        assert!(answer.is_empty(), "nothing is answered");
    }

    /// Receives every frame the other side writes, in order, until the stream ends.
    fn frames_from<R: AsyncRead + Unpin + Send + 'static>(
        mut reader: R,
    ) -> mpsc::UnboundedReceiver<Frame> {
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(frame)) = read_frame(&mut reader).await {
                if sender.send(frame).is_err() {
                    return;
                }
            }
        });
        receiver
    }

    /// The next frame from the proxy. A frame that never comes fails the test rather than hanging it.
    async fn next_frame(frames: &mut mpsc::UnboundedReceiver<Frame>) -> Frame {
        tokio::time::timeout(std::time::Duration::from_secs(10), frames.recv())
            .await
            .expect("a frame arrives")
            .expect("the stream stays open")
    }

    #[tokio::test]
    async fn a_local_write_failure_resets_the_channel_on_the_peer() {
        let (worker_end, peer_end) = tokio::io::duplex(1 << 20);
        let (worker_read, worker_write) = tokio::io::split(worker_end);
        let (peer_read, mut peer_write) = tokio::io::split(peer_end);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind proxy");
        let proxy = listener.local_addr().expect("proxy address");
        tokio::spawn(run_proxy(listener, worker_read, worker_write));
        let mut frames = frames_from(peer_read);

        let client = TcpStream::connect(proxy).await.expect("connect");
        let open = next_frame(&mut frames).await;
        assert_eq!(open.kind, FrameKind::Open);
        let id = open.id;

        // Closing the client makes the proxy send FIN. Wait for it, so the proxy's reads have ended before the
        // writes below start to fail.
        drop(client);
        assert_eq!(
            next_frame(&mut frames).await,
            Frame::control(FrameKind::Fin, id)
        );

        // The first writes into the closed connection can still succeed, so keep sending until one fails. The
        // proxy must then tell the peer that the channel is gone.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let data = Frame {
                kind: FrameKind::Data,
                id,
                payload: vec![b'x'; 1024],
            };
            write_frame(&mut peer_write, &data)
                .await
                .expect("send data");
            let reply =
                tokio::time::timeout(std::time::Duration::from_millis(200), frames.recv()).await;
            if let Ok(Some(frame)) = reply {
                if frame.kind == FrameKind::Reset && frame.id == id {
                    return;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the peer never learned that the channel was reset"
            );
        }
    }
}
