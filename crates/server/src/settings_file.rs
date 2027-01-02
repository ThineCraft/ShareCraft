//! The settings file the installers hand to the server (`--settings <file>`): `NAME=value`
//! lines, the format of `.env`. It holds passwords, so a file others on the machine can read is
//! refused. No error here ever shows a line or a value of the file.

use std::io::Read;
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub(crate) mod acl_windows;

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
    /// Others on the machine can read the passwords in the file, or own it.
    #[error(
        "settings file {} can be read by {who}: it holds passwords, so only the service account \
         and administrators may read or own it",
        .path.display()
    )]
    ReadableByOthers {
        /// The settings file.
        path: PathBuf,
        /// Who else can read or owns it.
        who: String,
    },
    /// A value that cannot be written as one `NAME=value` line. Only the name is kept.
    #[error(
        "{0} cannot be written to the settings file: its value holds a single quote or a line \
         break"
    )]
    BadValue(String),
    /// The `sharecraft` group exists, but the file could not be given to `root:sharecraft`.
    #[error(
        "cannot give settings file {} to root:sharecraft, so the service could not read it: run \
         setup as root",
        .0.display()
    )]
    NotSharedWithService(PathBuf),
    /// The file, or its temporary copy, could not be written.
    #[error("cannot write settings file {}: {}", .0.display(), .1)]
    Unwritable(PathBuf, std::io::ErrorKind),
}

/// Why reading `path` or its permissions failed.
fn io_error(path: &Path, error: &std::io::Error) -> SettingsFileError {
    match error.kind() {
        std::io::ErrorKind::NotFound => SettingsFileError::Missing(path.to_owned()),
        kind => SettingsFileError::Unreadable(path.to_owned(), kind),
    }
}

/// Checks that only the service and administrators (and the user running this) own and can read
/// `path`: on Unix by its owner, group and mode, on Windows by its owner and access list.
///
/// # Errors
/// If the file is not there, its permissions cannot be read, or others own or can read it.
pub fn check_private(path: &Path) -> Result<(), SettingsFileError> {
    match other_reader(path).map_err(|e| io_error(path, &e))? {
        None => Ok(()),
        Some(who) => Err(SettingsFileError::ReadableByOthers {
            path: path.to_owned(),
            who,
        }),
    }
}

/// Who else than the service, administrators and the user running this owns or can read the
/// file or folder `path`, if anyone: on Unix by its owner, group and mode, on Windows by its
/// owner and access list (for a folder, also the entries only what it holds inherits).
///
/// # Errors
/// If `path` is not there or its permissions cannot be read.
#[cfg(unix)]
pub fn other_reader(path: &Path) -> std::io::Result<Option<String>> {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::metadata(path)?;
    // The owner of `/proc/self` is the user this process runs as; if it cannot be read, only
    // root's files pass.
    let running = std::fs::metadata("/proc/self").ok().map(|own| own.uid());
    let users = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
    Ok(unix_reader(
        (file.uid(), file.gid(), file.mode()),
        running,
        &users,
        &groups,
    ))
}

/// Who else than root, the user `running` this and (for its group bits) the groups root and
/// `sharecraft` the owner, group and mode of a file let at it. `users` and `groups` are the
/// text of `/etc/passwd` and `/etc/group`.
#[cfg(any(unix, test))]
fn unix_reader(
    (uid, gid, mode): (u32, u32, u32),
    running: Option<u32>,
    users: &str,
    groups: &str,
) -> Option<String> {
    if mode & 0o007 != 0 {
        return Some(format!("others (mode {:04o})", mode & 0o7777));
    }
    if uid != 0 && Some(uid) != running {
        let name = entries(users).find(|&(_, id)| id == uid);
        return Some(name.map_or_else(
            || format!("its owner, user {uid}"),
            |(name, _)| format!("its owner, {name}"),
        ));
    }
    let service = entries(groups).find(|&(name, _)| name == "sharecraft");
    if mode & 0o070 != 0 && gid != 0 && service.is_none_or(|(_, id)| id != gid) {
        let name = entries(groups).find(|&(_, id)| id == gid);
        return Some(name.map_or_else(
            || format!("group {gid} (mode {:04o})", mode & 0o7777),
            |(name, _)| format!("group {name} (mode {:04o})", mode & 0o7777),
        ));
    }
    None
}

/// The name and number of each line of `/etc/passwd` or `/etc/group` (`name:x:number:…`).
#[cfg(any(unix, test))]
fn entries(text: &str) -> impl Iterator<Item = (&str, u32)> {
    text.lines().filter_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let id = fields.nth(1)?.parse().ok()?;
        Some((name, id))
    })
}

/// Who else than the service, administrators and the user running this owns or can read the
/// file or folder `path`, if anyone: on Unix by its owner, group and mode, on Windows by its
/// owner and access list (for a folder, also the entries only what it holds inherits).
///
/// # Errors
/// If `path` is not there or its permissions cannot be read.
#[cfg(windows)]
pub fn other_reader(path: &Path) -> std::io::Result<Option<String>> {
    let folder = std::fs::metadata(path)?.is_dir();
    acl_windows::other_reader(path, folder, &[])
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
    loaded.map_err(|error| parse_error(path, text, lines.rest.len(), error))
}

/// The error for `error`, met while parsing `text` (the settings file `path`) with `unread`
/// bytes of it not read yet. The error holds the line, and so perhaps a password: only its
/// number is kept. Its index is a position within the line, so the number is counted here.
fn parse_error(path: &Path, text: &str, unread: usize, error: dotenvy::Error) -> SettingsFileError {
    match error {
        dotenvy::Error::LineParse(bad, _) => {
            let read = text.len().saturating_sub(unread);
            let read = text.get(..read).map_or(0, |read| read.lines().count());
            SettingsFileError::Malformed {
                path: path.to_owned(),
                line: (read + 1).saturating_sub(bad.lines().count().max(1)),
            }
        }
        dotenvy::Error::Io(e) => io_error(path, &e),
        _ => SettingsFileError::Unreadable(path.to_owned(), std::io::ErrorKind::InvalidData),
    }
}

/// The settings in `text`, the contents of the settings file `path`, in file order, without
/// touching the environment. A byte-order mark and Windows line endings are accepted.
///
/// # Errors
/// `Malformed` for a line that is not `NAME=value`, naming only its number.
pub fn parse_values(path: &Path, text: &str) -> Result<Vec<(String, String)>, SettingsFileError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Some(at) = text.lines().position(|line| line.contains('\0')) {
        return Err(SettingsFileError::Malformed {
            path: path.to_owned(),
            line: at + 1,
        });
    }
    let mut lines = CountedLines {
        rest: text.as_bytes(),
    };
    let mut values = Vec::new();
    let mut iter = dotenvy::from_read_iter(&mut lines);
    loop {
        let item = iter.next();
        match item {
            None => return Ok(values),
            Some(Ok(pair)) => values.push(pair),
            Some(Err(error)) => {
                drop(iter);
                return Err(parse_error(path, text, lines.rest.len(), error));
            }
        }
    }
}

/// The value of `name` in `values` (as [`parse_values`] gives them): the first, as loading
/// the file would set it.
#[must_use]
pub fn value_of<'a>(values: &'a [(String, String)], name: &str) -> Option<&'a str> {
    values
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// Changes the settings file `path` (a missing file counts as empty): sets each name given a
/// value, removes each given `None`, and keeps every other line as it is. See [`updated_text`]
/// and [`write`].
///
/// # Errors
/// If the file cannot be read or written, or a value cannot be written.
pub fn update(path: &Path, changes: &[(&str, Option<&str>)]) -> Result<(), SettingsFileError> {
    let old = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io_error(path, &e)),
    };
    write(path, &updated_text(&old, changes)?)
}

/// `text`, a settings file, with `changes` made: a setting given a value replaces the first
/// line that sets it (later lines setting it are dropped) or, if there is none, is added at the
/// end; a setting given `None` loses every line that sets it. Comments, blank lines and
/// settings not named are kept byte for byte, and so are the byte-order mark and the line
/// endings. A value with anything but letters, digits and `-_./:,@+%~` is written in single
/// quotes, which `.env` takes literally.
///
/// # Errors
/// `BadValue` for a value holding a single quote, a line break or a NUL, which no line can hold.
pub fn updated_text(
    text: &str,
    changes: &[(&str, Option<&str>)],
) -> Result<String, SettingsFileError> {
    let (bom, body) = match text.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", text),
    };
    let newline = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::from(bom);
    let mut done: Vec<&str> = Vec::new();
    for entry in file_entries(body) {
        let change = entry
            .name
            .and_then(|name| changes.iter().find(|(key, _)| *key == name));
        match change {
            None => out.push_str(entry.text),
            Some(&(name, value)) => {
                if !done.contains(&name) {
                    done.push(name);
                    if let Some(value) = value {
                        out.push_str(&setting_line(name, value)?);
                        out.push_str(newline);
                    }
                }
            }
        }
    }
    for &(name, value) in changes {
        if done.contains(&name) {
            continue;
        }
        done.push(name);
        if let Some(value) = value {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(newline);
            }
            out.push_str(&setting_line(name, value)?);
            out.push_str(newline);
        }
    }
    Ok(out)
}

/// `NAME=value`, the value in single quotes unless it is plain.
fn setting_line(name: &str, value: &str) -> Result<String, SettingsFileError> {
    if value.contains(['\'', '\n', '\r', '\0']) {
        return Err(SettingsFileError::BadValue(name.to_owned()));
    }
    let plain = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:,@+%~".contains(c));
    Ok(if plain {
        format!("{name}={value}")
    } else {
        format!("{name}='{value}'")
    })
}

/// One entry of a settings file: a setting, its lines when a quoted value runs over several,
/// or a line that sets nothing (a comment, a blank line, anything else).
struct Entry<'a> {
    name: Option<&'a str>,
    text: &'a str,
}

/// The entries of the settings file `text`, whose texts put together are `text`.
fn file_entries(text: &str) -> Vec<Entry<'_>> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = line_end(rest);
        let line = rest.get(..end).unwrap_or(rest);
        let name = setting_name(line);
        if let Some(quote) = name.and_then(|_| unclosed_quote(line)) {
            // The value goes on until a line that closes the quote, or the end of the file.
            while end < rest.len() {
                let next = rest.get(end..).unwrap_or_default();
                let next_end = line_end(next);
                let next_line = next.get(..next_end).unwrap_or(next);
                end += next_end;
                if closes(next_line, quote) {
                    break;
                }
            }
        }
        let (entry, after) = rest.split_at_checked(end).unwrap_or((rest, ""));
        out.push(Entry { name, text: entry });
        rest = after;
    }
    out
}

/// The length of the first line of `text`, with its line break.
fn line_end(text: &str) -> usize {
    text.find('\n').map_or(text.len(), |at| at + 1)
}

/// The name `line` sets, if it is `NAME=…` (perhaps after `export `).
fn setting_name(line: &str) -> Option<&str> {
    let line = line.trim_start_matches([' ', '\t']);
    let line = line.strip_prefix("export ").unwrap_or(line);
    let (name, _) = line.split_once('=')?;
    let name = name.trim_end_matches([' ', '\t']);
    let good = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    good.then_some(name)
}

/// The quote that `line`'s value opens and does not close, if any.
fn unclosed_quote(line: &str) -> Option<char> {
    let (_, value) = line.split_once('=')?;
    let value = value.trim_start_matches([' ', '\t']);
    let quote = value.chars().next().filter(|c| *c == '\'' || *c == '"')?;
    let after = value.get(1..).unwrap_or_default();
    (!closes(after, quote)).then_some(quote)
}

/// Whether `text` holds a closing `quote` (for `"`, one not escaped with a backslash).
fn closes(text: &str, quote: char) -> bool {
    let mut escaped = false;
    for c in text.chars() {
        if escaped {
            escaped = false;
        } else if c == '\\' && quote == '"' {
            escaped = true;
        } else if c == quote {
            return true;
        }
    }
    false
}

/// Writes `text` to the settings file `path` in one step: into a new file in the same folder
/// (made if missing), which then replaces `path`, so a failed write leaves the old file whole.
/// On Unix the file is `root:sharecraft` mode 0640 when the `sharecraft` group exists (and the
/// write is refused unless this runs as root), else mode 0600 (ruling P5). On Windows it takes
/// the folder's permissions, which the installer narrows; check them with [`check_private`].
///
/// # Errors
/// `Unwritable` when the folder, the new file or the replacement cannot be made;
/// `NotSharedWithService` on Unix when the `sharecraft` group exists but this is not root.
pub fn write(path: &Path, text: &str) -> Result<(), SettingsFileError> {
    use std::io::Write;
    let unwritable = |e: &std::io::Error| SettingsFileError::Unwritable(path.to_owned(), e.kind());
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder.to_owned(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&folder).map_err(|e| unwritable(&e))?;
    let name = path
        .file_name()
        .map_or_else(|| "settings".into(), |name| name.to_string_lossy());
    let temporary = folder.join(format!(".{name}.{}.new", uuid::Uuid::new_v4().simple()));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|e| unwritable(&e))?;
        #[cfg(unix)]
        share_with_service(path, &file)?;
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| unwritable(&e))?;
        drop(file);
        std::fs::rename(&temporary, path).map_err(|e| unwritable(&e))
    })();
    if let Err(e) = written {
        // The new file may hold part of the text: it goes. The old file was not touched.
        let _ = std::fs::remove_file(&temporary);
        return Err(e);
    }
    Ok(())
}

/// Gives the new settings file to `root:sharecraft` with mode 0640 when the `sharecraft` group
/// exists; otherwise leaves it mode 0600, owned by whoever runs this.
///
/// # Errors
/// `NotSharedWithService` when the group exists but the file cannot be given to it (this does
/// not run as root): the service could not read it.
#[cfg(unix)]
fn share_with_service(path: &Path, file: &std::fs::File) -> Result<(), SettingsFileError> {
    use std::os::unix::fs::PermissionsExt;
    let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
    let mode = service_mode(&groups, |gid| {
        std::os::unix::fs::fchown(file, Some(0), Some(gid))
    })
    .map_err(|()| SettingsFileError::NotSharedWithService(path.to_owned()))?;
    if let Some(mode) = mode {
        file.set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(|e| SettingsFileError::Unwritable(path.to_owned(), e.kind()))?;
    }
    Ok(())
}

/// The mode for the new settings file, given `/etc/group`'s text `groups` and a `chown` to
/// root and a group: `None` (keep 0600) without a `sharecraft` group, 0640 once given to it,
/// and an error when it exists but `chown` fails.
#[cfg(any(unix, test))]
fn service_mode(
    groups: &str,
    chown: impl FnOnce(u32) -> std::io::Result<()>,
) -> Result<Option<u32>, ()> {
    let Some((_, gid)) = entries(groups).find(|&(name, _)| name == "sharecraft") else {
        return Ok(None);
    };
    chown(gid).map(|()| Some(0o640)).map_err(|_| ())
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
    fn unix_owner_group_and_others_are_judged() {
        let users = "root:x:0:0::/root:/bin/sh\nann:x:1000:1000::/home/ann:/bin/sh\n";
        let groups = "root:x:0:\nann:x:1000:\nsharecraft:x:990:\n";
        let reader = |file, running| unix_reader(file, running, users, groups);
        for file in [
            (0, 990, 0o100_640),
            (0, 0, 0o100_640),
            (1000, 1000, 0o100_600),
        ] {
            assert_eq!(reader(file, Some(1000)), None, "{file:?}");
        }
        assert_eq!(
            reader((0, 990, 0o100_644), Some(0)).as_deref(),
            Some("others (mode 0644)")
        );
        assert_eq!(
            reader((1000, 0, 0o100_600), Some(990)).as_deref(),
            Some("its owner, ann")
        );
        assert_eq!(
            reader((1001, 0, 0o100_600), None).as_deref(),
            Some("its owner, user 1001")
        );
        assert_eq!(
            reader((0, 1000, 0o100_640), Some(0)).as_deref(),
            Some("group ann (mode 0640)")
        );
        assert_eq!(
            reader((0, 1001, 0o100_620), Some(0)).as_deref(),
            Some("group 1001 (mode 0620)")
        );
        // Without a `sharecraft` group only root's group may be given anything.
        assert!(unix_reader((0, 990, 0o640), Some(0), users, "root:x:0:\n").is_some());
    }

    #[test]
    fn update_keeps_unknown_lines_and_comments() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sharecraft.env");
        std::fs::write(&path, "# keep\nOTHER=1\nSHARECRAFT_ADDR=127.0.0.1:8787\n").unwrap();
        update(
            &path,
            &[
                ("SHARECRAFT_ADDR", Some("0.0.0.0:8787")),
                ("SHARECRAFT_TLS", Some("acme")),
            ],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# keep\nOTHER=1\nSHARECRAFT_ADDR=0.0.0.0:8787\nSHARECRAFT_TLS=acme\n"
        );
    }

    #[test]
    fn update_keeps_bom_crlf_and_a_quoted_value_over_several_lines() {
        let text = "\u{feff}A=1\r\nLONG=\"one\r\ntwo\"\r\nB=2";
        assert_eq!(
            updated_text(text, &[("B", Some("3")), ("C", Some("4"))]).unwrap(),
            "\u{feff}A=1\r\nLONG=\"one\r\ntwo\"\r\nB=3\r\nC=4\r\n"
        );
        assert_eq!(
            updated_text(text, &[("LONG", None)]).unwrap(),
            "\u{feff}A=1\r\nB=2"
        );
    }

    #[test]
    fn update_removes() {
        let text =
            "A=1\nSHARECRAFT_TRUSTED_PROXIES=10.0.0.4\n# SHARECRAFT_TRUSTED_PROXIES=x\nB=2\n";
        assert_eq!(
            updated_text(text, &[("SHARECRAFT_TRUSTED_PROXIES", None)]).unwrap(),
            "A=1\n# SHARECRAFT_TRUSTED_PROXIES=x\nB=2\n"
        );
        // A setting named twice keeps only its first line, changed.
        assert_eq!(
            updated_text("A=1\nA=2\n", &[("A", Some("3"))]).unwrap(),
            "A=3\n"
        );
    }

    #[test]
    fn update_quotes() {
        let path = Path::new("s.env");
        for value in [
            "has space",
            "has#hash",
            r"C:\ProgramData\ShareCraft\data",
            "postgres://u:p%40@h:5432/d?sslmode=require",
            "$HOME and \"double\"",
            "",
        ] {
            let text = updated_text("", &[("SHARECRAFT_Q", Some(value))]).unwrap();
            if value.contains([' ', '#']) {
                assert_eq!(text, format!("SHARECRAFT_Q='{value}'\n"));
            }
            let read = parse_values(path, &text).unwrap();
            assert_eq!(value_of(&read, "SHARECRAFT_Q"), Some(value), "{text}");
        }
        for bad in ["it's", "two\nlines", "carriage\rreturn"] {
            let error = updated_text("", &[("SHARECRAFT_Q", Some(bad))]).unwrap_err();
            assert!(
                matches!(&error, SettingsFileError::BadValue(name) if name == "SHARECRAFT_Q"),
                "{error:?}"
            );
            assert!(!error.to_string().contains(bad));
        }
    }

    #[test]
    fn service_group_is_given_the_file_or_the_write_is_refused() {
        let with_group = "root:x:0:\nsharecraft:x:990:\n";
        let mut asked = None;
        let mode = service_mode(with_group, |gid| {
            asked = Some(gid);
            Ok(())
        });
        assert_eq!(mode, Ok(Some(0o640)));
        assert_eq!(asked, Some(990));
        // Not root: the group exists but the file cannot be given to it.
        let refused = service_mode(with_group, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert_eq!(refused, Err(()));
        // No group: the file stays the runner's, mode 0600, and no chown is tried.
        assert_eq!(
            service_mode("root:x:0:\n", |_| panic!("no chown without the group")),
            Ok(None)
        );
        let message = SettingsFileError::NotSharedWithService(PathBuf::from("/etc/s.env"));
        assert!(message.to_string().contains("run setup as root"));
    }

    #[test]
    fn update_writes_atomically() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sharecraft.env");
        std::fs::write(&path, "OLD=1\n").unwrap();
        let listing = || {
            let mut names: Vec<String> = std::fs::read_dir(folder.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        // A value no line can hold: nothing is written.
        update(&path, &[("NEW", Some("it's"))]).unwrap_err();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "OLD=1\n");
        // A good write leaves the file and nothing else.
        update(&path, &[("NEW", Some("2"))]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "OLD=1\nNEW=2\n");
        assert_eq!(listing(), ["sharecraft.env"]);
        // The replacement fails (a folder is in the way): what was there survives, and the new
        // file is gone.
        let blocked = folder.path().join("blocked.env");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("inside"), "kept").unwrap();
        let error = write(&blocked, "X=1\n").unwrap_err();
        assert!(
            matches!(error, SettingsFileError::Unwritable(..)),
            "{error:?}"
        );
        assert_eq!(
            std::fs::read_to_string(blocked.join("inside")).unwrap(),
            "kept"
        );
        assert_eq!(listing(), ["blocked.env", "sharecraft.env"]);
        // A missing folder is made.
        let deeper = folder.path().join("new").join("sharecraft.env");
        write(&deeper, "Y=1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&deeper).unwrap(), "Y=1\n");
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
