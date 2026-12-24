//! A private, innermost job for this daemon and everything it launches.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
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
        // No name, no inheritable security attributes and no breakaway flags.
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: CreateJobObjectW returned a new handle owned only by this process.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(raw) });
        let mut flags = 0;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: all buffers are live and sized for the selected information class.
        // Assign only ourselves, before any code that can launch a subprocess.
        unsafe {
            if GetHandleInformation(raw, &mut flags) == 0
                || flags & HANDLE_FLAG_INHERIT != 0
                || SetInformationJobObject(
                    raw,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of_val(&limits) as u32,
                ) == 0
                || AssignProcessToJobObject(raw, GetCurrentProcess()) == 0
            {
                return None;
            }
        }
        Some(job)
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
