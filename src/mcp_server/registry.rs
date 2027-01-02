//! One saved analyzer per root and a separate document view per connection and root.

#[cfg(windows)]
mod memory;
pub(super) mod pressure;
mod reads;
mod reload;

use super::identity::{LaunchIdentity, root_key};
use super::{
    AnalyzerMetrics, CloseDocumentSummary, LOADING_RETRY_TIMEOUT, ServerError, ToolId, WarmupState,
    WorkspaceSessionConfig, cargo_settings, normalize_workspace_root,
};
use crate::lsp_client::session::HostShutdown;
use crate::lsp_client::workspace::{CargoSettings, absolutize_path};
use crate::lsp_client::{
    SessionError, TrackedDocument, WorkspaceLoadingState, WorkspaceSession, WorkspaceSessionError,
    WorkspaceSessionPhase,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, oneshot};
use tokio::task;
use tokio_util::sync::CancellationToken;

/// A handle for one connection. Cloning the Arc keeps the same client identity.
pub struct ServerState {
    registry: Arc<Mutex<Registry>>,
    client: ClientId,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ClientId(u64);

#[derive(Default)]
struct Registry {
    metrics: AnalyzerMetrics,
    pressure_at: Option<Instant>,
    pressure_pending: bool,
    shutdown: Option<HostShutdown>,
    config: Option<Arc<WorkspaceSessionConfig>>,
    roots: HashMap<PathBuf, Arc<RwLock<Entry>>>,
    next_client: u64,
    clients: HashMap<ClientId, Client>,
}

#[derive(Default)]
struct Client {
    last_root: Option<PathBuf>,
    views: HashMap<PathBuf, View>,
}

// A cancelled first open can hand off its startup to queued opens. With no
// waiters, only tracked documents or a failure record need a persistent queue.
#[derive(Default)]
struct View {
    queue: Weak<RwLock<Entry>>,
    pinned: Option<Arc<RwLock<Entry>>>,
}

impl View {
    fn reserve(&mut self) -> Arc<RwLock<Entry>> {
        self.queue.upgrade().unwrap_or_else(|| {
            let entry = Arc::default();
            self.queue = Arc::downgrade(&entry);
            entry
        })
    }
}

#[derive(Default)]
struct Entry {
    live: Option<LiveSession>,
    last_used: Mutex<Option<Instant>>,
    failure: Option<Failure>,
    // Populated only while recovering a private analyzer.
    pending: HashMap<PathBuf, TrackedDocument>,
}

const MAX_RESTART_DELAY: Duration = Duration::from_secs(30);
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
const SAVED_LOAD_INTERVALS: u32 = 3;
const MAX_BACKGROUND_WARMUPS: usize = 2;
static WARMUP_SLOTS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_BACKGROUND_WARMUPS);

fn admission_timeout() -> ServerError {
    ServerError::not_ready("workspace is busy or still loading")
}

pub(super) fn low_memory() -> ServerError {
    ServerError::cancelled("low memory").retriable(false)
}

// One budget covers root resolution, both queues, launch and worker scheduling.
// Once the worker claims admission the LSP operation owns its own timeout.
async fn with_admission<T, F: Future<Output = Result<T, ServerError>>>(
    limit: Option<Duration>,
    run: impl FnOnce(oneshot::Sender<()>) -> F,
    timed_out: impl FnOnce() -> ServerError,
) -> Result<T, ServerError> {
    let (admitted, mut admission) = oneshot::channel();
    let operation = run(admitted);
    let Some(limit) = limit else {
        return operation.await;
    };
    tokio::pin!(operation);
    tokio::select! {
        result = &mut operation => result,
        wait = tokio::time::timeout(limit, &mut admission) => {
            if wait.is_err() {
                admission.close();
                if admission.try_recv().is_err() {
                    return Err(timed_out());
                }
            }
            operation.await
        }
    }
}

// The caller holds the view during saved startup. A worker may keep it
// past cancellation only after committing to dispatch the actual operation.
fn claim_view<G>(view: Weak<G>, admitted: oneshot::Sender<()>) -> Result<Arc<G>, ServerError> {
    let cancelled = || ServerError::cancelled("workspace operation cancelled");
    let guard = view.upgrade().ok_or_else(cancelled)?;
    admitted.send(()).map_err(|_| cancelled())?;
    Ok(guard)
}

struct Failure {
    config: Arc<WorkspaceSessionConfig>,
    at: Instant,
    delay: Duration,
    error: ServerError,
}

const PRESSURE_IDLE: Duration = Duration::from_secs(60);

fn expired(last: Instant, now: Instant, limit: Duration, pressure: Option<Instant>) -> bool {
    // Compare real use times instead of repeatedly ageing the same interval.
    let limit = if pressure.is_some_and(|at| last <= at) {
        limit.min(PRESSURE_IDLE)
    } else {
        limit
    };
    now.saturating_duration_since(last) >= limit
}

#[test]
fn pressure_caps_each_idle_interval_without_extending_short_limits() {
    let last = Instant::now();
    let after = |seconds| last + Duration::from_secs(seconds);
    let limit = Duration::from_secs(1500);
    assert!(!expired(last, after(59), limit, Some(after(40))));
    assert!(expired(last, after(60), limit, Some(after(59))));
    assert!(expired(last, after(75), limit, Some(after(75))));
    assert!(!expired(after(1), after(100), limit, Some(last)));
    assert!(expired(after(1), after(1501), limit, Some(last)));
    assert!(expired(last, after(5), Duration::from_secs(5), Some(last)));
    assert!(!expired(last, after(60), limit, None));
}

impl Entry {
    fn failed(&mut self, reservation: &Reservation, error: ServerError) -> ServerError {
        self.retire();
        if reservation
            .shutdown
            .as_ref()
            .is_some_and(|host| host.low_memory.is_cancelled())
        {
            // Deliberate eviction is not a failed launch. The next request
            // can restore the private documents without restart backoff.
            self.failure = None;
            return low_memory();
        }
        self.record_failure(&reservation.config, error.clone());
        error
    }

    fn record_failure(&mut self, config: &Arc<WorkspaceSessionConfig>, error: ServerError) {
        let at = Instant::now();
        let delay = self
            .failure
            .as_ref()
            .filter(|last| {
                Arc::ptr_eq(&last.config, config) && at.duration_since(last.at) < FAILURE_WINDOW
            })
            .map_or(Duration::from_secs(1), |last| {
                (last.delay * 2).min(MAX_RESTART_DELAY)
            });
        self.failure = Some(Failure {
            config: config.clone(),
            at,
            delay,
            error,
        });
    }

    fn check_restart(&self, reservation: &Reservation) -> Result<(), ServerError> {
        if let Some(last) = &self.failure
            && Arc::ptr_eq(&last.config, &reservation.config)
        {
            // All callers queued on a failed attempt see its original error.
            if reservation.arrived <= last.at {
                return Err(last.error.clone());
            }
            if reservation.arrived < last.at + last.delay {
                return Err(
                    ServerError::not_ready("rust-analyzer restart delayed").with_details(
                        serde_json::json!({
                            "retry_after_ms": (last.at + last.delay)
                                .saturating_duration_since(Instant::now()).as_millis()
                        }),
                    ),
                );
            }
        }
        Ok(())
    }

    fn idle(&self, now: Instant, limit: Duration, pressure_at: Option<Instant>) -> bool {
        if self.live.is_none() {
            return self.pending.is_empty()
                && self.failure.as_ref().is_none_or(|failure| {
                    now.saturating_duration_since(failure.at) >= FAILURE_WINDOW
                });
        }
        let last = *self.last_used.lock().expect("usage poisoned");
        // Ordinary expiry never interrupts a private editing session.
        if self.has_documents() && !pressure_at.is_some_and(|at| last.is_some_and(|t| t <= at)) {
            return false;
        }
        last.is_none_or(|last| expired(last, now, limit, pressure_at))
    }

    fn session(&mut self) -> &mut WorkspaceSession {
        &mut self.live.as_mut().expect("session ready").session
    }

    fn has_documents(&self) -> bool {
        !self.pending.is_empty()
            || self
                .live
                .as_ref()
                .is_some_and(|live| live.session.has_documents())
    }

    fn has_document(&self, path: &Path) -> Result<bool, WorkspaceSessionError> {
        if let Some(live) = &self.live {
            return Ok(live.session.document(path)?.is_some());
        }
        Ok(!self.pending.is_empty()
            && self
                .pending
                .contains_key(&absolutize_path(path.to_owned())?))
    }

    fn detach(&mut self) -> Option<LiveSession> {
        let mut live = self.live.take()?;
        self.pending = live.session.take_documents();
        Some(live)
    }

    fn retire(&mut self) {
        drop(self.detach());
    }

    fn dispatch<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, WorkspaceSessionError>,
    ) -> Result<T, WorkspaceSessionError> {
        // A panicking callback must not leave a partially updated analyzer in
        // the registry. Retain acknowledged documents for a fresh transport.
        struct Dispatch<'a>(&'a mut Entry);
        impl Drop for Dispatch<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    self.0.retire();
                }
            }
        }
        let guard = Dispatch(self);
        f(guard.0)
    }

    // Closing a buffer must also work during recovery or while Cargo settings
    // are invalid. Never launch or reload an analyzer just to discard text.
    fn close(&mut self, path: PathBuf) -> Result<CloseDocumentSummary, WorkspaceSessionError> {
        let path = absolutize_path(path)?;
        if let Some(live) = &mut self.live {
            match live.session.close_document(&path) {
                Ok(document) => {
                    return Ok(CloseDocumentSummary {
                        document_path: document.path,
                        already_closed: false,
                    });
                }
                Err(WorkspaceSessionError::DocumentNotOpen { .. }) => {}
                Err(error) if transport_lost(&error) => self.retire(),
                Err(error) => return Err(error),
            }
        }
        Ok(CloseDocumentSummary {
            already_closed: self.pending.remove(&path).is_none(),
            document_path: path,
        })
    }
}

fn transport_lost(error: &WorkspaceSessionError) -> bool {
    matches!(
        error,
        WorkspaceSessionError::Session(
            SessionError::Disconnected | SessionError::Io(_) | SessionError::RequestTimeout { .. }
        )
    )
}

struct LiveSession {
    config: Arc<WorkspaceSessionConfig>,
    launch: LaunchIdentity,
    settings: CargoSettings,
    session: WorkspaceSession,
    last_reload: Option<reload::Completion>,
    read_failure: OnceLock<ServerError>,
}

pub(super) enum Operation {
    Workspace(&'static str),
    Reload,
    RebuildProcMacros,
    Open,
    Close,
    Document(ToolId, PathBuf),
}

impl Operation {
    fn name(&self) -> &'static str {
        match self {
            Self::Reload => ToolId::ReloadWorkspace.name(),
            Self::RebuildProcMacros => ToolId::RebuildProcMacros.name(),
            Self::Open => ToolId::OpenDocument.name(),
            Self::Close => ToolId::CloseDocument.name(),
            Self::Workspace(name) => name,
            Self::Document(tool, _) => tool.name(),
        }
    }

    // Decide after acquiring this client's queue, so a preceding open or close
    // takes effect even for queries targeting a different file.
    fn uses_saved(&self, view: &Entry) -> bool {
        matches!(
            self,
            Self::Workspace(_) | Self::Reload | Self::RebuildProcMacros
        ) && !view.has_documents()
    }
}

struct Reservation {
    arrived: Instant,
    root: PathBuf,
    config: Arc<WorkspaceSessionConfig>,
    shutdown: Option<HostShutdown>,
    view: Arc<RwLock<Entry>>,
    saved: Arc<RwLock<Entry>>,
}

impl std::fmt::Debug for ServerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerState")
            .field("active_workspace_root", &self.active_workspace_root())
            .finish()
    }
}

impl Default for ServerState {
    fn default() -> Self {
        Self::attach(Arc::default())
    }
}

impl Drop for ServerState {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl ServerState {
    pub(super) fn with_shutdown(shutdown: HostShutdown) -> Self {
        Self::attach(Arc::new(Mutex::new(Registry {
            shutdown: Some(shutdown),
            ..Registry::default()
        })))
    }

    pub(super) fn shutdown(&self) -> Option<CancellationToken> {
        self.registry()
            .shutdown
            .as_ref()
            .map(|host| host.token().clone())
    }

    pub(super) fn memory_token(&self) -> CancellationToken {
        self.registry()
            .shutdown
            .as_ref()
            .map(|host| host.low_memory.clone())
            .unwrap_or_default()
    }

    fn attach(registry: Arc<Mutex<Registry>>) -> Self {
        let client = {
            let mut state = registry.lock().expect("registry poisoned");
            let id = ClientId(state.next_client);
            state.next_client = state
                .next_client
                .checked_add(1)
                .expect("client ID exhausted");
            if !state.stopping() {
                state.clients.insert(id, Client::default());
            }
            id
        };
        Self { registry, client }
    }

    pub(super) fn new_client(&self) -> Self {
        Self::attach(self.registry.clone())
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().expect("registry poisoned")
    }

    /// Stop admission and release private analyzers. Already dispatched work
    /// owns its queue until completion and cannot reattach a retired view.
    pub fn disconnect(&self) {
        let (retired, supervised) = {
            let mut registry = self.registry();
            (
                registry.clients.remove(&self.client),
                registry.shutdown.is_some(),
            )
        };
        // Detach synchronously, but never join a private analyzer's reader
        // threads on the daemon's shared pipe driver.
        if supervised
            && let Some(client) = retired
            && client.views.values().any(|view| view.pinned.is_some())
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || drop(client));
        }
    }

    /// Sweep a supervised registry on a blocking worker. The map lock prevents
    /// new reservations. Exclusive Arc access excludes waiters, startup and
    /// dispatched work, even after cancellation of the originating future.
    pub fn evict_idle(&self, limit: Duration) {
        self.sweep(limit, None);
    }

    /// Shorten only the current idle interval. A successful subsequent use
    /// starts a normal interval, even if a previous sweep had to skip a reader.
    pub(super) fn sweep(&self, limit: Duration, pressure: Option<Instant>) -> u64 {
        let mut retired = Vec::new();
        let mut evictions = 0;
        {
            let mut registry = self.registry();
            if registry.stopping() {
                return 0;
            }
            let now = Instant::now();
            registry.pressure_at = registry.pressure_at.max(pressure);
            let pressure_at = registry.pressure_at;
            let mut busy = false;
            let mut keep = |queue: &Arc<RwLock<Entry>>| {
                // Only reserve() can upgrade a weak queue, under this same
                // registry lock. Never wait for an entry while holding it.
                if Arc::strong_count(queue) != 1 {
                    busy = true;
                    return true;
                }
                let Ok(mut entry) = queue.try_write() else {
                    busy = true;
                    return true;
                };
                if entry.live.as_ref().is_some_and(|live| !live.healthy())
                    && let Some(dead) = entry.detach()
                {
                    let error = dead
                        .read_failure
                        .get()
                        .cloned()
                        .unwrap_or_else(|| SessionError::Disconnected.into());
                    entry.record_failure(&dead.config, error);
                    retired.push(dead);
                }
                if entry.idle(now, limit, pressure_at) {
                    evictions += u64::from(entry.live.is_some());
                    retired.extend(entry.detach());
                    // A private view can restore its tracked text on next use.
                    return !entry.pending.is_empty();
                }
                true
            };
            registry.roots.retain(|_, queue| keep(queue));
            for client in registry.clients.values_mut() {
                client.views.retain(|_, view| match &view.pinned {
                    Some(queue) => keep(queue),
                    None => view.queue.strong_count() != 0,
                });
            }
            // A private request can temporarily reserve an unused saved queue.
            // Do not lose that queue's deadline on the final pressure sweep.
            registry.pressure_pending = pressure_at.is_some() && busy;
            registry.metrics.idle_evictions += evictions;
        }
        // Never kill a child or wait for stdio threads under the registry lock.
        drop(retired);
        evictions
    }

    /// A different access policy invalidates all buffers. Within one policy a
    /// launch change retires saved sessions and private sessions restart on use.
    pub fn set_workspace_session_config(&self, config: WorkspaceSessionConfig) {
        let mut retired_views = Vec::new();
        let retired = {
            let mut registry = self.registry();
            if registry.config.as_deref() == Some(&config) {
                return;
            }
            let reset = registry
                .config
                .as_ref()
                .is_some_and(|current| current.access_context != config.access_context);
            registry.config = Some(Arc::new(config));
            registry.metrics = AnalyzerMetrics::default();
            for client in registry.clients.values_mut() {
                client.last_root = None;
                if reset {
                    retired_views.push(std::mem::take(&mut client.views));
                }
            }
            std::mem::take(&mut registry.roots)
        };
        // Dropping a transport can wait for its child and reader threads.
        drop((retired, retired_views));
    }

    /// Returns the configured session config, if any.
    pub fn workspace_session_config(&self) -> Option<WorkspaceSessionConfig> {
        self.registry().config.as_deref().cloned()
    }

    /// Returns this client's most recently routed root.
    pub fn active_workspace_root(&self) -> Option<PathBuf> {
        self.registry().clients.get(&self.client)?.last_root.clone()
    }

    fn config(&self) -> Result<Arc<WorkspaceSessionConfig>, ServerError> {
        let mut registry = self.registry();
        registry.client(self.client)?;
        registry
            .config
            .clone()
            .ok_or_else(|| ServerError::internal("workspace session config is not set"))
    }

    fn reserve(
        &self,
        path: &Path,
        config: Arc<WorkspaceSessionConfig>,
        arrived: Instant,
    ) -> Result<Reservation, ServerError> {
        let root = root_key(&normalize_workspace_root(path)?);
        let mut registry = self.registry();
        registry.check_config(&config)?;
        let view = registry
            .client(self.client)?
            .views
            .entry(root.clone())
            .or_default()
            .reserve();
        let saved = registry.roots.entry(root.clone()).or_default().clone();
        Ok(Reservation {
            arrived,
            root,
            config,
            shutdown: registry.shutdown.clone(),
            view,
            saved,
        })
    }

    /// Synchronous entry point for blocking callers, including the mock launcher.
    /// For `reload_workspace`, the callback observes the completed reload.
    pub fn with_workspace_session<T, F>(
        &self,
        root: impl AsRef<Path>,
        operation: &'static str,
        f: F,
    ) -> Result<T, ServerError>
    where
        F: FnOnce(&mut WorkspaceSession) -> Result<T, WorkspaceSessionError>,
    {
        let request = match ToolId::parse(operation) {
            Some(ToolId::OpenDocument) => Operation::Open,
            Some(ToolId::ReloadWorkspace) => Operation::Reload,
            Some(ToolId::RebuildProcMacros) => Operation::RebuildProcMacros,
            _ => Operation::Workspace(operation),
        };
        let reservation = self.reserve(root.as_ref(), self.config()?, Instant::now())?;
        let mut view = reservation.view.blocking_write();
        let mut saved = request
            .uses_saved(&view)
            .then(|| reservation.saved.blocking_write());
        let private = saved.is_none();
        self.route(
            &reservation,
            saved.as_deref_mut().unwrap_or(&mut view),
            private,
            request,
            || Ok(()),
            |entry| f(entry.session()),
        )
        .map_err(|error| error.with_operation(operation))
    }

    pub(super) async fn run_async<T, F>(
        self: &Arc<Self>,
        root: PathBuf,
        request: Operation,
        f: F,
    ) -> Result<T, ServerError>
    where
        T: Send + 'static,
        F: FnOnce(&mut WorkspaceSession) -> Result<T, WorkspaceSessionError> + Send + 'static,
    {
        self.run_queued(root, request, move |entry| f(entry.session()))
            .await
    }

    pub(super) async fn close_document(
        self: &Arc<Self>,
        root: PathBuf,
        path: PathBuf,
    ) -> Result<CloseDocumentSummary, ServerError> {
        self.run_queued(root, Operation::Close, move |entry| entry.close(path))
            .await
    }

    pub(super) async fn reload_workspace(
        self: &Arc<Self>,
        root: PathBuf,
    ) -> Result<(), ServerError> {
        // The registry owns the entire reload, including any changed settings.
        self.run_queued(root, Operation::Reload, |_| Ok(())).await
    }

    async fn reserve_async(
        self: &Arc<Self>,
        root: PathBuf,
        config: Arc<WorkspaceSessionConfig>,
    ) -> Result<Reservation, ServerError> {
        let state = self.clone();
        let arrived = Instant::now();
        let reservation = task::spawn_blocking(move || state.reserve(&root, config, arrived))
            .await
            .map_err(|_| ServerError::internal("workspace reservation failed"))??;
        super::paths::record_root(&reservation.root);
        Ok(reservation)
    }

    pub(super) fn metrics(&self) -> Result<AnalyzerMetrics, ServerError> {
        let mut registry = self.registry();
        registry.client(self.client)?;
        Ok(registry.metrics)
    }

    fn count(
        &self,
        config: &Arc<WorkspaceSessionConfig>,
        update: impl FnOnce(&mut AnalyzerMetrics),
    ) {
        let mut registry = self.registry();
        if registry.check_config(config).is_ok() {
            update(&mut registry.metrics);
        }
    }

    pub(super) async fn warm(self: &Arc<Self>, root: PathBuf) -> Result<WarmupState, ServerError> {
        let reservation = self.reserve_async(root, self.config()?).await?;
        let Ok(view) = reservation.view.try_read() else {
            return Ok(WarmupState::Busy);
        };
        if view.has_documents() {
            return Ok(WarmupState::Private);
        }
        drop(view);
        let Ok(mut entry) = reservation.saved.clone().try_write_owned() else {
            return Ok(WarmupState::Busy);
        };
        let Ok(slot) = WARMUP_SLOTS.try_acquire() else {
            return Ok(WarmupState::Busy);
        };
        let state = self.clone();
        let (reply, result) = oneshot::channel();
        task::spawn_blocking(move || {
            let _slot = slot;
            let mut reply = Some(reply);
            // Validate settings and the restart policy before acknowledging a start.
            let job = state.prepare(&reservation, &mut entry, false, false, || {
                state.count(&reservation.config, |m| m.warmups += 1);
                let _ = reply.take().unwrap().send(Ok(WarmupState::Scheduled));
            });
            if job.is_ok() {
                entry.touch();
            }
            if let Some(reply) = reply {
                let _ = reply.send(job.map(|_| WarmupState::Ready));
            }
        });
        result
            .await
            .map_err(|_| ServerError::internal("workspace warmup failed"))?
    }

    async fn run_queued<T, F>(
        self: &Arc<Self>,
        root: PathBuf,
        request: Operation,
        f: F,
    ) -> Result<T, ServerError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Entry) -> Result<T, WorkspaceSessionError> + Send + 'static,
    {
        let operation = request.name();
        let config = self.config()?;
        let limit = matches!(request, Operation::Reload | Operation::RebuildProcMacros)
            .then_some(config.workspace_loading_timeout);
        with_admission(
            limit,
            |admitted| async move {
                let reservation = self.reserve_async(root, config).await?;
                let view = reservation.view.clone().write_owned().await;
                let (mut target, view) = if request.uses_saved(&view) {
                    (reservation.saved.clone().write_owned().await, Some(view))
                } else {
                    (view, None)
                };
                let private = view.is_none();
                let guard = Arc::new(view);
                let pending = Arc::downgrade(&guard);
                let state = self.clone();
                task::spawn_blocking(move || {
                    if admitted.is_closed() {
                        return Err(admission_timeout());
                    }
                    state.route(
                        &reservation,
                        &mut target,
                        private,
                        request,
                        || claim_view(pending, admitted),
                        f,
                    )
                })
                .await
                .map_err(|_| ServerError::internal("workspace operation task failed"))?
            },
            admission_timeout,
        )
        .await
        .map_err(|error| error.with_operation(operation))
    }

    fn prepare(
        &self,
        reservation: &Reservation,
        entry: &mut Entry,
        private: bool,
        reload: bool,
        on_start: impl FnOnce(),
    ) -> Result<Option<CargoSettings>, ServerError> {
        // Validate after admission. Invalid input leaves the running session intact.
        let root = &reservation.root;
        let settings = cargo_settings::read(root)?;
        let launch = LaunchIdentity::read(root, &reservation.config)?;
        if let Some(live) = &mut entry.live
            && live.healthy()
            && Arc::ptr_eq(&live.config, &reservation.config)
            && live.launch == launch
        {
            let changed = !live.settings.equivalent(&settings);
            if changed && !reload {
                return Err(ServerError::not_ready(
                    "workspace Cargo settings changed, call reload_workspace",
                ));
            }
            ensure_ready(&mut live.session)?;
            if let Err(error) = live.session.drain_background_events() {
                return Err(entry.failed(reservation, error.into()));
            }
            if !private {
                self.count(&reservation.config, |m| m.reuses += 1);
            }
            return Ok(changed.then_some(settings));
        }

        self.registry().check(self.client, reservation)?;
        if entry.live.as_ref().is_some_and(|live| !live.healthy()) {
            // An exit between calls can be recovered before dispatch. Repeated
            // short-lived launches must not turn a queue into a restart loop.
            let read_failure = entry
                .live
                .as_ref()
                .and_then(|s| s.read_failure.get())
                .cloned();
            let during_read = read_failure.is_some();
            let error = entry.failed(
                reservation,
                read_failure.unwrap_or_else(|| SessionError::Disconnected.into()),
            );
            if during_read
                || entry
                    .failure
                    .as_ref()
                    .is_some_and(|f| f.delay > Duration::from_secs(1))
            {
                return Err(error);
            }
        } else {
            entry.check_restart(reservation)?;
        }
        entry.retire();
        if !private {
            self.count(&reservation.config, |m| {
                m.starts += 1;
                m.loading += 1;
            });
        }
        on_start();
        let started = Instant::now();
        let outcome = LiveSession::start(reservation, launch, settings, private);
        if !private {
            self.count(&reservation.config, |m| {
                m.loading -= 1;
                m.startup_failures += u64::from(outcome.is_err());
                m.startup_ms += started.elapsed().as_millis() as u64;
            });
        }
        let mut live = outcome.map_err(|error| entry.failed(reservation, error))?;
        if private {
            self.registry().check(self.client, reservation)?;
            if let Err(error) = live.session.restore_documents(&mut entry.pending) {
                return Err(entry.failed(reservation, error.into()));
            }
        } else {
            live.session.restrict_to_saved_files();
        }
        entry.live = Some(live);
        Ok(None)
    }

    fn route<T, G>(
        &self,
        reservation: &Reservation,
        entry: &mut Entry,
        private: bool,
        request: Operation,
        admit: impl FnOnce() -> Result<G, ServerError>,
        f: impl FnOnce(&mut Entry) -> Result<T, WorkspaceSessionError>,
    ) -> Result<T, ServerError> {
        self.registry().check(self.client, reservation)?;
        // An open buffer on another path must not trigger recovery or mask
        // the missing buffer behind a Cargo settings or restart error.
        if let Operation::Document(_, path) = &request
            && !entry.has_document(path)?
        {
            return Err(ServerError::document_not_available(path));
        }
        let opening = matches!(request, Operation::Open);
        let result = self.execute(reservation, entry, private, request, admit, f);
        if private {
            let open = entry.has_documents();
            if !open && !opening {
                entry.live = None;
            }
            // A failed launch without buffers must still observe backoff.
            // Never pin into a detached client or a new access context.
            let pin = open || (entry.failure.is_some() && entry.live.is_none());
            if let Ok(client) = self.registry().client(self.client)
                && let Some(view) = client.views.get_mut(&reservation.root)
                && view.queue.ptr_eq(&Arc::downgrade(&reservation.view))
            {
                view.pinned = pin.then(|| reservation.view.clone());
            }
        }
        entry.touch();
        result
    }

    fn execute<T, G>(
        &self,
        reservation: &Reservation,
        entry: &mut Entry,
        private: bool,
        request: Operation,
        admit: impl FnOnce() -> Result<G, ServerError>,
        f: impl FnOnce(&mut Entry) -> Result<T, WorkspaceSessionError>,
    ) -> Result<T, ServerError> {
        let reload = matches!(request, Operation::Reload);
        let update = if matches!(request, Operation::Close) {
            None
        } else {
            self.prepare(reservation, entry, private, reload, || {})?
        };
        let _view = {
            let mut registry = self.registry();
            let client = registry.check(self.client, reservation)?;
            let view = admit()?;
            client.last_root = Some(reservation.root.clone());
            view
        };

        if reload {
            self.reload(reservation, entry, update)?;
        } else if let Some(live) = &mut entry.live
            && !matches!(request, Operation::Workspace(_))
        {
            // Never share across document mutations or other refresh operations.
            live.last_reload = None;
        }
        let result = entry.dispatch(f);
        // The LSP response only acknowledges the request. Wait on the
        // admitted session's configuration before reporting MCP success.
        if matches!(request, Operation::RebuildProcMacros)
            && result.is_ok()
            && let Some(live) = &mut entry.live
            && let Err(error) = live.wait_for_refresh("proc-macro rebuild did not finish")
        {
            return Err(entry.failed(reservation, error));
        }
        if entry.live.as_ref().is_some_and(|live| !live.healthy())
            || result.as_ref().is_err_and(transport_lost)
        {
            return match result {
                Err(error) => Err(entry.failed(reservation, error.into())),
                Ok(value) => {
                    // An edit already committed to the tracked snapshot must
                    // not look like a failed edit that needs resubmission.
                    entry.failed(reservation, SessionError::Disconnected.into());
                    Ok(value)
                }
            };
        }
        result.map_err(ServerError::from)
    }
}

impl Registry {
    fn stopping(&self) -> bool {
        self.shutdown
            .as_ref()
            .is_some_and(|host| host.token().is_cancelled())
    }

    fn client(&mut self, id: ClientId) -> Result<&mut Client, ServerError> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(|host| host.low_memory.is_cancelled())
        {
            return Err(low_memory());
        }
        if self.stopping() {
            return Err(ServerError::cancelled("host shutting down"));
        }
        self.clients
            .get_mut(&id)
            .ok_or_else(|| ServerError::cancelled("client disconnected"))
    }

    fn check_config(&self, config: &Arc<WorkspaceSessionConfig>) -> Result<(), ServerError> {
        if self
            .config
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, config))
        {
            Ok(())
        } else {
            Err(ServerError::not_ready("workspace configuration changed"))
        }
    }

    fn check(
        &mut self,
        id: ClientId,
        reservation: &Reservation,
    ) -> Result<&mut Client, ServerError> {
        if reservation
            .shutdown
            .as_ref()
            .is_some_and(|host| host.low_memory.is_cancelled())
        {
            return Err(low_memory());
        }
        self.check_config(&reservation.config)?;
        self.client(id)
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.session.shutdown_if_stopping();
    }
}

impl LiveSession {
    fn healthy(&self) -> bool {
        self.read_failure.get().is_none()
            && self.session.phase() == WorkspaceSessionPhase::Ready
            && !self.session.is_disconnected()
    }

    fn start(
        reservation: &Reservation,
        launch: LaunchIdentity,
        settings: CargoSettings,
        private: bool,
    ) -> Result<Self, ServerError> {
        let Reservation { root, config, .. } = reservation;
        let mut session = config.spawn_initialized(
            &launch.program,
            root,
            settings.clone(),
            reservation.shutdown.clone(),
        )?;
        // Only the worker owns the launch. A caller deadline can expire
        // without killing a progressing saved analyzer or replaying a tool.
        let limit = config.workspace_loading_timeout;
        if !session.wait_until_loaded(limit)
            && !private
            && !session.is_disconnected()
            && matches!(
                session.loading_state(),
                WorkspaceLoadingState::InProgress { .. }
            )
        {
            session.wait_until_loaded(limit.saturating_mul(SAVED_LOAD_INTERVALS - 1));
        }
        check_loaded(&session)?;
        // A slow initialization can span a toolchain switch or a settings edit.
        if !settings.equivalent(&cargo_settings::read(root)?)
            || launch != LaunchIdentity::read(root, config)?
        {
            return Err(ServerError::not_ready(
                "analysis inputs changed during startup",
            ));
        }
        Ok(Self {
            config: config.clone(),
            launch,
            settings,
            session,
            last_reload: None,
            read_failure: OnceLock::new(),
        })
    }
}

fn ensure_ready(session: &mut WorkspaceSession) -> Result<(), ServerError> {
    if *session.loading_state() != WorkspaceLoadingState::Ready {
        session.wait_until_loaded(LOADING_RETRY_TIMEOUT);
    }
    check_loaded(session)
}

fn check_loaded(session: &WorkspaceSession) -> Result<(), ServerError> {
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
