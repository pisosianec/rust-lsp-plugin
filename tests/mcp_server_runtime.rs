#![allow(missing_docs)]

use serde_json::{Value, json};
use std::error::Error;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn pressure_cli_signals_without_resolving_an_analyzer() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("rust-lsp-pressure-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_rust-lsp-plugin"))
            .env("LOCALAPPDATA", &dir)
            .env("XDG_RUNTIME_DIR", &dir)
            .env("__RUST_LSP_PLUGIN_TEST_BIN", "missing-analyzer")
            .arg("pressure")
            .stdin(Stdio::null())
            .status()
    };
    assert!(run()?.success());
    let marker = dir.join("rust-lsp-plugin/pressure");
    let file = std::fs::File::options().write(true).open(&marker)?;
    file.set_modified(std::time::UNIX_EPOCH)?;
    drop(file);
    assert!(run()?.success());
    let info = std::fs::metadata(marker)?;
    assert!(info.modified()? > std::time::UNIX_EPOCH);
    assert_eq!(info.len(), 0);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
#[ignore = "checks the real one-minute idle deadline across processes"]
fn pressure_cli_reaches_standalone_and_only_shortens_existing_idle_intervals()
-> Result<(), Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("rust-lsp-pressure-host-{}", std::process::id()));
    let other = root.join("other");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&other)?;
    let command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rust-lsp-plugin"));
        command
            .env("LOCALAPPDATA", &root)
            .env("XDG_RUNTIME_DIR", &root);
        command
    };
    let mut child = command()
        .arg("--standalone")
        .env(
            "__RUST_LSP_PLUGIN_TEST_BIN",
            env!("CARGO_BIN_EXE_mock_rust_analyzer"),
        )
        .env("MOCK_REGISTRY", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    write_message(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"pressure","version":"1"}
        }}),
    )?;
    assert!(read_message(&mut stdout)?.unwrap()["result"].is_object());
    write_message(
        &mut stdin,
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )?;
    let mut id = 0;
    let mut call = |name: &str, arguments: Value| -> io::Result<Value> {
        id += 1;
        write_message(
            &mut stdin,
            &json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}}),
        )?;
        let mut reply = read_message(&mut stdout)?.unwrap();
        assert_eq!(reply["id"], id);
        assert!(reply["result"].is_object(), "{reply}");
        Ok(reply["result"]["structuredContent"]["data"].take())
    };
    let args = json!({"workspace_root":other});
    call("analyzer_status", json!({"workspace_root":root}))?;
    call("analyzer_status", args.clone())?;
    assert!(command().arg("pressure").status()?.success());
    thread::sleep(Duration::from_secs(5));
    assert!(command().arg("pressure").status()?.success());
    call("analyzer_status", args)?;
    thread::sleep(Duration::from_secs(2));
    assert_eq!(call("analyzer_metrics", json!({}))?["idle_evictions"], 0);
    thread::sleep(Duration::from_secs(56));
    assert_eq!(call("analyzer_metrics", json!({}))?["idle_evictions"], 1);
    thread::sleep(Duration::from_secs(4));
    assert_eq!(call("pressure", json!({}))?, 1);
    drop(stdin);
    wait_for_exit(&mut child, Duration::from_secs(5))?;
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn mcp_server_starts_serves_requests_and_exits_when_stdio_closes() -> Result<(), Box<dyn Error>> {
    let mut child = spawn_server()?;
    let mut stdin = child.stdin.take().expect("server stdin");
    let stdout = child.stdout.take().expect("server stdout");
    let mut stdout = BufReader::new(stdout);

    write_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "runtime-test",
                    "version": "0.0.0"
                }
            }
        }),
    )?;

    let initialize_response = read_message(&mut stdout)?.expect("initialize response");
    assert_eq!(initialize_response["id"], json!(1));
    assert!(
        initialize_response["result"]["serverInfo"]["name"]
            .as_str()
            .is_some_and(|name| !name.is_empty()),
        "server should report a non-empty server name"
    );
    assert!(
        initialize_response["result"]["capabilities"]["tools"].is_object(),
        "server should advertise tool capability"
    );

    write_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    )?;

    write_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
    )?;

    let tools_response = read_message(&mut stdout)?.expect("tools list response");
    assert_eq!(tools_response["id"], json!(2));
    let tools = tools_response["result"]["tools"]
        .as_array()
        .expect("tools list should be an array");
    assert!(
        !tools.is_empty(),
        "server should expose the registered read-only tools"
    );

    let tool_names = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect::<Vec<_>>();
    let mut tool_names = tool_names;
    tool_names.sort_unstable();

    let mut expected = vec![
        "batch",
        "implementations",
        "type_definitions",
        "document_symbols",
        "read_symbol",
        "call_hierarchy",
        "diagnostics",
        "expand_macro",
        "related_tests",
        "view_crate_graph",
        "view_hir",
        "view_mir",
        "code_actions",
        "resolve_code_action",
        "ssr",
        "definitions",
        "analyzer_status",
        "warm_workspace",
        "analyzer_metrics",
        "pressure",
        "view_syntax_tree",
        "references",
        "hover",
        "workspace_symbols",
        "open_document",
        "change_document",
        "replace_document",
        "close_document",
        "rename_symbol",
        "reload_workspace",
        "rebuild_proc_macros",
    ];
    expected.sort_unstable();
    assert_eq!(tool_names, expected);
    for tool in tools {
        for key in ["inputSchema", "outputSchema"] {
            let schema = &tool[key];
            assert_eq!(schema["type"], "object", "{} {key}", tool["name"]);
            assert_local_refs(schema, schema);
        }
        let input = &tool["inputSchema"];
        assert_eq!(input["additionalProperties"], false);
        let props = &input["properties"];
        assert_eq!(props["detail"]["enum"], json!(["compact", "full"]));
        if tool["name"] == "document_symbols" {
            for field in ["name", "kind", "depth", "max_depth"] {
                assert!(props[field].is_object(), "missing {field}");
            }
            let kinds = &input["definitions"]["Kind"]["enum"];
            for kind in ["function", "fn", "macro", "mod", "const", "var", "method"] {
                assert!(kinds.as_array().unwrap().contains(&json!(kind)));
            }
        }
        if tool["name"] == "read_symbol" {
            assert_eq!(
                follow_ref(input, &props["mode"])["enum"],
                json!(["body", "signature"])
            );
        }
        if props.get("loc").is_some() {
            assert!(props["loc"].get("default").is_none());
            if !matches!(
                tool["name"].as_str(),
                Some("diagnostics" | "analyzer_status")
            ) {
                assert!(
                    input["anyOf"].is_array(),
                    "missing path alternatives for {}",
                    tool["name"]
                );
            }
        }
        if tool["name"] == "definitions" {
            assert_eq!(input["oneOf"].as_array().unwrap().len(), 2);
            let output = &tool["outputSchema"];
            let views = follow_ref(output, &output["properties"]["data"]);
            assert_eq!(
                views["anyOf"][0]["items"]["$ref"],
                "#/definitions/DocumentLocation"
            );
            assert_eq!(views["anyOf"][1]["items"]["type"], "string");
        }
        if tool["name"] == "batch" {
            let item = follow_ref(input, &props["items"]["items"]);
            assert_eq!(item["additionalProperties"], false);
            assert_eq!(item["then"]["properties"]["method"]["const"], "hover");
            assert!(item["properties"].get("detail").is_none());
        }
        if matches!(
            tool["name"].as_str(),
            Some(
                "hover"
                    | "definitions"
                    | "analyzer_status"
                    | "references"
                    | "view_syntax_tree"
                    | "workspace_symbols"
            )
        ) {
            assert!(
                tool["outputSchema"]["properties"]["data"].is_object(),
                "{}",
                tool["name"]
            );
        }
        if tool["name"] == "references" {
            assert!(tool["outputSchema"]["properties"]["page"].is_object());
            assert_eq!(
                tool["outputSchema"]["definitions"]["PageMetadata"]["properties"]["next_offset"]["type"],
                json!(["integer", "null"])
            );
        }
        assert_eq!(props["detail"]["default"], "compact", "{}", tool["name"]);
        if props["document_path"].is_object() {
            assert_eq!(props["loc"]["type"], "string", "{}", tool["name"]);
            let required = tool["inputSchema"]["required"].as_array().unwrap();
            assert!(
                !required
                    .iter()
                    .any(|k| k == "document_path" || k == "position" || k == "range")
            );
        }
        if tool["name"] == "batch" {
            assert_eq!(
                tool["inputSchema"]["definitions"]["Item"]["properties"]["loc"]["type"],
                "string"
            );
        }
        if tool["name"] != "rename_symbol" {
            assert!(
                tool["outputSchema"]["definitions"]
                    .get("WorkspaceEditSummary")
                    .is_none()
            );
        }
        if tool["name"] != "analyzer_metrics" && tool["name"] != "pressure" {
            assert!(props["workspace_root"].is_object(), "{}", tool["name"]);
        }
        if tool["name"] == "hover" {
            assert!(props["range"].is_object() && props["position"].is_object());
        }
        if tool["name"] == "diagnostics" {
            assert!(props["document_path"].is_object() && props["document_paths"].is_object());
            assert!(
                tool["description"]
                    .as_str()
                    .unwrap()
                    .contains("document_paths")
            );
        }
    }
    // Invalid wire input must fail before starting an analyzer or editing a buffer.
    let root = std::env::current_dir()?;
    for (name, fields) in [
        ("open_document", json!({"text":"unused","loc":"lib.rs>1:0"})),
        (
            "close_document",
            json!({"document_path":"a.rs","loc":"b.rs"}),
        ),
        (
            "replace_document",
            json!({"text":"unused","loc":"a.rs","detail":false}),
        ),
        (
            "diagnostics",
            json!({"loc":"a.rs","document_paths":["b.rs"]}),
        ),
        ("definitions", json!({"loc":null})),
        ("definitions", json!({"loc":"a.rs>1:0","position":null})),
        (
            "definitions",
            json!({"loc":"a.rs>1:0","document_path":null}),
        ),
        ("definitions", json!({"loc":"a.rs>1:0","range":"1:0-2:0"})),
        (
            "rename_symbol",
            json!({"loc":"a.rs>1:0","position":"2:1","new_name":"f"}),
        ),
        ("batch", json!({"items":[{"method":"hover","loc":">1:0"}]})),
        (
            "batch",
            json!({"items":[{"method":"hover","loc":"a.rs>1:0","detail":"full"}]}),
        ),
        ("analyzer_metrics", json!({"detail":"invalid-detail"})),
        ("pressure", json!({"detail":"invalid-detail"})),
    ] {
        let mut arguments = fields;
        if !matches!(name, "analyzer_metrics" | "pressure") {
            arguments["workspace_root"] = json!(root);
        }
        write_message(
            &mut stdin,
            &json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":name,"arguments":arguments}
            }),
        )?;
        let reply = read_message(&mut stdout)?.expect("invalid request response");
        assert_eq!(reply["error"]["code"], -32602, "{name} {reply}");
        assert_eq!(
            reply["error"]["data"]["kind"], "invalid_input",
            "{name} {reply}"
        );
        assert!(!reply.to_string().contains("invalid-detail"));
    }
    assert!(
        child.try_wait()?.is_none(),
        "server exited before stdio closed"
    );

    drop(stdin);
    wait_for_exit(&mut child, Duration::from_secs(2))?;

    Ok(())
}

#[test]
fn standalone_shutdown_interrupts_background_indexing() -> Result<(), Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!(
        "rust-lsp-standalone-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir(&root)?;
    let gate = root.join("mock-hold-index");
    std::fs::write(&gate, "")?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-lsp-plugin"))
        .arg("--standalone")
        .env(
            "__RUST_LSP_PLUGIN_TEST_BIN",
            env!("CARGO_BIN_EXE_mock_rust_analyzer"),
        )
        .env("MOCK_REGISTRY", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    write_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {},
                        "clientInfo": { "name": "shutdown-test", "version": "1" } }
        }),
    )?;
    assert!(read_message(&mut stdout)?.unwrap()["result"].is_object());
    write_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        }),
    )?;
    write_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "warm_workspace", "arguments": { "workspace_root": root } }
        }),
    )?;
    let reply = read_message(&mut stdout)?.unwrap();
    assert_eq!(reply["result"]["structuredContent"]["data"], "scheduled");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !root.join("mock-indexing").exists() {
        assert!(Instant::now() < deadline, "indexing never started");
        thread::sleep(Duration::from_millis(10));
    }
    drop(stdin);
    let result = wait_for_exit(&mut child, Duration::from_secs(2));
    std::fs::remove_file(gate)?;
    child.wait()?;
    std::fs::remove_dir_all(root)?;
    result
}

fn spawn_server() -> Result<Child, io::Error> {
    let binary = env!("CARGO_BIN_EXE_rust-lsp-plugin");
    Command::new(binary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            return Err(format!("server exited with status {status}").into());
        }

        if start.elapsed() >= timeout {
            return Err("timed out waiting for server shutdown".into());
        }

        thread::sleep(Duration::from_millis(10));
    }
}

fn read_message(reader: &mut BufReader<ChildStdout>) -> io::Result<Option<Value>> {
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes == 0 {
        return Ok(None);
    }

    let line = line.trim_end_matches(['\r', '\n']);
    let message = serde_json::from_str(line).map_err(io::Error::other)?;
    Ok(Some(message))
}

fn write_message(stdin: &mut ChildStdin, message: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *stdin, message).map_err(io::Error::other)?;
    stdin.write_all(b"\n")?;
    stdin.flush()
}

fn follow_ref<'a>(root: &'a Value, node: &'a Value) -> &'a Value {
    let reference = node["$ref"].as_str().expect("local schema reference");
    root.pointer(reference.strip_prefix('#').expect("local reference"))
        .unwrap_or_else(|| panic!("unresolved schema reference {reference}"))
}

fn assert_local_refs(root: &Value, node: &Value) {
    match node {
        Value::Object(fields) => {
            if fields.contains_key("$ref") {
                follow_ref(root, node);
            }
            for child in fields.values() {
                assert_local_refs(root, child);
            }
        }
        Value::Array(items) => {
            for child in items {
                assert_local_refs(root, child);
            }
        }
        _ => {}
    }
}
