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
use windows_sys::Win32::System::Threading::WaitForSingleObject;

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
                let mut low = false;
                while !stop.is_cancelled() {
                    // The event remains signaled until memory recovers. Avoid a hot
                    // loop and check for recovery without waiting for high memory.
                    if low {
                        thread::sleep(Duration::from_millis(250));
                    }
                    // SAFETY: event outlives this synchronous wait.
                    let status = unsafe {
                        WaitForSingleObject(event.as_raw_handle(), if low { 0 } else { 500 })
                    };
                    let signaled = match status {
                        WAIT_OBJECT_0 => true,
                        WAIT_TIMEOUT => false,
                        _ => {
                            eprintln!("Low memory wait failed: {}", io::Error::last_os_error());
                            if let Some(state) = state.upgrade() {
                                state.set_low_memory(false);
                            }
                            return;
                        }
                    };
                    if signaled != low {
                        let Some(state) = state.upgrade() else { return };
                        state.set_low_memory(signaled);
                        low = signaled;
                    }
                }
            })?;
        Ok(())
    }

    fn set_low_memory(&self, low: bool) {
        let (host, saved, private) = {
            let mut registry = self.registry();
            let Some(host) = &mut registry.shutdown else {
                return;
            };
            if low == host.low_memory.is_cancelled() {
                return;
            }
            if !low {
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

    /// Inject a memory transition into an isolated mock host.
    #[cfg(feature = "e2e-test")]
    pub fn simulate_low_memory(&self, low: bool) {
        self.set_low_memory(low);
    }
}
