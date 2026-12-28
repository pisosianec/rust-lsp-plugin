//! One newline-delimited MCP stream per pipe. No request ID translation.

use super::RustAnalyzerMcpServer;
use rmcp::RoleServer;
use rmcp::model::{
    ClientJsonRpcMessage, ClientNotification, JsonRpcMessage, RequestId, ServerJsonRpcMessage,
};
use rmcp::transport::{Transport, async_rw::JsonRpcMessageCodec};
use std::collections::HashMap;
use std::io::{self, ErrorKind, Write};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::bytes::BytesMut;
use tokio_util::codec::Decoder;

const FRAME_BYTES: usize = 8 * 1024 * 1024;
const PENDING_BYTES: usize = 2 * FRAME_BYTES;
const MAX_PENDING: usize = 16;
const MAX_OUTPUT: usize = 16;
const IO_LIMIT: Duration = Duration::from_secs(15);
const INITIALIZE_LIMIT: Duration = Duration::from_secs(30);
const REQUEST_LIMIT: Duration = Duration::from_secs(180);

pub(super) async fn relay(pipe: NamedPipeClient) -> io::Result<()> {
    let (read, write) = tokio::io::split(pipe);
    let result = tokio::select! {
        result = forward(tokio::io::stdin(), write, Destination::Pipe) => result,
        result = forward(read, tokio::io::stdout(), Destination::Stdout) => {
            result.and(Err(ErrorKind::UnexpectedEof.into()))
        }
    };
    // A dead stream cannot safely carry a fabricated JSON-RPC reply. Report
    // the loss on the frontend's stderr, even for a clean pipe EOF.
    result.map_err(|error| io::Error::new(error.kind(),
        "MCP daemon connection interrupted. Private buffers lost. Start a new connection and reopen current text. Pending edits have unknown outcomes. Do not replay them."
    ))
}

#[derive(Clone, Copy)]
enum Destination {
    Pipe,
    Stdout,
}

async fn forward(
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    destination: Destination,
) -> io::Result<()> {
    let mut frames = Frames::new(input);
    while frames.read().await? {
        timeout(
            IO_LIMIT,
            write_frame(&mut output, &frames.line, destination),
        )
        .await??;
    }
    Ok(())
}

async fn write_frame(
    output: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
    destination: Destination,
) -> io::Result<()> {
    if let Destination::Pipe = destination {
        // Mio can accept a whole overlapped pipe write before it completes.
        // Submit the delimiter separately so a stalled frame hits the deadline.
        let (body, newline) = bytes.split_at(bytes.len() - 1);
        output.write_all(body).await?;
        output.write_all(newline).await?;
    } else {
        output.write_all(bytes).await?;
    }
    output.flush().await
}

// rmcp selects receive against other events. Keep partial bytes and the first
// byte deadline across cancellation. Idle initialized chats need no heartbeat.
struct Frames<R> {
    input: BufReader<R>,
    line: Vec<u8>,
    deadline: Option<Instant>,
}

impl<R: AsyncRead + Unpin> Frames<R> {
    fn new(input: R) -> Self {
        Self {
            input: BufReader::new(input),
            line: Vec::new(),
            deadline: None,
        }
    }

    async fn read(&mut self) -> io::Result<bool> {
        if self.deadline.is_none() {
            self.line.clear();
            if self.input.fill_buf().await?.is_empty() {
                return Ok(false);
            }
            self.deadline = Some(Instant::now() + IO_LIMIT);
        }
        let remaining = FRAME_BYTES - self.line.len();
        let mut limited = (&mut self.input).take(remaining as u64);
        timeout_at(
            self.deadline.unwrap(),
            limited.read_until(b'\n', &mut self.line),
        )
        .await??;
        if self.line.last() != Some(&b'\n') {
            return Err(ErrorKind::InvalidData.into());
        }
        self.deadline = None;
        Ok(true)
    }
}

struct Outgoing {
    line: Vec<u8>,
    deadline: Instant,
    done: oneshot::Sender<()>,
}

pub(super) async fn serve(server: RustAnalyzerMcpServer, pipe: NamedPipeServer) {
    let (read, write) = tokio::io::split(pipe);
    let (output, messages) = mpsc::channel(MAX_OUTPUT);
    let transport = Connection {
        frames: Frames::new(read),
        output,
        pending: HashMap::new(),
        initialize_by: Some(Instant::now() + INITIALIZE_LIMIT),
        failed: false,
    };
    tokio::select! {
        _ = server.serve_connection(transport) => {}
        _ = write_messages(write, messages) => {}
    }
}

struct Connection<R> {
    frames: Frames<R>,
    output: mpsc::Sender<Outgoing>,
    pending: HashMap<RequestId, (Instant, usize)>,
    initialize_by: Option<Instant>,
    failed: bool,
}

impl<R: AsyncRead + Unpin + Send> Transport<RoleServer> for Connection<R> {
    type Error = io::Error;

    fn send(
        &mut self,
        message: ServerJsonRpcMessage,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        match &message {
            JsonRpcMessage::Response(response) => {
                self.pending.remove(&response.id);
            }
            JsonRpcMessage::Error(error) => {
                self.pending.remove(&error.id);
            }
            _ => {}
        }
        // rmcp spawns send futures independently. Reserve queue capacity
        // synchronously so a stalled reader cannot accumulate waiting tasks.
        let (done, written) = oneshot::channel();
        let mut line = BoundedLine(Vec::new());
        if serde_json::to_writer(&mut line, &message).is_err() {
            self.failed = true;
        } else {
            line.0.push(b'\n');
            let frame = Outgoing {
                line: line.0,
                deadline: Instant::now() + IO_LIMIT,
                done,
            };
            if self.output.try_send(frame).is_err() {
                self.failed = true;
            }
        }
        async move { written.await.map_err(|_| ErrorKind::BrokenPipe.into()) }
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        while !self.failed {
            let deadline = self
                .pending
                .values()
                .map(|p| p.0)
                .chain(self.initialize_by)
                .min();
            let available = match deadline {
                Some(end) if end <= Instant::now() => return None,
                Some(end) => timeout_at(end, self.frames.read()).await.ok()?.ok()?,
                None => self.frames.read().await.ok()?,
            };
            if !available {
                return None;
            }
            let bytes = self.frames.line.len();
            let mut line = BytesMut::from(self.frames.line.as_slice());
            let mut codec =
                JsonRpcMessageCodec::<ClientJsonRpcMessage>::new_with_max_length(FRAME_BYTES);
            let Some(message) = codec.decode(&mut line).ok()? else {
                // Preserve rmcp's handling of unknown notifications.
                continue;
            };
            match &message {
                JsonRpcMessage::Request(request) => {
                    if self.pending.len() >= MAX_PENDING
                        || self.pending.contains_key(&request.id)
                        || self.pending.values().map(|p| p.1).sum::<usize>() + bytes > PENDING_BYTES
                    {
                        return None;
                    }
                    self.pending
                        .insert(request.id.clone(), (Instant::now() + REQUEST_LIMIT, bytes));
                }
                JsonRpcMessage::Notification(n)
                    if matches!(
                        n.notification,
                        ClientNotification::InitializedNotification(_)
                    ) =>
                {
                    self.initialize_by = None;
                }
                _ => {}
            }
            return Some(message);
        }
        None
    }

    async fn close(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn write_messages(
    mut output: impl AsyncWrite + Unpin,
    mut messages: mpsc::Receiver<Outgoing>,
) -> io::Result<()> {
    while let Some(frame) = messages.recv().await {
        let write = write_frame(&mut output, &frame.line, Destination::Pipe);
        timeout_at(frame.deadline, write).await??;
        let _ = frame.done.send(());
    }
    Ok(())
}

// Match the rmcp JSON codec without allocating an unbounded serialized reply.
struct BoundedLine(Vec<u8>);

impl Write for BoundedLine {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() >= FRAME_BYTES - self.0.len() {
            return Err(ErrorKind::InvalidData.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn truncated_or_oversized_input_is_never_forwarded() {
        let mut truncated = Frames::new(&b"{}"[..]);
        assert_eq!(
            truncated.read().await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        let mut large = vec![b'x'; FRAME_BYTES + 1];
        large[FRAME_BYTES] = b'\n';
        let mut frames = Frames::new(large.as_slice());
        assert_eq!(
            frames.read().await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(frames.line.len(), FRAME_BYTES);
    }

    #[tokio::test]
    async fn interrupted_receive_keeps_partial_bytes_and_frame_boundaries() {
        let (mut input, reader) = tokio::io::duplex(32);
        let mut frames = Frames::new(reader);
        input.write_all(b"{").await.unwrap();
        tokio::select! {
            biased;
            _ = frames.read() => panic!("unexpected complete frame"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(frames.line, b"{");
        input.write_all(b"}\r\n{}\n").await.unwrap();
        drop(input);
        assert!(frames.read().await.unwrap());
        assert_eq!(frames.line, b"{}\r\n");
        assert!(frames.read().await.unwrap());
        assert_eq!(frames.line, b"{}\n");
        assert!(!frames.read().await.unwrap());
    }
}
