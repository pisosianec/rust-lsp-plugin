//! Windows lifecycle fixtures. Only Child handles created here can be killed.

use super::*;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

const MOCK: &str = env!("CARGO_BIN_EXE_mock_rust_analyzer");
const SERVER: &str = env!("CARGO_BIN_EXE_rust-lsp-plugin");
const EXIT_LIMIT_MS: u32 = 3000;

#[test]
fn windows_server_does_not_request_a_console_at_load_time() {
    // The COM launcher starts this image before any Rust code can run.
    // The subsystem field has the same offset in PE32 and PE32+.
    const PE_OFFSET: usize = 0x3c;
    const SIGNATURE_AND_COFF_BYTES: usize = 4 + 20;
    const SUBSYSTEM_OFFSET: usize = 68;
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;

    let image = fs::read(SERVER).unwrap();
    let pe = u32::from_le_bytes(image[PE_OFFSET..PE_OFFSET + 4].try_into().unwrap()) as usize;
    assert_eq!(&image[pe..pe + 4], b"PE\0\0");
    let offset = pe + SIGNATURE_AND_COFF_BYTES + SUBSYSTEM_OFFSET;
    let subsystem = u16::from_le_bytes(image[offset..offset + 2].try_into().unwrap());
    assert_eq!(subsystem, IMAGE_SUBSYSTEM_WINDOWS_GUI);
}

struct Disposable(Child);

impl Drop for Disposable {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn owner() -> Disposable {
    Disposable(Command::new(MOCK).stdin(Stdio::piped()).spawn().unwrap())
}

fn birth(owner: &Child) -> u64 {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe {
        GetProcessTimes(
            owner.as_raw_handle(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    assert_ne!(ok, 0);
    (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime)
}

fn command(mode: &str, owner: &Child, created: u64) -> Command {
    let mut command = Command::new(SERVER);
    command
        .arg(mode)
        .arg(owner.id().to_string())
        .arg(created.to_string())
        .env("__RUST_LSP_PLUGIN_TEST_BIN", MOCK)
        .env("MOCK_REGISTRY", "1")
        .env("MOCK_VIEWS", "1")
        .env("MOCK_DAEMON_TREE", "1");
    command
}

fn launch(owner: &Child, created: u64) -> Disposable {
    let mut daemon = command("--test-daemon", owner, created);
    daemon.stdin(Stdio::null()).stdout(Stdio::null());
    Disposable(daemon.spawn().unwrap())
}

fn connect(owner: &Child, start: bool) -> Disposable {
    let mut client = command("--test-client", owner, birth(owner));
    if !start {
        client.arg("--attach-only");
    }
    client
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Disposable(client.spawn().unwrap())
}

fn observe(root: &Path, marker: &str) -> OwnedHandle {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok(text) = fs::read_to_string(root.join(marker))
            && let Ok(pid) = text.trim().parse()
        {
            // No terminate access, even for PIDs reported by the disposable mock.
            let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(!raw.is_null());
            return unsafe { OwnedHandle::from_raw_handle(raw) };
        }
        assert!(Instant::now() < deadline, "missing {marker}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait(process: &impl AsRawHandle, millis: u32) -> u32 {
    unsafe { WaitForSingleObject(process.as_raw_handle(), millis) }
}

struct Tree {
    client: Disposable,
    daemon: Disposable,
    owner: Disposable,
    analyzer: OwnedHandle,
    worker: OwnedHandle,
    root: PathBuf,
}

impl Tree {
    fn start(gate: Option<&str>) -> Self {
        let owner = owner();
        let daemon = launch(&owner.0, birth(&owner.0));
        let mut client = connect(&owner.0, false);
        let root = create_temp_workspace("owner");
        if let Some(gate) = gate {
            fs::write(root.join(gate), "").unwrap();
        }
        let params = if gate == Some("mock-hold") {
            let file = root.join("lib.rs");
            fs::write(&file, "").unwrap();
            json!({
                "name": "open_document",
                "arguments": { "workspace_root": root, "document_path": file, "text": "fn a() {}" }
            })
        } else {
            json!({
                "name": "workspace_symbols",
                "arguments": { "workspace_root": root, "query": "alpha" }
            })
        };
        let request = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": params
        });
        let mut input = client.0.stdin.take().unwrap();
        let mut output = BufReader::new(client.0.stdout.take().unwrap());
        let idle = gate.is_none();
        let (sent, ready) = std::sync::mpsc::channel();
        thread::spawn(move || {
            initialize_server(&mut input, &mut output).unwrap();
            write_message(&mut input, &request).unwrap();
            if idle {
                let reply = read_message(&mut output).unwrap().unwrap();
                assert_eq!(
                    reply["result"]["structuredContent"]["data"][0]["name"],
                    "alpha"
                );
            }
            sent.send(input).unwrap();
        });
        let input = ready.recv_timeout(Duration::from_secs(10)).unwrap();
        if idle {
            drop(input);
            wait_for_exit(&mut client.0, Duration::from_secs(3)).unwrap();
        } else {
            client.0.stdin = Some(input);
        }
        let analyzer = observe(&root, "mock-starts");
        let worker = observe(&root, "mock-worker");
        if gate == Some("mock-hold-request") {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !root.join("mock-blocked").exists() {
                assert!(Instant::now() < deadline, "request did not reach the mock");
                thread::sleep(Duration::from_millis(10));
            }
        }
        let tree = Self {
            client,
            daemon,
            owner,
            analyzer,
            worker,
            root,
        };
        tree.assert_alive();
        tree
    }

    fn assert_alive(&self) {
        assert_eq!(wait(&self.daemon.0, 150), WAIT_TIMEOUT);
        assert_eq!(wait(&self.owner.0, 0), WAIT_TIMEOUT);
        assert_eq!(wait(&self.analyzer, 0), WAIT_TIMEOUT);
        assert_eq!(wait(&self.worker, 0), WAIT_TIMEOUT);
    }

    fn assert_released(&self) {
        assert_eq!(wait(&self.daemon.0, EXIT_LIMIT_MS), WAIT_OBJECT_0);
        // Even with stdin still held open, a broken daemon connection must
        // end the frontend. It must not retry the interrupted request.
        assert_eq!(wait(&self.client.0, EXIT_LIMIT_MS), WAIT_OBJECT_0);
        assert_eq!(wait(&self.analyzer, EXIT_LIMIT_MS), WAIT_OBJECT_0);
        assert_eq!(wait(&self.worker, EXIT_LIMIT_MS), WAIT_OBJECT_0);
        let starts = fs::read_to_string(self.root.join("mock-starts")).unwrap();
        assert_eq!(starts.lines().count(), 1);
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        remove_temp_workspace(&self.root);
    }
}

#[test]
fn last_disconnect_keeps_saved_analysis_and_two_owners_are_independent() {
    let mut first = Tree::start(None);
    let mut second = Tree::start(None);
    drop(first.owner.0.stdin.take());
    first.assert_released();
    assert!(first.root.join("mock-graceful").exists());
    second.assert_alive();
    second.owner.0.kill().unwrap();
    second.assert_released();
}

#[test]
fn owner_crash_interrupts_initialization_and_a_blocked_request() {
    for gate in ["mock-hold", "mock-hold-request"] {
        let mut tree = Tree::start(Some(gate));
        tree.owner.0.kill().unwrap();
        tree.assert_released();
    }
}

#[test]
fn daemon_crash_releases_the_job_without_touching_the_owner() {
    use std::io::Read;

    let mut tree = Tree::start(Some("mock-hold"));
    tree.daemon.0.kill().unwrap();
    tree.assert_released();
    assert_eq!(wait(&tree.owner.0, 0), WAIT_TIMEOUT);
    let mut report = String::new();
    tree.client
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut report)
        .unwrap();
    assert!(report.contains("Private buffers lost"));
    assert!(!report.contains("fn a()"));
    fs::remove_file(tree.root.join("mock-hold")).unwrap();
    let mut fresh = Chat::initialize(connect(&tree.owner.0, true));
    fresh.analyzer(&tree.root);
    fresh.close();
    assert_eq!(
        fs::read_to_string(tree.root.join("mock-starts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn stale_identity_or_exit_before_binding_never_starts_a_host() {
    let mut owner = owner();
    let created = birth(&owner.0);
    let stale = launch(&owner.0, created + 1);
    assert_eq!(wait(&stale.0, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    assert_eq!(wait(&owner.0, 0), WAIT_TIMEOUT);
    drop(owner.0.stdin.take());
    assert_eq!(wait(&owner.0, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    let late = launch(&owner.0, created);
    assert_eq!(wait(&late.0, EXIT_LIMIT_MS), WAIT_OBJECT_0);
}

struct Chat {
    child: Disposable,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Chat {
    fn initialize(mut child: Disposable) -> Self {
        let mut input = child.0.stdin.take().unwrap();
        let mut output = BufReader::new(child.0.stdout.take().unwrap());
        initialize_server(&mut input, &mut output).unwrap();
        Self {
            child,
            input,
            output,
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let result = call_tool(&mut self.input, &mut self.output, 2, name, arguments).unwrap();
        result["structuredContent"]["data"].clone()
    }

    fn analyzer(&mut self, root: &Path) -> String {
        let data = self.tool("analyzer_status", json!({ "workspace_root": root }));
        data["status"].as_str().unwrap().to_owned()
    }

    fn close(mut self) {
        drop(self.input);
        wait_for_exit(&mut self.child.0, Duration::from_secs(3)).unwrap();
    }
}

#[test]
fn idle_sweep_releases_only_the_saved_tree_while_stdio_remains_connected() {
    let owner = owner();
    let saved = create_temp_workspace("idle-saved");
    let private = create_temp_workspace("idle-private");
    let file = private.join("lib.rs");
    fs::write(&file, "").unwrap();
    let mut command = command("--test-client", &owner.0, birth(&owner.0));
    command
        .env("RUST_LSP_PLUGIN_IDLE_SECONDS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut chat = Chat::initialize(Disposable(command.spawn().unwrap()));
    chat.tool(
        "open_document",
        json!({
            "workspace_root": private, "document_path": file, "text": "fn unsaved() {}"
        }),
    );
    let held = observe(&private, "mock-starts");
    let held_worker = observe(&private, "mock-worker");
    chat.analyzer(&saved);
    let idle = observe(&saved, "mock-starts");
    let worker = observe(&saved, "mock-worker");
    assert_eq!(wait(&idle, 5000), WAIT_OBJECT_0);
    assert_eq!(wait(&worker, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    assert_eq!(wait(&held, 0), WAIT_TIMEOUT);
    chat.tool(
        "close_document",
        json!({ "workspace_root": private, "document_path": file }),
    );
    assert_eq!(wait(&held, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    assert_eq!(wait(&held_worker, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    chat.analyzer(&saved);
    assert_eq!(
        fs::read_to_string(saved.join("mock-starts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    chat.close();
    drop(owner);
    remove_temp_workspace(&saved);
    remove_temp_workspace(&private);
}

#[test]
fn inherited_pipes_do_not_hide_analyzer_exit_during_a_private_request() {
    let owner = owner();
    let root = create_temp_workspace("inherited-pipes");
    let file = root.join("lib.rs");
    fs::write(&file, "").unwrap();
    fs::write(root.join("mock-inherit-pipes"), "").unwrap();
    let mut chat = Chat::initialize(connect(&owner.0, true));
    let edit = json!({ "workspace_root": root, "document_path": file, "text": "fn a() {}" });
    assert_eq!(chat.tool("open_document", edit.clone())["version"], 0);
    let analyzer = observe(&root, "mock-starts");
    let worker = observe(&root, "mock-worker");
    fs::write(root.join("mock-exit-on-request"), "").unwrap();
    write_message(
        &mut chat.input,
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "workspace_symbols", "arguments": { "workspace_root": root, "query": "a" }
            }
        }),
    )
    .unwrap();
    assert_eq!(wait(&analyzer, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    assert_eq!(wait(&worker, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    let reply = read_message(&mut chat.output).unwrap().unwrap();
    assert_eq!(reply["id"], 3);
    assert!(reply["error"].is_object());
    assert_eq!(
        fs::read_to_string(root.join("mock-starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    fs::remove_file(root.join("mock-exit-on-request")).unwrap();
    thread::sleep(Duration::from_secs(1));
    assert_eq!(chat.tool("replace_document", edit)["version"], 1);
    chat.close();
    drop(owner);
    remove_temp_workspace(&root);
}

#[test]
fn independent_stdio_launches_share_saved_work_and_keep_private_views_separate() {
    let mut owner = owner();
    let root = create_temp_workspace("ipc");
    let file = root.join("lib.rs");
    fs::write(&file, "fn saved() {}").unwrap();
    // Start both frontends before either initialize exchange completes.
    let first = connect(&owner.0, true);
    let second = connect(&owner.0, true);
    let (tx, rx) = std::sync::mpsc::channel();
    let workspace = root.clone();
    thread::spawn(move || {
        let mut a = Chat::initialize(first);
        let mut b = Chat::initialize(second);
        let saved = a.analyzer(&workspace);
        assert_eq!(b.analyzer(&workspace), saved);
        let edit = |text: &str| {
            json!({
                "workspace_root": workspace, "document_path": file, "text": text
            })
        };
        assert_eq!(a.tool("open_document", edit("fn a() {}"))["version"], 0);
        assert_eq!(a.tool("replace_document", edit("fn aa() {}"))["version"], 1);
        let private = a.analyzer(&workspace);
        assert_ne!(private, saved);
        assert_eq!(b.analyzer(&workspace), saved);
        assert_eq!(b.tool("open_document", edit("fn b() {}"))["version"], 0);
        let other = b.analyzer(&workspace);
        assert_ne!(other, private);
        assert_ne!(other, saved);
        a.child.0.kill().unwrap();
        assert_eq!(wait(&a.child.0, EXIT_LIMIT_MS), WAIT_OBJECT_0);
        assert_eq!(b.analyzer(&workspace), other);
        b.close();
        tx.send(saved).unwrap();
    });
    let saved = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    // Same token and owner, incompatible inherited analyzer environment.
    let mut incompatible = command("--test-client", &owner.0, birth(&owner.0));
    incompatible
        .arg("--attach-only")
        .env("MOCK_VIEWS", "different")
        .stdin(Stdio::piped());
    let mut rejected = Disposable(incompatible.spawn().unwrap());
    assert_eq!(wait(&rejected.0, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    assert!(!rejected.0.wait().unwrap().success());
    // Attach only, so an accidental daemon exit cannot be hidden by a restart.
    let third = connect(&owner.0, false);
    let workspace = root.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut c = Chat::initialize(third);
        assert_eq!(c.analyzer(&workspace), saved);
        c.close();
        tx.send(()).unwrap();
    });
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    drop(owner.0.stdin.take());
    assert_eq!(wait(&owner.0, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    remove_temp_workspace(&root);
}

#[test]
fn parallel_queries_during_startup_keep_the_pipe_open() {
    let owner = owner();
    let root = create_temp_workspace("pipe-burst");
    let gate = root.join("mock-hold");
    fs::write(&gate, "").unwrap();
    let client = connect(&owner.0, true);
    let workspace = root.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut chat = Chat::initialize(client);
        let mut ids: std::collections::BTreeSet<_> = (2_u64..32).collect();
        for id in &ids {
            let request = json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": "analyzer_status", "arguments": { "workspace_root": workspace } }
            });
            write_message(&mut chat.input, &request).unwrap();
        }
        // The reply proves the daemon admitted the entire burst before the
        // analyzer was allowed to finish any request.
        write_message(
            &mut chat.input,
            &json!({"jsonrpc":"2.0","id":32,"method":"ping"}),
        )
        .unwrap();
        let pong = read_message(&mut chat.output).unwrap().expect("ping reply");
        assert_eq!(pong["id"], 32);
        assert!(pong["result"].is_object());
        let analyzer = observe(&workspace, "mock-starts");
        fs::remove_file(gate).unwrap();
        let mut statuses = std::collections::BTreeSet::new();
        while !ids.is_empty() {
            let reply = read_message(&mut chat.output)
                .unwrap()
                .expect("pipe closed during burst");
            assert!(ids.remove(&reply["id"].as_u64().unwrap()));
            let status = &reply["result"]["structuredContent"]["data"]["status"];
            statuses.insert(status.as_str().expect("analyzer status").to_owned());
        }
        assert_eq!(
            statuses,
            std::collections::BTreeSet::from([chat.analyzer(&workspace)])
        );
        chat.close();
        tx.send(analyzer).unwrap();
    });
    let analyzer = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(owner);
    assert_eq!(wait(&analyzer, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    remove_temp_workspace(&root);
}

#[test]
fn cancellation_of_the_same_request_id_is_local_to_one_pipe() {
    let mut owner = owner();
    let root = create_temp_workspace("pipe-cancel");
    fs::write(root.join("mock-hold"), "").unwrap();
    let first = connect(&owner.0, true);
    let second = connect(&owner.0, true);
    let workspace = root.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut a = Chat::initialize(first);
        let mut b = Chat::initialize(second);
        let query = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "analyzer_status", "arguments": { "workspace_root": workspace } }
        });
        write_message(&mut a.input, &query).unwrap();
        let analyzer = observe(&workspace, "mock-starts");
        write_message(&mut b.input, &query).unwrap();
        write_message(
            &mut a.input,
            &json!({
                "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 2 }
            }),
        )
        .unwrap();
        let cancelled = read_message(&mut a.output).unwrap().unwrap();
        assert_eq!(cancelled["id"], 2);
        assert_eq!(cancelled["error"]["code"], -32800);
        fs::remove_file(workspace.join("mock-hold")).unwrap();
        let reply = read_message(&mut b.output).unwrap().unwrap();
        assert_eq!(reply["id"], 2);
        assert!(reply["result"]["structuredContent"]["data"]["status"].is_string());
        assert_eq!(
            fs::read_to_string(workspace.join("mock-starts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        a.close();
        b.close();
        tx.send(analyzer).unwrap();
    });
    let analyzer = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(owner.0.stdin.take());
    assert_eq!(wait(&analyzer, EXIT_LIMIT_MS), WAIT_OBJECT_0);
    remove_temp_workspace(&root);
}
