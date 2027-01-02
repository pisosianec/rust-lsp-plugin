#![allow(missing_docs)]

use serde_json::{Value, json};
use std::error::Error;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[test]
fn mcp_server_exposes_representative_read_only_analysis_tools() -> Result<(), Box<dyn Error>> {
    let workspace_root = create_temp_workspace("read-only-tools");
    let file_path = workspace_root.join("src").join("lib.rs");
    fs::create_dir_all(file_path.parent().expect("src dir"))?;
    fs::write(
        workspace_root.join("src/tests.rs"),
        "\nfn answer() {}\n\n#[test]\nfn direct_case() {\n    answer();\n}\n",
    )?;
    fs::write(
        &file_path,
        "pub fn answer() -> u32 {\n    42\n}\n\npub fn use_answer() -> u32 {\n    answer()\n}\n",
    )?;

    let mut child = spawn_server(&workspace_root)?;
    let mut stdin = child.stdin.take().expect("server stdin");
    let stdout = child.stdout.take().expect("server stdout");
    let mut stdout = BufReader::new(stdout);

    initialize_server(&mut stdin, &mut stdout)?;

    write_message(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
    )?;
    let tools_response = read_message(&mut stdout)?.expect("tools list response");
    let tools = tools_response["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(tools.iter().any(|tool| tool["name"] == "hover"));
    assert!(tools.iter().any(|tool| tool["name"] == "definitions"));
    assert!(tools.iter().any(|tool| tool["name"] == "references"));
    assert!(tools.iter().any(|tool| tool["name"] == "workspace_symbols"));
    assert!(tools.iter().any(|tool| tool["name"] == "analyzer_status"));
    assert!(tools.iter().any(|tool| tool["name"] == "view_syntax_tree"));
    let read_only_names: Vec<&str> = vec![
        "hover",
        "definitions",
        "references",
        "workspace_symbols",
        "read_symbol",
        "analyzer_status",
        "view_syntax_tree",
        "expand_macro",
        "related_tests",
        "view_crate_graph",
        "view_hir",
        "view_mir",
        "rename_symbol",
    ];
    let read_only_tools: Vec<_> = tools
        .iter()
        .filter(|tool| read_only_names.contains(&tool["name"].as_str().unwrap_or("")))
        .collect();
    assert_eq!(read_only_tools.len(), read_only_names.len());
    assert!(read_only_tools.iter().all(|tool| {
        tool["annotations"]["readOnlyHint"] == json!(true)
            && tool["annotations"]["destructiveHint"] == json!(false)
    }));

    let hover_result = call_tool(
        &mut stdin,
        &mut stdout,
        3,
        "hover",
        json!({
            "workspace_root": workspace_root,
            "document_path": file_path,
            "position": { "line": 5, "character": 4 }
        }),
    )?;
    assert_eq!(
        hover_result["structuredContent"]["data"]["contents"]["kind"],
        json!("markdown")
    );
    assert!(
        hover_result["structuredContent"]["data"]["contents"]["value"]
            .as_str()
            .expect("hover value")
            .contains("fn answer")
    );

    let definitions_result = call_tool(
        &mut stdin,
        &mut stdout,
        4,
        "definitions",
        json!({
            "workspace_root": workspace_root,
            "document_path": file_path,
            "position": { "line": 5, "character": 4 }
        }),
    )?;
    let definition = definitions_result["structuredContent"]["data"][0]
        .as_str()
        .expect("compact location");
    assert_eq!(definition, "src/lib.rs>1:3-1:9");
    assert!(
        definitions_result["structuredContent"]
            .get("execution")
            .is_none()
    );
    let text: Value =
        serde_json::from_str(definitions_result["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(text, definitions_result["structuredContent"]);

    let references_result = call_tool(
        &mut stdin,
        &mut stdout,
        5,
        "references",
        json!({
            "workspace_root": workspace_root,
            "loc": definition
        }),
    )?;
    assert_eq!(
        references_result["structuredContent"]["data"],
        json!({"src/lib.rs":["1:3-1:9","5:4-5:10"]})
    );

    let symbols_result = call_tool(
        &mut stdin,
        &mut stdout,
        6,
        "workspace_symbols",
        json!({
            "workspace_root": workspace_root,
            "query": "answer"
        }),
    )?;
    assert_eq!(
        symbols_result["structuredContent"]["data"][0]["name"],
        json!("answer")
    );
    assert_eq!(
        symbols_result["structuredContent"]["data"][0]["parent"],
        json!("crate")
    );

    let analyzer_status = call_tool(
        &mut stdin,
        &mut stdout,
        7,
        "analyzer_status",
        json!({
            "workspace_root": workspace_root,
            "document_path": file_path
        }),
    )?;
    assert!(
        analyzer_status["structuredContent"]["data"]["status"]
            .as_str()
            .expect("status string")
            .starts_with("status:file://")
    );

    let workspace_status = call_tool(
        &mut stdin,
        &mut stdout,
        8,
        "analyzer_status",
        json!({
            "workspace_root": workspace_root
        }),
    )?;
    assert_eq!(
        workspace_status["structuredContent"]["data"]["status"],
        json!("status:workspace")
    );

    let syntax_tree = call_tool(
        &mut stdin,
        &mut stdout,
        9,
        "view_syntax_tree",
        json!({
            "workspace_root": workspace_root,
            "document_path": file_path
        }),
    )?;
    assert!(
        syntax_tree["structuredContent"]["data"]["tree"]
            .as_str()
            .expect("tree string")
            .contains("syntax tree for file://")
    );

    let mut at = json!({
        "workspace_root": workspace_root,
        "document_path": file_path,
        "position": "5:4"
    });
    for (id, tool, text) in [
        (10, "view_hir", "hir debug output"),
        (11, "view_mir", "mir debug output"),
    ] {
        let response = call_tool(&mut stdin, &mut stdout, id, tool, at.clone())?;
        assert_eq!(response["structuredContent"]["data"]["text"], text);
        assert!(response["structuredContent"].get("page").is_none());
    }

    let tests = call_tool(&mut stdin, &mut stdout, 12, "related_tests", at.clone())?;
    let tests = &tests["structuredContent"];
    assert_eq!(tests["incomplete"], true);
    assert_eq!(tests["data"][0]["label"], "cargo test related_case");
    assert_eq!(tests["data"][0]["kind"], "cargo");
    assert!(tests["data"][0].get("args").is_none());
    assert_eq!(tests["data"].as_array().unwrap().len(), 3);
    assert_eq!(
        tests["data"][1],
        json!({
            "label":"direct_case", "kind":"cargo", "loc":"src/lib.rs>4:3-4:7"
        })
    );
    let mut paged = at.clone();
    paged["limit"] = json!(1);
    let first = call_tool(&mut stdin, &mut stdout, 34, "related_tests", paged.clone())?;
    let first = &first["structuredContent"];
    assert_eq!(first["page"]["total"], 3);
    assert_eq!(first["incomplete"], true);
    paged["offset"] = first["page"]["next_offset"].clone();
    paged["limit"] = json!(2);
    paged["detail"] = json!("full");
    let rest = call_tool(&mut stdin, &mut stdout, 35, "related_tests", paged)?;
    let rest = &rest["structuredContent"];
    assert_eq!(rest["incomplete"], true);
    assert_eq!(rest["page"]["truncated"], false);
    assert_eq!(rest["data"][0]["location"]["range"], "4:3-4:7");
    assert_eq!(rest["data"][1]["label"], "generated_case");
    assert!(rest["data"][0].get("args").is_none());
    let supplemented = call_tool(
        &mut stdin,
        &mut stdout,
        36,
        "related_tests",
        json!({"workspace_root":workspace_root, "loc":"src/tests.rs>1:3"}),
    )?;
    assert_eq!(
        supplemented["structuredContent"],
        json!({
            "data":[
                {"label":"direct_case", "kind":"cargo", "loc":"src/tests.rs>4:3-4:7"},
                {"label":"generated_case", "kind":"cargo", "loc":"src/tests.rs>4:3-4:7"}
            ],
            "incomplete":true
        })
    );

    let mut expand = at.clone();
    expand["search"] = json!("_print");
    expand["limit"] = json!(6);
    let result = call_tool(&mut stdin, &mut stdout, 13, "expand_macro", expand.clone())?;
    let result = &result["structuredContent"];
    assert_eq!(result["data"]["name"], "println!");
    assert_eq!(result["data"]["expansion"], "0: std");
    assert_eq!(result["data"]["matched_lines"], 1);
    assert_eq!(result["page"]["next_offset"], 6);
    expand["offset"] = result["page"]["next_offset"].clone();
    let next = call_tool(&mut stdin, &mut stdout, 14, "expand_macro", expand)?;
    assert_eq!(next["structuredContent"]["data"]["expansion"], "::io::");

    let graph = call_tool(
        &mut stdin,
        &mut stdout,
        15,
        "view_crate_graph",
        json!({"workspace_root": workspace_root}),
    )?;
    let crates = &graph["structuredContent"]["data"]["crates"];
    assert_eq!(crates[0], json!({"id":0, "name":"app", "dependencies":[1]}));
    assert_eq!(crates[1]["name"], "base");
    let dot = call_tool(
        &mut stdin,
        &mut stdout,
        16,
        "view_crate_graph",
        json!({
            "workspace_root": workspace_root, "format":"dot", "full":true
        }),
    )?;
    assert!(
        dot["structuredContent"]["data"]["dot"]
            .as_str()
            .unwrap()
            .contains("_0 -> _1")
    );

    at["compact"] = json!(true);
    let refs = call_tool(&mut stdin, &mut stdout, 17, "references", at.clone())?;
    let refs = &refs["structuredContent"];
    assert!(refs.get("page").is_none());
    let hits = &refs["data"]["src/lib.rs"];
    assert_eq!(hits[0]["symbol"], "answer");
    assert_eq!(hits[1]["at"], "5:4");
    assert_eq!(hits[1]["source"], "answer();");
    at["limit"] = json!(1);
    let first = call_tool(&mut stdin, &mut stdout, 18, "references", at.clone())?;
    assert_eq!(first["structuredContent"]["page"]["next_offset"], 1);
    at["offset"] = json!(1);
    let last = call_tool(&mut stdin, &mut stdout, 19, "references", at)?;
    assert_eq!(last["structuredContent"]["data"]["src/lib.rs"][0], hits[1]);
    assert!(last["structuredContent"].get("page").is_none());

    let full = call_tool(
        &mut stdin,
        &mut stdout,
        20,
        "analyzer_status",
        json!({
            "workspace_root":workspace_root, "full":true, "offset":7, "limit":9
        }),
    )?;
    assert_eq!(full["structuredContent"]["data"]["status"], "workspace");

    // The mock still reports a function while the saved declaration has changed.
    fs::write(&file_path, "macro_rules! answer { () => {} }\n")?;
    write_message(
        &mut stdin,
        &json!({
            "jsonrpc":"2.0", "id":101, "method":"tools/call",
            "params":{"name":"document_symbols","arguments":{
                "workspace_root":workspace_root,"loc":"src/lib.rs","kind":"macro"
            }}
        }),
    )?;
    let stale = read_message(&mut stdout)?.expect("stale macro response");
    assert_eq!(stale["error"]["data"]["kind"], "not_ready", "{stale}");

    let source = "\nfn answer() -> u32 {\n    42\n}\n";
    let opened = call_tool(
        &mut stdin,
        &mut stdout,
        21,
        "open_document",
        json!({"workspace_root":workspace_root, "document_path":"src/lib.rs", "text":source}),
    )?;
    let mut request = json!({
        "workspace_root":workspace_root, "symbol":"answer", "limit":23,
        "document_path":opened["structuredContent"]["data"]["document_path"]
    });
    let first = call_tool(&mut stdin, &mut stdout, 22, "read_symbol", request.clone())?;
    let first = &first["structuredContent"];
    assert_eq!(first["data"]["text"], "fn answer() -> u32 {\n");
    assert_eq!(first["data"]["source"], "buffer");
    assert!(first["data"].get("document_path").is_none());
    request["offset"] = first["page"]["next_offset"].clone();
    request["revision"] = first["data"]["revision"].clone();
    let last = call_tool(&mut stdin, &mut stdout, 23, "read_symbol", request)?;
    assert_eq!(last["structuredContent"]["data"]["text"], "    42\n}");
    assert!(last["structuredContent"].get("page").is_none());
    let doc = json!({"workspace_root":workspace_root,"loc":"src/lib.rs"});
    let mut signature = doc.clone();
    signature["symbol"] = json!("answer");
    signature["mode"] = json!("signature");
    let short = call_tool(&mut stdin, &mut stdout, 31, "read_symbol", signature)?;
    let short = &short["structuredContent"];
    assert_eq!(short["data"]["text"], "fn answer() -> u32");
    assert_ne!(short["data"]["revision"], first["data"]["revision"]);
    assert_eq!(short["data"]["source"], "buffer");
    let mut filtered = doc.clone();
    filtered["kind"] = json!(["fn", "method"]);
    filtered["max_depth"] = json!(0);
    filtered["name"] = json!("nsw");
    let selected = call_tool(
        &mut stdin,
        &mut stdout,
        32,
        "document_symbols",
        filtered.clone(),
    )?;
    assert_eq!(selected["structuredContent"]["data"][0]["name"], "answer");
    filtered["name"] = json!("missing");
    let empty = call_tool(&mut stdin, &mut stdout, 33, "document_symbols", filtered)?;
    assert_eq!(empty["structuredContent"]["data"], json!([]));
    let outline = call_tool(&mut stdin, &mut stdout, 24, "document_symbols", doc.clone())?;
    assert_eq!(
        outline["structuredContent"],
        json!({
            "data":[{"name":"answer","kind":"fn","at":"1:3"}]
        })
    );
    let mut verbose = doc;
    verbose["detail"] = json!("full");
    let outline = call_tool(&mut stdin, &mut stdout, 25, "document_symbols", verbose)?;
    let result = &outline["structuredContent"];
    assert_eq!(result["data"][0]["location"]["range"], "1:3-1:9");
    assert_eq!(result["data"][0]["range"], "1:0-3:1");
    assert_eq!(result["execution"]["progress_phase"], "completed");
    assert_eq!(result["page"]["truncated"], false);

    for (id, detail) in [(26, "compact"), (27, "full")] {
        let reply = call_tool(
            &mut stdin,
            &mut stdout,
            id,
            "batch",
            json!({"workspace_root":workspace_root,"detail":detail,"items":[
                {"method":"definitions","loc":"src/lib.rs>5:4"},
                {"method":"hover","document_path":"src/lib.rs","position":"1:3"}
            ]}),
        )?;
        let result = &reply["structuredContent"];
        let text: Value = serde_json::from_str(reply["content"][0]["text"].as_str().unwrap())?;
        assert_eq!(text, *result);
        let items = result["data"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1]["data"]["contents"]["kind"], "markdown");
        assert!(items.iter().all(|item| item.get("execution").is_none()));
        if detail == "full" {
            assert_eq!(
                items[0]["data"][0],
                json!({"document_path":"src/lib.rs","range":"1:3-1:9"})
            );
            assert_eq!(result["execution"]["progress_phase"], "completed");
        } else {
            assert_eq!(items[0]["data"][0], definition);
            assert!(result.get("execution").is_none());
        }
    }

    drop(stdin);
    wait_for_exit(&mut child, Duration::from_secs(2))?;
    remove_temp_workspace(&workspace_root);
    Ok(())
}

fn initialize_server(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
) -> Result<(), Box<dyn Error>> {
    write_message(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "server-read-only-tools-test",
                    "version": "0.0.0"
                }
            }
        }),
    )?;
    let initialize_response = read_message(stdout)?.expect("initialize response");
    assert_eq!(initialize_response["id"], json!(1));

    write_message(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    )?;

    Ok(())
}

fn call_tool(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    id: u64,
    name: &str,
    arguments: Value,
) -> Result<Value, Box<dyn Error>> {
    write_message(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        }),
    )?;
    let response = read_message(stdout)?.expect("tool response");
    assert_eq!(response["id"], json!(id));
    Ok(response["result"].clone())
}

fn spawn_server(_workspace_root: &Path) -> Result<Child, io::Error> {
    let binary = env!("CARGO_BIN_EXE_rust-lsp-plugin");
    let analyzer = env!("CARGO_BIN_EXE_mock_rust_analyzer");
    Command::new(binary)
        .env("__RUST_LSP_PLUGIN_TEST_BIN", analyzer)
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
