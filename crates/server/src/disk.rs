//! How much room a disk has: the data folder's disk is asked before a SharePoint library is
//! made read and write, because such a library holds its files here.
//!
//! On Windows the answer comes from `GetDiskFreeSpaceExW` (the bytes free to the account the
//! server runs as, quotas counted); elsewhere from `df -Pk`. The one Windows call is the only
//! place besides [`crate::share_login`] that allows unsafe code.

use std::io;
use std::path::Path;

use crate::AppState;

/// The bytes free on the disk that holds `path`, to the account the server runs as.
///
/// # Errors
/// When the disk cannot be asked, or `df` answers something that is not a table of numbers.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    free_bytes_of(path)
}

#[cfg(windows)]
fn free_bytes_of(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    windows_free(&wide)
}

/// The one unsafe call: `GetDiskFreeSpaceExW` on a NUL-ended wide path.
#[cfg(windows)]
#[allow(unsafe_code)]
fn windows_free(wide: &[u16]) -> io::Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    debug_assert_eq!(wide.last(), Some(&0), "the path must end with a NUL");
    let mut available: u64 = 0;
    // SAFETY: `wide` is NUL-ended (the caller adds the NUL) and outlives the call; the first
    // output points at a live `u64` and the other two are null, which the function allows.
    let done = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if done == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(available)
    }
}

#[cfg(not(windows))]
fn free_bytes_of(path: &Path) -> io::Result<u64> {
    let output = std::process::Command::new("df")
        .arg("-Pk")
        .arg(path)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("df could not read the disk"));
    }
    parse_df(&String::from_utf8_lossy(&output.stdout))
}

/// The available column of the row `df -Pk` printed, in bytes.
#[cfg(not(windows))]
fn parse_df(text: &str) -> io::Result<u64> {
    text.lines()
        .nth(1)
        .and_then(|row| row.split_whitespace().nth(3))
        .and_then(|kib| kib.parse::<u64>().ok())
        .map(|kib| kib.saturating_mul(1024))
        .ok_or_else(|| io::Error::other("df gave no free space"))
}

impl AppState {
    /// Makes [`AppState::free_bytes_of_data`] answer `bytes` (`None`: ask the disk again). For
    /// tests.
    #[doc(hidden)]
    pub fn set_free_bytes_for_tests(&self, bytes: Option<u64>) {
        *self
            .shared
            .free_bytes_for_tests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = bytes;
    }

    /// The bytes free on the disk of `config.data_dir`.
    ///
    /// # Errors
    /// As [`free_bytes`].
    pub(crate) async fn free_bytes_of_data(&self) -> io::Result<u64> {
        let told = *self
            .shared
            .free_bytes_for_tests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(bytes) = told {
            return Ok(bytes);
        }
        let path = self.config().data_dir.clone();
        tokio::task::spawn_blocking(move || free_bytes(&path))
            .await
            .map_err(io::Error::other)?
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn free_bytes_of_temp_dir_is_positive() {
        let free = free_bytes(&std::env::temp_dir()).unwrap();
        assert!(free > 0, "the temporary folder's disk has room");
    }

    #[test]
    fn a_folder_that_is_not_there_is_an_error() {
        let missing = std::env::temp_dir().join("sharecraft-no-such-folder-8c1f0e5a/inside");
        assert!(free_bytes(&missing).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn df_columns_are_read_in_kibibytes() {
        let table = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                     /dev/sda1 1000 400 600 40% /\n";
        assert_eq!(parse_df(table).unwrap(), 600 * 1024);
        assert!(parse_df("Filesystem\n").is_err());
    }
}
