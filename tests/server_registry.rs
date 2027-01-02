#![allow(missing_docs)]

use rust_lsp_plugin::lsp_client::WorkspaceSessionPhase;
use rust_lsp_plugin::mcp_server::{
    RustAnalyzerMcpServer, ServerError, ServerErrorKind, ServerState, WorkspaceSessionConfig,
};
use serde_json::{Value, json};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn assert_analysis_settings(options: &Value) {
    assert_eq!(options["checkOnSave"], false);
    assert_eq!(options["files"]["watcher"], "server");
    assert_eq!(options["cargo"]["autoreload"], true);
    assert_eq!(options["cargo"]["buildScripts"]["enable"], true);
    assert_eq!(options["procMacro"]["enable"], true);
    assert!(options["cargo"].get("extraEnv").is_none());
    assert!(
        options["cargo"]["buildScripts"]
            .get("overrideCommand")
            .is_none()
    );
    assert!(options.get("check").is_none());
}

fn reloaded_settings(state: &Value, expected_changes: usize) -> &Value {
    let changes = state["configuration_changes"].as_array().unwrap();
    assert_eq!(changes.len(), expected_changes);
    let settings = &changes.last().unwrap()["settings"]["rust-analyzer"];
    assert_analysis_settings(settings);
    assert_eq!(&state["config_response"][0], settings);
    settings
}

#[test]
fn cargo_features_follow_the_root_and_both_lsp_configuration_paths() -> Result<(), Box<dyn Error>> {
    let server = configured_server();
    let root = create_temp_workspace("features");
    let other = create_temp_workspace("default-features");
    let config = root.join("rust-analyzer.toml");
    let state = |path: &Path, operation| {
        server
            .state()
            .with_workspace_session(path, operation, |session| {
                session.request("state", json!(null))
            })
    };

    for (setting, expected) in [
        (r#""all""#, json!("all")),
        (
            r#"["extra", "engine/test-support"]"#,
            json!(["extra", "engine/test-support"]),
        ),
        ("[]", json!([])),
    ] {
        fs::write(
            &config,
            format!("checkOnSave = true\n[cargo]\nfeatures = {setting}\nextraArgs = ['ignored']\n"),
        )?;
        let configured = state(&root, "request")?;
        for options in [
            &configured["initialize_params"]["initializationOptions"],
            &configured["config_response"][0],
        ] {
            assert_eq!(options["cargo"]["features"], expected);
            assert!(options["cargo"].get("extraArgs").is_none());
            assert_analysis_settings(options);
        }
        let defaults = state(&other, "request")?;
        for options in [
            &defaults["initialize_params"]["initializationOptions"],
            &defaults["config_response"][0],
        ] {
            assert_analysis_settings(options);
            assert!(options["cargo"].get("features").is_none());
            assert!(options["cargo"].get("extraArgs").is_none());
        }
        // Each case checks initialization rather than an implicit refresh.
        server.state().evict_idle(Duration::ZERO);
    }
    drop(server);
    remove_temp_workspace(&root);
    remove_temp_workspace(&other);
    Ok(())
}

#[test]
fn invalid_cargo_settings_preserve_the_active_session_and_hide_file_contents()
-> Result<(), Box<dyn Error>> {
    let server = configured_server();
    let root = create_temp_workspace("valid");
    let invalid = create_temp_workspace("invalid");
    let inspect = |path: &Path| {
        server
            .state()
            .with_workspace_session(path, "request", |session| {
                session.request("state", json!(null))
            })
    };
    fs::write(
        root.join("rust-analyzer.toml"),
        r#"
        [cargo]
        extraArgs = ["--profile=analysis"]
        extraEnv = { CARGO_BUILD_PROFILE = "release", RUSTFLAGS = "ignored" }
        buildScripts.overrideCommand = ["ignored"]
        [check]
        overrideCommand = ["ignored"]
        "#,
    )?;
    let original = inspect(&root)?;
    for options in [
        &original["initialize_params"]["initializationOptions"],
        &original["config_response"][0],
    ] {
        assert_analysis_settings(options);
        assert!(options["cargo"].get("features").is_none());
        assert_eq!(options["cargo"]["extraArgs"], json!(["--profile=analysis"]));
    }
    for bad in [
        "features = [",
        "features = true",
        "features = 'invalid'",
        "features = ['']",
        "features = ['--flag']",
        "features = [1]",
        "extraArgs = '--profile=analysis'",
        "extraArgs = [1]",
        "extraArgs = ['--profile=release']",
        "extraArgs = ['--profile', 'dev']",
        "extraArgs = ['--profile=analysis', '--config', 'private-input']",
    ] {
        fs::write(
            invalid.join("rust-analyzer.toml"),
            format!("cargo.{bad} # private-input"),
        )?;
        let error = inspect(&invalid).unwrap_err();
        assert_eq!(error.kind, ServerErrorKind::InvalidInput);
        assert!(!error.message.contains("private-input"));
        assert_eq!(
            server.state().active_workspace_root(),
            Some(fs::canonicalize(&root)?)
        );
    }
    drop(server);
    remove_temp_workspace(&root);
    remove_temp_workspace(&invalid);
    Ok(())
}

#[test]
fn reload_updates_cargo_settings_without_dropping_open_buffers() -> Result<(), Box<dyn Error>> {
    let server = configured_server();
    let root = create_temp_workspace("feature-reload");
    let config = root.join("rust-analyzer.toml");
    let source = root.join("lib.rs");
    fs::write(&source, "")?;
    server
        .state()
        .with_workspace_session(&root, "open_document", |session| {
            session.open_document(&source, "rust", 1, "pub fn unsaved() {}")?;
            Ok(())
        })?;
    let reload = || {
        server
            .state()
            .with_workspace_session(&root, "reload_workspace", |session| {
                assert_eq!(
                    session.document(&source)?.unwrap().text(),
                    "pub fn unsaved() {}"
                );
                session.request("state", json!(null))
            })
    };
    let features = r#"cargo.features = "all""#;
    let profile = r#"cargo.extraArgs = ["--profile=analysis"]"#;
    let both = format!("{features}\n{profile}");
    fs::write(&config, features)?;
    let initial = reload()?;
    let features_only = reloaded_settings(&initial, 1);
    assert_eq!(features_only["cargo"]["features"], "all");
    assert!(features_only["cargo"].get("extraArgs").is_none());

    fs::write(&config, &both)?;
    let configured = reload()?;
    let settings = reloaded_settings(&configured, 2);
    assert_eq!(settings["cargo"]["features"], "all");
    assert_eq!(
        settings["cargo"]["extraArgs"],
        json!(["--profile=analysis"])
    );

    for bad in [
        "cargo.features = 1",
        "cargo.features = []\ncargo.extraArgs = ['--profile=release']",
    ] {
        fs::write(&config, bad)?;
        assert_eq!(reload().unwrap_err().kind, ServerErrorKind::InvalidInput);
    }
    fs::write(&config, &both)?;
    let unchanged = reload()?;
    assert_eq!(unchanged["reload_workspace_requests"], 3);
    assert_eq!(reloaded_settings(&unchanged, 2), settings);

    fs::write(&config, features)?;
    assert_eq!(reloaded_settings(&reload()?, 3), features_only);
    fs::write(&config, &both)?;
    assert_eq!(reloaded_settings(&reload()?, 4), settings);
    fs::remove_file(&config)?;
    let state = reload()?;
    let settings = reloaded_settings(&state, 5);
    assert!(settings["cargo"].get("features").is_none());
    assert!(settings["cargo"].get("extraArgs").is_none());

    // An ordinary request can arrive between the write and the explicit reload.
    fs::write(&config, &both)?;
    let stale = server
        .state()
        .with_workspace_session(&root, "references", |_| Ok(()))
        .unwrap_err();
    assert_eq!(stale.kind, ServerErrorKind::NotReady);
    assert!(stale.message.contains("reload_workspace"));
    let refreshed = reload()?;
    assert_eq!(refreshed["pid"], state["pid"]);
    assert_eq!(refreshed["reload_workspace_requests"], 7);
    assert_eq!(refreshed["rebuild_proc_macro_requests"], 0);
    assert_eq!(reloaded_settings(&refreshed, 6)["cargo"]["features"], "all");
    drop(server);
    remove_temp_workspace(&root);
    Ok(())
}

#[test]
fn workspace_session_reuses_existing_session_for_the_same_root() -> Result<(), Box<dyn Error>> {
    let server = configured_server();
    let workspace_root = create_temp_workspace("session-reuse");

    let first_state =
        server
            .state()
            .with_workspace_session(&workspace_root, "request", |session| {
                assert_eq!(session.phase(), WorkspaceSessionPhase::Ready);
                session.request("state", json!(null))
            })?;
    let second_state =
        server
            .state()
            .with_workspace_session(&workspace_root, "request", |session| {
                assert_eq!(session.phase(), WorkspaceSessionPhase::Ready);
                session.request("state", json!(null))
            })?;

    assert!(first_state["pid"].is_number());
    assert_eq!(first_state["pid"], second_state["pid"]);

    drop(server);
    remove_temp_workspace(&workspace_root);
    Ok(())
}

#[test]
fn workspace_session_survives_a_round_trip_between_roots() -> Result<(), Box<dyn Error>> {
    let server = configured_server();
    let workspace_one = create_temp_workspace("session-round-trip-one");
    let workspace_two = create_temp_workspace("session-round-trip-two");

    let first = pid(&server.state(), &workspace_one)?;
    assert_eq!(
        server.state().active_workspace_root().as_deref(),
        Some(std::fs::canonicalize(&workspace_one)?.as_path())
    );

    assert_ne!(first, pid(&server.state(), &workspace_two)?);
    assert_eq!(
        server.state().active_workspace_root().as_deref(),
        Some(std::fs::canonicalize(&workspace_two)?.as_path())
    );
    assert_eq!(first, pid(&server.state(), &workspace_one.join("."))?);
    assert_eq!(
        first,
        pid(&server.state(), &fs::canonicalize(&workspace_one)?)?
    );

    drop(server);
    remove_temp_workspace(&workspace_one);
    remove_temp_workspace(&workspace_two);
    Ok(())
}

#[test]
fn concurrent_startup_and_operations_do_not_block_another_root() -> Result<(), Box<dyn Error>> {
    let state = configured_server().state();
    let a = create_temp_workspace("concurrent-a");
    let b = create_temp_workspace("concurrent-b");
    fs::write(a.join("mock-hold"), "")?;
    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let first = scope.spawn(|| pid(&state, &a));
        wait_for_start(&a);
        let second = scope.spawn(|| pid(&state, &a));
        state.evict_idle(Duration::ZERO);
        let other = pid(&state, &b)?;
        fs::remove_file(a.join("mock-hold"))?;
        let first = first.join().unwrap()?;
        assert_ne!(first, other);
        assert_eq!(second.join().unwrap()?, first);
        assert_eq!(
            fs::read_to_string(a.join("mock-starts"))?.lines().count(),
            1
        );

        let (entered, waiting) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let server = &state;
        let root = &a;
        let busy = scope.spawn(move || {
            server.with_workspace_session(root, "request", |session| {
                entered.send(()).unwrap();
                blocked
                    .recv_timeout(Duration::from_secs(5))
                    .expect("root B stalled");
                session.request("ping", Value::Null)
            })
        });
        waiting.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(pid(&state, &b)?, other);
        state.evict_idle(Duration::ZERO);
        release.send(())?;
        busy.join().unwrap()?;
        assert_eq!(pid(&state, &a)?, first);
        assert_ne!(pid(&state, &b)?, other);
        Ok(())
    })?;
    drop(state);
    remove_temp_workspace(&a);
    remove_temp_workspace(&b);
    Ok(())
}

#[test]
fn failed_startup_and_disconnection_throttle_only_the_affected_queue() -> Result<(), Box<dyn Error>>
{
    let state = configured_server().state();
    let root = create_temp_workspace("recovery");
    let other = create_temp_workspace("unaffected");
    let healthy = pid(&state, &other)?;
    fs::write(root.join("mock-fail"), "")?;
    assert!(pid(&state, &root).is_err());
    fs::remove_file(root.join("mock-fail"))?;
    for _ in 0..3 {
        assert_eq!(
            pid(&state, &root).unwrap_err().kind,
            ServerErrorKind::NotReady
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        1
    );
    assert_eq!(pid(&state, &other)?, healthy);
    thread::sleep(Duration::from_secs(1));
    let recovered = pid(&state, &root)?;
    assert_eq!(pid(&state, &root)?, recovered);
    let lost = state.with_workspace_session(&root, "disconnect", |session| {
        session.request("disconnect", Value::Null)
    });
    assert!(lost.is_err());
    let delayed = pid(&state, &root).unwrap_err();
    assert_eq!(delayed.kind, ServerErrorKind::NotReady);
    assert!(delayed.details.unwrap()["retry_after_ms"].as_u64().unwrap() > 1000);
    thread::sleep(Duration::from_secs(2));
    pid(&state, &root)?;
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        3
    );
    drop(state);
    remove_temp_workspace(&root);
    remove_temp_workspace(&other);
    Ok(())
}

#[test]
fn retired_startup_cannot_publish_into_the_new_generation() -> Result<(), Box<dyn Error>> {
    let state = configured_server().state();
    let root = create_temp_workspace("retired");
    fs::write(root.join("mock-hold"), "")?;
    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let old = scope.spawn(|| pid(&state, &root));
        wait_for_start(&root);
        state.set_workspace_session_config(mock_config().access_context("other"));
        fs::remove_file(root.join("mock-hold"))?;
        let current = pid(&state, &root)?;
        assert_eq!(
            old.join().unwrap().unwrap_err().kind,
            ServerErrorKind::NotReady
        );
        assert_eq!(pid(&state, &root)?, current);
        Ok(())
    })?;
    drop(state);
    remove_temp_workspace(&root);
    Ok(())
}

#[test]
fn compatibility_tracks_effective_settings_and_launch_inputs() -> Result<(), Box<dyn Error>> {
    let state = configured_server().state();
    let root = create_temp_workspace("compatibility");
    let config = root.join("rust-analyzer.toml");
    fs::write(&config, "cargo.features = ['a', 'b']")?;
    let first = pid(&state, &root)?;
    fs::write(&config, "cargo.features = ['b', 'a', 'a']")?;
    state.set_workspace_session_config(mock_config());
    assert_eq!(pid(&state, &root)?, first);
    fs::write(
        &config,
        "cargo.features = ['a', 'b']\ncargo.extraArgs = ['--profile=analysis']",
    )?;
    assert_eq!(
        pid(&state, &root).unwrap_err().kind,
        ServerErrorKind::NotReady
    );
    state.with_workspace_session(&root, "reload_workspace", |_| Ok(()))?;
    assert_eq!(pid(&state, &root)?, first);
    fs::write(
        root.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = 'stable'",
    )?;
    pid(&state, &root)?;
    fs::create_dir(root.join(".cargo"))?;
    fs::write(
        root.join(".cargo/config.toml"),
        "[build]\ntarget = 'wasm32-unknown-unknown'",
    )?;
    pid(&state, &root)?;
    let target = mock_config().env("CARGO_BUILD_TARGET", "aarch64-linux-android");
    state.set_workspace_session_config(target.clone());
    pid(&state, &root)?;
    state.set_workspace_session_config(target.env("RUSTFLAGS", "-Cdebuginfo=0"));
    pid(&state, &root)?;
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        5
    );
    drop(state);
    remove_temp_workspace(&root);
    Ok(())
}

#[test]
fn workspace_session_returns_structured_errors_for_invalid_roots() -> Result<(), Box<dyn Error>> {
    let server = configured_server();

    let relative_error = server
        .state()
        .with_workspace_session(
            PathBuf::from("relative/root"),
            "request",
            |_session| -> Result<(), rust_lsp_plugin::lsp_client::WorkspaceSessionError> {
                unreachable!("relative roots should fail before routing")
            },
        )
        .expect_err("relative root should be rejected");
    assert_eq!(relative_error.kind, ServerErrorKind::InvalidInput);

    let nonexistent = PathBuf::from("/tmp/rust-lsp-plugin-nonexistent-root-that-does-not-exist");
    let nonexistent_error = server
        .state()
        .with_workspace_session(
            &nonexistent,
            "request",
            |_session| -> Result<(), rust_lsp_plugin::lsp_client::WorkspaceSessionError> {
                unreachable!("nonexistent roots should fail before routing")
            },
        )
        .expect_err("nonexistent root should be rejected");
    assert_eq!(nonexistent_error.kind, ServerErrorKind::InvalidInput);

    Ok(())
}

#[test]
fn supervised_reuse_answers_pending_configuration_requests() -> Result<(), Box<dyn Error>> {
    let server = RustAnalyzerMcpServer::with_shutdown(Default::default());
    let state = server.state();
    state.set_workspace_session_config(mock_config());
    let root = create_temp_workspace("pending-configuration");
    let request = |method: &str| {
        state.with_workspace_session(&root, "request", |session| {
            session.request(method, Value::Null)
        })
    };
    let initial = request("state")?;
    assert!(initial["config_response"][0].is_object());
    request("server_request")?;
    let after = request("state")?;
    assert_eq!(after["pid"], initial["pid"]);
    assert_eq!(after["config_response"], json!([]));
    assert_eq!(after["reload_workspace_requests"], 0);
    drop((state, server));
    remove_temp_workspace(&root);
    Ok(())
}

#[test]
fn path_errors_do_not_retire_another_clients_saved_session() -> Result<(), Box<dyn Error>> {
    let host = configured_server();
    let root = create_temp_workspace("path-error");
    let initial = pid(&host.state(), &root)?;
    let client = host.new_client().state();
    // Exercise local filesystem failure below MCP input validation.
    let error = client
        .with_workspace_session(&root, "view_syntax_tree", |session| {
            session.view_syntax_tree(root.join("bad\0name.rs"))
        })
        .unwrap_err();
    assert_eq!(error.kind, ServerErrorKind::InvalidInput);
    assert_eq!(pid(&host.state(), &root)?, initial);
    drop((client, host));
    remove_temp_workspace(&root);
    Ok(())
}

#[test]
fn private_recovery_preserves_buffers_only_within_the_same_access_context()
-> Result<(), Box<dyn Error>> {
    let host = configured_server();
    let client = host.new_client().state();
    let root = create_temp_workspace("private-recovery");
    let source = root.join("lib.rs");
    fs::write(&source, "fn saved() {}")?;
    let inspect = || {
        client.with_workspace_session(&root, "request", |session| {
            session.request("state", Value::Null)
        })
    };
    host.state()
        .with_workspace_session(&root, "request", |session| {
            assert!(
                session
                    .open_document(&source, "rust", 0, "wrong view")
                    .is_err()
            );
            assert!(session.notify("textDocument/didOpen", Value::Null).is_err());
            Ok(())
        })?;
    client.with_workspace_session(&root, "open_document", |session| {
        session.open_document(&source, "rust", 0, "fn initial() {}")?;
        session.change_document(&source, 9, "fn private() {}")?;
        assert!(session.change_document(&source, 9, "stale").is_err());
        Ok(())
    })?;
    let initial = inspect()?;
    let documents = &initial["open_documents"];
    assert_eq!(documents.as_object().unwrap().len(), 1);
    let buffer = documents.as_object().unwrap().values().next().unwrap();
    assert_eq!(buffer["version"], 9);
    assert_eq!(buffer["text"], "fn private() {}");
    let shared = host
        .state()
        .with_workspace_session(&root, "request", |session| {
            session.request("state", Value::Null)
        })?;
    assert_eq!(shared["open_documents"], json!({}));
    assert_eq!(shared["closed_documents"], json!([]));
    assert!(
        shared["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .all(|method| !method.as_str().unwrap().starts_with("textDocument/did"))
    );

    fs::write(&source, "fn disk_edit() {}")?;
    client.evict_idle(Duration::ZERO);
    assert_eq!(inspect()?["pid"], initial["pid"]);
    let lost = client.with_workspace_session(&root, "disconnect", |session| {
        session.request("disconnect", Value::Null)
    });
    assert!(lost.is_err());
    thread::sleep(Duration::from_secs(1));
    fs::write(root.join("mock-fail"), "")?;
    assert!(inspect().is_err());
    fs::remove_file(root.join("mock-fail"))?;
    client.evict_idle(Duration::ZERO);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(&inspect()?["open_documents"], documents);

    fs::write(
        root.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = 'stable'",
    )?;
    assert_eq!(&inspect()?["open_documents"], documents);
    host.state()
        .set_workspace_session_config(mock_config().env("RUSTFLAGS", "-Cdebuginfo=0"));
    assert_eq!(&inspect()?["open_documents"], documents);
    host.state()
        .set_workspace_session_config(mock_config().access_context("new"));
    let reset = inspect()?;
    assert_eq!(reset["open_documents"], json!({}));
    assert_eq!(reset["pid"].as_u64(), Some(pid(&host.state(), &root)?));
    assert_eq!(fs::read_to_string(&source)?, "fn disk_edit() {}");
    drop((client, host));
    remove_temp_workspace(&root);
    Ok(())
}

#[test]
fn detached_open_can_finish_without_republishing_private_state() -> Result<(), Box<dyn Error>> {
    let host = configured_server();
    let client = host.new_client().state();
    let root = create_temp_workspace("detached-open");
    let source = root.join("lib.rs");
    fs::write(&source, "")?;
    let shared = pid(&host.state(), &root)?;
    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let (entered, waiting) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let connection = &client;
        let workspace = &root;
        let open = scope.spawn(move || {
            connection.with_workspace_session(workspace, "open_document", |session| {
                session.open_document(source, "rust", 0, "fn pending() {}")?;
                entered.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            })
        });
        waiting.recv_timeout(Duration::from_secs(5))?;
        client.disconnect();
        assert_eq!(pid(&host.new_client().state(), &root)?, shared);
        release.send(())?;
        open.join().unwrap()?;
        assert_eq!(
            pid(&client, &root).unwrap_err().kind,
            ServerErrorKind::Cancelled
        );
        assert_eq!(pid(&host.state(), &root)?, shared);
        Ok(())
    })?;
    drop((client, host));
    remove_temp_workspace(&root);
    Ok(())
}

// Two rmcp transports in one process, with identical clientInfo and request IDs.
struct Connection {
    io: tokio::io::BufReader<tokio::io::DuplexStream>,
    task: tokio::task::JoinHandle<rust_lsp_plugin::mcp_server::ServerResult<()>>,
    next_id: u64,
}

impl Connection {
    async fn connect(handler: RustAnalyzerMcpServer) -> Self {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let mut connection = Self {
            io: tokio::io::BufReader::new(client),
            task: tokio::spawn(handler.serve_connection(server)),
            next_id: 1,
        };
        connection
            .send(json!({
                "jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "1" }
                }
            }))
            .await;
        let response = connection.receive().await;
        assert!(response["result"]["capabilities"].is_object());
        connection
            .send(json!({
                "jsonrpc": "2.0", "method": "notifications/initialized"
            }))
            .await;
        connection
    }

    async fn send(&mut self, message: Value) {
        use tokio::io::AsyncWriteExt;
        let line = format!("{message}\n");
        self.io.get_mut().write_all(line.as_bytes()).await.unwrap();
    }

    async fn receive(&mut self) -> Value {
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(60), self.io.read_line(&mut line))
            .await
            .expect("MCP response timeout")
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        let id = self.begin(name, arguments).await;
        let response = self.receive().await;
        assert_eq!(response["id"], id);
        response
    }

    async fn begin(&mut self, name: &str, arguments: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }))
        .await;
        id
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.call(name, arguments).await;
        let result = &response["result"]["structuredContent"];
        assert!(result.is_object(), "tool {name} failed");
        result.clone()
    }

    async fn analyzer(&mut self, root: &Path) -> String {
        let reply = self
            .tool("analyzer_status", json!({ "workspace_root": root }))
            .await;
        reply["data"]["status"].as_str().unwrap().to_owned()
    }

    async fn disconnect(self) {
        drop(self.io);
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .expect("transport did not detach")
            .unwrap()
            .unwrap();
    }
}

async fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now() < deadline, "fixture gate was never reached");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn warmup_returns_before_indexing_and_shares_counters_without_paths()
-> Result<(), Box<dyn Error>> {
    let host = configured_server();
    let root = create_temp_workspace("warmup");
    let mut a = Connection::connect(host.new_client()).await;
    let mut b = Connection::connect(host.new_client()).await;
    let args = json!({ "workspace_root": root });
    assert_eq!(b.tool("pressure", json!({})).await["data"], 0);
    let metrics = b.tool("analyzer_metrics", json!({})).await;
    assert_eq!(metrics["data"]["starts"], 0);
    fs::write(root.join("rust-analyzer.toml"), "cargo.features = [")?;
    let invalid = a.call("warm_workspace", args.clone()).await;
    assert_eq!(invalid["error"]["data"]["kind"], "invalid_input");
    assert!(!root.join("mock-starts").exists());
    fs::remove_file(root.join("rust-analyzer.toml"))?;
    fs::write(root.join("mock-hold-index"), "")?;
    let initial = a.tool("warm_workspace", args.clone()).await;
    assert_eq!(initial["data"], "scheduled");
    wait_for_file(&root.join("mock-indexing")).await;
    a.disconnect().await;
    assert_eq!(b.tool("warm_workspace", args.clone()).await["data"], "busy");
    let metrics = b.tool("analyzer_metrics", json!({})).await;
    assert_eq!(metrics["data"]["loading"], 1);
    assert_eq!(metrics["data"]["warmups"], 1);
    assert_eq!(b.tool("pressure", json!({})).await["data"], 0);
    host.state().evict_idle(Duration::ZERO);
    fs::remove_file(root.join("mock-hold-index"))?;
    b.analyzer(&root).await;
    assert_eq!(
        b.tool("warm_workspace", args.clone()).await["data"],
        "ready"
    );
    let metrics = b.tool("analyzer_metrics", json!({})).await;
    let data = &metrics["data"];
    assert_eq!(data["loading"], 0);
    assert_eq!(data["starts"], 1);
    assert_eq!(data["reuses"], 2);
    assert!(data["startup_ms"].as_u64().unwrap() > 0);
    assert!(data.as_object().unwrap().values().all(Value::is_u64));
    assert_eq!(b.tool("pressure", json!({})).await["data"], 0);
    host.state().evict_idle(Duration::ZERO);
    let metrics = b.tool("analyzer_metrics", json!({})).await;
    assert_eq!(metrics["data"]["idle_evictions"], 1);
    assert_eq!(metrics["data"]["starts"], 1);
    let path = root.join("lib.rs");
    fs::write(&path, "")?;
    b.tool(
        "open_document",
        json!({ "workspace_root": root, "document_path": path, "text": "fn local() {}" }),
    )
    .await;
    assert_eq!(b.tool("pressure", json!({})).await["data"], 0);
    assert_eq!(b.tool("warm_workspace", args).await["data"], "private");
    host.state().evict_idle(Duration::ZERO);
    assert_eq!(
        b.tool("analyzer_metrics", json!({})).await["data"]["idle_evictions"],
        2
    );
    b.analyzer(&root).await;
    assert_eq!(
        b.tool("analyzer_metrics", json!({})).await["data"]["starts"],
        1
    );
    b.disconnect().await;
    drop(host);
    remove_temp_workspace(&root);
    Ok(())
}

#[test]
fn admission_budget_includes_waiting_for_a_reservation() -> Result<(), Box<dyn Error>> {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_time()
        .build()?
        .block_on(async {
            let host = configured_server();
            let root = create_temp_workspace("reservation");
            host.state().set_workspace_session_config(
                mock_config().workspace_loading_timeout(Duration::from_millis(300)),
            );
            let mut client = Connection::connect(host.new_client()).await;
            let args = json!({ "workspace_root": root });
            // Occupy the only blocking worker before either root can be resolved.
            let (release, held) = mpsc::channel::<()>();
            let worker =
                tokio::task::spawn_blocking(move || held.recv_timeout(Duration::from_secs(5)));
            for tool in ["analyzer_status", "reload_workspace"] {
                let reply =
                    tokio::time::timeout(Duration::from_secs(2), client.call(tool, args.clone()))
                        .await?;
                assert_eq!(reply["error"]["data"]["kind"], "not_ready");
                assert_eq!(reply["error"]["data"]["operation"], tool);
            }
            assert_eq!(
                client.tool("analyzer_metrics", json!({})).await["data"]["read_timeouts"],
                1
            );
            release.send(())?;
            worker.await??;
            client.disconnect().await;
            drop(host);
            assert!(!root.join("mock-starts").exists());
            remove_temp_workspace(&root);
            Ok(())
        })
}

#[tokio::test]
async fn caller_deadlines_leave_one_indexer_running_without_replaying_requests()
-> Result<(), Box<dyn Error>> {
    for tool in ["workspace_symbols", "reload_workspace"] {
        let host = configured_server();
        let root = create_temp_workspace(tool);
        host.state().set_workspace_session_config(
            mock_config().workspace_loading_timeout(Duration::from_millis(700)),
        );
        let mut a = Connection::connect(host.new_client()).await;
        let mut b = Connection::connect(host.new_client()).await;
        fs::write(root.join("mock-hold-index"), "")?;
        let args = if tool == "workspace_symbols" {
            json!({ "workspace_root": root, "query": "hold_first" })
        } else {
            json!({ "workspace_root": root })
        };
        let first = a.begin(tool, args).await;
        wait_for_file(&root.join("mock-indexing")).await;
        b.begin("analyzer_status", json!({ "workspace_root": root }))
            .await;
        let reply = a.receive().await;
        assert_eq!(reply["id"], first);
        assert_eq!(reply["error"]["data"]["kind"], "not_ready");
        assert_eq!(b.receive().await["error"]["data"]["kind"], "not_ready");
        let metrics = b.tool("analyzer_metrics", json!({})).await;
        assert_eq!(
            metrics["data"]["read_timeouts"],
            if tool == "workspace_symbols" { 2 } else { 1 }
        );
        // A detached saved launch must no longer pin its caller's private view.
        let closed = tokio::time::timeout(
            Duration::from_millis(600),
            a.tool(
                "close_document",
                json!({
                    "workspace_root": root, "document_path": root.join("lib.rs")
                }),
            ),
        )
        .await?;
        assert_eq!(closed["data"]["already_closed"], true);
        host.state().evict_idle(Duration::ZERO);
        fs::remove_file(root.join("mock-hold-index"))?;
        let observer = host.state();
        let workspace = root.clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            observer
                .with_workspace_session(workspace, "request", |s| s.request("state", Value::Null))
        })
        .await??;
        assert_eq!(snapshot["reload_workspace_requests"], 0);
        assert!(!root.join("mock-reading").exists());
        a.analyzer(&root).await;
        assert_eq!(
            fs::read_to_string(root.join("mock-starts"))?
                .lines()
                .count(),
            1
        );
        a.disconnect().await;
        b.disconnect().await;
        drop(host);
        remove_temp_workspace(&root);
    }
    Ok(())
}

#[tokio::test]
async fn stalled_indexing_has_a_hard_limit_and_backoff() -> Result<(), Box<dyn Error>> {
    let host = configured_server();
    let root = create_temp_workspace("index-deadline");
    host.state().set_workspace_session_config(
        mock_config().workspace_loading_timeout(Duration::from_millis(350)),
    );
    let mut a = Connection::connect(host.new_client()).await;
    fs::write(root.join("mock-hold-index"), "")?;
    let first = a
        .call("analyzer_status", json!({ "workspace_root": root }))
        .await;
    assert_eq!(first["error"]["data"]["kind"], "not_ready");
    let observer = host.state();
    let workspace = root.clone();
    let waiter = tokio::task::spawn_blocking(move || pid(&observer, &workspace));
    let failure = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await??
        .unwrap_err();
    assert_eq!(failure.kind, ServerErrorKind::NotReady);
    let metrics = a.tool("analyzer_metrics", json!({})).await;
    assert_eq!(metrics["data"]["startup_failures"], 1);
    assert_eq!(metrics["data"]["loading"], 0);
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        1
    );
    a.disconnect().await;
    drop(host);
    remove_temp_workspace(&root);
    Ok(())
}

#[tokio::test]
async fn overlapping_reads_on_one_transport_and_across_clients_share_one_analyzer()
-> Result<(), Box<dyn Error>> {
    let host = configured_server();
    let root = create_temp_workspace("parallel-reads");
    host.state()
        .set_workspace_session_config(mock_config().request_timeout(Duration::from_secs(4)));
    let mut a = Connection::connect(host.new_client()).await;
    let mut b = Connection::connect(host.new_client()).await;
    a.analyzer(&root).await;
    let query = |name: &str| json!({ "workspace_root": root, "query": name });
    for same_client in [true, false] {
        let first = a.begin("workspace_symbols", query("hold_first")).await;
        let gate = root.join("mock-reading");
        wait_for_file(&gate).await;
        fs::remove_file(gate)?;
        host.state().evict_idle(Duration::ZERO);
        let other = if same_client { &mut a } else { &mut b };
        let second = other.tool("workspace_symbols", query("second")).await;
        assert_eq!(second["data"][0]["name"], "second");
        b.tool("workspace_symbols", query("release")).await;
        let reply = a.receive().await;
        assert_eq!(reply["id"], first);
        assert_eq!(
            reply["result"]["structuredContent"]["data"][0]["name"],
            "hold_first"
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        1
    );
    a.disconnect().await;
    b.disconnect().await;
    drop(host);
    remove_temp_workspace(&root);
    Ok(())
}

#[tokio::test]
async fn a_private_edit_waits_for_an_outstanding_read_and_preserves_the_view()
-> Result<(), Box<dyn Error>> {
    let host = configured_server();
    let root = create_temp_workspace("read-barrier");
    let source = root.join("lib.rs");
    fs::write(&source, "")?;
    host.state()
        .set_workspace_session_config(mock_config().request_timeout(Duration::from_secs(2)));
    let mut a = Connection::connect(host.new_client()).await;
    let edit = json!({ "workspace_root": root, "document_path": source, "text": "fn a() {}" });
    a.tool("open_document", edit.clone()).await;
    let read = a
        .begin(
            "workspace_symbols",
            json!({ "workspace_root": root, "query": "hold_first" }),
        )
        .await;
    wait_for_file(&root.join("mock-reading")).await;
    let write = a.begin("replace_document", edit.clone()).await;
    // The mock services writes immediately. This edit must stay queued
    // until the original read times out and invalidates the transport.
    let first = a.receive().await;
    let second = a.receive().await;
    for reply in [&first, &second] {
        let error = &reply["error"]["data"];
        assert_eq!(error["kind"], "timeout");
        assert_eq!(error["retriable"], true);
        assert_eq!(error["details"]["timeout_ms"], 2000);
    }
    assert!(
        first["id"] == read && second["id"] == write
            || first["id"] == write && second["id"] == read
    );
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let updated = a.tool("replace_document", edit).await;
    assert_eq!(updated["data"]["version"], 1);
    a.disconnect().await;
    drop(host);
    remove_temp_workspace(&root);
    Ok(())
}

#[tokio::test]
async fn document_validation_precedes_launch_and_recovery() -> Result<(), Box<dyn Error>> {
    let root = create_temp_workspace("document-input");
    let mut client = Connection::connect(configured_server()).await;
    let edit = |path: &Path| {
        json!({
            "workspace_root": root, "document_path": path, "text": "fn local() {}"
        })
    };
    for path in [PathBuf::new(), root.join("bad\0name.rs")] {
        let response = client.call("open_document", edit(&path)).await;
        assert_eq!(response["error"]["data"]["kind"], "invalid_input");
    }
    assert!(!root.join("mock-starts").exists());

    let open = root.join("open.rs");
    client.tool("open_document", edit(&open)).await;
    fs::write(root.join("rust-analyzer.toml"), "cargo.features = [")?;
    let missing = client
        .call("replace_document", edit(&root.join("other.rs")))
        .await;
    let error = &missing["error"]["data"];
    assert_eq!(error["kind"], "document_not_available");
    assert_eq!(error["details"]["requires_open"], true);
    fs::remove_file(root.join("rust-analyzer.toml"))?;
    let replaced = client.tool("replace_document", edit(&open)).await;
    assert_eq!(replaced["data"]["version"], 1);
    client.disconnect().await;
    remove_temp_workspace(&root);
    Ok(())
}

#[tokio::test]
async fn incomplete_macro_rebuild_preserves_the_private_snapshot() -> Result<(), Box<dyn Error>> {
    let root = create_temp_workspace("incomplete-rebuild");
    let host = configured_server();
    host.state().set_workspace_session_config(
        mock_config().workspace_loading_timeout(Duration::from_millis(500)),
    );
    let mut client = Connection::connect(host).await;
    let edit = json!({
        "workspace_root": root, "document_path": root.join("lib.rs"), "text": "fn local() {}"
    });
    client.tool("open_document", edit.clone()).await;
    fs::write(root.join("mock-incomplete-rebuild"), "")?;
    let response = client
        .call("rebuild_proc_macros", json!({ "workspace_root": root }))
        .await;
    assert_eq!(response["error"]["data"]["kind"], "not_ready");
    assert_eq!(
        response["error"]["data"]["operation"],
        "rebuild_proc_macros"
    );
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        1
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let replaced = client.tool("replace_document", edit).await;
    assert_eq!(replaced["data"]["version"], 1);
    client.disconnect().await;
    remove_temp_workspace(&root);
    Ok(())
}

#[tokio::test]
async fn overlapping_mcp_reloads_share_one_pass_per_revision() -> Result<(), Box<dyn Error>> {
    let host = configured_server();
    let root = create_temp_workspace("reload-queue");
    fs::create_dir(root.join("member"))?;
    fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = ['member']")?;
    let member = root.join("member/Cargo.toml");
    fs::write(&member, "[package]\nname = 'one'")?;
    let mut a = Connection::connect(host.new_client()).await;
    let mut b = Connection::connect(host.new_client()).await;
    let args = json!({ "workspace_root": root });
    let inspect = || {
        let state = host.state();
        let path = root.clone();
        tokio::task::spawn_blocking(move || {
            state.with_workspace_session(path, "request", |session| {
                session.request("state", Value::Null)
            })
        })
    };
    let initial = inspect().await??;
    let (first, second) = tokio::join!(
        a.tool("reload_workspace", args.clone()),
        b.tool("reload_workspace", args.clone())
    );
    assert_eq!(first, second);
    assert_eq!(inspect().await??["reload_workspace_requests"], 1);

    // A later call always runs. A change during the gated call is covered
    // even if no other client sends an explicit reload for that change.
    for (path, text, count) in [
        (&member, "[package]\nname = 'two'", 3),
        (
            &root.join("rust-analyzer.toml"),
            "cargo.features = 'all'",
            5,
        ),
    ] {
        fs::write(root.join("mock-hold-reload"), "")?;
        let edit = async {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !root.join("mock-reloading").exists() {
                assert!(Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            fs::write(path, text).unwrap();
            fs::remove_file(root.join("mock-reloading")).unwrap();
            fs::remove_file(root.join("mock-hold-reload")).unwrap();
        };
        tokio::join!(a.tool("reload_workspace", args.clone()), edit);
        let state = inspect().await??;
        assert_eq!(state["pid"], initial["pid"]);
        assert_eq!(state["reload_workspace_requests"], count);
        assert_eq!(state["rebuild_proc_macro_requests"], 0);
    }
    let state = inspect().await??;
    assert_eq!(reloaded_settings(&state, 1)["cargo"]["features"], "all");
    a.disconnect().await;
    b.disconnect().await;
    drop(host);
    remove_temp_workspace(&root);
    Ok(())
}

#[test]
fn replaced_configuration_cannot_complete_another_generations_reload() -> Result<(), Box<dyn Error>>
{
    let state = configured_server().state();
    let root = create_temp_workspace("reload-generation");
    let first = pid(&state, &root)?;
    fs::write(root.join("mock-hold-reload"), "")?;
    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let old =
            scope.spawn(|| state.with_workspace_session(&root, "reload_workspace", |_| Ok(())));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !root.join("mock-reloading").exists() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        state.set_workspace_session_config(mock_config().env("RUSTFLAGS", "-Cdebuginfo=0"));
        fs::remove_file(root.join("mock-hold-reload"))?;
        let current = state.with_workspace_session(&root, "reload_workspace", |session| {
            session.request("state", Value::Null)
        })?;
        assert_eq!(
            old.join().unwrap().unwrap_err().kind,
            ServerErrorKind::NotReady
        );
        assert_ne!(current["pid"], first);
        assert_eq!(current["reload_workspace_requests"], 1);
        Ok(())
    })?;
    drop(state);
    remove_temp_workspace(&root);
    Ok(())
}

#[tokio::test]
async fn rename_rejects_analyzer_coordinates_outside_utf8() -> Result<(), Box<dyn Error>> {
    let root = create_temp_workspace("rename-utf16");
    fs::write(root.join("lib.rs"), "fn café() {}")?;
    let host = RustAnalyzerMcpServer::new();
    host.state()
        .set_workspace_session_config(mock_config().env("MOCK_UTF16", "1"));
    let mut client = Connection::connect(host.new_client()).await;
    let result = client.call("rename_symbol", json!({
        "workspace_root":root, "document_path":"lib.rs", "position":"0:3-0:8", "new_name":"other"
    })).await;
    assert_eq!(result["error"]["data"]["kind"], "capability_unsupported");
    client.disconnect().await;
    drop(host);
    remove_temp_workspace(&root);
    Ok(())
}

#[tokio::test]
async fn mcp_connections_share_only_saved_analysis() -> Result<(), Box<dyn Error>> {
    let root = create_temp_workspace("client-views");
    let source = root.join("lib.rs");
    let caller = root.join("caller.rs");
    fs::write(&source, "pub fn saved() {}")?;
    fs::write(&caller, "fn call() { saved(); }")?;
    let host = RustAnalyzerMcpServer::new();
    host.state()
        .set_workspace_session_config(mock_config().env("MOCK_VIEWS", "1"));
    let second = host.new_client();
    let retained = second.state();
    let mut a = Connection::connect(host.new_client()).await;
    let mut b = Connection::connect(second).await;
    let (shared, other) = tokio::join!(a.analyzer(&root), b.analyzer(&root));
    assert_eq!(shared, other);

    let document = json!({ "workspace_root": root, "document_path": source });
    let edit = |text: &str| {
        json!({
            "workspace_root": root, "document_path": source, "text": text
        })
    };
    let query = json!({
        "workspace_root": root, "document_path": caller,
        "detail": "full",
        "position": { "line": 0, "character": 12 }
    });
    a.tool("open_document", edit("fn a() {}")).await;
    let mut change = edit("fn updated_a() {}");
    change["version"] = json!(7);
    a.tool("change_document", change).await;
    assert_eq!(b.analyzer(&root).await, shared);
    assert_eq!(b.tool("references", query.clone()).await["data"], json!([]));
    let closed = b.tool("close_document", document.clone()).await;
    assert_eq!(closed["data"]["already_closed"], true);

    let opened = b.tool("open_document", edit("fn b() {}")).await;
    assert_eq!(opened["data"]["version"], 0);
    let replaced = b.tool("replace_document", edit("fn updated_b() {}")).await;
    assert_eq!(replaced["data"]["version"], 1);
    let (first, second) = tokio::join!(a.analyzer(&root), b.analyzer(&root));
    assert_ne!(first, shared);
    assert_ne!(second, shared);
    assert_ne!(first, second);

    fs::write(&source, "pub fn external() {}")?;
    for (client, version) in [(&mut a, 7), (&mut b, 1)] {
        let refs = client.tool("references", query.clone()).await;
        let location = &refs["data"][0];
        assert_eq!(
            fs::canonicalize(root.join(location["document_path"].as_str().unwrap()))?,
            fs::canonicalize(&source)?
        );
        assert_eq!(location["range"], format!("{version}:0-{version}:1"));
        let mut rename = query.clone();
        rename["position"] = location["range"].clone();
        rename["new_name"] = json!("preview");
        let preview = client.tool("rename_symbol", rename).await;
        let change = &preview["workspace_edit"]["changes"][0];
        assert_eq!(change["document_path"], location["document_path"]);
        assert_eq!(change["edits"][0]["range"], location["range"]);
        assert_eq!(change["edits"][0]["new_text"], "preview");
    }
    assert_eq!(fs::read_to_string(&source)?, "pub fn external() {}");
    assert_eq!(fs::read_to_string(&caller)?, "fn call() { saved(); }");

    let another = json!({
        "workspace_root": root, "document_path": caller, "text": "fn other() {}"
    });
    a.tool("open_document", another).await;
    a.tool("close_document", document.clone()).await;
    assert_eq!(a.analyzer(&root).await, first);
    let close = json!({ "workspace_root": root, "document_path": caller });
    let settings = root.join("rust-analyzer.toml");
    fs::write(&settings, "cargo.features = [")?;
    let closed = a.tool("close_document", close).await;
    assert_eq!(closed["data"]["already_closed"], false);
    fs::remove_file(settings)?;
    assert_eq!(a.analyzer(&root).await, shared);
    assert_eq!(b.analyzer(&root).await, second);
    b.disconnect().await;
    assert!(retained.active_workspace_root().is_none());
    assert_eq!(a.tool("references", query).await["data"], json!([]));
    assert_eq!(a.analyzer(&root).await, shared);
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        3
    );
    a.disconnect().await;
    drop((retained, host));
    remove_temp_workspace(&root);
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "checks the real one-minute Windows pressure deadline"]
async fn low_memory_pressure_reaches_the_idle_monitor() -> Result<(), Box<dyn Error>> {
    let root = create_temp_workspace("low-memory-pressure");
    let stop = tokio_util::sync::CancellationToken::new();
    let host = RustAnalyzerMcpServer::with_shutdown(stop.clone());
    host.state().set_workspace_session_config(mock_config());
    // No ordinary idle timeout. Only the pressure signal can evict this session.
    host.state().monitor_mock_idle(stop.clone());
    let mut client = Connection::connect(host.new_client()).await;
    client.analyzer(&root).await;
    let last_use = tokio::time::Instant::now();
    for seconds in [5, 30] {
        tokio::time::sleep_until(last_use + Duration::from_secs(seconds)).await;
        host.state().simulate_memory_notification(Some((768, 8499)));
    }
    tokio::time::sleep_until(last_use + Duration::from_secs(55)).await;
    assert_eq!(
        client.tool("analyzer_metrics", json!({})).await["data"]["idle_evictions"],
        0
    );
    tokio::time::sleep_until(last_use + Duration::from_secs(63)).await;
    assert_eq!(
        client.tool("analyzer_metrics", json!({})).await["data"]["idle_evictions"],
        1
    );
    client.disconnect().await;
    stop.cancel();
    drop(host);
    remove_temp_workspace(&root);
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn low_memory_kills_all_analyzers_and_cancels_calls_until_recovery()
-> Result<(), Box<dyn Error>> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    let root = create_temp_workspace("low-memory");
    let startup = create_temp_workspace("low-memory-startup");
    fs::write(root.join("lib.rs"), "fn saved() {}")?;
    fs::write(startup.join("mock-hold-index"), "")?;
    let host = RustAnalyzerMcpServer::with_shutdown(Default::default());
    host.state()
        .set_workspace_session_config(mock_config().request_timeout(Duration::from_secs(30)));
    let mut reader = Connection::connect(host.new_client()).await;
    let mut editor = Connection::connect(host.new_client()).await;
    let mut loader = Connection::connect(host.new_client()).await;
    let edit = json!({"workspace_root":root,"document_path":"lib.rs","text":"fn unsaved() {}"});
    editor.tool("open_document", edit.clone()).await;
    reader
        .begin(
            "workspace_symbols",
            json!({"workspace_root":root,"query":"hold_first"}),
        )
        .await;
    loader
        .begin("analyzer_status", json!({"workspace_root":startup}))
        .await;
    wait_for_file(&root.join("mock-reading")).await;
    wait_for_file(&startup.join("mock-indexing")).await;
    let starts = fs::read_to_string(root.join("mock-starts"))?
        + &fs::read_to_string(startup.join("mock-starts"))?;
    let handles: Vec<_> = starts
        .lines()
        .map(|line| {
            // SAFETY: observe only the mock children, with no terminate access.
            let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, line.parse().unwrap()) };
            assert!(!raw.is_null());
            unsafe { OwnedHandle::from_raw_handle(raw) }
        })
        .collect();
    assert_eq!(handles.len(), 3);
    let signal = |available| {
        let state = host.state();
        tokio::task::spawn_blocking(move || state.simulate_memory_notification(available))
    };
    // A signaled event with 4.5 GiB of usable RAM and 8.3 GiB of commit
    // headroom must leave both the in-flight requests and the editor alive.
    for available in [(4608, 8499), (4608, 8499), (768, 8499), (768, 8499)] {
        signal(Some(available)).await?;
        let reply = editor.call("analyzer_metrics", json!({})).await;
        assert!(reply["result"].is_object(), "{reply}");
    }
    for handle in &handles {
        // SAFETY: the observed process handle stays open for this wait.
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) },
            windows_sys::Win32::Foundation::WAIT_TIMEOUT
        );
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        // A single critical sample must stop even the busy analyzers.
        signal(Some((256, 8499))).await.unwrap();
        for reply in [
            reader.receive().await,
            loader.receive().await,
            editor
                .call("analyzer_status", json!({"workspace_root":root}))
                .await,
        ] {
            assert_eq!(reply["error"]["message"], "low memory", "{reply}");
            assert_eq!(reply["error"]["data"]["kind"], "cancelled");
            assert_eq!(reply["error"]["data"]["retriable"], false);
        }
    })
    .await?;
    for handle in handles {
        // SAFETY: the observed process handle stays open for this wait.
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 1000) },
            WAIT_OBJECT_0
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        2
    );
    // Recovery must be detected even if the notification remains signaled.
    signal(Some((768, 8499))).await?;
    reader.analyzer(&root).await;
    assert_eq!(
        editor.tool("replace_document", edit).await["data"]["version"],
        1
    );
    assert_eq!(fs::read_to_string(root.join("lib.rs"))?, "fn saved() {}");
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        4
    );
    reader.disconnect().await;
    loader.disconnect().await;
    editor.disconnect().await;
    drop(host);
    remove_temp_workspace(&root);
    remove_temp_workspace(&startup);
    Ok(())
}

#[tokio::test]
async fn cancelling_dispatched_reads_leaves_the_same_session_usable() -> Result<(), Box<dyn Error>>
{
    let root = create_temp_workspace("cancel-active");
    let host = configured_server();
    let mut a = Connection::connect(host.new_client()).await;
    let mut b = Connection::connect(host.new_client()).await;
    let query = |name: &str| json!({"workspace_root":root,"query":name});
    let id = a.begin("workspace_symbols", query("hold_first")).await;
    wait_for_file(&root.join("mock-reading")).await;
    a.send(json!({"jsonrpc":"2.0", "method":"notifications/cancelled",
        "params":{"requestId":id,"reason":"test"}}))
        .await;
    let reply = a.receive().await;
    assert_eq!(reply["error"]["code"], -32800);
    // This exclusive callback cannot run until the cancelled read releases
    // its view. No LSP response for the held request has been sent yet.
    let state = host.state();
    let path = root.clone();
    let observed = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || {
            state.with_workspace_session(&path, "request", |s| s.request("state", Value::Null))
        }),
    )
    .await???;
    assert_eq!(observed["cancelled"].as_array().unwrap().len(), 1);
    b.tool("workspace_symbols", query("release")).await;
    let fresh = a.tool("workspace_symbols", query("after")).await;
    assert_eq!(fresh["data"][0]["name"], "after");
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?
            .lines()
            .count(),
        1
    );
    let unsupported = a
        .call(
            "call_hierarchy",
            json!({
                "workspace_root":root,"document_path":root.join("lib.rs"),"position":"0:0"
            }),
        )
        .await;
    assert_eq!(
        unsupported["error"]["data"]["kind"],
        "capability_unsupported"
    );
    a.disconnect().await;
    b.disconnect().await;
    drop(host);
    remove_temp_workspace(&root);
    Ok(())
}

#[tokio::test]
#[ignore = "requires installed rust-analyzer and Rust sources"]
async fn real_analyzer_keeps_concurrent_diagnostic_views_private() -> Result<(), Box<dyn Error>> {
    let root = create_temp_workspace("real-views");
    let path = root.join("lib.rs");
    let good = "pub fn value() -> i32 { 42 }";
    let bad = "pub fn value() -> i32 { false }";
    let saved = "pub fn value() -> i32 { false } pub fn second() -> i32 { true }";
    fs::write(&path, saved)?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='view_test'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n[workspace]\n",
    )?;
    let host = RustAnalyzerMcpServer::new();
    let analyzer = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join(format!("rust-analyzer{}", std::env::consts::EXE_SUFFIX)))
        .find(|file| file.is_file())
        .expect("installed analyzer");
    host.state().set_workspace_session_config(
        WorkspaceSessionConfig::new(analyzer).env("CARGO_NET_OFFLINE", "true"),
    );
    let mut a = Connection::connect(host.new_client()).await;
    let mut b = Connection::connect(host.new_client()).await;
    let doc = json!({"workspace_root":root,"document_path":path});
    let open = |text: &str| json!({"workspace_root":root,"document_path":path,"text":text});
    let (first, second) = tokio::join!(
        a.tool("open_document", open(good)),
        b.tool("open_document", open(bad))
    );
    assert_eq!(first["data"]["version"], 0);
    assert_eq!(second["data"]["version"], 0);
    let (clean, broken) = tokio::join!(
        a.tool("diagnostics", doc.clone()),
        b.tool("diagnostics", doc.clone())
    );
    for report in [&clean, &broken] {
        assert_eq!(report["source"], "buffer");
        assert_eq!(report["version"], 0);
    }
    assert_eq!(clean["reliable"], true);
    assert_eq!(clean["errors"], 0);
    assert_eq!(broken["reliable"], true);
    assert_eq!(broken["errors"], 1);
    a.tool("close_document", doc.clone()).await;
    assert_eq!(b.tool("diagnostics", doc.clone()).await, broken);
    b.tool("close_document", doc.clone()).await;
    let restored = a.tool("diagnostics", doc).await;
    assert!(restored.get("source").is_none());
    assert_eq!(restored["reliable"], true);
    assert_eq!(restored["errors"], 2);
    assert_eq!(fs::read_to_string(&path)?, saved);
    a.disconnect().await;
    b.disconnect().await;
    drop(host);
    remove_temp_workspace(&root);
    Ok(())
}

fn configured_server() -> RustAnalyzerMcpServer {
    let server = RustAnalyzerMcpServer::new();
    server.state().set_workspace_session_config(mock_config());
    server
}

fn mock_config() -> WorkspaceSessionConfig {
    WorkspaceSessionConfig::new(env!("CARGO_BIN_EXE_mock_rust_analyzer"))
        .env("MOCK_REGISTRY", "1")
        .ready_timeout(Duration::from_millis(200))
}

fn pid(state: &ServerState, root: &Path) -> Result<u64, ServerError> {
    state.with_workspace_session(root, "request", |session| {
        let state = session.request("state", Value::Null)?;
        Ok(state["pid"].as_u64().expect("mock PID"))
    })
}

fn wait_for_start(root: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !root.join("mock-starts").exists() {
        assert!(Instant::now() < deadline, "mock did not start");
        thread::sleep(Duration::from_millis(10));
    }
}

fn create_temp_workspace(label: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time went backwards")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "rust-lsp-plugin-{label}-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&path).expect("create temp workspace");
    path
}

fn remove_temp_workspace(path: &Path) {
    let _ = fs::remove_dir_all(path);
}
