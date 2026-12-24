//! The pipe name routes a connection. It is never a credential.

use super::{Mode, access::Access, owner::Owner};
use crate::resolve_rust_analyzer;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};

const PROTOCOL: &[u8; 8] = b"RLMCP\0\0\x01";
pub(super) const HELLO_LEN: usize = 8 + 4 + 8 + 32;
pub(super) const READY: &[u8; 8] = b"READY\0\0\x01";

pub(super) struct Scope {
    pub owner: Arc<Owner>,
    pub mode: Mode,
    pub access: Access,
    pub key: String,
    pub program: PathBuf,
    pub hello: [u8; HELLO_LEN],
    image: PathBuf,
}

impl Scope {
    pub fn new(owner: Arc<Owner>, mode: Mode) -> Option<Self> {
        let program = std::path::absolute(resolve_rust_analyzer().ok()?).ok()?;
        let environment = std::env::vars_os()
            .map(|(name, value)| (name.to_ascii_uppercase(), value))
            .collect();
        Self::with_environment(owner, mode, program, &environment)
    }

    pub(super) fn with_environment(
        owner: Arc<Owner>,
        mode: Mode,
        program: PathBuf,
        environment: &BTreeMap<OsString, OsString>,
    ) -> Option<Self> {
        let current = Owner::open(std::process::id())?;
        let image = current.image()?;
        let access = Access::read(&current)?;
        if !access.same_login(&Access::read(&owner)?) || !owner.alive() {
            return None;
        }
        let mut scope = Sha256::new();
        scope.update(access.digest);
        scope.update(owner.identity.pid.to_le_bytes());
        scope.update(owner.identity.created.to_le_bytes());
        hash_field(&mut scope, image.as_os_str());
        let key = format!("rust-lsp-{:x}", scope.finalize());

        // The registry sees only the daemon's environment. Check the frontend
        // against it before admission, without exposing variables in names or logs.
        let mut launch = Sha256::new();
        launch.update(key.as_bytes());
        hash_field(&mut launch, program.as_os_str());
        for (name, value) in environment {
            hash_field(&mut launch, name);
            hash_field(&mut launch, value);
        }
        let mut hello = [0; HELLO_LEN];
        hello[..8].copy_from_slice(PROTOCOL);
        hello[8..12].copy_from_slice(&owner.identity.pid.to_le_bytes());
        hello[12..20].copy_from_slice(&owner.identity.created.to_le_bytes());
        hello[20..].copy_from_slice(&launch.finalize());
        Some(Self {
            owner,
            mode,
            access,
            key,
            program,
            hello,
            image,
        })
    }

    pub fn pipe_name(&self) -> String {
        format!(r"\\.\pipe\{}", self.key)
    }

    pub fn server(&self, pipe: &impl AsRawHandle) -> Option<Owner> {
        let mut pid = 0;
        let ok = unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) };
        // A desktop host can be activated independently of the launcher.
        // The normal MCP handshake still requires containment and exact hello.
        self.peer(ok, pid)
    }

    pub fn client(&self, pipe: &impl AsRawHandle) -> Option<Owner> {
        let mut pid = 0;
        let ok = unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) };
        let peer = self.peer(ok, pid)?;
        match self.mode {
            Mode::Desktop => {
                if peer.desktop_ancestor()?.identity != self.owner.identity {
                    return None;
                }
            }
            #[cfg(feature = "e2e-test")]
            Mode::Fixture => {}
        }
        Some(peer)
    }

    fn peer(&self, ok: i32, pid: u32) -> Option<Owner> {
        let peer = verified_peer(ok, pid, &self.image, &self.access)?;
        (peer.session == self.owner.session
            && peer.identity.created >= self.owner.identity.created
            && self.owner.alive())
            .then_some(peer)
    }
}

pub(super) fn activation_client(pipe: &impl AsRawHandle, access: &Access) -> Option<Owner> {
    let mut pid = 0;
    // SAFETY: the pipe and PID output remain valid for the call.
    let ok = unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) };
    verified_peer(ok, pid, &std::env::current_exe().ok()?, access)
}

fn verified_peer(ok: i32, pid: u32, image: &Path, access: &Access) -> Option<Owner> {
    if ok == 0 || pid == std::process::id() {
        return None;
    }
    let peer = Owner::open(pid)?;
    (peer.image()? == image && Access::read(&peer)? == *access && peer.alive()).then_some(peer)
}

fn hash_field(hash: &mut Sha256, field: &OsStr) {
    // NUL cannot occur in Windows process paths or environment fields.
    for unit in field.encode_wide().chain([0]) {
        hash.update(unit.to_le_bytes());
    }
}
