#![allow(missing_docs)]
// COM launches the same image as the stdio frontend. Prevent console
// allocation before main while keeping the pipes supplied by the MCP client.
#![cfg_attr(windows, windows_subsystem = "windows")]

use rust_lsp_plugin::mcp_server::{RustAnalyzerMcpServer, ServerResult, WorkspaceSessionConfig};

#[cfg(windows)]
mod daemon;

fn main() -> ServerResult<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "pressure")
    {
        if std::env::args_os().len() != 2 {
            return Err("pressure takes no arguments".into());
        }
        return Ok(rust_lsp_plugin::mcp_server::signal_pressure()?);
    }
    #[cfg(windows)]
    match std::env::args_os().nth(1).as_deref() {
        Some(flag) if flag == "--standalone" => return standalone(),
        Some(flag) if flag == "--pipe-host" => return daemon::host_process(),
        #[cfg(feature = "e2e-test")]
        Some(flag) if flag == "--test-daemon" => return daemon::fixture(true),
        #[cfg(feature = "e2e-test")]
        Some(flag) if flag == "--test-client" => return daemon::fixture(false),
        flag if (flag.is_none() || flag.is_some_and(|arg| arg == "--daemon"))
            && std::env::var_os("__RUST_LSP_PLUGIN_TEST_BIN").is_none() =>
        {
            return daemon::launch();
        }
        // Unknown launch modes and ordinary mock-based stdio tests stay local.
        _ => {}
    }
    standalone()
}

#[tokio::main(flavor = "current_thread")]
async fn standalone() -> ServerResult<()> {
    let config = WorkspaceSessionConfig::new(resolve_rust_analyzer()?);
    RustAnalyzerMcpServer::serve_standalone(config).await
}

/// Resolves the rust-analyzer binary.
///
/// In normal use, the server expects `rust-analyzer` to be on PATH. Tests can
/// override this by setting `__RUST_LSP_PLUGIN_TEST_BIN` to a mock binary path.
fn resolve_rust_analyzer() -> ServerResult<std::ffi::OsString> {
    if let Some(test_bin) = std::env::var_os("__RUST_LSP_PLUGIN_TEST_BIN") {
        return Ok(test_bin);
    }

    let binary = format!("rust-analyzer{}", std::env::consts::EXE_SUFFIX);
    if let Some(path) = std::env::var_os("PATH").and_then(|paths| which(&binary, &paths)) {
        Ok(path.into_os_string())
    } else {
        Err(
            "`rust-analyzer` not found in PATH. Install it with rustup component add rust-analyzer"
                .into(),
        )
    }
}

fn which(binary: &str, paths: &std::ffi::OsStr) -> Option<std::path::PathBuf> {
    std::env::split_paths(paths).find_map(|dir| {
        let candidate = dir.join(binary);
        candidate.is_file().then_some(candidate)
    })
}
