//! Connect before touching stdio. No retries once a transport is selected.

use super::{HANDSHAKE_LIMIT, Mode, Scope, activation, job, scope::READY, transport};
use rust_lsp_plugin::mcp_server::ServerResult;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::runtime::Builder;
use tokio::time::{sleep, timeout};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_PIPE_BUSY, GetLastError, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateMutexW, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
    WaitForSingleObject,
};

pub(super) const START_LIMIT: Duration = Duration::from_secs(5);
const RETRY_INTERVAL: Duration = Duration::from_millis(25);

pub(super) fn run(scope: Scope, start: bool) -> Option<ServerResult<()>> {
    let runtime = Builder::new_current_thread().enable_all().build().ok()?;
    let result = runtime.block_on(async {
        let pipe = match timeout(START_LIMIT, connect(&scope, start)).await {
            Ok(pipe) => pipe?,
            Err(_) => {
                eprintln!("Rust MCP startup timed out before forwarding.");
                return None;
            }
        };
        // Even an immediate disconnect here can have an unknown outcome.
        Some(transport::relay(pipe).await.map_err(Into::into))
    });
    // Tokio stdin is a blocking read. Pipe EOF must also stop an idle client
    // whose parent still has the write end of stdin open.
    runtime.shutdown_background();
    result
}

async fn connect(scope: &Scope, start: bool) -> Option<NamedPipeClient> {
    let name = scope.pipe_name();
    let mut election = None;
    let mut child: Option<OwnedHandle> = None;
    // Keep the activation channel alive until the normal authenticated pipe
    // is ready. A completed overlapped write need not have reached the host.
    let mut activation_channel = None;
    let mut options = ClientOptions::new();
    options.security_qos_flags(SECURITY_IDENTIFICATION);
    while scope.owner.alive() {
        match options.open(&name) {
            Ok(mut pipe) => {
                let peer = scope.server(&pipe)?;
                let handshake = async {
                    pipe.write_all(&scope.hello).await.ok()?;
                    let mut reply = [0; READY.len()];
                    pipe.read_exact(&mut reply).await.ok()?;
                    (reply == *READY && peer.alive() && scope.owner.alive()).then_some(pipe)
                };
                return timeout(HANDSHAKE_LIMIT, handshake).await.ok()?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(process) = &child {
                    if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } != WAIT_TIMEOUT {
                        if activation_channel.is_some() {
                            eprintln!(
                                "Rust MCP desktop host exited before binding. Check the owner, job and launch environment."
                            );
                        }
                        return None;
                    }
                } else if election.is_some() {
                    // Rechecked after winning. The daemon also requires the
                    // first pipe instance, even if a launcher dies mid-start.
                    match job::parent_job(scope.owner.identity.pid)? {
                        job::ParentJob::Compatible => child = Some(spawn(scope)?),
                        job::ParentJob::ClientOnly => {
                            let (host, channel) = activation::start(scope).await?;
                            child = Some(host);
                            activation_channel = Some(channel);
                        }
                    }
                } else if start && let Some(guard) = elect(scope)? {
                    election = Some(guard);
                    continue;
                }
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
            Err(_) => return None,
        }
        sleep(RETRY_INTERVAL).await;
    }
    None
}

// The first handle reserves startup until readiness or failure. Never wait
// on a mutex held by another client, and never leave a persistent lock file.
fn elect(scope: &Scope) -> Option<Option<OwnedHandle>> {
    let security = scope.access.security()?;
    let name: Vec<u16> = format!("Local\\{}-launch\0", scope.key)
        .encode_utf16()
        .collect();
    // SAFETY: the descriptor and NUL-terminated name outlive the call.
    let raw = unsafe { CreateMutexW(&security.0, 0, name.as_ptr()) };
    if raw.is_null() {
        return None;
    }
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let guard = unsafe { OwnedHandle::from_raw_handle(raw) };
    Some((!existed).then_some(guard))
}

fn spawn(scope: &Scope) -> Option<OwnedHandle> {
    let image: Vec<u16> = std::env::current_exe()
        .ok()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let command = match scope.mode {
        Mode::Desktop => "rust-lsp-plugin --pipe-host".to_owned(),
        #[cfg(feature = "e2e-test")]
        Mode::Fixture => format!(
            "rust-lsp-plugin --test-daemon {} {}",
            scope.owner.identity.pid, scope.owner.identity.created
        ),
    };
    let mut args: Vec<u16> = command.encode_utf16().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: explicit executable, mutable NUL-terminated command line, no
    // inherited handles or console. Never request breakaway from a parent job.
    let ok = unsafe {
        CreateProcessW(
            image.as_ptr(),
            args.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NO_WINDOW,
            null(),
            null(),
            &startup,
            &mut process,
        )
    };
    if ok == 0 {
        return None;
    }
    unsafe {
        drop(OwnedHandle::from_raw_handle(process.hThread));
        Some(OwnedHandle::from_raw_handle(process.hProcess))
    }
}
