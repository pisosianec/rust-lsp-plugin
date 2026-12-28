//! Discover only ancestors of this launch. A PID by itself is never an owner.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{
    ERROR_NO_MORE_FILES, ERROR_SUCCESS, FILETIME, GetLastError, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::Packaging::Appx::GetPackageFamilyName;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    GetProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};

const CODEX_FAMILY: &str = "OpenAI.Codex_2p2nqsd0c76g0";
const MAX_ANCESTORS: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Identity {
    pub pid: u32,
    pub created: u64, // Windows FILETIME, including sub-millisecond precision.
}

pub(super) struct Owner {
    pub identity: Identity,
    pub handle: OwnedHandle,
    pub session: u32,
}

impl Owner {
    pub fn open(pid: u32) -> Option<Self> {
        // No control over the owner, including in the fixture.
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        let raw = unsafe { OpenProcess(access, 0, pid) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: OpenProcess returned a new, non-inheritable handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut birth = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let mut session = 0;
        // SAFETY: handle remains open and all output buffers are distinct.
        unsafe {
            if GetProcessId(raw) != pid
                || GetProcessTimes(raw, &mut birth, &mut exit, &mut kernel, &mut user) == 0
                || ProcessIdToSessionId(pid, &mut session) == 0
            {
                return None;
            }
        }
        let created = (u64::from(birth.dwHighDateTime) << 32) | u64::from(birth.dwLowDateTime);
        let process = Self {
            identity: Identity { pid, created },
            handle,
            session,
        };
        process.alive().then_some(process)
    }

    pub fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    pub fn image(&self) -> Option<PathBuf> {
        let mut path = vec![0u16; 32768];
        let mut len = path.len() as u32;
        // SAFETY: len is the writable capacity in UTF-16 code units.
        let ok = unsafe {
            QueryFullProcessImageNameW(self.handle.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
        };
        (ok != 0).then(|| PathBuf::from(OsString::from_wide(&path[..len as usize])))
    }

    fn desktop(&self) -> bool {
        let Some(image) = self.image() else {
            return false;
        };
        if !desktop_image(&image) {
            return false;
        }
        let mut family = [0u16; 128];
        let mut len = family.len() as u32;
        // SAFETY: the returned length includes the trailing NUL.
        let result = unsafe {
            GetPackageFamilyName(self.handle.as_raw_handle(), &mut len, family.as_mut_ptr())
        };
        result == ERROR_SUCCESS
            && family[..len as usize]
                .iter()
                .copied()
                .eq(CODEX_FAMILY.encode_utf16().chain([0]))
    }

    pub fn discover() -> Option<Self> {
        Self::open(std::process::id())?.desktop_ancestor()
    }

    pub fn desktop_ancestor(&self) -> Option<Self> {
        let parents = snapshot()?;
        let mut child = Self::open(self.identity.pid)?;
        if child.identity != self.identity {
            return None;
        }
        let mut found = false;
        for _ in 0..MAX_ANCESTORS {
            let pid = parents.get(&child.identity.pid)?.parent;
            let entry = parents.get(&pid)?;
            // Electron helpers share the app image. Follow contiguous desktop
            // ancestors to the main process, never search sibling instances.
            if found && !entry.desktop_candidate {
                return Some(child);
            }
            let parent = Self::open(pid)?;
            // A replacement for an exited parent cannot predate its child.
            // Treat indistinguishable timestamps as inconclusive too.
            if parent.session != child.session || !older(parent.identity, child.identity) {
                return None;
            }
            if entry.desktop_candidate && parent.desktop() {
                found = true;
            } else if found {
                // An ambiguous second Codex launch is not a reliable boundary.
                return None;
            }
            child = parent;
        }
        None
    }

    #[cfg(feature = "e2e-test")]
    pub fn fixture(expected: Identity) -> Option<Self> {
        let owner = Self::open(expected.pid)?;
        let mock = std::env::current_exe()
            .ok()?
            .with_file_name("mock_rust_analyzer.exe");
        (owner.identity == expected
            && owner.image()?.canonicalize().ok()? == mock.canonicalize().ok()?)
        .then_some(owner)
    }
}

fn older(parent: Identity, child: Identity) -> bool {
    parent.pid != child.pid && parent.created != 0 && parent.created < child.created
}

fn desktop_executable(name: &OsStr) -> bool {
    name.eq_ignore_ascii_case("Codex.exe") || name.eq_ignore_ascii_case("ChatGPT.exe")
}

fn desktop_image(image: &Path) -> bool {
    image.file_name().is_some_and(desktop_executable)
        && image
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|dir| dir.eq_ignore_ascii_case("app"))
}

struct Link {
    parent: u32,
    desktop_candidate: bool,
}

fn snapshot() -> Option<HashMap<u32, Link>> {
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: the snapshot owns a new handle, closed after enumeration.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut parents = HashMap::new();
    // SAFETY: the snapshot and initialized output storage outlive both calls.
    let mut next = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while next != 0 {
        let end = entry.szExeFile.iter().position(|&c| c == 0)?;
        let name = OsString::from_wide(&entry.szExeFile[..end]);
        parents.insert(
            entry.th32ProcessID,
            Link {
                parent: entry.th32ParentProcessID,
                desktop_candidate: desktop_executable(&name),
            },
        );
        next = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        if next == 0 && unsafe { GetLastError() } != ERROR_NO_MORE_FILES {
            return None;
        }
    }
    Some(parents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_reused_ambiguous_and_self_parent_ids() {
        let child = Identity {
            pid: 9,
            created: 100,
        };
        assert!(older(
            Identity {
                pid: 7,
                created: 99
            },
            child
        ));
        assert!(!older(
            Identity {
                pid: 7,
                created: 100
            },
            child
        ));
        assert!(!older(
            Identity {
                pid: 7,
                created: 101
            },
            child
        ));
        assert!(!older(
            Identity {
                pid: 9,
                created: 99
            },
            child
        ));
    }

    #[test]
    fn recognizes_both_desktop_executables_in_the_app_directory() {
        assert!(desktop_image(Path::new(r"C:\package\app\ChatGPT.exe")));
        assert!(desktop_image(Path::new(r"C:\package\APP\chatgpt.EXE")));
        assert!(desktop_image(Path::new(r"C:\package\app\Codex.exe")));
    }

    #[test]
    fn rejects_cli_paths_and_unrelated_images() {
        assert!(!desktop_image(Path::new(
            r"C:\package\app\resources\codex.exe"
        )));
        assert!(!desktop_image(Path::new(
            r"C:\OpenAI\Codex\bin\version\codex.exe"
        )));
        assert!(!desktop_image(Path::new(r"C:\package\bin\ChatGPT.exe")));
        assert!(!desktop_image(Path::new(
            r"C:\package\app\ChatGPTHelper.exe"
        )));
    }
}
