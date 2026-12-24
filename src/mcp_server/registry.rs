//! In-process workspace routing. The registry lock protects only admission and removal.

use super::identity::{LaunchIdentity, root_key};
use super::{
    LOADING_RETRY_TIMEOUT, RELOAD_WORKSPACE, ServerError, WorkspaceSessionConfig, cargo_settings,
    normalize_workspace_root,
};
use crate::lsp_client::workspace::CargoSettings;
use crate::lsp_client::{
    SessionError, WorkspaceLoadingState, WorkspaceSession, WorkspaceSessionError,
    WorkspaceSessionPhase,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task;

/// Sessions belong to one trusted server instance. No process-global state is shared.
#[derive(Default)]
pub struct ServerState {
    registry: Mutex<Registry>,
}

#[derive(Default)]
struct Registry {
    config: Option<Arc<WorkspaceSessionConfig>>,
    roots: HashMap<PathBuf, Arc<AsyncMutex<Entry>>>,
    last_root: Option<PathBuf>,
}

// A root has one current launch identity and feature/profile selection per config
// generation. Serialize changes here so an explicit reload can retain open documents.
#[derive(Default)]
struct Entry {
    live: Option<LiveSession>,
    startup_error: Option<ServerError>,
}

struct LiveSession {
    launch: LaunchIdentity,
    settings: CargoSettings,
    session: WorkspaceSession,
}

struct Reservation {
    root: PathBuf,
    config: Arc<WorkspaceSessionConfig>,
    entry: Arc<AsyncMutex<Entry>>,
}

impl std::fmt::Debug for ServerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerState")
            .field("active_workspace_root", &self.active_workspace_root())
            .finish()
    }
}

impl ServerState {
    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().expect("registry poisoned")
    }

    /// Changing the launch configuration retires the previous generation, including
    /// any startups still in flight. Identical settings preserve the registry.
    pub fn set_workspace_session_config(&self, config: WorkspaceSessionConfig) {
        let retired = {
            let mut registry = self.registry();
            if registry.config.as_deref() == Some(&config) {
                return;
            }
            registry.config = Some(Arc::new(config));
            registry.last_root = None;
            std::mem::take(&mut registry.roots)
        };
        // Dropping a transport can wait for its child and reader threads.
        drop(retired);
    }

    /// Returns the configured session config, if any.
    pub fn workspace_session_config(&self) -> Option<WorkspaceSessionConfig> {
        self.registry().config.as_deref().cloned()
    }

    /// Returns the most recently routed root. Other roots can still be live.
    pub fn active_workspace_root(&self) -> Option<PathBuf> {
        self.registry().last_root.clone()
    }

    fn config(&self) -> Result<Arc<WorkspaceSessionConfig>, ServerError> {
        self.registry()
            .config
            .clone()
            .ok_or_else(|| ServerError::internal("workspace session config is not set"))
    }

    fn reserve(
        &self,
        path: &Path,
        config: Arc<WorkspaceSessionConfig>,
    ) -> Result<Reservation, ServerError> {
        let root = root_key(&normalize_workspace_root(path)?);
        let mut registry = self.registry();
        if !registry
            .config
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &config))
        {
            return Err(ServerError::not_ready("workspace configuration changed"));
        }
        let entry = registry.roots.entry(root.clone()).or_default().clone();
        Ok(Reservation {
            root,
            config,
            entry,
        })
    }

    /// Synchronous entry point for blocking callers, including the mock launcher.
    pub fn with_workspace_session<T, F>(
        &self,
        root: impl AsRef<Path>,
        operation: &'static str,
        f: F,
    ) -> Result<T, ServerError>
    where
        F: FnOnce(&mut WorkspaceSession) -> Result<T, WorkspaceSessionError>,
    {
        let reservation = self.reserve(root.as_ref(), self.config()?)?;
        let mut entry = reservation.entry.blocking_lock();
        self.route(&reservation, &mut entry, operation, || false, f)
            .map_err(|error| error.with_operation(operation))
    }

    pub(super) async fn run_async<T, F>(
        self: &Arc<Self>,
        root: PathBuf,
        operation: &'static str,
        f: F,
    ) -> Result<T, ServerError>
    where
        T: Send + 'static,
        F: FnOnce(&mut WorkspaceSession) -> Result<T, WorkspaceSessionError> + Send + 'static,
    {
        let state = self.clone();
        let config = self.config()?;
        let failed =
            || ServerError::internal("workspace operation task failed").with_operation(operation);
        let reservation = task::spawn_blocking(move || state.reserve(&root, config))
            .await
            .map_err(|_| failed())??;

        // Queued callers consume no blocking workers. Dropping this future removes
        // a waiter, but an admitted launch belongs to the registry until it finishes.
        let mut entry = reservation.entry.clone().lock_owned().await;
        let state = self.clone();
        let (reply, result) = oneshot::channel();
        task::spawn_blocking(move || {
            let outcome = state.route(&reservation, &mut entry, operation, || reply.is_closed(), f);
            let _ = reply.send(outcome);
        });
        result
            .await
            .map_err(|_| failed())?
            .map_err(|error| error.with_operation(operation))
    }

    fn prepare(
        &self,
        reservation: &Reservation,
        entry: &mut Entry,
        reload: bool,
    ) -> Result<Option<CargoSettings>, ServerError> {
        if let Some(error) = &entry.startup_error {
            return Err(error.clone());
        }
        self.registry().check(reservation)?;

        // Read after admission to this root, never from a snapshot taken before
        // waiting for an earlier request or reload. Invalid input preserves live state.
        let root = &reservation.root;
        let settings = cargo_settings::read(root)?;
        let launch = LaunchIdentity::read(root, &reservation.config)?;
        if let Some(live) = &mut entry.live
            && live.healthy()
            && live.launch == launch
        {
            let changed = !live.settings.equivalent(&settings);
            if !changed || reload || live.session.open_documents()?.next().is_some() {
                ensure_ready(&mut live.session)?;
                return Ok(changed.then_some(settings));
            }
        }

        self.registry().check(reservation)?;
        match LiveSession::start(reservation, launch, settings) {
            Ok(live) => {
                entry.live = Some(live);
                Ok(None)
            }
            Err(error) => {
                // Detach only this attempt. Already queued callers observe the
                // same failure, while a subsequent reservation can start afresh.
                entry.startup_error = Some(error.clone());
                self.registry().remove(reservation);
                Err(error)
            }
        }
    }

    fn route<T>(
        &self,
        reservation: &Reservation,
        entry: &mut Entry,
        operation: &'static str,
        cancelled: impl Fn() -> bool,
        f: impl FnOnce(&mut WorkspaceSession) -> Result<T, WorkspaceSessionError>,
    ) -> Result<T, ServerError> {
        let reload = operation == RELOAD_WORKSPACE;
        let update = self.prepare(reservation, entry, reload)?;
        {
            let mut registry = self.registry();
            registry.check(reservation)?;
            if cancelled() {
                return Err(ServerError::cancelled("workspace operation cancelled"));
            }
            registry.last_root = Some(reservation.root.clone());
        }

        // Take ownership for the callback. A panic or failed configuration transition
        // cannot publish a half-updated session to the next caller.
        let mut live = entry.live.take().expect("session ready");
        let changing_on_reload = reload && update.is_some();
        if let Some(settings) = update {
            live.session.update_cargo_settings(settings.clone())?;
            live.settings = settings;
            // A read may win the race with an explicit reload. Keep this client's
            // buffers and finish the configuration transition before serving it.
            if !reload {
                live.session.reload_workspace()?;
                live.session
                    .wait_until_loaded(reservation.config.workspace_loading_timeout);
                ensure_ready(&mut live.session)?;
                self.registry().check(reservation)?;
                if cancelled() {
                    entry.live = Some(live);
                    return Err(ServerError::cancelled("workspace operation cancelled"));
                }
            }
        }
        let result = f(&mut live.session);
        let broken = match &result {
            Err(WorkspaceSessionError::Session(SessionError::Disconnected)) => true,
            Err(WorkspaceSessionError::Session(SessionError::Io(error))) => matches!(
                error.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::NotConnected
            ),
            _ => false,
        };
        if live.healthy() && !broken && (!changing_on_reload || result.is_ok()) {
            entry.live = Some(live);
        }
        result.map_err(ServerError::from)
    }
}

impl Registry {
    fn remove(&mut self, reservation: &Reservation) {
        if self.check(reservation).is_ok() {
            self.roots.remove(&reservation.root);
            if self.last_root.as_ref() == Some(&reservation.root) {
                self.last_root = None;
            }
        }
    }

    fn check(&self, reservation: &Reservation) -> Result<(), ServerError> {
        if self
            .roots
            .get(&reservation.root)
            .is_some_and(|current| Arc::ptr_eq(current, &reservation.entry))
        {
            Ok(())
        } else {
            Err(ServerError::not_ready("workspace configuration changed"))
        }
    }
}

impl LiveSession {
    fn healthy(&self) -> bool {
        self.session.phase() == WorkspaceSessionPhase::Ready && !self.session.is_disconnected()
    }

    fn start(
        reservation: &Reservation,
        launch: LaunchIdentity,
        settings: CargoSettings,
    ) -> Result<Self, ServerError> {
        let Reservation { root, config, .. } = reservation;
        let mut session = config.spawn_initialized(&launch.program, root, settings.clone())?;
        ensure_ready(&mut session)?;
        // A slow initialization can span a toolchain switch or a settings edit.
        if !settings.equivalent(&cargo_settings::read(root)?)
            || launch != LaunchIdentity::read(root, config)?
        {
            return Err(ServerError::not_ready(
                "analysis inputs changed during startup",
            ));
        }
        Ok(Self {
            launch,
            settings,
            session,
        })
    }
}

fn ensure_ready(session: &mut WorkspaceSession) -> Result<(), ServerError> {
    if *session.loading_state() != WorkspaceLoadingState::Ready {
        session.wait_until_loaded(LOADING_RETRY_TIMEOUT);
    }
    if session.is_disconnected() {
        return Err(SessionError::Disconnected.into());
    }
    match session.loading_state() {
        WorkspaceLoadingState::Ready => Ok(()),
        WorkspaceLoadingState::InProgress { message } => {
            let detail = message
                .as_deref()
                .unwrap_or("workspace is still being indexed");
            Err(ServerError::not_ready(format!(
                "rust-analyzer is not ready: {detail}"
            )))
        }
        WorkspaceLoadingState::NotStarted => Err(ServerError::not_ready(
            "rust-analyzer has not started loading the workspace yet",
        )),
    }
}
