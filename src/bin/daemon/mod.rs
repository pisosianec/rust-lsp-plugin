//! One listener and one saved registry per verified Windows owner and access scope.

mod access;
mod activation;
mod client;
mod job;
mod owner;
mod scope;
mod transport;

use super::{RustAnalyzerMcpServer, WorkspaceSessionConfig, standalone};
use job::Job;
use owner::Owner;
use rust_lsp_plugin::mcp_server::ServerResult;
use scope::{HELLO_LEN, READY, Scope};
use std::os::windows::io::AsRawHandle;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    INFINITE, WaitForMultipleObjects, WaitForSingleObject,
};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(2);
const MAX_CLIENTS: usize = 16;
const DEFAULT_IDLE_SECONDS: u64 = 25 * 60;
const SWEEP_PERIOD: Duration = Duration::from_secs(30);
const ANALYZER_REQUEST_LIMIT: Duration = Duration::from_secs(60);

fn idle_limit() -> Duration {
    idle_duration(
        std::env::var("RUST_LSP_PLUGIN_IDLE_SECONDS")
            .ok()
            .as_deref(),
    )
}

fn idle_duration(setting: Option<&str>) -> Duration {
    let seconds = setting
        .and_then(|value| value.parse().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT_IDLE_SECONDS);
    Duration::from_secs(seconds)
}

#[test]
fn idle_duration_defaults_to_twenty_five_minutes_and_honors_overrides() {
    for setting in [None, Some("0"), Some("-1"), Some("invalid")] {
        assert_eq!(idle_duration(setting), Duration::from_secs(1500));
    }
    assert_eq!(idle_duration(Some("90")), Duration::from_secs(90));
}

#[derive(Clone, Copy)]
enum Mode {
    Desktop,
    #[cfg(feature = "e2e-test")]
    Fixture,
}

pub(super) fn launch() -> ServerResult<()> {
    Owner::discover()
        .and_then(|owner| Scope::new(Arc::new(owner), Mode::Desktop))
        .and_then(|scope| client::run(scope, true))
        .unwrap_or_else(standalone)
}

pub(super) fn host_process() -> ServerResult<()> {
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    let owner = match args.as_slice() {
        [] => Owner::discover().ok_or("no verified desktop owner")?,
        [flag, config, embedding]
            if flag == "--codex-config" && embedding.eq_ignore_ascii_case("-Embedding") =>
        {
            activation::receive(std::path::Path::new(config))
                .ok_or("desktop activation unavailable")?
        }
        _ => return Err("invalid pipe host arguments".into()),
    };
    supervise(owner, Mode::Desktop)
}

#[cfg(feature = "e2e-test")]
pub(super) fn fixture(host: bool) -> ServerResult<()> {
    let mut args = std::env::args().skip(2);
    let expected = owner::Identity {
        pid: args.next().ok_or("missing fixture PID")?.parse()?,
        created: args
            .next()
            .ok_or("missing fixture creation time")?
            .parse()?,
    };
    // A bad fixture must never fall through to discovery of a real owner.
    let owner = Owner::fixture(expected).ok_or("invalid fixture owner")?;
    if host {
        return supervise(owner, Mode::Fixture);
    }
    let start = args.next().as_deref() != Some("--attach-only");
    Scope::new(Arc::new(owner), Mode::Fixture)
        .and_then(|scope| client::run(scope, start))
        .ok_or("fixture failed to connect")?
}

fn supervise(owner: Owner, mode: Mode) -> ServerResult<()> {
    if !owner.alive() {
        return Ok(());
    }
    // Only the launcher can fall back. This process has no stdio transport.
    let job = Job::enter(owner.identity.pid).ok_or("daemon containment unavailable")?;
    // Assignment is irreversible. Once bound, never fall back or re-open a PID.
    if !owner.alive() {
        job.finish(0);
    }
    let owner = Arc::new(owner);
    let startup_owner = owner.clone();
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let Ok(worker) = thread::Builder::new().spawn(move || {
        let _ = host(startup_owner, mode, signal);
    }) else {
        job.finish(1);
    };

    // Keep the original thread outside the runtime, including during PATH
    // resolution, initialization, transport teardown and blocking pool drain.
    let handles = [owner.handle.as_raw_handle(), worker.as_raw_handle()];
    // SAFETY: both owned handles remain live until the end of supervision.
    let reason = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
    if reason != WAIT_OBJECT_0 {
        // An unexpected worker exit (including panic) or a failed wait.
        job.finish(1);
    }
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    stop.cancel();
    let remaining = deadline.saturating_duration_since(Instant::now());
    let result = unsafe { WaitForSingleObject(handles[1], remaining.as_millis() as u32) };
    match result {
        WAIT_OBJECT_0 | WAIT_TIMEOUT => job.finish(0),
        _ => job.finish(1),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn host(owner: Arc<Owner>, mode: Mode, stop: CancellationToken) -> ServerResult<()> {
    let scope = Arc::new(Scope::new(owner, mode).ok_or("daemon scope unavailable")?);
    let host = Arc::new(RustAnalyzerMcpServer::with_shutdown(stop.clone()));
    // Keep the registry alive without counting a synthetic client.
    host.state().disconnect();
    host.state().set_workspace_session_config(
        WorkspaceSessionConfig::new(&scope.program)
            .access_context(&scope.key)
            .request_timeout(ANALYZER_REQUEST_LIMIT),
    );
    let mut security = scope
        .access
        .security()
        .ok_or("daemon security unavailable")?;
    let name = scope.pipe_name();
    let mut bind = |first| {
        // SAFETY: the descriptor remains owned here for the entire synchronous
        // CreateNamedPipeW call. Every instance rejects remote connections.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(&name, (&raw mut security.0).cast())
        }
    };
    let mut listener = bind(true)?;
    let mut clients = JoinSet::new();
    let limit = idle_limit();
    let maintenance = async {
        loop {
            tokio::time::sleep(limit.min(SWEEP_PERIOD)).await;
            let state = host.state();
            // At most one sweep in flight. Dropping this future never waits
            // for a child or delays the supervisor's hard deadline.
            let _ = tokio::task::spawn_blocking(move || state.evict_idle(limit)).await;
        }
    };
    tokio::pin!(maintenance);
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = &mut maintenance => break,
            _ = clients.join_next(), if !clients.is_empty() => {}
            connected = listener.connect() => {
                // Keep at least one server handle open across every handoff,
                // even if this client disconnected before ConnectNamedPipe.
                let pipe = std::mem::replace(&mut listener, bind(false)?);
                if connected.is_ok() && clients.len() < MAX_CLIENTS && scope.owner.alive() {
                    clients.spawn(accept(pipe, scope.clone(), host.clone(), stop.clone()));
                }
            }
        }
    }
    drop(listener);
    while clients.join_next().await.is_some() {}
    Ok(())
}

async fn accept(
    mut pipe: NamedPipeServer,
    scope: Arc<Scope>,
    host: Arc<RustAnalyzerMcpServer>,
    stop: CancellationToken,
) {
    let handshake = async {
        let peer = scope.client(&pipe)?;
        let mut hello = [0; HELLO_LEN];
        pipe.read_exact(&mut hello).await.ok()?;
        if hello != scope.hello || !peer.alive() || !scope.owner.alive() || stop.is_cancelled() {
            return None;
        }
        pipe.write_all(READY).await.ok()?;
        Some(peer)
    };
    let _peer = tokio::select! {
        biased;
        _ = stop.cancelled() => return,
        result = tokio::time::timeout(HANDSHAKE_LIMIT, handshake) => {
            let Ok(Some(peer)) = result else { return };
            peer
        }
    };
    transport::serve(host.new_client(), pipe).await;
}
