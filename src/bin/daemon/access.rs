//! Access policy comes from live primary tokens, never MCP metadata.

use super::owner::Owner;
use sha2::{Digest, Sha256};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use std::slice;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Globalization::lstrlenW;
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetLengthSid, GetTokenInformation, IsTokenRestricted, PSID, SECURITY_ATTRIBUTES,
    TOKEN_ELEVATION, TOKEN_GROUPS_AND_PRIVILEGES, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenElevationType, TokenGroupsAndPrivileges,
    TokenIntegrityLevel, TokenIsAppContainer, TokenMandatoryPolicy, TokenSessionId, TokenUIAccess,
    TokenUser, TokenVirtualizationEnabled,
};
use windows_sys::Win32::System::SystemServices::SE_GROUP_LOGON_ID;
use windows_sys::Win32::System::Threading::OpenProcessToken;

#[derive(PartialEq, Eq)]
pub(super) struct Access {
    user: String,
    logon: String,
    session: u32,
    pub can_activate: bool,
    pub digest: [u8; 32],
}

impl Access {
    pub fn same_login(&self, other: &Self) -> bool {
        self.user == other.user && self.logon == other.logon && self.session == other.session
    }

    fn primary_token(process: &Owner) -> Option<OwnedHandle> {
        let mut raw = null_mut();
        // SAFETY: query-only, non-inheritable primary token of a pinned process.
        if unsafe { OpenProcessToken(process.handle.as_raw_handle(), TOKEN_QUERY, &mut raw) } == 0 {
            return None;
        }
        Some(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    fn elevated(token: &OwnedHandle) -> Option<bool> {
        // TokenElevation rejects even oversized buffers with ERROR_BAD_LENGTH.
        let mut elevation = TOKEN_ELEVATION::default();
        let size = size_of::<TOKEN_ELEVATION>() as u32;
        let mut bytes = 0;
        // SAFETY: the live token has TOKEN_QUERY and the output is exactly
        // one properly aligned TOKEN_ELEVATION.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenElevation,
                (&raw mut elevation).cast(),
                size,
                &mut bytes,
            )
        };
        (ok != 0 && bytes == size).then_some(elevation.TokenIsElevated != 0)
    }

    pub fn read(process: &Owner) -> Option<Self> {
        let token = Self::primary_token(process)?;
        let mut buffer = vec![0u64; 8192];
        let mut query = |class: TOKEN_INFORMATION_CLASS| {
            let mut bytes = 0;
            // SAFETY: aligned storage for the selected token information classes.
            // Consume each result before reusing the buffer. Oversize tokens fail closed.
            let ok = unsafe {
                GetTokenInformation(
                    token.as_raw_handle(),
                    class,
                    buffer.as_mut_ptr().cast(),
                    size_of_val(&buffer[..]) as u32,
                    &mut bytes,
                )
            };
            (ok != 0).then_some(buffer.as_ptr())
        };

        let mut hash = Sha256::new();
        let mut logon = None;
        let can_activate;
        // SAFETY: all pointers below are from successful GetTokenInformation
        // calls. The kernel returns the arrays and SIDs within the same buffer.
        let user = unsafe {
            if IsTokenRestricted(token.as_raw_handle()) != 0
                || *query(TokenIsAppContainer)?.cast::<u32>() != 0
                || *query(TokenSessionId)?.cast::<u32>() != process.session
            {
                return None;
            }
            let user = sid_string((*query(TokenUser)?.cast::<TOKEN_USER>()).User.Sid)?;
            hash.update(user.as_bytes());
            hash.update(process.session.to_le_bytes());
            // Per-user COM runs under the caller. Never offer a privileged
            // identity to the registered local server.
            let elevated = Self::elevated(&token)?;
            let ui_access = *query(TokenUIAccess)?.cast::<u32>();
            can_activate = process.session != 0 && !elevated && ui_access == 0;
            for class in [TokenElevationType, TokenMandatoryPolicy] {
                hash.update((*query(class)?.cast::<u32>()).to_le_bytes());
            }
            hash.update(ui_access.to_le_bytes());
            hash.update((*query(TokenVirtualizationEnabled)?.cast::<u32>()).to_le_bytes());
            let integrity = &*query(TokenIntegrityLevel)?.cast::<TOKEN_MANDATORY_LABEL>();
            hash_sid(&mut hash, integrity.Label.Sid);
            let info = &*query(TokenGroupsAndPrivileges)?.cast::<TOKEN_GROUPS_AND_PRIVILEGES>();
            if info.RestrictedSidCount != 0 || info.SidCount == 0 {
                return None;
            }
            hash.update(info.AuthenticationId.HighPart.to_le_bytes());
            hash.update(info.AuthenticationId.LowPart.to_le_bytes());
            hash.update(info.SidCount.to_le_bytes());
            for group in slice::from_raw_parts(info.Sids, info.SidCount as usize) {
                hash.update(group.Attributes.to_le_bytes());
                hash_sid(&mut hash, group.Sid);
                let mask = SE_GROUP_LOGON_ID as u32;
                if group.Attributes & mask == mask {
                    logon = Some(sid_string(group.Sid)?);
                }
            }
            if info.PrivilegeCount != 0 {
                let privileges =
                    slice::from_raw_parts(info.Privileges, info.PrivilegeCount as usize);
                for privilege in privileges {
                    hash.update(privilege.Luid.HighPart.to_le_bytes());
                    hash.update(privilege.Luid.LowPart.to_le_bytes());
                    hash.update(privilege.Attributes.to_le_bytes());
                }
            }
            user
        };
        Some(Self {
            user,
            logon: logon?,
            session: process.session,
            can_activate,
            digest: hash.finalize().into(),
        })
    }

    pub fn security(&self) -> Option<Security> {
        // Only this logon can open the object. Both ends additionally verify
        // the peer executable, user, access policy and owner before MCP starts.
        let sddl: Vec<u16> = format!("D:P(A;;GA;;;{})\0", self.logon)
            .encode_utf16()
            .collect();
        let mut descriptor = null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        (ok != 0).then(|| {
            Security(SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            })
        })
    }
}

// The caller holds the token information buffer containing this valid SID.
unsafe fn hash_sid(hash: &mut Sha256, sid: PSID) {
    hash.update(unsafe { slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize) });
}

unsafe fn sid_string(sid: PSID) -> Option<String> {
    let mut string = null_mut();
    unsafe {
        if ConvertSidToStringSidW(sid, &mut string) == 0 {
            return None;
        }
        let result = String::from_utf16(slice::from_raw_parts(string, lstrlenW(string) as usize));
        LocalFree(string.cast());
        result.ok()
    }
}

pub(super) struct Security(pub SECURITY_ATTRIBUTES);

impl Drop for Security {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0.lpSecurityDescriptor) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_elevation_from_the_current_windows_token() {
        let process = Owner::open(std::process::id()).unwrap();
        let token = Access::primary_token(&process).unwrap();
        assert!(Access::elevated(&token).is_some());
    }
}
