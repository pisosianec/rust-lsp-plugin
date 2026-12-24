//! Opt-in Windows host. The initial transport is still stdio until IPC lands.

mod job;
mod owner;

use super::{RustAnalyzerMcpServer, configure, standalone};
use job::Job;
use owner::Owner;
use rust_lsp_plugin::mcp_server::ServerResult;
use std::os::windows::io::AsRawHandle;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForMultipleObjects, WaitForSingleObject};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

pub(super) fn launch() -> ServerResult<()> {
    match Owner::discover() {
        Some(owner) => supervise(owner),
        None => standalone(),
    }
}

#[cfg(feature = "e2e-test")]
pub(super) fn fixture() -> ServerResult<()> {
    let mut args = std::env::args().skip(2);
    let expected = owner::Identity {
        pid: args.next().ok_or("missing fixture PID")?.parse()?,
        created: args.next().ok_or("missing fixture creation time")?.parse()?,
    };
    // A bad fixture must never fall through to discovery of a real owner.
    supervise(Owner::fixture(expected).ok_or("invalid fixture owner")?)
}

fn supervise(owner: Owner) -> ServerResult<()> {
    if !owner.alive() {
        return Ok(());
    }
    let Some(job) = Job::enter(owner.identity.pid) else {
        if !owner.alive() {
            return Ok(());
        }
        return standalone();
    };
    // Assignment is irreversible. Once bound, never fall back or re-open a PID.
    if !owner.alive() {
        job.finish(0);
    }
    let owner = Arc::new(owner);
    let startup_owner = owner.clone();
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let Ok(worker) = thread::Builder::new().spawn(move || {
        if let Err(error) = host(startup_owner, signal) {
            eprintln!("daemon startup failed: {error}");
        }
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
async fn host(owner: Arc<Owner>, stop: CancellationToken) -> ServerResult<()> {
    let host = RustAnalyzerMcpServer::with_shutdown(stop.clone());
    // Keep the registry alive without counting a synthetic client.
    host.state().disconnect();
    configure(&host)?;
    if owner.alive() && !stop.is_cancelled() {
        // EOF or a failed handshake ends just this connection. The next step
        // replaces this one transport with the owner-scoped accept loop.
        let _ = host.new_client().serve_stdio().await;
    }
    stop.cancelled().await;
    Ok(())
}
