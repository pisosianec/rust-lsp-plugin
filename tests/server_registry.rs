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
    assert_eq!(settings["files"]["watcher"], "client");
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
                session.reload_workspace()?;
                assert!(session.wait_until_loaded(Duration::from_secs(2)));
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
    assert_eq!(settings["cargo"]["extraArgs"], json!(["--profile=analysis"]));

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
    let refreshed = server
        .state()
        .with_workspace_session(&root, "request", |session| {
            assert_eq!(
                session.document(&source)?.unwrap().text(),
                "pub fn unsaved() {}"
            );
            session.request("state", Value::Null)
        })?;
    assert_eq!(refreshed["pid"], state["pid"]);
    assert_eq!(reloaded_settings(&refreshed, 6)["cargo"]["features"], "all");
    assert_eq!(
        reloaded_settings(&reload()?, 6),
        reloaded_settings(&refreshed, 6)
    );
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
        let other = pid(&state, &b)?;
        fs::remove_file(a.join("mock-hold"))?;
        let first = first.join().unwrap()?;
        assert_ne!(first, other);
        assert_eq!(second.join().unwrap()?, first);
        assert_eq!(fs::read_to_string(a.join("mock-starts"))?.lines().count(), 1);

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
        release.send(())?;
        busy.join().unwrap()?;
        Ok(())
    })?;
    drop(state);
    remove_temp_workspace(&a);
    remove_temp_workspace(&b);
    Ok(())
}

#[test]
fn failed_startup_and_disconnection_allow_a_fresh_attempt() -> Result<(), Box<dyn Error>> {
    let state = configured_server().state();
    let root = create_temp_workspace("recovery");
    fs::write(root.join("mock-fail"), "")?;
    assert!(pid(&state, &root).is_err());
    fs::remove_file(root.join("mock-fail"))?;
    let recovered = pid(&state, &root)?;
    assert_eq!(pid(&state, &root)?, recovered);
    let lost = state.with_workspace_session(&root, "disconnect", |session| {
        session.request("disconnect", Value::Null)
    });
    assert!(lost.is_err());
    pid(&state, &root)?;
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))?.lines().count(),
        3
    );
    drop(state);
    remove_temp_workspace(&root);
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
    pid(&state, &root)?;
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
        fs::read_to_string(root.join("mock-starts"))?.lines().count(),
        6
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
