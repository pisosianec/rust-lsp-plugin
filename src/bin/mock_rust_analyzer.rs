#![allow(missing_docs)]

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

// Only registry fixtures opt in, with a temporary workspace as the child cwd.
fn registry_startup() -> io::Result<bool> {
    if std::env::var_os("MOCK_REGISTRY").is_none() {
        return Ok(true);
    }
    let mut starts = OpenOptions::new()
        .create(true)
        .append(true)
        .open("mock-starts")?;
    writeln!(starts, "{}", std::process::id())?;
    if std::env::var_os("MOCK_DAEMON_TREE").is_some() {
        use std::process::{Command, Stdio};

        // One fixture keeps all LSP pipes open across a direct child exit.
        // The worker exits on its own even if process containment fails.
        let inherit = Path::new("mock-inherit-pipes").exists();
        let pipe = || {
            if inherit {
                Stdio::inherit()
            } else {
                Stdio::null()
            }
        };
        let worker = Command::new(std::env::current_exe()?)
            .arg("--mock-worker")
            .stdin(pipe())
            .stdout(pipe())
            .stderr(pipe())
            .spawn()?;
        fs::write("mock-worker", worker.id().to_string())?;
        thread::spawn(move || {
            let mut worker = worker;
            let _ = worker.wait();
        });
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while Path::new("mock-hold").exists() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "startup gate"));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(!Path::new("mock-fail").exists())
}

fn main() -> io::Result<()> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--mock-worker")) {
        thread::sleep(Duration::from_secs(30));
        return Ok(());
    }
    eprintln!("mock-rust-analyzer: ready");
    let fail_shutdown = std::env::var_os("MOCK_SHUTDOWN_FAILURE").is_some();
    let fail_initialized = std::env::var_os("MOCK_INITIALIZED_FAILURE").is_some();
    let hang_on_exit = std::env::var_os("MOCK_HANG_ON_EXIT").is_some();
    let emit_extra_startup_progress = std::env::var_os("MOCK_EXTRA_STARTUP_PROGRESS").is_some();
    let inspect_views = std::env::var_os("MOCK_VIEWS").is_some();

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut cancelled = Vec::new();
    let mut notifications = Vec::new();
    let mut open_documents = BTreeMap::<String, Value>::new();
    let mut closed_documents = Vec::new();
    let mut configuration_changes = Vec::new();
    let mut watched_file_changes = Vec::new();
    let mut reload_workspace_requests = 0u64;
    let mut rebuild_proc_macro_requests = 0u64;
    let mut shutdown_requested = false;
    let mut initialize_params = None;
    let mut initialized_received = false;
    let mut config_response = Value::Null;
    let mut delayed_symbol = None;

    while let Some(message) = read_message(&mut reader)? {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id").cloned();

        match (method, id) {
            (Some("initialize"), Some(id)) => {
                if !registry_startup()? {
                    break;
                }
                initialize_params = message.get("params").cloned();
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "capabilities": {
                                "completionProvider": {
                                    "resolveProvider": false,
                                    "triggerCharacters": [".", ":"]
                                },
                                "definitionProvider": true,
                                "typeDefinitionProvider": true,
                                "implementationProvider": true,
                                "experimental": {"hoverRange": true, "ssr": true},
                                "codeActionProvider": {"resolveProvider": true},
                                "diagnosticProvider": {"interFileDependencies":true,"workspaceDiagnostics":false},
                                "documentSymbolProvider": true,
                                "hoverProvider": true,
                                "positionEncoding": if std::env::var_os("MOCK_UTF16").is_some() { "utf-16" } else { "utf-8" },
                                "referencesProvider": true,
                                "renameProvider": {
                                    "prepareProvider": true
                                },
                                "workspaceSymbolProvider": true
                            },
                            "serverInfo": {
                                "name": "mock-rust-analyzer",
                                "version": "0.0.0"
                            }
                        }
                    }),
                )?;
            }
            (Some("ping"), Some(id)) => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "echo": params }
                    }),
                )?;
            }
            (Some("slow_ping"), Some(id)) => {
                thread::sleep(Duration::from_millis(200));
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "echo": params }
                    }),
                )?;
            }
            (Some("textDocument/hover"), Some(id)) => {
                let uri = text_document_uri(&message);
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "contents": {
                                "kind": "markdown",
                                "value": "```rust\nfn answer() -> u32\n```"
                            },
                            "range": hover_range()
                        }
                    }),
                )?;
                let _ = uri;
            }
            (Some("textDocument/completion"), Some(id)) => {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isIncomplete": false,
                            "items": [
                                {
                                    "label": "answer",
                                    "kind": 3,
                                    "detail": "fn answer() -> u32",
                                    "documentation": {
                                        "kind": "markdown",
                                        "value": "Returns the answer."
                                    },
                                    "insertText": "answer"
                                }
                            ]
                        }
                    }),
                )?;
            }
            (
                Some(
                    "textDocument/definition"
                    | "textDocument/typeDefinition"
                    | "textDocument/implementation",
                ),
                Some(id),
            ) => {
                let uri = text_document_uri(&message);
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": [
                            {
                                "uri": uri,
                                "range": symbol_range()
                            }
                        ]
                    }),
                )?;
            }
            // In the isolation fixture each open buffer supplies a cross-file
            // location. Encode its version as the line to distinguish two views
            // of the very same path without returning any document text.
            (Some("textDocument/references" | "textDocument/rename"), Some(id))
                if inspect_views =>
            {
                let mut references = Vec::new();
                let mut changes = serde_json::Map::new();
                for (uri, document) in &open_documents {
                    let line = &document["version"];
                    let range = json!({
                        "start": { "line": line, "character": 0 },
                        "end": { "line": line, "character": 1 }
                    });
                    references.push(json!({ "uri": uri, "range": range }));
                    changes.insert(
                        uri.clone(),
                        json!([{ "range": range, "newText": message["params"]["newName"] }]),
                    );
                }
                let result = if method == Some("textDocument/rename") {
                    json!({ "changes": changes })
                } else {
                    Value::Array(references)
                };
                write_message(
                    &mut writer,
                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                )?;
            }
            (Some("textDocument/references"), Some(id)) => {
                let uri = text_document_uri(&message);
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": [
                            {
                                "uri": uri,
                                "range": symbol_range()
                            },
                            {
                                "uri": uri,
                                "range": {
                                    "start": { "line": 5, "character": 4 },
                                    "end": { "line": 5, "character": 10 }
                                }
                            }
                        ]
                    }),
                )?;
            }
            (Some("textDocument/prepareRename"), Some(id)) => {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "range": symbol_range(),
                            "placeholder": "answer"
                        }
                    }),
                )?;
            }
            (Some("textDocument/rename"), Some(id)) => {
                let uri = text_document_uri(&message);
                let new_name = message
                    .get("params")
                    .and_then(|params| params.get("newName"))
                    .cloned()
                    .unwrap_or_else(|| json!("renamed"));
                let mut changes = serde_json::Map::new();
                changes.insert(
                    uri,
                    Value::Array(vec![json!({
                        "range": symbol_range(),
                        "newText": new_name
                    })]),
                );
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "changes": changes
                        }
                    }),
                )?;
            }
            (Some("textDocument/documentSymbol"), Some(id)) => {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": [
                            {
                                "name": "answer",
                                "detail": "fn() -> u32",
                                "kind": 12,
                                "range": {
                                    "start": { "line": 1, "character": 0 },
                                    "end": { "line": 3, "character": 1 }
                                },
                                "selectionRange": symbol_range(),
                                "children": []
                            }
                        ]
                    }),
                )?;
            }
            (Some("workspace/symbol"), Some(id)) => {
                if std::env::var_os("MOCK_DAEMON_TREE").is_some()
                    && Path::new("mock-exit-on-request").exists()
                {
                    break;
                }
                if std::env::var_os("MOCK_DAEMON_TREE").is_some()
                    && Path::new("mock-hold-request").exists()
                {
                    fs::write("mock-blocked", "")?;
                    thread::sleep(Duration::from_secs(15));
                }
                let query = message
                    .get("params")
                    .and_then(|params| params.get("query"))
                    .cloned()
                    .unwrap_or_else(|| json!(""));
                let query = query.as_str().unwrap_or_default();
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": [
                        {
                            "name": query,
                            "kind": 12,
                            "location": {
                                "uri": format!("file:///workspace/{query}.rs"),
                                "range": symbol_range()
                            },
                            "containerName": "crate"
                        }
                    ]
                });
                if std::env::var_os("MOCK_REGISTRY").is_some() && query == "hold_first" {
                    delayed_symbol = Some(response);
                    fs::write("mock-reading", "")?;
                    continue;
                }
                write_message(&mut writer, &response)?;
                if query == "release"
                    && let Some(first) = delayed_symbol.take()
                {
                    write_message(&mut writer, &first)?;
                }
            }
            (Some("rust-analyzer/analyzerStatus"), Some(id)) => {
                let uri = message
                    .get("params")
                    .and_then(|params| params.get("textDocument"))
                    .and_then(|text_document| text_document.get("uri"))
                    .and_then(Value::as_str)
                    .unwrap_or("workspace");
                let status = if inspect_views {
                    std::process::id().to_string()
                } else {
                    format!("status:{uri}")
                };
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": status
                    }),
                )?;
            }
            (Some("rust-analyzer/fetchDependencyList"), Some(id)) => {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "crates": [
                                {
                                    "name": "serde",
                                    "version": "1.0.0",
                                    "path": "file:///deps/serde/Cargo.toml"
                                }
                            ]
                        }
                    }),
                )?;
            }
            (Some("rust-analyzer/reloadWorkspace"), Some(id)) => {
                reload_workspace_requests += 1;
                if std::env::var_os("MOCK_REGISTRY").is_some()
                    && Path::new("mock-hold-reload").exists()
                {
                    fs::write("mock-reloading", "")?;
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while Path::new("mock-hold-reload").exists() {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, "reload gate"));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": null
                    }),
                )?;
                config_response = Value::Null;
                request_configuration(&mut writer)?;
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "window/workDoneProgress/create",
                        "id": format!("progress-create-reload-{reload_workspace_requests}"),
                        "params": {
                            "token": format!("reload-{reload_workspace_requests}")
                        }
                    }),
                )?;
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": {
                            "token": format!("reload-{reload_workspace_requests}"),
                            "value": {
                                "kind": "begin",
                                "title": "Fetching",
                                "message": "Reloading workspace"
                            }
                        }
                    }),
                )?;
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": {
                            "token": format!("reload-{reload_workspace_requests}"),
                            "value": {
                                "kind": "end"
                            }
                        }
                    }),
                )?;
            }
            (Some("rust-analyzer/rebuildProcMacros"), Some(id)) => {
                rebuild_proc_macro_requests += 1;
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": null
                    }),
                )?;
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "window/workDoneProgress/create",
                        "id": format!("progress-create-rebuild-{rebuild_proc_macro_requests}"),
                        "params": {
                            "token": format!("rebuild-{rebuild_proc_macro_requests}")
                        }
                    }),
                )?;
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": {
                            "token": format!("rebuild-{rebuild_proc_macro_requests}"),
                            "value": {
                                "kind": "begin",
                                "title": "Loading proc-macros",
                                "message": "Rebuilding proc macros"
                            }
                        }
                    }),
                )?;
                if std::env::var_os("MOCK_REGISTRY").is_some()
                    && Path::new("mock-incomplete-rebuild").exists()
                {
                    continue;
                }
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": {
                            "token": format!("rebuild-{rebuild_proc_macro_requests}"),
                            "value": {
                                "kind": "end"
                            }
                        }
                    }),
                )?;
            }
            (Some("rust-analyzer/viewSyntaxTree"), Some(id)) => {
                let uri = text_document_uri(&message);
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": format!("syntax tree for {uri}")
                    }),
                )?;
            }
            (Some("rust-analyzer/viewFileText"), Some(id)) => {
                let uri = message["params"]["uri"].as_str().unwrap();
                let text = open_documents
                    .get(uri)
                    .and_then(|doc| doc["text"].as_str())
                    .unwrap_or(
                        "fn answer() -> u32 {\n    42\n}\n\nfn main() {\n    answer();\n}\n",
                    );
                write_message(
                    &mut writer,
                    &json!({"jsonrpc":"2.0","id":id,"result":text.replace("\r\n","\n")}),
                )?;
            }
            (Some("rust-analyzer/viewCrateGraph"), Some(id)) => {
                let dot = "digraph rust_analyzer_crate_graph {\n    _0[label=\"app\"][shape=\"box\"];\n    _1[label=\"base\"][shape=\"box\"];\n    _0 -> _1[label=\"\"];\n}\n";
                write_message(&mut writer, &json!({"jsonrpc":"2.0","id":id,"result":dot}))?;
            }
            (Some("rust-analyzer/viewHir"), Some(id)) => {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": "hir debug output"
                    }),
                )?;
            }
            (Some("rust-analyzer/viewMir"), Some(id)) => {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": "mir debug output"
                    }),
                )?;
            }
            (Some("rust-analyzer/expandMacro"), Some(id)) => {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "name": "println!",
                            "expansion": "std::io::_print(format_args!(\"hi\"))"
                        }
                    }),
                )?;
            }
            (Some("experimental/runnables"), Some(id)) => {
                if message["params"]["position"].is_null() {
                    let test = |label: &str, start, end, args: &[&str]| {
                        json!({
                            "label": label,
                            "kind": "cargo",
                            "args": {"cargoArgs":["test"], "executableArgs":args, "cwd":"/workspace"},
                            "location": {
                                "targetUri":text_document_uri(&message),
                                "targetRange":{"start":{"line":start,"character":0},"end":{"line":end,"character":0}},
                                "targetSelectionRange":{"start":{"line":start,"character":3},"end":{"line":start,"character":7}}
                            }
                        })
                    };
                    let found = test("direct_case", 4, 7, &["--exact"]);
                    write_message(
                        &mut writer,
                        &json!({
                            "jsonrpc":"2.0", "id":id, "result":[
                                test("all_cases", 0, 20, &[]), found, found,
                                test("generated_case", 4, 7, &["--exact"]),
                                test("unrelated", 7, 9, &["--exact"])
                            ]
                        }),
                    )?;
                    continue;
                }
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": [
                            {
                                "label": "cargo test answer",
                                "kind": "cargo",
                                "args": {
                                    "cargoArgs": ["test", "answer"],
                                    "executableArgs": ["--exact"],
                                    "cwd": "/workspace",
                                    "workspaceRoot": "/workspace",
                                    "environment": {}
                                }
                            }
                        ]
                    }),
                )?;
            }
            (Some("rust-analyzer/relatedTests"), Some(id)) => {
                if text_document_uri(&message).ends_with("/tests.rs") {
                    write_message(&mut writer, &json!({"jsonrpc":"2.0", "id":id, "result":[]}))?;
                    continue;
                }
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": [
                            {
                                "runnable": {
                                    "label": "cargo test related_case",
                                    "kind": "cargo",
                                    "args": {
                                        "cargoArgs": ["test", "related_case"],
                                        "executableArgs": [],
                                        "cwd": "/workspace",
                                        "workspaceRoot": "/workspace",
                                        "environment": {}
                                    }
                                }
                            }
                        ]
                    }),
                )?;
            }
            (Some("server_request"), Some(id)) => {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "workspace/configuration",
                        "id": "config-1",
                        "params": { "items": [] }
                    }),
                )?;
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "status": "request-sent" }
                    }),
                )?;
            }
            (Some("disconnect"), Some(_)) => break,
            (Some("state"), Some(id)) => {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "pid": std::process::id(),
                            "cancelled": cancelled,
                            "closed_documents": closed_documents,
                            "configuration_changes": configuration_changes,
                            "config_response": config_response,
                            "initialize_params": initialize_params,
                            "initialized_received": initialized_received,
                            "notifications": notifications,
                            "open_documents": open_documents,
                            "rebuild_proc_macro_requests": rebuild_proc_macro_requests,
                            "reload_workspace_requests": reload_workspace_requests,
                            "shutdown_requested": shutdown_requested
                            ,
                            "watched_file_changes": watched_file_changes
                        }
                    }),
                )?;
            }
            (Some("shutdown"), Some(id)) => {
                if fail_shutdown {
                    let _ = id;
                    break;
                }
                shutdown_requested = true;
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": null
                    }),
                )?;
            }
            (Some("exit"), None) => {
                if shutdown_requested && std::env::var_os("MOCK_DAEMON_TREE").is_some() {
                    fs::write("mock-graceful", "")?;
                }
                if hang_on_exit {
                    loop {
                        thread::sleep(Duration::from_secs(1));
                    }
                }
                break;
            }
            (Some("initialized"), None) => {
                if fail_initialized {
                    break;
                }
                if emit_extra_startup_progress {
                    write_message(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "$/progress",
                            "params": {
                                "token": "rustAnalyzer/cargo",
                                "value": {
                                    "kind": "end",
                                    "message": "Cargo metadata complete"
                                }
                            }
                        }),
                    )?;
                }
                initialized_received = true;
                record_notification(&mut writer, &mut notifications, "initialized")?;
                request_configuration(&mut writer)?;
                // Register the progress token via window/workDoneProgress/create
                // so the client tracks it in registered_progress_tokens.
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "window/workDoneProgress/create",
                        "id": "progress-create-workspace",
                        "params": {
                            "token": "rustAnalyzer/workspace"
                        }
                    }),
                )?;
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": {
                            "token": "rustAnalyzer/workspace",
                            "value": {
                                "kind": "begin",
                                "title": "Indexing",
                                "message": "Loading workspace"
                            }
                        }
                    }),
                )?;
                if std::env::var_os("MOCK_REGISTRY").is_some()
                    && Path::new("mock-hold-index").exists()
                {
                    fs::write("mock-indexing", "")?;
                    let deadline = Instant::now() + Duration::from_secs(12);
                    while Path::new("mock-hold-index").exists() {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, "index gate"));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": {
                            "token": "rustAnalyzer/workspace",
                            "value": {
                                "kind": "end",
                                "message": "Workspace ready"
                            }
                        }
                    }),
                )?;
            }
            (Some("$/cancelRequest"), None) => {
                if let Some(id) = message
                    .get("params")
                    .and_then(|params| params.get("id"))
                    .cloned()
                {
                    cancelled.push(id);
                }
            }
            (Some("textDocument/didOpen"), None) => {
                record_notification(&mut writer, &mut notifications, "textDocument/didOpen")?;
                if let Some(document) = message
                    .get("params")
                    .and_then(|params| params.get("textDocument"))
                    && let Some(uri) = document.get("uri").and_then(Value::as_str)
                {
                    open_documents.insert(uri.to_owned(), document.clone());
                }
            }
            (Some("textDocument/didChange"), None) => {
                record_notification(&mut writer, &mut notifications, "textDocument/didChange")?;
                if let Some(params) = message.get("params") {
                    let uri = params
                        .get("textDocument")
                        .and_then(|document| document.get("uri"))
                        .and_then(Value::as_str);
                    let version = params
                        .get("textDocument")
                        .and_then(|document| document.get("version"))
                        .cloned();
                    let text = params
                        .get("contentChanges")
                        .and_then(Value::as_array)
                        .and_then(|changes| changes.last())
                        .and_then(|change| change.get("text"))
                        .cloned();

                    if let (Some(uri), Some(version), Some(text)) = (uri, version, text)
                        && let Some(document) = open_documents.get_mut(uri)
                    {
                        document["version"] = version;
                        document["text"] = text;
                    }
                }
            }
            (Some("textDocument/didSave"), None) => {
                record_notification(&mut writer, &mut notifications, "textDocument/didSave")?;
            }
            (Some("textDocument/didClose"), None) => {
                record_notification(&mut writer, &mut notifications, "textDocument/didClose")?;
                if let Some(uri) = message
                    .get("params")
                    .and_then(|params| params.get("textDocument"))
                    .and_then(|document| document.get("uri"))
                    .and_then(Value::as_str)
                {
                    open_documents.remove(uri);
                    closed_documents.push(uri.to_owned());
                }
            }
            (Some("workspace/didChangeConfiguration"), None) => {
                record_notification(
                    &mut writer,
                    &mut notifications,
                    "workspace/didChangeConfiguration",
                )?;
                if let Some(params) = message.get("params") {
                    configuration_changes.push(params.clone());
                }
            }
            (Some("workspace/didChangeWatchedFiles"), None) => {
                record_notification(
                    &mut writer,
                    &mut notifications,
                    "workspace/didChangeWatchedFiles",
                )?;
                if let Some(changes) = message
                    .get("params")
                    .and_then(|params| params.get("changes"))
                    .and_then(Value::as_array)
                {
                    watched_file_changes.extend(changes.iter().cloned());
                }
            }
            (None, Some(id)) if id == json!("config-1") => {
                config_response = message.get("result").cloned().unwrap_or(Value::Null);
            }
            (None, Some(id))
                if id
                    .as_str()
                    .is_some_and(|s| s.starts_with("progress-create-")) =>
            {
                // Response to window/workDoneProgress/create — nothing to store.
            }
            (Some(method), None) => {
                record_notification(&mut writer, &mut notifications, method)?;
            }
            _ => {}
        }

        thread::sleep(Duration::from_millis(10));
    }

    Ok(())
}

fn request_configuration(writer: &mut impl Write) -> io::Result<()> {
    write_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "workspace/configuration",
            "id": "config-1",
            "params": {
                "items": [
                    { "section": "rust-analyzer" },
                    { "section": "rust-analyzer.procMacro" }
                ]
            }
        }),
    )
}

fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut content_length = None;

    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Ok(None);
        }

        if line == "\r\n" {
            break;
        }

        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed header"))?;

        if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid length"))?,
            );
        }
    }

    let content_length = content_length
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing length"))?;
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map_err(io::Error::other)
        .map(Some)
}

fn write_message(writer: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(message).map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

fn record_notification(
    writer: &mut impl Write,
    notifications: &mut Vec<String>,
    method: &str,
) -> io::Result<()> {
    notifications.push(method.to_owned());
    write_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "$/progress",
            "params": {
                "token": "mock-progress",
                "value": {
                    "kind": "report",
                    "message": format!("saw:{method}")
                }
            }
        }),
    )
}

fn text_document_uri(message: &Value) -> String {
    message
        .get("params")
        .and_then(|params| params.get("textDocument"))
        .and_then(|document| document.get("uri"))
        .and_then(Value::as_str)
        .unwrap_or("file:///workspace/src/lib.rs")
        .to_owned()
}

fn hover_range() -> Value {
    json!({
        "start": { "line": 1, "character": 3 },
        "end": { "line": 1, "character": 9 }
    })
}

fn symbol_range() -> Value {
    json!({
        "start": { "line": 1, "character": 3 },
        "end": { "line": 1, "character": 9 }
    })
}
