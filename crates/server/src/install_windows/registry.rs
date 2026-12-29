//! Reading what bringing over needs from Windows: an account's identifier from its name, and the
//! text values of a key in a signed-in user's part of the registry (`HKEY_USERS\<SID>`): the
//! user's own environment variables and shell folders. Reading only: nothing here changes the
//! registry. Calling Windows takes unsafe code, which the crate denies everywhere else.

#![allow(unsafe_code)]

use std::io;
use std::ptr::{null, null_mut};

use crate::settings_file::acl_windows::sid_text;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, WIN32_ERROR,
};
use windows_sys::Win32::Security::{LookupAccountNameW, PSID};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_USERS, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegEnumValueW, RegOpenKeyExW,
};

/// `text` as a NUL-terminated UTF-16 string; a NUL inside is refused.
fn wide(text: &str) -> io::Result<Vec<u16>> {
    if text.contains('\0') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(text.encode_utf16().chain([0]).collect())
}

fn os_error(code: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(code.cast_signed())
}

/// The identifier (`S-1-5-21-…`) of the account `name` (`user`, `DOMAIN\user` or
/// `user@domain`).
///
/// # Errors
/// If Windows knows no such account.
pub(super) fn account_sid(name: &str) -> io::Result<String> {
    let account = wide(name)?;
    // An identifier is at most 68 bytes; this is aligned for one.
    let mut sid = [0_u64; 16];
    let mut sid_size = u32::try_from(size_of_val(&sid)).unwrap_or(0);
    let mut domain = [0_u16; 257];
    let mut domain_length = 257_u32;
    let mut kind = 0;
    // SAFETY: `account` is NUL-terminated and lives until the call returns; both buffers hold
    // the sizes passed with them; a null system name asks this computer.
    let found = unsafe {
        LookupAccountNameW(
            null(),
            account.as_ptr(),
            sid.as_mut_ptr().cast(),
            &raw mut sid_size,
            domain.as_mut_ptr(),
            &raw mut domain_length,
            &raw mut kind,
        )
    };
    if found == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid: PSID = sid.as_mut_ptr().cast();
    sid_text(sid)
}

/// An open registry key, closed when dropped.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key was opened by RegOpenKeyExW and is closed only here.
        unsafe { RegCloseKey(self.0) };
    }
}

/// Opens `path` below `parent` to read it; `None` when it is not there.
fn open(parent: HKEY, path: &str) -> io::Result<Option<Key>> {
    let name = wide(path)?;
    let mut key: HKEY = null_mut();
    // SAFETY: `name` is NUL-terminated and lives until the call returns; `key` is valid for a
    // write.
    let code = unsafe { RegOpenKeyExW(parent, name.as_ptr(), 0, KEY_READ, &raw mut key) };
    match code {
        ERROR_SUCCESS => Ok(Some(Key(key))),
        ERROR_FILE_NOT_FOUND => Ok(None),
        code => Err(os_error(code)),
    }
}

/// The text values (`REG_SZ` and `REG_EXPAND_SZ`, the latter not expanded) of the key `path` in
/// the part of the registry of the user `sid`, by name. `None` when that user's part is not
/// loaded (the user is not signed in); an empty list when the user has no such key.
///
/// # Errors
/// If the registry cannot be read.
pub(super) fn user_values(sid: &str, path: &str) -> io::Result<Option<Vec<(String, String)>>> {
    if sid.contains('\\') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let Some(user) = open(HKEY_USERS, sid)? else {
        return Ok(None);
    };
    let Some(key) = open(user.0, path)? else {
        return Ok(Some(Vec::new()));
    };
    let mut values = Vec::new();
    let mut name = vec![0_u16; 16_384];
    let mut data = vec![0_u16; 2_048];
    let mut index = 0;
    loop {
        let mut name_length = u32::try_from(name.len()).unwrap_or(0);
        let mut data_size = u32::try_from(data.len() * 2).unwrap_or(0);
        let mut kind = 0;
        // SAFETY: both buffers hold the sizes passed with them (in units and bytes), and the
        // other out pointers are valid for writes.
        let code = unsafe {
            RegEnumValueW(
                key.0,
                index,
                name.as_mut_ptr(),
                &raw mut name_length,
                null(),
                &raw mut kind,
                data.as_mut_ptr().cast(),
                &raw mut data_size,
            )
        };
        match code {
            ERROR_SUCCESS => {}
            ERROR_NO_MORE_ITEMS => return Ok(Some(values)),
            ERROR_MORE_DATA => {
                // The value is longer than the buffer: grow it and read the same value again.
                let units = (data_size as usize).div_ceil(2).max(data.len() * 2);
                data = vec![0; units];
                continue;
            }
            code => return Err(os_error(code)),
        }
        index += 1;
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            continue;
        }
        let value_name =
            String::from_utf16_lossy(name.get(..name_length as usize).unwrap_or_default());
        let units = (data_size as usize / 2).min(data.len());
        let text = data.get(..units).unwrap_or_default();
        // The stored text usually ends with its NUL.
        let end = text
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(text.len());
        let value = String::from_utf16_lossy(text.get(..end).unwrap_or_default());
        values.push((value_name, value));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::settings_file::acl_windows::current_user_sid;

    #[test]
    fn install_windows_the_signed_in_users_variables_are_read() {
        // Reading only: the current user's part of the registry is always loaded.
        let sid = current_user_sid().unwrap();
        let folders = user_values(
            &sid,
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders",
        )
        .unwrap()
        .unwrap();
        assert!(
            folders.iter().any(|(name, _)| name == "AppData"),
            "{folders:?}"
        );
        assert!(user_values(&sid, "Environment").unwrap().is_some());
        assert!(user_values(&sid, r"Software\ShareCraft\NoSuchKey").unwrap() == Some(Vec::new()));
        assert_eq!(
            user_values("S-1-5-21-1-2-3-999999", "Environment").unwrap(),
            None
        );
    }

    #[test]
    fn install_windows_an_account_is_found_by_its_name() {
        assert_eq!(account_sid("SYSTEM").unwrap(), "S-1-5-18");
        assert!(account_sid("no-such-account-of-sharecraft").is_err());
    }
}
