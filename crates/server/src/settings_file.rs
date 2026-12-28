//! The settings file the installers hand to the server (`--settings <file>`): `NAME=value`
//! lines, the format of `.env`. It holds passwords, so a file others on the machine can read is
//! refused. No error here ever shows a line or a value of the file.

use std::io::Read;
use std::path::{Path, PathBuf};

#[cfg(windows)]
mod acl_windows;

/// Why a settings file was not used. No variant holds a line or a value of the file.
#[derive(Debug, thiserror::Error)]
pub enum SettingsFileError {
    /// There is no such file.
    #[error("settings file {} does not exist", .0.display())]
    Missing(PathBuf),
    /// The file, or who may read it, could not be read.
    #[error("cannot read settings file {}: {}", .0.display(), .1)]
    Unreadable(PathBuf, std::io::ErrorKind),
    /// A line that is not `NAME=value`.
    #[error("cannot read settings file {}: line {line} is malformed", .path.display())]
    Malformed {
        /// The settings file.
        path: PathBuf,
        /// The number of the line, from 1.
        line: usize,
    },
    /// Others on the machine can read the passwords in the file.
    #[error(
        "settings file {} can be read by {who}: it holds passwords, so only its owner, the \
         service account and administrators may read it",
        .path.display()
    )]
    ReadableByOthers {
        /// The settings file.
        path: PathBuf,
        /// Who else can read it.
        who: String,
    },
}

/// Why reading `path` or its permissions failed.
fn io_error(path: &Path, error: &std::io::Error) -> SettingsFileError {
    match error.kind() {
        std::io::ErrorKind::NotFound => SettingsFileError::Missing(path.to_owned()),
        kind => SettingsFileError::Unreadable(path.to_owned(), kind),
    }
}

/// Checks that only the file's owner, the service and administrators can read `path`: on Unix
/// that its mode gives others nothing, on Windows that its access list allows no one else to
/// read it.
///
/// # Errors
/// If the file is not there, its permissions cannot be read, or others can read it.
#[cfg(unix)]
pub fn check_private(path: &Path) -> Result<(), SettingsFileError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| io_error(path, &e))?
        .permissions()
        .mode();
    if mode & 0o007 == 0 {
        return Ok(());
    }
    Err(SettingsFileError::ReadableByOthers {
        path: path.to_owned(),
        who: format!("others (mode {:04o})", mode & 0o7777),
    })
}

/// Checks that only the file's owner, the service and administrators can read `path`: on Unix
/// that its mode gives others nothing, on Windows that its access list allows no one else to
/// read it.
///
/// # Errors
/// If the file is not there, its permissions cannot be read, or others can read it.
#[cfg(windows)]
pub fn check_private(path: &Path) -> Result<(), SettingsFileError> {
    match acl_windows::other_reader(path).map_err(|e| io_error(path, &e))? {
        None => Ok(()),
        Some(who) => Err(SettingsFileError::ReadableByOthers {
            path: path.to_owned(),
            who,
        }),
    }
}

/// Sets the variables of the settings file `path` that are not set already, after
/// [`check_private`]. The format is that of `.env`; a byte-order mark and Windows line endings
/// are accepted.
///
/// # Errors
/// If [`check_private`] fails, or the file cannot be read or has a malformed line.
pub fn load(path: &Path) -> Result<(), SettingsFileError> {
    check_private(path)?;
    let text = std::fs::read_to_string(path).map_err(|e| io_error(path, &e))?;
    apply(path, &text)
}

/// Sets the unset variables named in `text`, the contents of the settings file `path`.
fn apply(path: &Path, text: &str) -> Result<(), SettingsFileError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let malformed = |line| SettingsFileError::Malformed {
        path: path.to_owned(),
        line,
    };
    // The environment cannot hold a NUL, and the panic for trying would show the value.
    if let Some(at) = text.lines().position(|line| line.contains('\0')) {
        return Err(malformed(at + 1));
    }
    let mut lines = CountedLines {
        rest: text.as_bytes(),
    };
    let loaded = dotenvy::from_read_iter(&mut lines).load();
    match loaded {
        Ok(()) => Ok(()),
        // The error holds the line, and so perhaps a password: only its number is kept. Its
        // index is a position within the line, so the number is counted here.
        Err(dotenvy::Error::LineParse(bad, _)) => {
            let read = text.len() - lines.rest.len();
            let read = text.get(..read).map_or(0, |read| read.lines().count());
            Err(malformed(
                (read + 1).saturating_sub(bad.lines().count().max(1)),
            ))
        }
        Err(dotenvy::Error::Io(e)) => Err(io_error(path, &e)),
        Err(_) => Err(SettingsFileError::Unreadable(
            path.to_owned(),
            std::io::ErrorKind::InvalidData,
        )),
    }
}

/// A reader that gives at most one line at a time, so that what has been read ends with the line
/// being parsed.
struct CountedLines<'a> {
    rest: &'a [u8],
}

impl Read for CountedLines<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let line = self
            .rest
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(self.rest.len(), |at| at + 1);
        let mut part = self.rest.get(..line).unwrap_or(self.rest);
        let count = part.read(out)?;
        self.rest = self.rest.get(count..).unwrap_or_default();
        Ok(count)
    }
}

/// Takes `--settings <file>` out of `args`, wherever it is: the file, if named, and the other
/// arguments in order.
///
/// # Errors
/// If `--settings` is the last argument, or is given twice.
pub fn split_settings_arg(args: Vec<String>) -> Result<(Option<PathBuf>, Vec<String>), String> {
    let mut path = None;
    let mut rest = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg != "--settings" {
            rest.push(arg);
            continue;
        }
        let Some(file) = args.next() else {
            return Err("--settings needs a file".to_owned());
        };
        if path.replace(PathBuf::from(file)).is_some() {
            return Err("--settings is given twice".to_owned());
        }
    }
    Ok((path, rest))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn settings_argument_is_taken_out_wherever_it_is() {
        let (path, rest) =
            split_settings_arg(args(&["--settings", "a.env", "add-user", "--email", "x"])).unwrap();
        assert_eq!(path, Some(PathBuf::from("a.env")));
        assert_eq!(rest, args(&["add-user", "--email", "x"]));
        let (path, rest) = split_settings_arg(args(&["setup", "--settings", "a.env"])).unwrap();
        assert_eq!(path, Some(PathBuf::from("a.env")));
        assert_eq!(rest, args(&["setup"]));
        let (path, rest) = split_settings_arg(args(&["rebuild"])).unwrap();
        assert_eq!(path, None);
        assert_eq!(rest, args(&["rebuild"]));
    }

    #[test]
    fn settings_argument_without_a_file_or_twice_is_refused() {
        let error = split_settings_arg(args(&["--settings"])).unwrap_err();
        assert!(error.contains("--settings needs a file"), "{error}");
        let error = split_settings_arg(args(&["--settings", "a", "--settings", "b"])).unwrap_err();
        assert!(error.contains("given twice"), "{error}");
    }

    #[test]
    fn a_parse_error_is_placed_on_the_line_it_starts_on() {
        let line = |text: &str| match apply(Path::new("s.env"), text) {
            Err(SettingsFileError::Malformed { line, .. }) => line,
            other => panic!("expected Malformed, got {other:?}"),
        };
        // No final newline, comments and blanks before, and the same text earlier in the file.
        assert_eq!(line("# bad line\r\n\r\nbad line"), 3);
        assert_eq!(line("bad line\nSHARECRAFT_P1_TEST=1\n"), 1);
        // An unterminated quote is reported where it opens, not at the end of the file.
        assert_eq!(line("\n\nSHARECRAFT_P2_TEST=\"open\nmore\nmore\n"), 3);
        // A NUL cannot be put in the environment (and std's panic would show the value).
        assert_eq!(line("# c\nSHARECRAFT_P3_TEST=a\0b\n"), 2);
    }
}
