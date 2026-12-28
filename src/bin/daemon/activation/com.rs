//! Single-use, per-user local COM activation. Only a routing PID crosses COM.

use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::ptr::{null, null_mut};
use windows_sys::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows_sys::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoGetClassObject, CoInitializeEx,
    CoRegisterClassObject, CoRevokeClassObject, CoUninitialize, REGCLS_SINGLEUSE,
};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::UI::Shell::{IStream_Read, IStream_Reset, IStream_Write};
use windows_sys::core::{GUID, IUnknown_Vtbl};

const CLASS: GUID = GUID::from_u128(0x0188db67_f4a1_40b1_a505_889da6ac5c4e);
const STREAM: GUID = GUID::from_u128(0x0000000c_0000_0000_c000_000000000046);
const KEY: &str = r"Software\Classes\CLSID\{0188db67-f4a1-40b1-a505-889da6ac5c4e}\LocalServer32";

// LocalServer32 has no RunAs override. Use the default launching user,
// without overriding the process-wide COM activation policy in either direction.
fn local_context(can_activate: bool) -> Result<u32, Failure> {
    can_activate
        .then_some(CLSCTX_LOCAL_SERVER)
        .ok_or(Failure::Caller)
}

// Report only fixed stage names and numeric codes. Never include registry
// contents, command lines, environment data or arbitrary COM error strings.
#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("per-user activation requires a non-elevated desktop client without UIAccess")]
    Caller,
    #[error("ServerExecutable lookup failed (Win32 {0})")]
    Registry(u32),
    #[error("ServerExecutable does not match the running image")]
    Image,
    #[error("{0} failed (HRESULT 0x{1:08X})")]
    Com(&'static str, i32),
    #[error("CoGetClassObject returned no stream")]
    NoStream,
    #[error("COM returned an invalid host PID")]
    InvalidPid,
}

// A missing or stale registration must not activate some other release.
fn registered_here() -> Result<(), Failure> {
    let key: Vec<_> = KEY.encode_utf16().chain([0]).collect();
    let value: Vec<_> = "ServerExecutable".encode_utf16().chain([0]).collect();
    let mut path = vec![0u16; 32768];
    let mut bytes = size_of_val(&path[..]) as u32;
    // SAFETY: both names are terminated and the buffer length is in bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            path.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return Err(Failure::Registry(status));
    }
    let path = path
        .get(..bytes as usize / 2)
        .and_then(|s| s.strip_suffix(&[0]))
        .ok_or(Failure::Image)?;
    let image = std::env::current_exe().map_err(|_| Failure::Image)?;
    if !bytes.is_multiple_of(2) || OsString::from_wide(path) != image.as_os_str() {
        return Err(Failure::Image);
    }
    Ok(())
}

struct Apartment;

impl Apartment {
    fn enter() -> Result<Self, Failure> {
        // SAFETY: balance both S_OK and S_FALSE on this same thread.
        let result = unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) };
        if result < 0 {
            return Err(Failure::Com("CoInitializeEx", result));
        }
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct Stream(*mut c_void);

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: each successful call below returns one owned IStream
        // reference. Every COM interface starts with the IUnknown methods.
        unsafe {
            let vtable = *self.0.cast::<*const IUnknown_Vtbl>();
            ((*vtable).Release)(self.0);
        }
    }
}

pub(super) fn request(can_activate: bool) -> Result<u32, Failure> {
    let context = local_context(can_activate)?;
    registered_here()?;
    let _apartment = Apartment::enter()?;
    let mut raw = null_mut();
    // SAFETY: local activation only, using the standard marshaled IStream
    // interface. The PID is untrusted until both pipe peers are checked.
    let result = unsafe { CoGetClassObject(&CLASS, context, null(), &STREAM, &mut raw) };
    if result < 0 {
        return Err(Failure::Com("CoGetClassObject", result));
    }
    if raw.is_null() {
        return Err(Failure::NoStream);
    }
    let stream = Stream(raw);
    let mut bytes = [0u8; 4];
    let status = unsafe { IStream_Read(stream.0, bytes.as_mut_ptr().cast(), 4) };
    if status != 0 {
        return Err(Failure::Com("IStream_Read", status));
    }
    match u32::from_le_bytes(bytes) {
        0 => Err(Failure::InvalidPid),
        pid => Ok(pid),
    }
}

pub(super) struct Registration {
    cookie: u32,
    _apartment: Apartment,
}

impl Registration {
    pub fn publish() -> Option<Self> {
        registered_here().ok()?;
        let apartment = Apartment::enter().ok()?;
        let mut raw = null_mut();
        // SAFETY: OLE allocates and frees the backing store. The class object
        // has exactly one consumer, so no two clients share a stream cursor.
        if unsafe { CreateStreamOnHGlobal(null_mut(), 1, &mut raw) } < 0 || raw.is_null() {
            return None;
        }
        let stream = Stream(raw);
        let bytes = std::process::id().to_le_bytes();
        let mut cookie = 0;
        // SAFETY: the stream owns a reference through publication. COM
        // retains its own reference until revocation or single use.
        unsafe {
            if IStream_Write(stream.0, bytes.as_ptr().cast(), 4) != 0
                || IStream_Reset(stream.0) != 0
                || CoRegisterClassObject(
                    &CLASS,
                    stream.0,
                    CLSCTX_LOCAL_SERVER,
                    REGCLS_SINGLEUSE as u32,
                    &mut cookie,
                ) < 0
            {
                return None;
            }
        }
        Some(Self {
            cookie,
            _apartment: apartment,
        })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: the apartment outlives revocation on its creating thread.
        unsafe { CoRevokeClassObject(self.cookie) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_uses_only_the_registered_local_server_context() {
        assert_eq!(local_context(true).unwrap(), CLSCTX_LOCAL_SERVER);
        assert!(matches!(local_context(false), Err(Failure::Caller)));
    }

    #[test]
    fn activation_errors_keep_the_stage_and_unsigned_hresult() {
        let error = Failure::Com("CoGetClassObject", 0x80070005u32 as i32);
        assert_eq!(
            error.to_string(),
            "CoGetClassObject failed (HRESULT 0x80070005)"
        );
    }
}
