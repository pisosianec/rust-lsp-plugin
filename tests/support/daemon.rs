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

fn launch(owner: &Child, created: u64) -> Disposable {
    Disposable(
        Command::new(SERVER)
            .arg("--test-daemon")
            .arg(owner.id().to_string())
            .arg(created.to_string())
            .env("__RUST_LSP_PLUGIN_TEST_BIN", MOCK)
            .env("MOCK_REGISTRY", "1")
            .env("MOCK_DAEMON_TREE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    )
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
    daemon: Disposable,
    owner: Disposable,
    analyzer: OwnedHandle,
    worker: OwnedHandle,
    root: PathBuf,
}

impl Tree {
    fn start(gate: Option<&str>) -> Self {
        let owner = owner();
        let mut daemon = launch(&owner.0, birth(&owner.0));
        let root = create_temp_workspace("owner");
        if let Some(gate) = gate {
            fs::write(root.join(gate), "").unwrap();
        }
        let request = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "workspace_symbols",
                "arguments": { "workspace_root": root, "query": "alpha" }
            }
        });
        let mut input = daemon.0.stdin.take().unwrap();
        let mut output = BufReader::new(daemon.0.stdout.take().unwrap());
        let idle = gate.is_none();
        let (sent, ready) = std::sync::mpsc::channel();
        thread::spawn(move || {
            initialize_server(&mut input, &mut output).unwrap();
            write_message(&mut input, &request).unwrap();
            if idle {
                let reply = read_message(&mut output).unwrap().unwrap();
                assert_eq!(reply["result"]["structuredContent"]["data"][0]["name"], "alpha");
            }
            sent.send(input).unwrap();
        });
        let input = ready.recv_timeout(Duration::from_secs(10)).unwrap();
        if idle {
            drop(input);
        } else {
            daemon.0.stdin = Some(input);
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
        assert_eq!(wait(&self.analyzer, EXIT_LIMIT_MS), WAIT_OBJECT_0);
        assert_eq!(wait(&self.worker, EXIT_LIMIT_MS), WAIT_OBJECT_0);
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
    let mut tree = Tree::start(Some("mock-hold"));
    tree.daemon.0.kill().unwrap();
    tree.assert_released();
    assert_eq!(wait(&tree.owner.0, 0), WAIT_TIMEOUT);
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
