//! Only explicit reloads sample project descriptors. Ordinary reads rely on
//! the analyzer's existing server-side watcher.

use super::{Entry, LaunchIdentity, LiveSession, Reservation, ServerState, cargo_settings};
use crate::lsp_client::SessionError;
use crate::lsp_client::workspace::CargoSettings;
use crate::mcp_server::ServerError;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read};
use std::path::{Component, Path};
use std::time::Instant;

// The containing live session already identifies the root, private view,
// host generation and launch inputs. Never transfer this across restarts.
pub(super) struct Completion {
    finished: Instant,
    project: u64,
}

impl ServerState {
    pub(super) fn reload(
        &self,
        reservation: &Reservation,
        entry: &mut Entry,
        mut update: Option<CargoSettings>,
    ) -> Result<(), ServerError> {
        let root = &reservation.root;
        let live = entry.live.as_mut().expect("session ready");
        let mut project = project_revision(root);
        if update.is_none()
            && let Some(last) = &live.last_reload
            && reservation.arrived < last.finished
            && project == Some(last.project)
        {
            return Ok(());
        }

        live.last_reload = None;
        // Catch one change even if there is no second caller. Under continuous
        // edits, leave the next explicit request responsible for the latest
        // generation instead of spinning or publishing a stale completion.
        for _ in 0..2 {
            self.registry().check(self.client, reservation)?;
            if let Err(error) = live.reload_once(update.take()) {
                // Never reuse a partially applied configuration. Preserve the
                // private snapshot and share this failure with queued callers.
                return Err(entry.failed(reservation, error));
            }
            let finished = Instant::now();
            let settings = cargo_settings::read(root)?;
            let current = project_revision(root);
            if live.launch != LaunchIdentity::read(root, &reservation.config)? {
                return Err(ServerError::not_ready(
                    "launch inputs changed during reload",
                ));
            }
            {
                let registry = self.registry();
                if registry.stopping() {
                    return Err(ServerError::cancelled("host shutting down"));
                }
                registry.check_config(&reservation.config)?;
            }
            let changed = !live.settings.equivalent(&settings);
            if !changed && current == project {
                live.last_reload = current.map(|project| Completion { finished, project });
                return Ok(());
            }
            update = changed.then_some(settings);
            project = current;
        }
        Err(ServerError::not_ready(
            "project kept changing during reload, call reload_workspace again",
        ))
    }
}

impl LiveSession {
    fn reload_once(&mut self, update: Option<CargoSettings>) -> Result<(), ServerError> {
        if let Some(settings) = update {
            self.session.update_cargo_settings(settings.clone())?;
            self.settings = settings;
        }
        self.session.reload_workspace()?;
        self.wait_for_refresh("workspace reload did not finish")
    }

    pub(super) fn wait_for_refresh(&mut self, incomplete: &'static str) -> Result<(), ServerError> {
        let loaded = self
            .session
            .wait_until_loaded(self.config.workspace_loading_timeout);
        if !self.healthy() {
            return Err(SessionError::Disconnected.into());
        }
        if !loaded {
            return Err(ServerError::not_ready(incomplete));
        }
        Ok(())
    }
}

// Keep only a process-local change detector. No cargo metadata invocation,
// recursive directory walk or stored manifest contents. Uncertain revisions
// still allow explicit reloads but never suppress a concurrent request.
fn project_revision(root: &Path) -> Option<u64> {
    const MAX_BYTES: usize = 8 * 1024 * 1024;
    const MAX_MEMBERS: usize = 1024;

    let mut budget = MAX_BYTES;
    let mut hash = DefaultHasher::new();
    let mut sample = |path: &Path| -> Option<Vec<u8>> {
        path.hash(&mut hash);
        match fs::metadata(path) {
            Ok(meta) if meta.is_file() && meta.len() <= budget as u64 => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                false.hash(&mut hash);
                return Some(Vec::new());
            }
            _ => return None,
        }
        let target = fs::canonicalize(path).ok()?;
        if !target.starts_with(root) {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(target)
            .ok()?
            .take(budget as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        budget = budget.checked_sub(bytes.len())?;
        true.hash(&mut hash);
        bytes.hash(&mut hash);
        Some(bytes)
    };
    sample(&root.join("Cargo.lock"))?;
    sample(&root.join("rust-project.json"))?;
    let manifest = sample(&root.join("Cargo.toml"))?;
    let manifest: serde_json::Value = toml::from_str(std::str::from_utf8(&manifest).ok()?).ok()?;
    if let Some(members) = manifest["workspace"]["members"].as_array() {
        if members.len() > MAX_MEMBERS {
            return None;
        }
        let mut remaining = MAX_MEMBERS;
        for member in members {
            let pattern = member.as_str()?;
            let prefix = pattern.strip_suffix("/*");
            let name = prefix.unwrap_or(pattern);
            if name.contains(['*', '?', '[', ':'])
                || Path::new(name)
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
            {
                return None;
            }
            let directory = root.join(name);
            if prefix.is_some() {
                let directory = fs::canonicalize(directory).ok()?;
                if !directory.starts_with(root) {
                    return None;
                }
                // Support common crates/* members without recursive scans.
                let mut manifests = Vec::new();
                for item in fs::read_dir(directory).ok()? {
                    remaining = remaining.checked_sub(1)?;
                    let item = item.ok()?;
                    if item.file_type().ok()?.is_dir() {
                        manifests.push(item.path().join("Cargo.toml"));
                    }
                }
                manifests.sort_unstable();
                for path in manifests {
                    sample(&path)?;
                }
            } else {
                remaining = remaining.checked_sub(1)?;
                sample(&directory.join("Cargo.toml"))?;
            }
        }
    }
    Some(hash.finish())
}
