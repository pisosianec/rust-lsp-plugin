//! The private job for this daemon and everything it launches.

#[path = "../../windows_job.rs"]
mod windows_job;

use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::ptr::null_mut;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, IsProcessInJob, JobObjectBasicProcessIdList, QueryInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

pub(super) struct Job(OwnedHandle);

const MAX_JOB_MEMBERS: usize = 1024;

impl Job {
    pub fn enter(owner_pid: u32) -> Option<Self> {
        if !compatible_parent_job(owner_pid) {
            return None;
        }
        let job = windows_job::kill_on_close().ok()?;
        // SAFETY: assign only this process, before starting any child.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
            return None;
        }
        Some(Self(job))
    }

    pub fn finish(self, code: u32) -> ! {
        // This includes the daemon itself. Never wait for Tokio, CRT/stdio
        // teardown or a blocked LSP pipe beyond the supervisor's deadline.
        unsafe { TerminateJobObject(self.0.as_raw_handle(), code) };
        // If explicit termination fails, closing the last handle is fail-safe.
        drop(self);
        std::process::abort()
    }
}

fn compatible_parent_job(owner_pid: u32) -> bool {
    let mut nested = 0;
    if unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut nested) } == 0 {
        return false;
    }
    if nested == 0 {
        return true;
    }

    // A client-only outer job could destroy the daemon on chat disconnect.
    // NULL queries the immediate inherited job, including its nested members.
    // Use the layout of JOBOBJECT_BASIC_PROCESS_ID_LIST with bounded extra
    // slots. An unreadable or oversized list disables daemon mode.
    #[repr(C)]
    struct Members {
        assigned: u32,
        count: u32,
        pids: [usize; MAX_JOB_MEMBERS],
    }
    let mut list = Members {
        assigned: 0,
        count: 0,
        pids: [0; MAX_JOB_MEMBERS],
    };
    // SAFETY: the buffer is aligned for ULONG_PTR and its byte size is exact.
    let ok = unsafe {
        QueryInformationJobObject(
            null_mut(),
            JobObjectBasicProcessIdList,
            (&raw mut list).cast(),
            size_of_val(&list) as u32,
            null_mut(),
        )
    };
    ok != 0
        && list.count == list.assigned
        && list
            .pids
            .get(..list.count as usize)
            .is_some_and(|pids| pids.contains(&(owner_pid as usize)))
}
