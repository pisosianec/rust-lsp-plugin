//! Session runtime for stdio-backed JSON-RPC servers such as `rust-analyzer`.

use lsp_server::{Message, Notification, Request, RequestId, Response, ResponseError};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, BufWriter, Read};
#[cfg(windows)]
use std::os::windows::io::OwnedHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvError, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const HOST_CANCEL_INTERVAL: Duration = Duration::from_millis(25);
const HOST_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(200);
pub(super) const HOST_EVENT_LIMIT: usize = 1024;

// Scope the token to the synchronous dispatch, never to the shared analyzer
// or its startup. Dropping a cancelled future must release a blocked reader.
tokio::task_local! {
    pub(crate) static READ_CANCEL: CancellationToken;
}

fn read_cancelled() -> bool {
    READ_CANCEL
        .try_with(CancellationToken::is_cancelled)
        .unwrap_or(false)
}

fn cancelled_request() -> SessionError {
    SessionError::ServerError(ResponseError {
        code: -32800,
        message: "read cancelled".into(),
        data: None,
    })
}

// Both MCP modes cancel active waits on host exit. Only the Windows daemon
// requires nested jobs. Standalone must also work when nesting is unavailable.
#[derive(Clone)]
pub(crate) struct HostShutdown {
    stop: CancellationToken,
    #[cfg(windows)]
    require_job: bool,
    // Keep access to children independent of the workspace locks. A launch
    // may be stuck in initialize or a reader may be blocked writing to stdin.
    pub(crate) low_memory: CancellationToken,
    processes: Arc<Mutex<Vec<std::sync::Weak<AnalyzerProcess>>>>,
}

impl HostShutdown {
    pub(crate) fn standalone(stop: CancellationToken) -> Self {
        Self {
            stop,
            #[cfg(windows)]
            require_job: false,
            low_memory: CancellationToken::new(),
            processes: Arc::default(),
        }
    }

    pub(crate) fn daemon(stop: CancellationToken) -> Self {
        Self {
            #[cfg(windows)]
            require_job: true,
            ..Self::standalone(stop)
        }
    }

    pub(crate) fn token(&self) -> &CancellationToken {
        &self.stop
    }

    fn register(&self, process: &Arc<AnalyzerProcess>) -> Result<(), SessionError> {
        let mut processes = self.processes.lock().expect("processes poisoned");
        if self.low_memory.is_cancelled() || self.stop.is_cancelled() {
            drop(processes);
            process.kill();
            let _ = process.child.lock().expect("child poisoned").wait();
            return Err(SessionError::Disconnected);
        }
        processes.retain(|weak| weak.strong_count() != 0);
        processes.push(Arc::downgrade(process));
        Ok(())
    }

    #[cfg(windows)]
    pub(crate) fn kill_analyzers(&self) {
        let processes = std::mem::take(&mut *self.processes.lock().expect("processes poisoned"));
        for process in processes.into_iter().filter_map(|weak| weak.upgrade()) {
            process.kill();
        }
    }
}

struct AnalyzerProcess {
    child: Mutex<Child>,
    #[cfg(windows)]
    job: Mutex<Option<OwnedHandle>>,
}

impl AnalyzerProcess {
    fn kill(&self) {
        #[cfg(windows)]
        drop(self.job.lock().expect("job poisoned").take());
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
        }
    }
}

#[cfg(windows)]
#[test]
fn standalone_cancellation_does_not_require_a_nested_job() {
    let stop = CancellationToken::new();
    let standalone = HostShutdown::standalone(stop.clone());
    let daemon = HostShutdown::daemon(stop.clone());
    assert!(!standalone.require_job);
    assert!(daemon.require_job);
    stop.cancel();
    assert!(standalone.token().is_cancelled() && daemon.token().is_cancelled());
}

fn request_id_from_outgoing(id: u64) -> Result<RequestId, SessionError> {
    let id = i32::try_from(id).map_err(|_| SessionError::Protocol("request id overflow".into()))?;
    Ok(RequestId::from(id))
}

/// Transport-level events emitted by a running session.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// A server notification.
    Notification(Notification),
    /// A normalized progress notification extracted from `$/progress`.
    Progress {
        /// Progress token.
        token: Value,
        /// Progress payload.
        value: Value,
    },
    /// A server-originated request that higher layers may answer.
    ServerRequest(Request),
    /// A line observed on the child process stderr stream.
    Stderr(String),
}

/// Errors produced by session setup, transport, or JSON-RPC handling.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// The child process could not be started.
    #[error("failed to spawn process: {0}")]
    Spawn(#[source] io::Error),
    /// A required stdio pipe was not available on the spawned process.
    #[error("child process missing {0} pipe")]
    MissingPipe(&'static str),
    /// Transport I/O failed while reading or writing frames.
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    /// A frame body could not be decoded as JSON.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// The peer sent an invalid or unsupported JSON-RPC payload.
    #[error("json-rpc protocol error: {0}")]
    Protocol(String),
    /// The peer answered a request with a JSON-RPC error object.
    #[error("json-rpc request failed: {0:?}")]
    ServerError(ResponseError),
    /// A request exceeded its configured response deadline.
    #[error("request timed out after {timeout:?}: {method}")]
    RequestTimeout {
        /// The JSON-RPC method that timed out.
        method: String,
        /// The configured timeout that elapsed.
        timeout: Duration,
    },
    /// The child process did not exit within the configured shutdown timeout.
    #[error("child process did not exit within {timeout:?}")]
    ProcessExitTimeout {
        /// The configured shutdown timeout that elapsed.
        timeout: Duration,
    },
    /// The child process or transport disconnected before completion.
    #[error("session disconnected")]
    Disconnected,
}

impl From<RecvError> for SessionError {
    fn from(_: RecvError) -> Self {
        Self::Disconnected
    }
}

/// Builder for a stdio-backed JSON-RPC session.
pub struct SessionBuilder {
    program: OsString,
    args: Vec<OsString>,
    current_dir: Option<PathBuf>,
    envs: Vec<(OsString, OsString)>,
    request_timeout: Option<Duration>,
    shutdown_timeout: Duration,
}

impl SessionBuilder {
    /// Creates a builder for the given program.
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            current_dir: None,
            envs: Vec::new(),
            request_timeout: None,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }

    /// Adds a single command-line argument.
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// Adds multiple command-line arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_os_string()));
        self
    }

    /// Sets the child process working directory.
    pub fn current_dir(mut self, path: impl AsRef<Path>) -> Self {
        self.current_dir = Some(path.as_ref().to_path_buf());
        self
    }

    /// Adds an environment variable for the child process.
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.envs
            .push((key.as_ref().to_os_string(), value.as_ref().to_os_string()));
        self
    }

    /// Sets the default timeout applied to `request`.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    /// Sets the maximum time spent waiting for the child process to exit.
    pub fn shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// Spawns the configured child process and starts the session runtime.
    pub fn spawn(self) -> Result<Session, SessionError> {
        self.spawn_for_host(None)
    }

    pub(super) fn spawn_for_host(
        self,
        host: Option<HostShutdown>,
    ) -> Result<Session, SessionError> {
        let supervised = host.is_some();
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if supervised {
                Stdio::null()
            } else {
                Stdio::piped()
            });

        if let Some(current_dir) = self.current_dir {
            command.current_dir(current_dir);
        }

        for (key, value) in self.envs {
            command.env(key, value);
        }

        #[cfg(windows)]
        let (mut child, job) = spawn_windows(command, host.as_ref())?;
        #[cfg(not(windows))]
        let mut child = command.spawn().map_err(SessionError::Spawn)?;
        let stdin = child
            .stdin
            .take()
            .ok_or(SessionError::MissingPipe("stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or(SessionError::MissingPipe("stdout"))?;
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, event_rx, stderr_handle) = if supervised {
            // The daemon has no consumer of raw notifications or stderr.
            let (tx, rx) = mpsc::sync_channel(HOST_EVENT_LIMIT);
            (Events::Supervised(tx), rx, None)
        } else {
            let stderr = child
                .stderr
                .take()
                .ok_or(SessionError::MissingPipe("stderr"))?;
            let (tx, rx) = mpsc::channel();
            let handle = spawn_stderr_thread(stderr, tx.clone());
            (Events::All(tx), rx, Some(handle))
        };
        let process = Arc::new(AnalyzerProcess {
            child: Mutex::new(child),
            #[cfg(windows)]
            job: Mutex::new(job),
        });
        if let Some(host) = &host {
            host.register(&process)?;
        }
        let terminated = Arc::new(AtomicBool::new(false));
        let analysis = Arc::new(AnalysisStatus::default());
        let reader_handle = spawn_stdout_thread(
            stdout,
            Arc::clone(&pending),
            event_tx,
            Arc::clone(&terminated),
            analysis.clone(),
        );

        Ok(Session {
            writer: Mutex::new(BufWriter::new(stdin)),
            process,
            pending,
            next_id: AtomicU64::new(1),
            event_rx: Mutex::new(Some(event_rx)),
            reader_handle: Mutex::new(Some(reader_handle)),
            stderr_handle: Mutex::new(stderr_handle),
            terminated,
            analysis,
            request_timeout: self.request_timeout,
            shutdown_timeout: self.shutdown_timeout,
            shutdown_sent: AtomicBool::new(false),
            host_shutdown: host,
        })
    }
}

#[cfg(windows)]
fn spawn_windows(
    mut command: Command,
    host: Option<&HostShutdown>,
) -> Result<(Child, Option<OwnedHandle>), SessionError> {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::{ChildExt, CommandExt};
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED, ResumeThread};

    // Neither the desktop host nor the standalone frontend has a console
    // for a console-mode analyzer or rustup proxy to inherit.
    let Some(host) = host else {
        let child = command
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(SessionError::Spawn)?;
        return Ok((child, None));
    };

    // Contain rustup proxies and their descendants before they can spawn.
    // Standalone can still supervise the direct child if nesting is unavailable.
    let mut job = match codex_desktop_host::kill_on_close() {
        Ok(job) => Some(job),
        Err(error) if host.require_job => return Err(SessionError::Spawn(error)),
        Err(_) => None,
    };
    let mut child = command
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .spawn()
        .map_err(SessionError::Spawn)?;
    // SAFETY: use only the new child's process and primary thread handles.
    if let Some(handle) = &job
        && unsafe { AssignProcessToJobObject(handle.as_raw_handle(), child.as_raw_handle()) } == 0
    {
        if host.require_job {
            let error = io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            return Err(SessionError::Spawn(error));
        }
        job = None;
    }
    let error = if host.stop.is_cancelled() || host.low_memory.is_cancelled() {
        SessionError::Disconnected
    } else {
        // SAFETY: the child owns this primary thread, created suspended above.
        match unsafe { ResumeThread(child.main_thread_handle().as_raw_handle()) } {
            1 => return Ok((child, job)),
            u32::MAX => SessionError::Spawn(io::Error::last_os_error()),
            _ => SessionError::Protocol("unexpected child suspend count".into()),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    Err(error)
}

type PendingMap = Arc<Mutex<HashMap<u64, Sender<Result<Value, SessionError>>>>>;

/// Reusable transport session around a stdio-speaking JSON-RPC server.
pub struct Session {
    writer: Mutex<BufWriter<std::process::ChildStdin>>,
    process: Arc<AnalyzerProcess>,
    pending: PendingMap,
    next_id: AtomicU64,
    event_rx: Mutex<Option<Receiver<SessionEvent>>>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
    stderr_handle: Mutex<Option<JoinHandle<()>>>,
    terminated: Arc<AtomicBool>,
    analysis: Arc<AnalysisStatus>,
    request_timeout: Option<Duration>,
    shutdown_timeout: Duration,
    shutdown_sent: AtomicBool,
    host_shutdown: Option<HostShutdown>,
}

// The stdout reader is the sole writer. Odd revisions identify uninterrupted
// healthy intervals. A complete reload between two samples must be observable.
#[derive(Default)]
struct AnalysisStatus(AtomicU64);

impl AnalysisStatus {
    fn update(&self, params: &Value) {
        let ready = params["quiescent"] == true && params["health"] == "ok";
        if self.revision().is_some() != ready {
            self.0.fetch_add(1, Ordering::Release);
        }
    }

    fn revision(&self) -> Option<u64> {
        let revision = self.0.load(Ordering::Acquire);
        (revision % 2 == 1).then_some(revision)
    }
}

impl Session {
    pub(super) fn analysis_revision(&self) -> Option<u64> {
        self.analysis.revision()
    }

    pub(super) fn supervised(&self) -> bool {
        self.host_shutdown.is_some()
    }

    pub(crate) fn is_terminated(&self) -> bool {
        if self.terminated.load(Ordering::SeqCst) || self.stopping() {
            return true;
        }
        // A descendant can keep stdio open after the supervised process
        // exits. Check the original child without blocking an eviction sweep.
        #[cfg(windows)]
        if self.host_shutdown.is_some()
            && let Ok(mut child) = self.process.child.try_lock()
            && let Ok(Some(_)) = child.try_wait()
        {
            self.terminated.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    fn stopping(&self) -> bool {
        self.host_shutdown
            .as_ref()
            .is_some_and(|host| host.stop.is_cancelled() || host.low_memory.is_cancelled())
    }

    // Both initialize and ordinary requests can be waiting on a silent child.
    // Only MCP host sessions slice active waits. Idle sessions have no timer.
    pub(super) fn receive<T>(
        &self,
        rx: &Receiver<T>,
        timeout: Option<Duration>,
    ) -> Result<T, RecvTimeoutError> {
        if self.host_shutdown.is_none() && READ_CANCEL.try_with(|_| ()).is_err() {
            return match timeout {
                Some(limit) => rx.recv_timeout(limit),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
        }
        let start = Instant::now();
        loop {
            if self.stopping() || read_cancelled() {
                return Err(RecvTimeoutError::Disconnected);
            }
            let slice = timeout.map_or(HOST_CANCEL_INTERVAL, |limit| {
                HOST_CANCEL_INTERVAL.min(limit.saturating_sub(start.elapsed()))
            });
            match rx.recv_timeout(slice) {
                // Give an already delivered response priority over process exit.
                Err(RecvTimeoutError::Timeout) if self.is_terminated() => {
                    return Err(RecvTimeoutError::Disconnected);
                }
                Err(RecvTimeoutError::Timeout) if timeout.is_none_or(|t| start.elapsed() < t) => {}
                result => return result,
            }
        }
    }

    pub(super) fn shutdown_if_stopping(&mut self) {
        if self
            .host_shutdown
            .as_ref()
            .is_some_and(|host| host.stop.is_cancelled())
            && !thread::panicking()
        {
            // Allow just the final LSP shutdown/exit exchange. The native
            // supervisor bounds blocked writes, reader joins and the total.
            self.host_shutdown = None;
            self.request_timeout = Some(HOST_SHUTDOWN_TIMEOUT);
            self.shutdown_timeout = HOST_SHUTDOWN_TIMEOUT;
            let _ = self.shutdown();
        }
    }

    /// Takes ownership of the event receiver, if it has not already been taken.
    pub fn take_event_receiver(&self) -> Option<Receiver<SessionEvent>> {
        self.event_rx
            .lock()
            .expect("event receiver poisoned")
            .take()
    }

    /// Sends a JSON-RPC request and waits for the correlated response.
    pub fn request<P>(&self, method: &str, params: P) -> Result<Value, SessionError>
    where
        P: Serialize,
    {
        self.request_inner(method, params, self.request_timeout)
    }

    /// Sends a JSON-RPC request using a per-call timeout override.
    pub fn request_with_timeout<P>(
        &self,
        method: &str,
        params: P,
        timeout: Duration,
    ) -> Result<Value, SessionError>
    where
        P: Serialize,
    {
        self.request_inner(method, params, Some(timeout))
    }

    fn request_inner<P>(
        &self,
        method: &str,
        params: P,
        timeout: Option<Duration>,
    ) -> Result<Value, SessionError>
    where
        P: Serialize,
    {
        if read_cancelled() {
            return Err(cancelled_request());
        }
        let request_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let message = Message::Request(Request::new(
            request_id_from_outgoing(request_id)?,
            method.to_owned(),
            params,
        ));

        let (tx, rx) = mpsc::channel();
        {
            let mut pending = self.pending.lock().expect("pending map poisoned");
            if self.is_terminated() {
                return Err(SessionError::Disconnected);
            }
            pending.insert(request_id, tx);
        }

        if let Err(error) = self.write_message(&message) {
            self.pending
                .lock()
                .expect("pending map poisoned")
                .remove(&request_id);
            return Err(error);
        }

        match self.receive(&rx, timeout) {
            Ok(result) => result,
            Err(error) => {
                self.pending
                    .lock()
                    .expect("pending map poisoned")
                    .remove(&request_id);
                if read_cancelled() {
                    let _ = self.cancel_request(request_id_from_outgoing(request_id)?);
                    return Err(cancelled_request());
                }
                match error {
                    RecvTimeoutError::Timeout => Err(SessionError::RequestTimeout {
                        method: method.to_owned(),
                        timeout: timeout.expect("only timed waits can expire"),
                    }),
                    RecvTimeoutError::Disconnected => Err(SessionError::Disconnected),
                }
            }
        }
    }

    /// Sends a JSON-RPC notification.
    pub fn notify<P>(&self, method: &str, params: P) -> Result<(), SessionError>
    where
        P: Serialize,
    {
        let message = Message::Notification(Notification::new(method.to_owned(), params));
        self.write_message(&message)
    }

    /// Sends a JSON-RPC success response to a server-originated request.
    pub fn respond<R>(&self, id: RequestId, result: R) -> Result<(), SessionError>
    where
        R: Serialize,
    {
        let message = Message::Response(Response::new_ok(id, result));
        self.write_message(&message)
    }

    /// Sends a JSON-RPC error response to a server-originated request.
    pub fn respond_error(
        &self,
        id: RequestId,
        code: i64,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Result<(), SessionError> {
        let mut response = Response::new_err(
            id,
            i32::try_from(code)
                .map_err(|_| SessionError::Protocol("response error code overflow".into()))?,
            message.into(),
        );
        if let Some(data) = data {
            response.error = Some(ResponseError {
                data: Some(data),
                ..response.error.expect("new_err sets error")
            });
        }
        let message = Message::Response(response);
        self.write_message(&message)
    }

    /// Requests cancellation for an in-flight request.
    pub fn cancel_request(&self, id: RequestId) -> Result<(), SessionError> {
        self.notify("$/cancelRequest", json!({ "id": id }))
    }

    /// Performs the standard `shutdown` request followed by the `exit` notification.
    pub fn shutdown(&self) -> Result<(), SessionError> {
        if self.shutdown_sent.swap(true, Ordering::SeqCst) {
            return Ok(());
        }

        let result = (|| {
            self.request("shutdown", Value::Null)?;
            self.notify("exit", Value::Null)?;
            self.finish_process()
        })();

        if result.is_err() && !matches!(result, Err(SessionError::ProcessExitTimeout { .. })) {
            self.shutdown_sent.store(false, Ordering::SeqCst);
        }

        result
    }

    fn write_message(&self, message: &Message) -> Result<(), SessionError> {
        if self.is_terminated() {
            return Err(SessionError::Disconnected);
        }

        let mut writer = self.writer.lock().expect("writer poisoned");
        message.write(&mut *writer)?;
        Ok(())
    }

    fn finish_process(&self) -> Result<(), SessionError> {
        self.terminated.store(true, Ordering::SeqCst);
        close_pending(&self.pending, SessionError::Disconnected);

        let (status, forced_shutdown) = {
            let mut child = self.process.child.lock().expect("child poisoned");
            wait_for_child_exit_or_kill(&mut child, self.shutdown_timeout)?
        };
        #[cfg(windows)]
        drop(self.process.job.lock().expect("job poisoned").take());
        self.join_transport();

        if forced_shutdown {
            Err(SessionError::ProcessExitTimeout {
                timeout: self.shutdown_timeout,
            })
        } else if status.success() {
            Ok(())
        } else {
            Err(SessionError::Protocol(format!(
                "child process exited with status {status}"
            )))
        }
    }

    fn join_transport(&self) {
        // A standalone proxy can pass its pipe handles to a descendant even
        // when the OS denied job assignment. Under low memory, drop stdin and
        // let the reader exit on EOF instead of blocking the memory watcher.
        if !self
            .host_shutdown
            .as_ref()
            .is_some_and(|host| host.low_memory.is_cancelled())
        {
            join_transport_threads(&self.reader_handle, &self.stderr_handle);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Close descendant pipe writers before joining either reader.
        #[cfg(windows)]
        drop(self.process.job.lock().expect("job poisoned").take());
        if self.shutdown_sent.load(Ordering::SeqCst) {
            return;
        }

        self.terminated.store(true, Ordering::SeqCst);
        close_pending(&self.pending, SessionError::Disconnected);

        if let Ok(mut child) = self.process.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }

        self.join_transport();
    }
}

fn join_transport_threads(
    reader_handle: &Mutex<Option<JoinHandle<()>>>,
    stderr_handle: &Mutex<Option<JoinHandle<()>>>,
) {
    if let Ok(mut handle) = reader_handle.lock()
        && let Some(handle) = handle.take()
    {
        let _ = handle.join();
    }

    if let Ok(mut handle) = stderr_handle.lock()
        && let Some(handle) = handle.take()
    {
        let _ = handle.join();
    }
}

fn wait_for_child_exit_or_kill(
    child: &mut Child,
    timeout: Duration,
) -> Result<(ExitStatus, bool), SessionError> {
    if let Some(status) = wait_for_child_exit(child, timeout)? {
        return Ok((status, false));
    }

    let _ = child.kill();
    let status = child.wait()?;
    Ok((status, true))
}

fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let start = Instant::now();

    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }

        if start.elapsed() >= timeout {
            return Ok(None);
        }

        thread::sleep(Duration::from_millis(10));
    }
}

enum Events {
    All(Sender<SessionEvent>),
    Supervised(mpsc::SyncSender<SessionEvent>),
}

impl Events {
    fn send(&self, event: SessionEvent) -> Result<(), SessionError> {
        match self {
            Self::All(tx) => tx.send(event).map_err(|_| SessionError::Disconnected),
            // Never block the only reader that can deliver request responses.
            // Losing a control event would make the session unreliable.
            Self::Supervised(tx) => tx.try_send(event).map_err(|error| match error {
                mpsc::TrySendError::Full(_) => {
                    SessionError::Protocol("analyzer event queue full".into())
                }
                mpsc::TrySendError::Disconnected(_) => SessionError::Disconnected,
            }),
        }
    }
}

// lsp-server 0.7.9 resizes its payload buffer from Content-Length before
// reading the body. Bound that allocation before decoding an extension reply.
fn read_bounded(input: &mut impl BufRead) -> io::Result<Option<Message>> {
    const HEADER_LIMIT: usize = 16 * 1024;
    const BODY_LIMIT: usize = 32 * 1024 * 1024;
    let mut header = String::new();
    loop {
        let start = header.len();
        let read = (&mut *input)
            .take((HEADER_LIMIT - start) as u64)
            .read_line(&mut header)?;
        if read == 0 && start == 0 {
            return Ok(None);
        }
        let line = header[start..].strip_suffix("\r\n").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized or malformed LSP header",
            )
        })?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(": ")
            && name.eq_ignore_ascii_case("Content-Length")
            && value.parse::<usize>().is_ok_and(|len| len > BODY_LIMIT)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "LSP response exceeds 32 MiB",
            ));
        }
    }
    Message::read(&mut header.as_bytes().chain(input))
}

fn spawn_stdout_thread(
    stdout: ChildStdout,
    pending: PendingMap,
    event_tx: Events,
    terminated: Arc<AtomicBool>,
    analysis: Arc<AnalysisStatus>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);

        loop {
            let message = match &event_tx {
                Events::Supervised(_) => read_bounded(&mut reader),
                Events::All(_) => Message::read(&mut reader),
            };
            match message {
                Ok(Some(message)) => {
                    if let Message::Notification(n) = &message
                        && n.method == "experimental/serverStatus"
                    {
                        analysis.update(&n.params);
                    }
                    if let Err(error) = handle_incoming_message(message, &pending, &event_tx) {
                        terminated.store(true, Ordering::SeqCst);
                        close_pending(&pending, error);
                        break;
                    }
                }
                Ok(None) => {
                    terminated.store(true, Ordering::SeqCst);
                    close_pending(&pending, SessionError::Disconnected);
                    break;
                }
                Err(error) => {
                    terminated.store(true, Ordering::SeqCst);
                    close_pending(&pending, SessionError::Io(error));
                    break;
                }
            }
        }
    })
}

fn spawn_stderr_thread(stderr: ChildStderr, event_tx: Sender<SessionEvent>) -> JoinHandle<()> {
    thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if event_tx.send(SessionEvent::Stderr(line)).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    })
}

fn close_pending(pending: &PendingMap, error: SessionError) {
    let waiters = pending
        .lock()
        .expect("pending map poisoned")
        .drain()
        .map(|(_, sender)| sender)
        .collect::<Vec<_>>();

    for sender in waiters {
        let _ = sender.send(Err(match &error {
            SessionError::Spawn(inner) => SessionError::Protocol(inner.to_string()),
            SessionError::MissingPipe(pipe) => SessionError::Protocol(pipe.to_string()),
            SessionError::Io(inner) => {
                SessionError::Io(io::Error::new(inner.kind(), inner.to_string()))
            }
            SessionError::Json(inner) => SessionError::Protocol(inner.to_string()),
            SessionError::Protocol(message) => SessionError::Protocol(message.clone()),
            SessionError::ServerError(server) => SessionError::ServerError(server.clone()),
            SessionError::RequestTimeout { method, timeout } => SessionError::RequestTimeout {
                method: method.clone(),
                timeout: *timeout,
            },
            SessionError::ProcessExitTimeout { timeout } => {
                SessionError::ProcessExitTimeout { timeout: *timeout }
            }
            SessionError::Disconnected => SessionError::Disconnected,
        }));
    }
}

fn handle_incoming_message(
    message: Message,
    pending: &PendingMap,
    event_tx: &Events,
) -> Result<(), SessionError> {
    match message {
        Message::Request(request) => event_tx.send(SessionEvent::ServerRequest(request)),
        Message::Notification(notification) => {
            if notification.method == "$/progress" {
                let params_value = &notification.params;
                let token = params_value.get("token").cloned().ok_or_else(|| {
                    SessionError::Protocol("progress notification missing token".into())
                })?;
                let value = params_value.get("value").cloned().ok_or_else(|| {
                    SessionError::Protocol("progress notification missing value".into())
                })?;
                event_tx.send(SessionEvent::Progress { token, value })?;
            }
            if matches!(event_tx, Events::All(_)) {
                event_tx.send(SessionEvent::Notification(notification))?;
            }
            Ok(())
        }
        Message::Response(response) => {
            let id = parse_outgoing_response_id(&response.id)?;
            let result = if let Some(error) = response.error {
                Err(SessionError::ServerError(error))
            } else {
                Ok(response.result.unwrap_or(Value::Null))
            };

            if let Some(sender) = pending.lock().expect("pending map poisoned").remove(&id) {
                let _ = sender.send(result);
            }
            Ok(())
        }
    }
}

fn parse_outgoing_response_id(id: &RequestId) -> Result<u64, SessionError> {
    let value = serde_json::to_value(id)?;
    let number = value
        .as_i64()
        .ok_or_else(|| SessionError::Protocol("response id must be an integer".into()))?;
    u64::try_from(number)
        .map_err(|_| SessionError::Protocol("response id must be non-negative".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervised_frames_bound_headers_and_body_without_consuming_the_next_reply() {
        let mut frames = Vec::new();
        for id in [1, 2] {
            Message::Response(Response::new_ok(RequestId::from(id), "🦀"))
                .write(&mut frames)
                .unwrap();
        }
        let mut input = frames.as_slice();
        for id in [1, 2] {
            let Some(Message::Response(r)) = read_bounded(&mut input).unwrap() else {
                panic!()
            };
            assert_eq!(r.id, RequestId::from(id));
        }
        assert!(read_bounded(&mut input).unwrap().is_none());
        for bad in [
            "x".repeat(20_000),
            "content-length: 33554433\r\n\r\n".into(),
        ] {
            assert_eq!(
                read_bounded(&mut bad.as_bytes()).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn interrupted_analysis_is_observable_even_after_recovery() {
        let status = AnalysisStatus::default();
        let ok = json!({"health":"ok", "quiescent":true});
        assert_eq!(status.revision(), None);
        status.update(&ok);
        let first = status.revision().unwrap();
        status.update(&ok);
        assert_eq!(status.revision(), Some(first));
        status.update(&json!({"health":"ok","quiescent":false}));
        status.update(&ok);
        assert_ne!(status.revision().unwrap(), first);
        status.update(&json!({"health":"warning","quiescent":true}));
        assert_eq!(status.revision(), None);
    }

    #[test]
    fn supervised_events_skip_raw_notifications_and_never_block_responses() {
        let (tx, rx) = mpsc::sync_channel(1);
        let events = Events::Supervised(tx);
        let pending = PendingMap::default();
        let notify = |method: &str, params| {
            let message = Message::Notification(Notification::new(method.to_owned(), params));
            handle_incoming_message(message, &pending, &events)
        };
        notify("textDocument/publishDiagnostics", Value::Null).unwrap();
        let progress = json!({"token": 1, "value": {"kind": "begin"}});
        notify("$/progress", progress.clone()).unwrap();
        assert!(matches!(
            notify("$/progress", progress),
            Err(SessionError::Protocol(_))
        ));
        assert!(matches!(rx.try_recv(), Ok(SessionEvent::Progress { .. })));
        assert!(rx.try_recv().is_err());
    }
}
