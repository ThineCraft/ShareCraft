//! Who may read a file, from its access list (`GetNamedSecurityInfoW`). Reading only: nothing
//! here changes a permission. Calling Windows takes unsafe code, which the crate denies
//! everywhere else.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

// The account of the service the installer makes may read the file.
use crate::service_windows::SERVICE_NAME;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, GENERIC_ALL, GENERIC_READ, HANDLE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, GetAce, GetTokenInformation,
    INHERIT_ONLY_ACE, LookupAccountSidW, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_READ_DATA, WRITE_DAC, WRITE_OWNER};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// What an entry of a file's access list does, by its type.
#[derive(Debug, PartialEq, Eq)]
enum EntryKind {
    /// Allows, and is laid out as [`ACCESS_ALLOWED_ACE`] (types 0 and 9).
    Allows,
    /// Denies, audits or labels: gives no one anything.
    GivesNothing,
    /// Allows in a form not read here (compound and object entries), or a type not known.
    Unknown,
}

fn entry_kind(ace_type: u8) -> EntryKind {
    match ace_type {
        0 | 9 => EntryKind::Allows,
        1..=3 | 6..=8 | 10 | 12..=21 => EntryKind::GivesNothing,
        _ => EntryKind::Unknown,
    }
}

/// The identifier of the account of the service `name` (`NT SERVICE\name`), known from the name
/// alone, so the check works before the service is installed: `S-1-5-80-` and the SHA-1 of the
/// upper-case name in UTF-16LE, as five numbers.
pub(crate) fn service_sid(name: &str) -> io::Result<String> {
    let bytes: Vec<u8> = name
        .to_uppercase()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(&bytes);
    let digest = hasher.try_finalize().map_err(io::Error::other)?;
    let mut sid = "S-1-5-80".to_owned();
    for part in digest.as_bytes().as_chunks::<4>().0 {
        let part = u32::from_le_bytes(*part);
        sid = format!("{sid}-{part}");
    }
    Ok(sid)
}

/// Whether `sid` may own or read the file: SYSTEM, Administrators, ShareCraft's service, the
/// user of this process or one of the accounts `also` (identifiers as text).
fn may_read(sid: &str, service: &str, user: &str, also: &[String]) -> bool {
    matches!(sid, "S-1-5-18" | "S-1-5-32-544")
        || sid == service
        || sid == user
        || also.iter().any(|other| other == sid)
}

/// Memory Windows allocated, freed when dropped.
pub(crate) struct Local(pub(crate) *mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer is null or was returned by a call documented to be freed with
        // `LocalFree`, and nothing uses it after this.
        unsafe { LocalFree(self.0) };
    }
}

/// Who else than SYSTEM, Administrators, ShareCraft's service, the user of this process and the
/// accounts `also` (identifiers as text) owns or may read `path` (or change who may), if anyone
/// does. For a `folder`, entries that only what it holds inherits count too: files made in it
/// later would be readable by them.
///
/// # Errors
/// If the file's access list or this process's user cannot be read.
pub(crate) fn other_reader(
    path: &Path,
    folder: bool,
    also: &[String],
) -> io::Result<Option<String>> {
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    if name.iter().filter(|&&unit| unit == 0).count() > 1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut owner: PSID = null_mut();
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `name` is a NUL-terminated UTF-16 buffer that lives until the call returns, the
    // out pointers are valid for writes, and the two not asked for are null.
    let code = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut owner,
            null_mut(),
            &raw mut dacl,
            null_mut(),
            &raw mut descriptor,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code.cast_signed()));
    }
    // `owner` and `dacl` point into the descriptor, which lives until this function returns.
    let _descriptor = Local(descriptor);
    // No access list at all lets everyone do everything.
    if dacl.is_null() {
        return Ok(Some("Everyone".to_owned()));
    }
    let user = sid_text(current_user()?.sid())?;
    let service = service_sid(SERVICE_NAME)?;
    // The owner may always change who can read the file.
    if owner.is_null() {
        return Ok(Some("an unknown owner".to_owned()));
    }
    let owner_text = sid_text(owner)?;
    if !may_read(&owner_text, &service, &user, also) {
        return Ok(Some(account_name(owner).unwrap_or(owner_text)));
    }
    // SAFETY: `dacl` is a non-null access list inside the live descriptor.
    let count = unsafe { (*dacl).AceCount };
    for index in 0..u32::from(count) {
        let mut entry: *mut c_void = null_mut();
        // SAFETY: `dacl` is a valid access list and `entry` is valid for a write.
        if unsafe { GetAce(dacl, index, &raw mut entry) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: every entry starts with a header, and `GetAce` returned one of this list.
        let header = unsafe { (*entry).Header };
        // An inherit-only entry is for what a folder holds, not for this file; for a folder it
        // is checked, so nothing made in it later is readable by others.
        if !folder && u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        match entry_kind(header.AceType) {
            EntryKind::Allows => {}
            EntryKind::GivesNothing => continue,
            EntryKind::Unknown => {
                return Ok(Some(format!(
                    "an access entry of type {} that is not understood",
                    header.AceType
                )));
            }
        }
        // SAFETY: an entry of these two types is laid out as `ACCESS_ALLOWED_ACE`.
        let mask = unsafe { (*entry).Mask };
        // Who may change the permissions or the owner can give themselves reading.
        if mask & (FILE_READ_DATA | GENERIC_READ | GENERIC_ALL | WRITE_DAC | WRITE_OWNER) == 0 {
            continue;
        }
        // SAFETY: the account's identifier starts at `SidStart` and lies inside the entry.
        let sid: PSID = unsafe { &raw mut (*entry).SidStart }.cast();
        let text = sid_text(sid)?;
        // Creator owner stands for the owner, checked above.
        if text == "S-1-3-0" || may_read(&text, &service, &user, also) {
            continue;
        }
        return Ok(Some(account_name(sid).unwrap_or(text)));
    }
    Ok(None)
}
/// The user this process runs as: the answer of `GetTokenInformation`, in a buffer aligned for
/// [`TOKEN_USER`].
struct User(Vec<u64>);

impl User {
    fn sid(&self) -> PSID {
        // SAFETY: the buffer holds a `TOKEN_USER` written by Windows and is aligned for it; its
        // identifier points into the same buffer.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
}

fn current_user() -> io::Result<User> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the current process's handle is always valid and `token` is valid for a write.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut size = 0;
    // SAFETY: asking for the size alone; nothing is written but `size`.
    unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &raw mut size) };
    let mut buffer = vec![0_u64; (size as usize).div_ceil(8).max(1)];
    // SAFETY: the buffer is at least `size` bytes, valid for writes.
    let done = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &raw mut size,
        )
    };
    let result = if done == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(User(buffer))
    };
    // SAFETY: `token` was opened above and is not used again.
    unsafe { CloseHandle(token) };
    result
}

/// The identifier of the user this process runs as, as text.
///
/// # Errors
/// If the process's token cannot be read.
pub(crate) fn current_user_sid() -> io::Result<String> {
    sid_text(current_user()?.sid())
}

/// The identifier as text (`S-1-5-18`).
pub(crate) fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text: *mut u16 = null_mut();
    // SAFETY: `sid` is a valid identifier and `text` is valid for a write.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _text = Local(text.cast());
    let mut length = 0;
    // SAFETY: the call returned a NUL-terminated string, which is read up to its NUL.
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: the `length` units before the NUL are initialised and live.
    Ok(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(text, length)
    }))
}

/// The account's name (`BUILTIN\Users`), if Windows knows it.
pub(crate) fn account_name(sid: PSID) -> Option<String> {
    let mut name = [0_u16; 257];
    let mut domain = [0_u16; 257];
    let (mut name_length, mut domain_length) = (257_u32, 257_u32);
    let mut kind = 0;
    // SAFETY: both buffers hold the number of units passed with them, `sid` is a valid
    // identifier, and a null system name asks this computer.
    let found = unsafe {
        LookupAccountSidW(
            std::ptr::null(),
            sid,
            name.as_mut_ptr(),
            &raw mut name_length,
            domain.as_mut_ptr(),
            &raw mut domain_length,
            &raw mut kind,
        )
    };
    if found == 0 {
        return None;
    }
    let name = String::from_utf16_lossy(name.get(..name_length as usize)?);
    let domain = String::from_utf16_lossy(domain.get(..domain_length as usize)?);
    Some(if domain.is_empty() {
        name
    } else {
        format!("{domain}\\{name}")
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// What `sc showsid ShareCraft` prints.
    const SHARECRAFT: &str = "S-1-5-80-2938993308-571709103-31469388-2116614626-620034349";

    #[test]
    fn the_service_sid_is_computed_from_the_name() {
        assert_eq!(service_sid(SERVICE_NAME).unwrap(), SHARECRAFT);
    }

    #[test]
    fn only_system_administrators_the_service_and_the_process_user_may_read() {
        let user = "S-1-5-21-1-2-3-1001";
        for sid in ["S-1-5-18", "S-1-5-32-544", SHARECRAFT, user] {
            assert!(may_read(sid, SHARECRAFT, user, &[]), "{sid}");
        }
        for sid in [
            "S-1-1-0",
            "S-1-5-32-545",
            "S-1-5-80-0",
            "S-1-5-80-3951239711-1671533544-1416304335-3763227691-3930497994",
            "S-1-5-21-1-2-3-1002",
        ] {
            assert!(!may_read(sid, SHARECRAFT, user, &[]), "{sid}");
        }
    }

    // Final review C1: the cluster's folder also lets PostgreSQL's service in, and only it.
    #[test]
    fn accounts_given_may_read_too_and_no_others() {
        let user = "S-1-5-21-1-2-3-1001";
        let postgres = service_sid("ShareCraftPostgreSQL").unwrap();
        let also = [postgres.clone()];
        assert!(!may_read(&postgres, SHARECRAFT, user, &[]));
        assert!(may_read(&postgres, SHARECRAFT, user, &also));
        assert!(!may_read("S-1-5-32-545", SHARECRAFT, user, &also));
    }

    #[test]
    fn allowing_entries_of_other_types_are_not_passed_over() {
        for ace_type in [4, 5, 11, 22, 255] {
            assert_eq!(entry_kind(ace_type), EntryKind::Unknown, "{ace_type}");
        }
        for ace_type in [0, 9] {
            assert_eq!(entry_kind(ace_type), EntryKind::Allows, "{ace_type}");
        }
        for ace_type in [1, 2, 6, 10, 12, 17] {
            assert_eq!(entry_kind(ace_type), EntryKind::GivesNothing, "{ace_type}");
        }
    }
}
