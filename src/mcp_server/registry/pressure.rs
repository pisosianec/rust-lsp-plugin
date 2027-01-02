//! A per-user timestamp carries one advisory event across differently configured
//! build and MCP processes. No client connection, project path or request payload
//! crosses the boundary. Each running registry observes the same signal.

use super::*;
use std::fs;
use std::io;
use std::time::SystemTime;

fn marker() -> Option<PathBuf> {
    let dir = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
    }?;
    dir.is_absolute()
        .then(|| dir.join("rust-lsp-plugin/pressure"))
}

/// Notify running analyzers without resolving rust-analyzer or activating a host.
///
/// # Errors
/// Returns an I/O error if the per-user marker cannot be updated.
pub fn signal_pressure() -> io::Result<()> {
    let path = marker().ok_or_else(|| io::Error::other("no local data directory"))?;
    fs::create_dir_all(path.parent().unwrap())?;
    fs::File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)?
        .set_modified(SystemTime::now())
}

fn stamp(path: Option<&Path>) -> Option<SystemTime> {
    fs::metadata(path?).ok()?.modified().ok()
}

impl ServerState {
    /// Run one monitor per registry. Standalone sessions have no ordinary idle
    /// limit. A signal that predates startup must not affect new sessions.
    pub fn monitor_idle(self: Arc<Self>, limit: Option<Duration>, stop: CancellationToken) {
        #[cfg(windows)]
        if let Err(error) = self.watch_memory(stop.clone()) {
            eprintln!("Cannot monitor low memory: {error}");
        }
        self.start_idle_monitor(limit, stop, marker());
    }

    /// Exercise idle sweeps using only notifications injected into this host.
    #[cfg(all(windows, feature = "e2e-test"))]
    pub fn monitor_mock_idle(self: Arc<Self>, stop: CancellationToken) {
        self.start_idle_monitor(None, stop, None);
    }

    fn start_idle_monitor(
        self: Arc<Self>,
        limit: Option<Duration>,
        stop: CancellationToken,
        path: Option<PathBuf>,
    ) {
        let mut previous = stamp(path.as_deref());
        let period = limit.map(|idle| idle.min(Duration::from_secs(30)));
        let mut swept = Instant::now();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                let state = self.clone();
                let file = path.clone();
                // Never perform filesystem I/O or join analyzer threads on
                // the pipe driver. Serialize sweeps, including slow retirements.
                let work = task::spawn_blocking(move || {
                    let changed = stamp(file.as_deref()).filter(|&time| Some(time) != previous);
                    let now = Instant::now();
                    // A query may have completed between the signal and this poll.
                    let pressure = changed
                        .and_then(|time| now.checked_sub(time.elapsed().unwrap_or_default()));
                    // Include the first sweep after the last possible deadline,
                    // even when the machine slept through the entire interval.
                    let recent = {
                        let registry = state.registry();
                        registry.pressure_pending
                            || registry.pressure_at.is_some_and(|at| {
                                swept.saturating_duration_since(at) < PRESSURE_IDLE
                            })
                    };
                    if pressure.is_some() || recent || period.is_some_and(|p| swept.elapsed() >= p)
                    {
                        state.sweep(limit.unwrap_or(Duration::MAX), pressure);
                        swept = now;
                    }
                    (changed.or(previous), swept)
                });
                let Ok(next) = work.await else { return };
                (previous, swept) = next;
            }
        });
    }
}
