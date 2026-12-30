//! Setting a folder's permissions from SDDL text (`SetNamedSecurityInfoW`), reading its access
//! list back, and whether this process is elevated. Calling Windows takes unsafe code, which the
//! crate denies everywhere else.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

use crate::settings_file::acl_windows::{Local, account_name, sid_text};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, GetTokenInformation,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_DACL_PROTECTED, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `path` as a NUL-terminated UTF-16 name.
fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    if name.iter().filter(|&&unit| unit == 0).count() > 1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(name)
}

/// The security descriptor `sddl` describes, as Windows reads it; freed when dropped.
fn descriptor(sddl: &str) -> io::Result<Local> {
    let text: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `text` is NUL-terminated and lives until the call returns; `descriptor` is valid
    // for a write, and the size is not asked for.
    let made = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            null_mut(),
        )
    };
    if made == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Local(descriptor))
}

/// Makes the folder `path` (its parent must be there) with the owner and access list of `sddl`
/// from the start, so it is never open to more. [`apply`] afterwards adds what it inherits.
pub(super) fn create(path: &Path, sddl: &str) -> io::Result<()> {
    let name = wide_path(path)?;
    let descriptor = descriptor(sddl)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    // SAFETY: `name` is NUL-terminated; `attributes` points to the live descriptor and both live
    // until the call returns.
    if unsafe { CreateDirectoryW(name.as_ptr(), &raw const attributes) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The owner of `path`: its identifier as text, and its account's name if Windows knows it.
/// The caller has checked that `path` is not a link.
pub(super) fn owner(path: &Path) -> io::Result<(String, Option<String>)> {
    let name = wide_path(path)?;
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `name` is NUL-terminated and lives until the call returns; the out pointers are
    // valid for writes, and those not asked for are null.
    let code = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &raw mut descriptor,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code.cast_signed()));
    }
    // `owner` points into the descriptor, which lives until this function returns.
    let _descriptor = Local(descriptor);
    if owner.is_null() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no owner"));
    }
    Ok((sid_text(owner)?, account_name(owner)))
}

/// Sets the access list of `path`, and its owner when `sddl` names one, to those of `sddl`. A
/// protected access list (`D:P`) drops what `path` inherited; any other keeps inheriting from
/// its folder. Windows passes the change on to what `path` holds.
pub(super) fn apply(path: &Path, sddl: &str) -> io::Result<()> {
    let name = wide_path(path)?;
    let held = descriptor(sddl)?;
    let descriptor = held.0;
    let (mut present, mut defaulted) = (0, 0);
    let mut dacl: *mut ACL = null_mut();
    // SAFETY: `descriptor` is the live descriptor made above; the out pointers are valid.
    if unsafe {
        GetSecurityDescriptorDacl(
            descriptor,
            &raw mut present,
            &raw mut dacl,
            &raw mut defaulted,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if present == 0 || dacl.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the permissions name no access list",
        ));
    }
    let mut owner: PSID = null_mut();
    // SAFETY: as above.
    if unsafe { GetSecurityDescriptorOwner(descriptor, &raw mut owner, &raw mut defaulted) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let (mut control, mut revision) = (0_u16, 0_u32);
    // SAFETY: as above.
    if unsafe { GetSecurityDescriptorControl(descriptor, &raw mut control, &raw mut revision) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut what = DACL_SECURITY_INFORMATION
        | if control & SE_DACL_PROTECTED == 0 {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        } else {
            PROTECTED_DACL_SECURITY_INFORMATION
        };
    if !owner.is_null() {
        what |= OWNER_SECURITY_INFORMATION;
    }
    // SAFETY: `name` is NUL-terminated; `owner` (null or not asked for) and `dacl` point into the
    // live descriptor; group and audit list are not set.
    let code = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            what,
            owner,
            null_mut(),
            dacl,
            null_mut(),
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code.cast_signed()));
    }
    Ok(())
}

/// The entries of `path`'s access list: identifier, access mask and flags, in order.
pub(super) fn dacl_entries(path: &Path) -> io::Result<Vec<(String, u32, u8)>> {
    let name = wide_path(path)?;
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `name` is NUL-terminated and lives until the call returns; the out pointers are
    // valid for writes, and those not asked for are null.
    let code = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &raw mut dacl,
            null_mut(),
            &raw mut descriptor,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code.cast_signed()));
    }
    let _descriptor = Local(descriptor);
    if dacl.is_null() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no access list"));
    }
    // SAFETY: `dacl` is a non-null access list inside the live descriptor.
    let count = unsafe { (*dacl).AceCount };
    let mut entries = Vec::with_capacity(usize::from(count));
    for index in 0..u32::from(count) {
        let mut entry: *mut c_void = null_mut();
        // SAFETY: `dacl` is a valid access list and `entry` is valid for a write.
        if unsafe { GetAce(dacl, index, &raw mut entry) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: every entry starts with a header, and `GetAce` returned one of this list.
        let header = unsafe { (*entry).Header };
        if header.AceType != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("an access entry of type {}", header.AceType),
            ));
        }
        // SAFETY: an entry of type 0 is laid out as `ACCESS_ALLOWED_ACE`; its identifier starts
        // at `SidStart` and lies inside the entry.
        let (mask, sid) = unsafe { ((*entry).Mask, (&raw mut (*entry).SidStart).cast()) };
        entries.push((sid_text(sid)?, mask, header.AceFlags));
    }
    Ok(entries)
}

/// Whether this process's token is elevated; false if that cannot be read.
pub(super) fn is_elevated() -> bool {
    let mut token: HANDLE = null_mut();
    // SAFETY: the current process's handle is always valid and `token` is valid for a write.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut size = 0;
    // SAFETY: `elevation` is a `TOKEN_ELEVATION`, the size passed is its own, and `size` is valid
    // for a write.
    let done = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast(),
            u32::try_from(size_of::<TOKEN_ELEVATION>()).unwrap_or(0),
            &raw mut size,
        )
    };
    // SAFETY: `token` was opened above and is not used again.
    unsafe { CloseHandle(token) };
    done != 0 && elevation.TokenIsElevated != 0
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::install_windows::{StatePart, state_sddl};
    use crate::settings_file::acl_windows::{current_user_sid, service_sid};

    // Windows reads each part's permissions text; nothing is set.
    #[test]
    fn install_windows_sddl_is_accepted_by_windows() {
        let server = service_sid("ShareCraft").unwrap();
        let postgres = service_sid("ShareCraftPostgreSQL").unwrap();
        let me = current_user_sid().unwrap();
        for part in [StatePart::Root].into_iter().chain(StatePart::INSIDE) {
            for installer in [None, Some(me.as_str())] {
                let sddl = state_sddl(part, &server, &postgres, installer);
                assert!(descriptor(&sddl).is_ok(), "{sddl}");
            }
        }
        let tls = super::super::tls_files::tls_sddl(&server);
        assert!(descriptor(&tls).is_ok(), "{tls}");
        assert!(descriptor("D:(A;;XX;;;nonsense)").is_err());
    }
}
