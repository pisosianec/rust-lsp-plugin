//! Shared by the daemon supervisor and each supervised LSP transport.

use std::io;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::ptr::null;
use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};

pub(crate) fn kill_on_close() -> io::Result<OwnedHandle> {
    // No name, no inheritable security attributes and no breakaway flags.
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the new job handle has exactly one owner.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut flags = 0;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the job and both buffers remain live throughout the calls.
    unsafe {
        if GetHandleInformation(raw, &mut flags) == 0
            || SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    if flags & HANDLE_FLAG_INHERIT != 0 {
        return Err(io::Error::other("unexpected inheritable job handle"));
    }
    Ok(job)
}
