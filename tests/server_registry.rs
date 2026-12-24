#![allow(missing_docs)]

use rust_lsp_plugin::lsp_client::WorkspaceSessionPhase;
use rust_lsp_plugin::mcp_server::{RustAnalyzerMcpServer, ServerErrorKind, WorkspaceSessionConfig};
use serde_json::{Value, json};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn assert_analysis_settings(options: &Value) {
    assert_eq!(options["checkOnSave"], false);
    assert_eq!(options["cargo"]["buildScripts"]["enable"], true);
    assert_eq!(options["procMacro"]["enable"], true);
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
        }
    }
    remove_temp_workspace(&root);
    remove_temp_workspace(&other);
    Ok(())
}

#[test]
fn invalid_features_preserve_the_active_session_and_hide_file_contents()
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
        "[cargo]\nautoreload = true",
    )?;
    let original = inspect(&root)?;
    assert!(
        original["config_response"][0]["cargo"]
            .get("features")
            .is_none()
    );
    for bad in ["[", "true", "'invalid'", "['']", "['--flag']", "[1]"] {
        fs::write(
            invalid.join("rust-analyzer.toml"),
            format!("cargo.features = {bad} # private-input"),
        )?;
        let error = inspect(&invalid).unwrap_err();
        assert_eq!(error.kind, ServerErrorKind::InvalidInput);
        assert!(!error.message.contains("private-input"));
        assert_eq!(
            server.state().active_workspace_root(),
            Some(fs::canonicalize(&root)?)
        );
    }
    remove_temp_workspace(&root);
    remove_temp_workspace(&invalid);
    Ok(())
}

#[test]
fn reload_updates_and_clears_features_without_dropping_open_buffers() -> Result<(), Box<dyn Error>>
{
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
    fs::write(&config, r#"cargo.features = "all""#)?;
    let state = reload()?;
    let settings = &state["configuration_changes"][0]["settings"]["rust-analyzer"];
    assert_analysis_settings(settings);
    assert_eq!(settings["cargo"]["features"], "all");
    assert_eq!(settings["cargo"]["autoreload"], true);
    assert_eq!(&state["config_response"][0], settings);
    let unchanged = reload()?;
    assert_eq!(
        unchanged["configuration_changes"].as_array().unwrap().len(),
        1
    );
    assert_eq!(&unchanged["config_response"][0], settings);
    fs::write(&config, "cargo.features = 1")?;
    assert_eq!(reload().unwrap_err().kind, ServerErrorKind::InvalidInput);
    fs::remove_file(&config)?;
    let state = reload()?;
    let settings = &state["configuration_changes"][1]["settings"]["rust-analyzer"];
    assert_analysis_settings(settings);
    assert_eq!(settings["cargo"]["autoreload"], true);
    assert!(settings["cargo"].get("features").is_none());
    assert_eq!(&state["config_response"][0], settings);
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

    assert_eq!(
        first_state["initialize_params"]["rootPath"],
        second_state["initialize_params"]["rootPath"]
    );

    remove_temp_workspace(&workspace_root);
    Ok(())
}

#[test]
fn workspace_session_replaces_when_root_changes() -> Result<(), Box<dyn Error>> {
    let server = configured_server();
    let workspace_one = create_temp_workspace("session-replace-one");
    let workspace_two = create_temp_workspace("session-replace-two");

    server
        .state()
        .with_workspace_session(&workspace_one, "request", |session| {
            session.request("state", json!(null))
        })?;
    assert_eq!(
        server.state().active_workspace_root().as_deref(),
        Some(std::fs::canonicalize(&workspace_one)?.as_path())
    );

    server
        .state()
        .with_workspace_session(&workspace_two, "request", |session| {
            session.request("state", json!(null))
        })?;
    assert_eq!(
        server.state().active_workspace_root().as_deref(),
        Some(std::fs::canonicalize(&workspace_two)?.as_path())
    );

    remove_temp_workspace(&workspace_one);
    remove_temp_workspace(&workspace_two);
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
    let binary = env!("CARGO_BIN_EXE_mock_rust_analyzer");
    server.state().set_workspace_session_config(
        WorkspaceSessionConfig::new(binary).ready_timeout(Duration::from_millis(200)),
    );
    server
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
