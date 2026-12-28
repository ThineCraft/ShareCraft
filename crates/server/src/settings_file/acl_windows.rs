//! Who may read a file, from its access list (`GetNamedSecurityInfoW`). Reading only: nothing
//! here changes a permission. Calling Windows takes unsafe code, which the crate denies
//! everywhere else.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, GENERIC_ALL, GENERIC_READ, HANDLE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetTokenInformation,
    INHERIT_ONLY_ACE, LookupAccountSidW, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::FILE_READ_DATA;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// The two kinds of entry of a file's access list that allow something; both are laid out as
/// [`ACCESS_ALLOWED_ACE`].
const ALLOWED: u8 = 0;
const ALLOWED_CALLBACK: u8 = 9;

/// Memory Windows allocated, freed when dropped.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer is null or was returned by a call documented to be freed with
        // `LocalFree`, and nothing uses it after this.
        unsafe { LocalFree(self.0) };
    }
}

/// The name of an account other than SYSTEM, Administrators, a Windows service, the file's
/// owner and the user of this process that may read `path`, if there is one.
///
/// # Errors
/// If the file's access list or this process's user cannot be read.
pub(super) fn other_reader(path: &Path) -> io::Result<Option<String>> {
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
    let user = current_user()?;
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
        // An inherit-only entry is for what a folder holds, not for this file.
        if !matches!(header.AceType, ALLOWED | ALLOWED_CALLBACK)
            || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
        {
            continue;
        }
        // SAFETY: an entry of these two types is laid out as `ACCESS_ALLOWED_ACE`.
        let mask = unsafe { (*entry).Mask };
        if mask & (FILE_READ_DATA | GENERIC_READ | GENERIC_ALL) == 0 {
            continue;
        }
        // SAFETY: the account's identifier starts at `SidStart` and lies inside the entry.
        let sid: PSID = unsafe { &raw mut (*entry).SidStart }.cast();
        // SAFETY: `sid`, `owner` and the user's identifier are valid and live; `EqualSid` only
        // reads them.
        let same = |other: PSID| !other.is_null() && unsafe { EqualSid(sid, other) } != 0;
        if same(owner) || same(user.sid()) {
            continue;
        }
        let text = sid_text(sid)?;
        // SYSTEM, Administrators, creator owner, and the accounts of services (NT SERVICE\…).
        if matches!(text.as_str(), "S-1-5-18" | "S-1-5-32-544" | "S-1-3-0")
            || text.starts_with("S-1-5-80-")
        {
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

/// The identifier as text (`S-1-5-18`).
fn sid_text(sid: PSID) -> io::Result<String> {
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
fn account_name(sid: PSID) -> Option<String> {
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
