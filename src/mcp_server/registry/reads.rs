//! Share only immutable LSP operations. A client view stays locked for the
//! entire read, including the time spent waiting for the saved workspace.

use super::*;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard};

type Reader = OwnedRwLockReadGuard<Entry>;

enum Admission {
    Prepare(OwnedRwLockWriteGuard<Entry>),
    Join(Reader),
}

impl Admission {
    async fn acquire(queue: &Arc<RwLock<Entry>>, client_view: bool) -> Self {
        // The first arrival handles startup or recovery. Readers behind it
        // join as soon as it downgrades, before its LSP response arrives.
        if let Ok(writer) = queue.clone().try_write_owned() {
            return Self::Prepare(writer);
        }
        let reader = queue.clone().read_owned().await;
        if (client_view && !reader.has_documents())
            || reader.live.as_ref().is_some_and(LiveSession::healthy)
        {
            return Self::Join(reader);
        }
        drop(reader);
        Self::Prepare(queue.clone().write_owned().await)
    }

    fn entry(&self) -> &Entry {
        match self {
            Self::Prepare(entry) => entry,
            Self::Join(entry) => entry,
        }
    }

    fn share(self) -> Reader {
        match self {
            Self::Prepare(writer) => writer.downgrade(),
            Self::Join(reader) => reader,
        }
    }
}

impl Entry {
    pub(super) fn touch(&self) {
        *self.last_used.lock().expect("usage poisoned") = Some(Instant::now());
    }
}

struct ReadAccess {
    entry: Reader,
    view: Option<Reader>,
    reservation: Reservation,
}

impl ReadAccess {
    fn dispatch<T>(
        self,
        state: &ServerState,
        f: impl FnOnce(&WorkspaceSession) -> Result<T, WorkspaceSessionError>,
    ) -> Result<T, ServerError> {
        let live = self.entry.live.as_ref().expect("prepared read");
        {
            let mut registry = state.registry();
            let client = registry.check(state.client, &self.reservation)?;
            client.last_root = Some(self.reservation.root.clone());
        }
        let result = f(&live.session);
        let failed = result.as_ref().is_err_and(transport_lost) || !live.healthy();
        if failed {
            live.read_failed.store(true, Ordering::Release);
        }
        self.entry.touch();
        let queue = if self.view.is_some() {
            &self.reservation.saved
        } else {
            &self.reservation.view
        };
        drop(self.entry);
        // Release a failed process as soon as its last reader exits. A queued
        // writer can take over recovery. Never retire a replacement session.
        if failed
            && let Ok(mut entry) = queue.try_write()
            && entry
                .live
                .as_ref()
                .is_some_and(|s| s.read_failed.load(Ordering::Acquire))
        {
            entry.failed(&self.reservation, SessionError::Disconnected.into());
        }
        result.map_err(ServerError::from)
    }
}

impl ServerState {
    async fn admit_read(
        self: &Arc<Self>,
        reservation: Reservation,
    ) -> Result<ReadAccess, ServerError> {
        let view = Admission::acquire(&reservation.view, true).await;
        let (mut target, view) = if view.entry().has_documents() {
            (view, None)
        } else {
            let view = view.share();
            (
                Admission::acquire(&reservation.saved, false).await,
                Some(view),
            )
        };
        let state = self.clone();
        task::spawn_blocking(move || {
            state.registry().check(state.client, &reservation)?;
            match &mut target {
                Admission::Prepare(entry) => {
                    state.prepare(&reservation, entry, view.is_none(), false, || {})?;
                    entry.touch();
                }
                Admission::Join(entry) => {
                    let live = entry.live.as_ref().expect("reader has a session");
                    let settings = cargo_settings::read(&reservation.root)?;
                    if !live.settings.equivalent(&settings) {
                        return Err(ServerError::not_ready(
                            "workspace Cargo settings changed, call reload_workspace",
                        ));
                    }
                    if !Arc::ptr_eq(&live.config, &reservation.config)
                        || live.launch
                            != LaunchIdentity::read(&reservation.root, &reservation.config)?
                    {
                        return Err(ServerError::not_ready(
                            "analysis inputs changed during a read",
                        ));
                    }
                    if let Err(error) = live.session.drain_background_events() {
                        live.read_failed.store(true, Ordering::Release);
                        return Err(error.into());
                    }
                    if view.is_some() {
                        state.count(&reservation.config, |m| m.reuses += 1);
                    }
                }
            }
            Ok(ReadAccess {
                entry: target.share(),
                view,
                reservation,
            })
        })
        .await
        .map_err(|_| ServerError::internal("workspace read preparation failed"))?
    }

    pub(in crate::mcp_server) async fn read<T, F>(
        self: &Arc<Self>,
        root: PathBuf,
        f: F,
    ) -> Result<T, ServerError>
    where
        T: Send + 'static,
        F: FnOnce(&WorkspaceSession) -> Result<T, WorkspaceSessionError> + Send + 'static,
    {
        let reservation = self.reserve_async(root).await?;
        let config = reservation.config.clone();
        let access = tokio::time::timeout(
            config.workspace_loading_timeout,
            self.admit_read(reservation),
        )
        .await
        .map_err(|_| {
            self.count(&config, |m| m.read_timeouts += 1);
            admission_timeout()
        })??;
        let (reply, result) = oneshot::channel();
        let state = self.clone();
        task::spawn_blocking(move || {
            if !reply.is_closed() {
                let _ = reply.send(access.dispatch(&state, f));
            }
        });
        result
            .await
            .map_err(|_| ServerError::internal("workspace read failed"))?
    }
}
