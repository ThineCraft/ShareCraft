//! The two Windows calls the service needs that have no safe form here: pointing standard output
//! and error at the log file, and writing to the Application event log.

#![allow(unsafe_code)]

use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};

use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
use windows_sys::Win32::System::EventLog::{
    DeregisterEventSource, EVENTLOG_ERROR_TYPE, RegisterEventSourceW, ReportEventW,
};

/// Sends everything this process prints from now on to `file`. The caller keeps `file` open for
/// as long as anything may still print to it.
pub(super) fn point_output_at(file: &File) -> std::io::Result<()> {
    for stream in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: the handle is an open one, of `file`; the call only records its value.
        if unsafe { SetStdHandle(stream, file.as_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Writes `message` as an error from `source` to the Application event log. Nothing is done if
/// the log cannot be written: there is nowhere left to say so.
pub(super) fn report_error(source: &str, message: &str) {
    let wide = |text: &str| -> Vec<u16> {
        // An event's string may not be longer than 31,839 characters, and ends at a NUL.
        text.encode_utf16()
            .take_while(|&unit| unit != 0)
            .take(31_000)
            .chain([0])
            .collect()
    };
    let (source, message) = (wide(source), wide(message));
    // SAFETY: `source` ends with a NUL and outlives the call; a null server is this computer.
    let log = unsafe { RegisterEventSourceW(null(), source.as_ptr()) };
    if log.is_null() {
        return;
    }
    let strings = [message.as_ptr()];
    // SAFETY: `log` is the open log just registered; `strings` holds the one string the count
    // says, which ends with a NUL and outlives the call; there is no identifier and no data.
    unsafe {
        ReportEventW(
            log,
            EVENTLOG_ERROR_TYPE,
            0,
            1,
            null_mut(),
            1,
            0,
            strings.as_ptr(),
            null(),
        );
        DeregisterEventSource(log);
    }
}
