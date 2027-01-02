//! One newline-delimited MCP stream per pipe. No request ID translation.

use super::RustAnalyzerMcpServer;
use rmcp::RoleServer;
use rmcp::model::{
    ClientJsonRpcMessage, ClientNotification, ClientRequest, JsonRpcMessage, JsonRpcRequest,
    RequestId, ServerJsonRpcMessage,
};
use rmcp::transport::{Transport, async_rw::JsonRpcMessageCodec};
use std::collections::HashMap;
use std::io::{self, ErrorKind, Write};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use tokio_util::bytes::BytesMut;
use tokio_util::codec::Decoder;

const FRAME_BYTES: usize = 8 * 1024 * 1024;
const PENDING_BYTES: usize = 128 * 1024 * 1024;
const MAX_PENDING: usize = 128;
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
    // A full daemon deliberately stops reading requests. The frontend must
    // allow that wait without relaxing the deadline on replies to Codex.
    let write_limit = match destination {
        Destination::Pipe => REQUEST_LIMIT,
        Destination::Stdout => IO_LIMIT,
    };
    while frames.read().await? {
        timeout(
            write_limit,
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
    let (transport, messages) = Connection::new(read);
    tokio::select! {
        _ = server.serve_connection(transport) => {}
        _ = write_messages(write, messages) => {}
    }
}

struct Pending {
    deadline: Instant,
    bytes: usize,
    reply: mpsc::OwnedPermit<Outgoing>,
}

struct Connection<R> {
    frames: Frames<R>,
    output: mpsc::Sender<Outgoing>,
    pending: HashMap<RequestId, Pending>,
    // rmcp cancels receive whenever a reply is ready. Keep the next request
    // and its original deadline across those polls without rereading the pipe.
    waiting: Option<(JsonRpcRequest<ClientRequest>, Instant)>,
    initialize_by: Option<Instant>,
    failed: bool,
}

impl<R: AsyncRead + Unpin> Connection<R> {
    fn new(read: R) -> (Self, mpsc::Receiver<Outgoing>) {
        // Pending requests and queued replies share a single bound. Even if
        // all requests finish together, each reply already has a slot.
        let (output, messages) = mpsc::channel(MAX_PENDING);
        let connection = Self {
            frames: Frames::new(read),
            output,
            pending: HashMap::new(),
            waiting: None,
            initialize_by: Some(Instant::now() + INITIALIZE_LIMIT),
            failed: false,
        };
        (connection, messages)
    }
}

impl<R: AsyncRead + Unpin + Send> Transport<RoleServer> for Connection<R> {
    type Error = io::Error;

    fn send(
        &mut self,
        message: ServerJsonRpcMessage,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        let pending = match &message {
            JsonRpcMessage::Response(response) => self.pending.remove(&response.id),
            JsonRpcMessage::Error(error) => self.pending.remove(&error.id),
            _ => None,
        };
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
            if let Some(request) = pending {
                request.reply.send(frame);
            } else if self.output.try_send(frame).is_err() {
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
                .map(|p| p.deadline)
                .chain(self.waiting.as_ref().map(|(_, end)| *end))
                .chain(self.initialize_by)
                .min();
            if deadline.is_some_and(|end| end <= Instant::now()) {
                return None;
            }
            if self.waiting.is_some() {
                let bytes = self.frames.line.len();
                if self.pending.values().map(|p| p.bytes).sum::<usize>() + bytes > PENDING_BYTES {
                    // A response cancels this receive and releases its input
                    // bytes in send. The next poll rechecks the same frame.
                    sleep_until(deadline?).await;
                    return None;
                }
                let reply = timeout_at(deadline?, self.output.clone().reserve_owned())
                    .await
                    .ok()?
                    .ok()?;
                let (request, deadline) = self.waiting.take()?;
                self.pending.insert(
                    request.id.clone(),
                    Pending {
                        deadline,
                        bytes,
                        reply,
                    },
                );
                return Some(JsonRpcMessage::Request(request));
            }
            let available = match deadline {
                Some(end) => timeout_at(end, self.frames.read()).await.ok()?.ok()?,
                None => self.frames.read().await.ok()?,
            };
            if !available {
                return None;
            }
            let mut line = BytesMut::from(self.frames.line.as_slice());
            let mut codec =
                JsonRpcMessageCodec::<ClientJsonRpcMessage>::new_with_max_length(FRAME_BYTES);
            let Some(message) = codec.decode(&mut line).ok()? else {
                // Preserve rmcp's handling of unknown notifications.
                continue;
            };
            match message {
                JsonRpcMessage::Request(request) => {
                    if self.pending.contains_key(&request.id) {
                        return None;
                    }
                    self.waiting = Some((request, Instant::now() + REQUEST_LIMIT));
                }
                JsonRpcMessage::Notification(n)
                    if matches!(
                        n.notification,
                        ClientNotification::InitializedNotification(_)
                    ) =>
                {
                    self.initialize_by = None;
                    return Some(JsonRpcMessage::Notification(n));
                }
                other => return Some(other),
            }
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

    fn pings(ids: impl IntoIterator<Item = i64>) -> Vec<u8> {
        let mut input = Vec::new();
        for id in ids {
            writeln!(input, r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#).unwrap();
        }
        input
    }

    async fn expect_request(connection: &mut Connection<&[u8]>, id: i64) {
        let Some(JsonRpcMessage::Request(request)) = connection.receive().await else {
            panic!("missing request {id}");
        };
        assert_eq!(request.id, RequestId::Number(id));
    }

    async fn expect_waiting(connection: &mut Connection<&[u8]>) {
        // Model rmcp selecting a response while the next request is waiting.
        tokio::task::yield_now().await;
        tokio::select! {
            biased;
            _ = connection.receive() => panic!("request admitted or connection closed at capacity"),
            _ = std::future::ready(()) => {}
        }
        assert!(connection.waiting.is_some());
    }

    fn pong(id: i64) -> ServerJsonRpcMessage {
        JsonRpcMessage::response(rmcp::model::ServerResult::empty(()), RequestId::Number(id))
    }

    #[tokio::test]
    async fn all_128_replies_fit_and_the_next_request_resumes_after_dequeue() {
        let input = pings(1..=129);
        let (mut connection, mut output) = Connection::new(input.as_slice());
        for id in 1..=128 {
            expect_request(&mut connection, id).await;
        }
        expect_waiting(&mut connection).await;
        let replies: Vec<_> = (1..=128)
            .rev()
            .map(|id| tokio::spawn(connection.send(pong(id))))
            .collect();
        assert_eq!(output.len(), 128);
        expect_waiting(&mut connection).await;
        for (id, reply) in (1..=128).rev().zip(replies) {
            let frame = output.try_recv().unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&frame.line).unwrap()["id"],
                id
            );
            frame.done.send(()).unwrap();
            reply.await.unwrap().unwrap();
            if id == 128 {
                expect_request(&mut connection, 129).await;
            }
        }
        assert!(connection.receive().await.is_none());
    }

    #[tokio::test]
    async fn combined_input_limit_holds_the_next_frame_until_a_reply() {
        let input = pings(1..=18);
        let (mut connection, _output) = Connection::new(input.as_slice());
        // Simulate full frames without allocating 128 MiB in the test.
        for id in 1..=16 {
            expect_request(&mut connection, id).await;
            connection
                .pending
                .get_mut(&RequestId::Number(id))
                .unwrap()
                .bytes = FRAME_BYTES;
        }
        assert_eq!(PENDING_BYTES, 128 * 1024 * 1024);
        expect_waiting(&mut connection).await;
        drop(connection.send(pong(1)));
        expect_request(&mut connection, 17).await;
        expect_request(&mut connection, 18).await;
    }

    #[tokio::test]
    async fn duplicate_outstanding_ids_still_close_the_connection() {
        let input = pings([1, 1]);
        let (mut connection, _output) = Connection::new(input.as_slice());
        expect_request(&mut connection, 1).await;
        assert!(connection.receive().await.is_none());
    }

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
