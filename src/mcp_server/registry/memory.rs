//! Windows low-memory events must reach active launches and requests even
//! while the async runtime and every workspace lock are occupied.

use super::*;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::thread;
use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Memory::{
    CreateMemoryResourceNotification, LowMemoryResourceNotification,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

const MIB: u64 = 1024 * 1024;
const LOW_BYTES: u64 = 1024 * MIB;
const CRITICAL_BYTES: u64 = 256 * MIB;
const RECHECK: Duration = Duration::from_millis(250);

fn headroom(info: &PERFORMANCE_INFORMATION) -> Option<u64> {
    if info.PageSize == 0 || info.CommitLimit == 0 {
        return None;
    }
    // PhysicalAvailable includes reclaimable standby pages. Use system commit
    // headroom as well, since committed allocations can outgrow physical RAM.
    let commit = info.CommitLimit.saturating_sub(info.CommitTotal);
    let pages = info.PhysicalAvailable.min(commit);
    Some((pages as u64).saturating_mul(info.PageSize as u64))
}

fn available_bytes() -> Option<u64> {
    let mut info = PERFORMANCE_INFORMATION::default();
    // SAFETY: the buffer is writable and its byte size matches the Win32 type.
    if unsafe { K32GetPerformanceInfo(&mut info, size_of::<PERFORMANCE_INFORMATION>() as u32) } == 0
    {
        return None;
    }
    headroom(&info)
}

impl ServerState {
    pub(super) fn watch_memory(self: &Arc<Self>, stop: CancellationToken) -> io::Result<()> {
        // SAFETY: the API returns a new owned handle or NULL on failure.
        let raw = unsafe { CreateMemoryResourceNotification(LowMemoryResourceNotification) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this is the only owner. The handle is closed after the last wait.
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        let state = Arc::downgrade(self);
        thread::Builder::new()
            .name("low-memory".into())
            .spawn(move || {
                let mut signaled = false;
                while !stop.is_cancelled() {
                    // Throttle even when we ignored the previous signal. Windows
                    // can keep the event set while memory is already sufficient.
                    if signaled {
                        thread::sleep(RECHECK);
                    }
                    // SAFETY: event outlives this synchronous wait.
                    let status = unsafe {
                        WaitForSingleObject(event.as_raw_handle(), if signaled { 0 } else { 500 })
                    };
                    signaled = match status {
                        WAIT_OBJECT_0 => true,
                        WAIT_TIMEOUT if !signaled => continue,
                        WAIT_TIMEOUT => false,
                        _ => {
                            eprintln!("Low memory wait failed: {}", io::Error::last_os_error());
                            if let Some(state) = state.upgrade() {
                                state.observe_memory(None);
                            }
                            return;
                        }
                    };
                    let Some(state) = state.upgrade() else { return };
                    state.observe_memory(if signaled { available_bytes() } else { None });
                }
            })?;
        Ok(())
    }

    fn observe_memory(&self, available: Option<u64>) {
        let (host, saved, private) = {
            let mut registry = self.registry();
            let critical = available.is_some_and(|bytes| bytes <= CRITICAL_BYTES);
            if !critical && available.is_some_and(|bytes| bytes <= LOW_BYTES) {
                // Each host receives its own notification. Let the regular idle
                // monitor sweep so slow retirements cannot delay a critical sample.
                registry.pressure_at = Some(Instant::now());
            }
            let Some(host) = &mut registry.shutdown else {
                return;
            };
            if critical == host.low_memory.is_cancelled() {
                return;
            }
            if !critical {
                // Outstanding requests keep their cancelled token. Never replay
                // an old command or restart an analyzer automatically.
                host.low_memory = CancellationToken::new();
                return;
            }
            host.low_memory.cancel();
            let host = host.clone();
            let saved = std::mem::take(&mut registry.roots);
            let private = registry
                .clients
                .values()
                .flat_map(|client| client.views.values())
                .filter_map(|view| view.queue.upgrade())
                .collect::<Vec<_>>();
            (host, saved, private)
        };
        // Terminate all processes before retiring their transports. Registration
        // rejects launches racing with cancellation.
        host.kill_analyzers();
        drop(saved);
        for view in private {
            // Never stall recovery behind a busy client. Its outstanding
            // reservation observes cancellation and retires the failed session.
            if let Ok(mut entry) = view.try_write() {
                entry.retire();
                entry.failure = None;
            }
        }
    }

    /// Inject a notification with available physical and commit MiB into a mock host.
    #[cfg(feature = "e2e-test")]
    pub fn simulate_memory_notification(&self, available: Option<(u64, u64)>) {
        self.observe_memory(available.map(|(ram, commit)| ram.min(commit).saturating_mul(MIB)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_memory_uses_available_pages_and_remaining_system_commit() {
        let mut info = PERFORMANCE_INFORMATION {
            PageSize: 4096,
            PhysicalAvailable: 4608 * 256,
            CommitLimit: 24268 * 256,
            CommitTotal: 15769 * 256,
            ..Default::default()
        };
        assert_eq!(headroom(&info), Some(4608 * MIB));
        info.CommitTotal = info.CommitLimit - 128 * 256;
        assert_eq!(headroom(&info), Some(128 * MIB));
        info.CommitTotal = info.CommitLimit + 1;
        assert_eq!(headroom(&info), Some(0));
        assert_eq!(headroom(&PERFORMANCE_INFORMATION::default()), None);
        assert!(available_bytes().is_some());
    }

    #[test]
    fn low_memory_caps_idle_time_and_only_cancels_at_the_critical_threshold() {
        let state = ServerState::with_shutdown(HostShutdown::daemon(CancellationToken::new()));
        let active = state.memory_token();
        state.observe_memory(Some(LOW_BYTES + 1));
        assert!(state.registry().pressure_at.is_none());
        let last = Instant::now();
        for bytes in [LOW_BYTES, CRITICAL_BYTES + 1] {
            state.observe_memory(Some(bytes));
            let pressure = state.registry().pressure_at;
            assert!(!active.is_cancelled());
            assert!(!expired(
                last,
                last + Duration::from_secs(59),
                Duration::MAX,
                pressure
            ));
            assert!(expired(last, last + PRESSURE_IDLE, Duration::MAX, pressure));
        }
        for recovered in [Some(CRITICAL_BYTES + 1), Some(LOW_BYTES + 1), None] {
            let current = state.memory_token();
            state.observe_memory(Some(CRITICAL_BYTES));
            assert!(current.is_cancelled());
            assert!(state.memory_token().is_cancelled());
            state.observe_memory(recovered);
            assert!(current.is_cancelled());
            assert!(!state.memory_token().is_cancelled());
        }
    }
}
