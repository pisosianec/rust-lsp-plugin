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
    private: bool,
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
        let result = f(&live.session).map_err(|error| {
            let lost = transport_lost(&error);
            let error = ServerError::from(error);
            if lost {
                live.read_failure.get_or_init(|| error.clone());
            }
            error
        });
        let failed = !live.healthy();
        if failed {
            live.read_failure
                .get_or_init(|| SessionError::Disconnected.into());
        }
        self.entry.touch();
        let queue = if self.private {
            &self.reservation.view
        } else {
            &self.reservation.saved
        };
        drop(self.entry);
        // Release a failed process as soon as its last reader exits. A queued
        // writer can take over recovery. Never retire a replacement session.
        if failed
            && let Ok(mut entry) = queue.try_write()
            && let Some(error) = entry
                .live
                .as_ref()
                .and_then(|s| s.read_failure.get())
                .cloned()
        {
            entry.failed(&self.reservation, error);
        }
        result
    }
}

impl ServerState {
    async fn run_read<T, F>(
        self: &Arc<Self>,
        root: PathBuf,
        config: Arc<WorkspaceSessionConfig>,
        admitted: oneshot::Sender<()>,
        f: F,
    ) -> Result<T, ServerError>
    where
        T: Send + 'static,
        F: FnOnce(&WorkspaceSession) -> Result<T, WorkspaceSessionError> + Send + 'static,
    {
        let reservation = self.reserve_async(root, config).await?;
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
        let private = view.is_none();
        let guard = Arc::new(view);
        let pending = Arc::downgrade(&guard);
        let state = self.clone();
        task::spawn_blocking(move || {
            if admitted.is_closed() {
                return Err(admission_timeout());
            }
            state.registry().check(state.client, &reservation)?;
            match &mut target {
                Admission::Prepare(entry) => {
                    state.prepare(&reservation, entry, private, false, || {})?;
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
                        return Err(live.read_failure.get_or_init(|| error.into()).clone());
                    }
                    if !private {
                        state.count(&reservation.config, |m| m.reuses += 1);
                    }
                }
            }
            let _view = claim_view(pending, admitted)?;
            ReadAccess {
                entry: target.share(),
                private,
                reservation,
            }
            .dispatch(&state, f)
        })
        .await
        .map_err(|_| ServerError::internal("workspace read failed"))?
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
        let config = self.config()?;
        let cancel = CancellationToken::new();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let read = with_admission(
            Some(config.workspace_loading_timeout),
            |admitted| {
                self.run_read(root, config.clone(), admitted, move |session| {
                    crate::lsp_client::session::READ_CANCEL.sync_scope(cancel, || f(session))
                })
            },
            || {
                self.count(&config, |m| m.read_timeouts += 1);
                admission_timeout()
            },
        );
        // A compound query must not turn N separate LSP timeouts into an
        // unbounded hold on a client view. Preserve the launch budget.
        let budget = config
            .workspace_loading_timeout
            .saturating_add(Duration::from_secs(60));
        tokio::time::timeout(budget, read)
            .await
            .map_err(|_| ServerError::timeout("workspace read", budget))?
    }
}
