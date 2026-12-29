//! Keep the shared analyzer registry separate from the desktop host and IPC lifetime.

mod transport;

use super::{RustAnalyzerMcpServer, WorkspaceSessionConfig, standalone};
use codex_desktop_host::{Context, Desktop};
use rust_lsp_plugin::mcp_server::ServerResult;
use std::time::Duration;
use std::{pin::Pin, sync::Arc};
use tokio::net::windows::named_pipe::NamedPipeServer;

const HOST: Desktop = Desktop {
    name: "rust-lsp-plugin",
    program: "rust-analyzer.exe",
    class: 0x0188db67_f4a1_40b1_a505_889da6ac5c4e,
};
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

pub(super) fn launch() -> ServerResult<()> {
    match HOST.client(true, transport::relay) {
        Some(result) => Ok(result?),
        None => standalone(),
    }
}

pub(super) fn host_process() -> ServerResult<()> {
    Ok(HOST.host_process(init)?)
}

#[cfg(feature = "e2e-test")]
pub(super) fn fixture(host: bool) -> ServerResult<()> {
    const MOCK: &str = "mock_rust_analyzer.exe";
    let desktop = Desktop {
        program: MOCK,
        ..HOST
    };
    if host {
        return Ok(desktop.fixture_host(MOCK, init)?);
    }
    let start = std::env::args_os()
        .nth(4)
        .is_none_or(|arg| arg != "--attach-only");
    let result = desktop
        .fixture_client(MOCK, start, transport::relay)
        .ok_or("fixture failed to connect")?;
    Ok(result?)
}

type Session = Pin<Box<dyn Future<Output = ()> + Send>>;

fn init(ctx: Context) -> impl Fn(NamedPipeServer) -> Session {
    let host = Arc::new(RustAnalyzerMcpServer::with_shutdown(ctx.stop.clone()));
    // Keep the registry alive without counting a synthetic client.
    host.state().disconnect();
    host.state().set_workspace_session_config(
        WorkspaceSessionConfig::new(&ctx.program)
            .access_context(&ctx.key)
            .request_timeout(ANALYZER_REQUEST_LIMIT),
    );
    let limit = idle_limit();
    let registry = host.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = ctx.stop.cancelled() => return,
                _ = tokio::time::sleep(limit.min(SWEEP_PERIOD)) => {}
            }
            let state = registry.state();
            // At most one sweep in flight. The supervisor bounds shutdown.
            let _ = tokio::task::spawn_blocking(move || state.evict_idle(limit)).await;
        }
    });
    move |pipe| Box::pin(transport::serve(host.new_client(), pipe))
}
