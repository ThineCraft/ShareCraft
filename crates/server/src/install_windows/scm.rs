//! The Windows calls the services need that `windows-service` does not make in the form needed:
//! making a service and changing its command line, account and display name with the command
//! line taken exactly as given (`windows-service` quotes only paths with spaces), and the event
//! source key in the registry (ruling Q12). Calling Windows takes unsafe code, which the crate
//! denies everywhere else.

#![allow(unsafe_code)]

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegSetValueExW,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfigW, CloseServiceHandle, CreateServiceW, OpenSCManagerW, SC_HANDLE,
    SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE, SERVICE_AUTO_START, SERVICE_ERROR_NORMAL,
    SERVICE_NO_CHANGE, SERVICE_QUERY_STATUS, SERVICE_WIN32_OWN_PROCESS,
};

/// The event types the source writes: error, warning and information.
const TYPES_SUPPORTED: u32 = 7;

/// `text` as a NUL-terminated UTF-16 string; a NUL inside is refused.
fn wide(text: &str) -> io::Result<Vec<u16>> {
    if text.contains('\0') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(text.encode_utf16().chain([0]).collect())
}

/// `names` as Windows takes a list of dependencies: each name ends with a NUL, and the list with
/// one more. An empty list is an empty string: no dependencies.
fn wide_list(names: &[String]) -> io::Result<Vec<u16>> {
    let mut list = Vec::new();
    for name in names {
        list.extend(wide(name)?);
    }
    list.push(0);
    Ok(list)
}

/// A handle of the service manager or of a service, closed when dropped.
struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is an open one, from OpenSCManagerW or CreateServiceW, and is
        // closed only here.
        unsafe { CloseServiceHandle(self.0) };
    }
}

/// What a service is made with or changed to: each `None` is left as it is.
pub(super) struct Settings<'a> {
    pub command_line: Option<&'a str>,
    pub account: Option<&'a str>,
    pub display_name: Option<&'a str>,
    pub dependencies: Option<&'a [String]>,
    /// Started automatically with Windows; `false` leaves the start type as it is.
    pub automatic: bool,
}

/// Makes the service `name`, run in its own process, started automatically, with every field
/// of `settings` (all must be given). A virtual account (`NT SERVICE\<name>`) takes no password.
pub(super) fn create(name: &str, settings: &Settings<'_>) -> io::Result<()> {
    let (Some(command_line), Some(account), Some(display_name), Some(dependencies)) = (
        settings.command_line,
        settings.account,
        settings.display_name,
        settings.dependencies,
    ) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let (name, command_line, account, display_name, dependencies) = (
        wide(name)?,
        wide(command_line)?,
        wide(account)?,
        wide(display_name)?,
        wide_list(dependencies)?,
    );
    // SAFETY: null names this computer and its active database.
    let manager = unsafe {
        OpenSCManagerW(
            null(),
            null(),
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
        )
    };
    if manager.is_null() {
        return Err(io::Error::last_os_error());
    }
    let manager = Handle(manager);
    // SAFETY: the manager handle is open; every string is NUL-terminated (the dependencies
    // doubly) and lives until the call returns; no group, no tag and no password.
    let service = unsafe {
        CreateServiceW(
            manager.0,
            name.as_ptr(),
            display_name.as_ptr(),
            SERVICE_QUERY_STATUS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            command_line.as_ptr(),
            null(),
            null_mut(),
            dependencies.as_ptr(),
            account.as_ptr(),
            null(),
        )
    };
    if service.is_null() {
        return Err(io::Error::last_os_error());
    }
    drop(Handle(service));
    Ok(())
}

/// Changes the service whose open handle is `service` (opened with change rights) as
/// `settings` says. The password is never set: a virtual account takes none.
pub(super) fn change(service: SC_HANDLE, settings: &Settings<'_>) -> io::Result<()> {
    let text = |value: Option<&str>| value.map(wide).transpose();
    let command_line = text(settings.command_line)?;
    let account = text(settings.account)?;
    let display_name = text(settings.display_name)?;
    let dependencies = settings.dependencies.map(wide_list).transpose()?;
    let pointer = |value: &Option<Vec<u16>>| value.as_ref().map_or(null(), |v| v.as_ptr());
    // SAFETY: `service` is an open handle the caller holds for the call; every string given is
    // NUL-terminated (the dependencies doubly) and lives until the call returns; null leaves a
    // field as it is.
    let changed = unsafe {
        ChangeServiceConfigW(
            service,
            SERVICE_NO_CHANGE,
            if settings.automatic {
                SERVICE_AUTO_START
            } else {
                SERVICE_NO_CHANGE
            },
            SERVICE_NO_CHANGE,
            pointer(&command_line),
            null(),
            null_mut(),
            pointer(&dependencies),
            pointer(&account),
            null(),
            pointer(&display_name),
        )
    };
    if changed == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The error for the registry's answer `code`.
fn registry(code: WIN32_ERROR) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(
            i32::try_from(code).unwrap_or(i32::MAX),
        ))
    }
}

/// Registers the Application event log source under `key` (below `HKEY_LOCAL_MACHINE`) with the
/// message file `message_file` (expanded by Windows when read), or sets it again.
pub(super) fn set_event_source(key: &str, message_file: &str) -> io::Result<()> {
    let (key, message_file) = (wide(key)?, wide(message_file)?);
    let mut opened: HKEY = null_mut();
    // SAFETY: `key` is NUL-terminated and lives until the call returns; `opened` is valid for a
    // write; no class, no security attributes, and the disposition is not asked for.
    registry(unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            null(),
            &raw mut opened,
            null_mut(),
        )
    })?;
    let set = (|| {
        let file_bytes = u32::try_from(message_file.len() * 2)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let value_name = wide("EventMessageFile")?;
        // SAFETY: `opened` is the key just opened for setting values; the data is the
        // NUL-terminated string, `file_bytes` long, and lives until the call returns.
        registry(unsafe {
            RegSetValueExW(
                opened,
                value_name.as_ptr(),
                0,
                REG_EXPAND_SZ,
                message_file.as_ptr().cast(),
                file_bytes,
            )
        })?;
        let value_name = wide("TypesSupported")?;
        let types = TYPES_SUPPORTED.to_ne_bytes();
        // SAFETY: as above; the data is the four bytes of a DWORD.
        registry(unsafe {
            RegSetValueExW(opened, value_name.as_ptr(), 0, REG_DWORD, types.as_ptr(), 4)
        })
    })();
    // SAFETY: `opened` is open and closed only here.
    unsafe { RegCloseKey(opened) };
    set
}

/// Removes the key `key` (below `HKEY_LOCAL_MACHINE`, with no keys under it). `false` if it was
/// not there.
pub(super) fn remove_key(key: &str) -> io::Result<bool> {
    let key = wide(key)?;
    // SAFETY: `key` is NUL-terminated and lives until the call returns.
    let code = unsafe { RegDeleteKeyW(HKEY_LOCAL_MACHINE, key.as_ptr()) };
    if code == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    registry(code).map(|()| true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn install_windows_dependencies_are_a_double_nul_list() {
        let list = wide_list(&["A".to_owned(), "BC".to_owned()]).unwrap();
        assert_eq!(list, [65, 0, 66, 67, 0, 0]);
        assert_eq!(wide_list(&[]).unwrap(), [0]);
        assert!(wide_list(&["A\0B".to_owned()]).is_err());
    }
}
