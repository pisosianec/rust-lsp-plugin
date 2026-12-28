//! A single-use local COM server can host a daemon when Codex owns the
//! frontend through a per-client job. No client job or owner is modified.

mod com;
mod environment;

use super::access::Access;
use super::client::START_LIMIT;
use super::owner::Owner;
use super::scope::{self, HELLO_LEN, Scope};
use super::{HANDSHAKE_LIMIT, Mode, job};
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, ServerOptions};
use tokio::runtime::Builder;
use tokio::time::timeout;
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

const MAX_NAMES_BYTES: usize = 64 * 1024;

fn pipe_name(pid: u32) -> String {
    format!(r"\\.\pipe\rust-lsp-activation-v1-{pid}")
}

pub(super) async fn start(scope: &Scope) -> Option<(OwnedHandle, NamedPipeClient)> {
    if !matches!(scope.mode, Mode::Desktop) {
        return None;
    }
    // COM activation can block beyond the frontend's deadline. Only the
    // asynchronous side can connect to the host and complete activation.
    let allowed = scope.access.can_activate;
    let pid = match tokio::task::spawn_blocking(move || com::request(allowed)).await {
        Ok(Ok(pid)) => pid,
        Ok(Err(error)) => {
            eprintln!("Rust MCP desktop activation failed at COM startup. {error}.");
            return None;
        }
        Err(_) => {
            eprintln!("Rust MCP desktop activation worker failed.");
            return None;
        }
    };
    let mut pipe = match ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(pipe_name(pid))
    {
        Ok(pipe) => pipe,
        Err(error) => {
            eprintln!(
                "Rust MCP activation pipe open failed (Win32 {}).",
                error.raw_os_error().unwrap_or_default()
            );
            return None;
        }
    };
    let Some(server) = scope
        .server(&pipe)
        .filter(|server| server.identity.pid == pid)
    else {
        eprintln!("Rust MCP activation pipe peer verification failed.");
        return None;
    };
    let names = serde_json::to_vec(&environment::names()?).ok()?;
    if names.len() > MAX_NAMES_BYTES {
        return None;
    }
    pipe.write_all(&scope.hello).await.ok()?;
    pipe.write_u32_le(names.len() as u32).await.ok()?;
    pipe.write_all(&names).await.ok()?;
    pipe.flush().await.ok()?;
    Some((server.handle, pipe))
}

pub(super) fn receive(config: &Path) -> Option<Owner> {
    let runtime = Builder::new_current_thread().enable_all().build().ok()?;
    let (owner, peer, hello, names) = runtime.block_on(async {
        let current = Owner::open(std::process::id())?;
        let access = Access::read(&current)?;
        if !access.can_activate {
            return None;
        }
        let mut security = access.security()?;
        // SAFETY: the protected descriptor lives through pipe creation.
        let mut pipe = unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .max_instances(1)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    pipe_name(current.identity.pid),
                    (&raw mut security.0).cast(),
                )
                .ok()?
        };
        // Publish only after the one local rendezvous is listening. Revoke
        // on the same thread even on cancellation or a malformed message.
        let _registration = com::Registration::publish()?;
        timeout(START_LIMIT, pipe.connect()).await.ok()?.ok()?;
        let peer = scope::activation_client(&pipe, &access)?;
        let owner = peer.desktop_ancestor()?;
        if current.identity.created < owner.identity.created
            || !access.same_login(&Access::read(&owner)?)
            || job::parent_job(owner.identity.pid)? != job::ParentJob::Compatible
        {
            return None;
        }
        let (hello, names) = timeout(HANDSHAKE_LIMIT, read_launch(&mut pipe))
            .await
            .ok()??;
        Some((owner, peer, hello, names))
    })?;
    drop(runtime);

    // The supplied PID or environment names confer no authority. Recompute
    // the normal hello locally before changing this new process's environment.
    let environment = environment::load(config, names)?;
    let program = environment::program(&environment)?;
    let scope = Scope::with_environment(Arc::new(owner), Mode::Desktop, program, &environment)?;
    if scope.hello != hello || !peer.alive() || !scope.owner.alive() {
        return None;
    }
    environment::apply(environment)?;
    Arc::try_unwrap(scope.owner).ok()
}

async fn read_launch(
    pipe: &mut (impl AsyncRead + Unpin),
) -> Option<([u8; HELLO_LEN], Vec<String>)> {
    let mut hello = [0; HELLO_LEN];
    pipe.read_exact(&mut hello).await.ok()?;
    let len = pipe.read_u32_le().await.ok()? as usize;
    if len > MAX_NAMES_BYTES {
        return None;
    }
    let mut data = vec![0; len];
    pipe.read_exact(&mut data).await.ok()?;
    Some((hello, serde_json::from_slice(&data).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(len: usize, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![7; HELLO_LEN];
        bytes.extend((len as u32).to_le_bytes());
        bytes.extend(payload);
        bytes
    }

    #[tokio::test]
    async fn activation_requires_a_bounded_complete_list_of_names() {
        let names = br#"["Path","TEMP"]"#;
        let valid = frame(names.len(), names);
        let (hello, keys) = read_launch(&mut valid.as_slice()).await.unwrap();
        assert_eq!(hello, [7; HELLO_LEN]);
        assert_eq!(keys, ["Path", "TEMP"]);
        for bytes in [
            vec![7; HELLO_LEN - 1],
            frame(MAX_NAMES_BYTES + 1, b""),
            frame(names.len() + 1, names),
            frame(2, b"{}"),
        ] {
            assert!(read_launch(&mut bytes.as_slice()).await.is_none());
        }
    }
}
