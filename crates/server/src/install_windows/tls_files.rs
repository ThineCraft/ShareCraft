//! `install-windows tls-files --cert <file> --key <file> [--state <dir>]` (ruling S12b): copies
//! the certificate and key the administrator gave the installer into the state folder's `tls`
//! folder, which only SYSTEM, Administrators and the server's service account may read, and
//! points the settings at the copies when there are settings.
//!
//! The administrator keeps the key somewhere private (a profile, Downloads, a folder only
//! Administrators may read), where `NT SERVICE\ShareCraft` cannot read it; a key put where the
//! service can read it under `%ProgramData%` would be open to every user. The installer's
//! elevated process reads the files the administrator named, so a key the administrator can
//! read is enough.
//!
//! Both files are read before anything changes: one that cannot be read refuses the action, and
//! so do settings that do not use certificate files. Given new files, the copies are replaced
//! (that is how the administrator renews them). The contents are never shown or logged; the
//! folder is `<state>\tls`, not `<state>\data\tls`, which is ACME's.

use std::path::{Path, PathBuf};

use super::{Folders, USAGE};

/// The folder of the copies under the state folder.
pub const TLS_FOLDER: &str = "tls";
/// The certificate's copy in [`TLS_FOLDER`].
pub const CERT_FILE: &str = "certificate.pem";
/// The key's copy in [`TLS_FOLDER`].
pub const KEY_FILE: &str = "key.pem";
/// The largest file taken: a PEM certificate chain or key is a few kilobytes.
const MAX_SIZE: u64 = 1024 * 1024;

/// Where the copies go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copies {
    /// The folder that holds them.
    pub folder: PathBuf,
    /// The certificate's copy.
    pub cert: PathBuf,
    /// The key's copy.
    pub key: PathBuf,
}

/// Where the copies go under the state folder `state`.
#[must_use]
pub fn copies(state: &Path) -> Copies {
    let folder = state.join(TLS_FOLDER);
    Copies {
        cert: folder.join(CERT_FILE),
        key: folder.join(KEY_FILE),
        folder,
    }
}

/// The permissions of the copies' folder as SDDL, given the identifier of the server's service
/// account: owned by Administrators, inheriting nothing, SYSTEM and Administrators with full
/// control, the server allowed to read. No one else, not Users, may read the key.
#[must_use]
pub fn tls_sddl(server: &str) -> String {
    format!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;{server})")
}

/// The arguments of `tls-files`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Args {
    pub(super) cert: PathBuf,
    pub(super) key: PathBuf,
    pub(super) folders: Folders,
}

/// The arguments of `tls-files`: `--cert <file> --key <file> [--state <dir>]`.
pub(super) fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut cert = None;
    let mut key = None;
    let mut folders = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--cert" => &mut cert,
            "--key" => &mut key,
            "--state" => {
                folders.push(arg.clone());
                folders.push(args.next().cloned().unwrap_or_default());
                continue;
            }
            other => {
                return Err(format!(
                    "unknown argument{}; {USAGE}",
                    crate::cli::shown_argument(other)
                ));
            }
        };
        let value = args
            .next()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("{arg} needs a file"))?;
        if slot.replace(PathBuf::from(value)).is_some() {
            return Err(format!("{arg} is given twice"));
        }
    }
    let folders = super::parse_folders(&folders, &["--state"])?;
    let (Some(cert), Some(key)) = (cert, key) else {
        return Err(format!(
            "tls-files needs --cert <file> and --key <file>; {USAGE}"
        ));
    };
    Ok(Args { cert, key, folders })
}

/// Bytes that are overwritten with zeros when dropped: the key, read into memory.
pub(super) struct Wiped(pub(super) Vec<u8>);

impl Drop for Wiped {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

/// The contents of the `what` file (certificate or key) at `path`. The message of a refusal
/// names the file, never what is in it.
///
/// # Errors
/// If the file cannot be read, is not a file, is empty or is larger than a PEM file can be.
pub fn read_source(path: &Path, what: &str) -> Result<Vec<u8>, String> {
    let cannot =
        |e: &dyn std::fmt::Display| format!("cannot read the {what} file {}: {e}", path.display());
    let metadata = std::fs::metadata(path).map_err(|e| cannot(&e))?;
    if !metadata.is_file() {
        return Err(cannot(&"it is not a file"));
    }
    if metadata.len() > MAX_SIZE {
        return Err(format!(
            "the {what} file {} is larger than 1 MiB, which no PEM {what} is",
            path.display()
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| cannot(&e))?;
    if bytes.is_empty() {
        return Err(format!("the {what} file {} is empty", path.display()));
    }
    Ok(bytes)
}

/// The settings changes that point the settings file `settings`, holding `values`, at the
/// copies `copies`.
///
/// # Errors
/// If the settings do not use certificate files (`SHARECRAFT_TLS` is not `files`): setup changes
/// that, not this. Or if a copy's path is not Unicode text.
pub fn settings_changes(
    values: &[(String, String)],
    settings: &Path,
    copies: &Copies,
) -> Result<Vec<(&'static str, String)>, String> {
    use crate::setup::{TLS, TLS_CERT, TLS_KEY};
    let files = crate::settings_file::value_of(values, TLS)
        .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("files"));
    if !files {
        return Err(format!(
            "the settings in {} do not use certificate files ({TLS} is not files); run setup \
             with --https files to use them",
            settings.display()
        ));
    }
    let text = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("{} cannot be written in the settings", path.display()))
    };
    Ok(vec![
        (TLS_CERT, text(&copies.cert)?),
        (TLS_KEY, text(&copies.key)?),
    ])
}

/// Writes `bytes` to `path` in one step: into a new file in the same folder, which then
/// replaces `path`, so a failed write leaves the old copy whole. The new file takes the
/// folder's permissions.
///
/// # Errors
/// If the new file cannot be made or written, or cannot replace `path`.
pub fn write_copy(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let cannot = |e: &dyn std::fmt::Display| format!("cannot write {}: {e}", path.display());
    let folder = path.parent().ok_or_else(|| cannot(&"it has no folder"))?;
    let name = path
        .file_name()
        .map_or_else(|| "copy".into(), |name| name.to_string_lossy());
    let temporary = folder.join(format!(".{name}.{}.new", uuid::Uuid::new_v4().simple()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(cannot(&e));
    }
    Ok(())
}

/// `tls-files`: copies the certificate `cert` and the key `key` into the state folder `state`'s
/// [`TLS_FOLDER`], open to the server `names.server` (see [`tls_sddl`]), and points the settings
/// file at the copies if it is there. Logs its steps in the state folder; returns the copies.
///
/// # Errors
/// Before anything changes: a file that cannot be read, a state folder that is not there,
/// settings that do not use certificate files, a `tls` folder that is a junction or is owned by
/// anyone but Administrators, SYSTEM or TrustedInstaller. Then a folder or file that cannot be
/// made, written or given its permissions. Off Windows, always.
#[cfg(windows)]
pub fn copy_tls_files(
    cert: &Path,
    key: &Path,
    state: &Path,
    names: &super::Names,
) -> Result<Copies, String> {
    let mut steps = super::Steps::new("tls-files");
    let done = copy_steps(cert, key, state, names, &mut steps);
    steps.finish(state, done.as_ref().err());
    done
}

/// `tls-files` off Windows: refused.
///
/// # Errors
/// Always: this is not Windows.
#[cfg(not(windows))]
pub fn copy_tls_files(
    _cert: &Path,
    _key: &Path,
    _state: &Path,
    _names: &super::Names,
) -> Result<Copies, String> {
    Err(super::NOT_WINDOWS.to_owned())
}

/// Makes the copies' folder `folder` with the permissions of [`tls_sddl`] for the service
/// `server`, or sets them again on the one there: whether this made it. One that is there is
/// refused if it is a junction or link, or is owned by anyone but Administrators, SYSTEM or
/// TrustedInstaller.
///
/// # Errors
/// If the folder is refused, cannot be made or its permissions set.
#[cfg(windows)]
pub(super) fn private_folder(folder: &Path, server: &str) -> Result<bool, String> {
    use super::{acl, check_folder};
    let account = crate::settings_file::acl_windows::service_sid(server)
        .map_err(|e| format!("cannot work out the account of service {server}: {e}"))?;
    let there = check_folder(folder, &[])?;
    let sddl = tls_sddl(&account);
    if !there {
        // Made with its permissions, never open to more for a moment.
        acl::create(folder, &sddl)
            .map_err(|e| format!("cannot make folder {}: {e}", folder.display()))?;
    }
    acl::apply(folder, &sddl).map_err(|e| {
        format!(
            "cannot set the permissions of folder {}: {e}",
            folder.display()
        )
    })?;
    Ok(!there)
}

/// Where the settings `values` keep the certificate and key when they use certificate files
/// (`SHARECRAFT_TLS=files`): none when they do not.
///
/// # Errors
/// Settings that use certificate files but lack either path, or give one that is not a full
/// path (from where the server ran, which is not known here).
pub fn sources(values: &[(String, String)]) -> Result<Option<(PathBuf, PathBuf)>, String> {
    use crate::setup::{TLS, TLS_CERT, TLS_KEY};
    let value = |name: &'static str| {
        crate::settings_file::value_of(values, name)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    if !value(TLS).is_some_and(|mode| mode.eq_ignore_ascii_case("files")) {
        return Ok(None);
    }
    let path = |name: &'static str| {
        let path = value(name)
            .map(PathBuf::from)
            .ok_or_else(|| format!("{TLS}=files needs {name}, which is not set"))?;
        if path.is_absolute() {
            Ok(path)
        } else {
            Err(format!(
                "{name} is not a full path ({}), so the file cannot be found",
                path.display()
            ))
        }
    };
    Ok(Some((path(TLS_CERT)?, path(TLS_KEY)?)))
}

#[cfg(windows)]
fn copy_steps(
    cert: &Path,
    key: &Path,
    state: &Path,
    names: &super::Names,
    steps: &mut super::Steps,
) -> Result<Copies, String> {
    use super::{SETTINGS_FILE, plain_folder, read_settings};
    use crate::settings_file;
    // Everything is read and checked before anything changes.
    let cert_bytes = Wiped(read_source(cert, "certificate")?);
    let key_bytes = Wiped(read_source(key, "key")?);
    if !plain_folder(state) {
        return Err(format!(
            "the state folder {} is not there; prepare makes it",
            state.display()
        ));
    }
    let copies = copies(state);
    let settings = state.join(SETTINGS_FILE);
    let changes = if settings.exists() {
        Some(settings_changes(
            &read_settings(state)?,
            &settings,
            &copies,
        )?)
    } else {
        None
    };
    if private_folder(&copies.folder, &names.server)? {
        steps.note(&format!("made folder {}", copies.folder.display()));
    } else {
        steps.note(&format!(
            "folder {} is there already",
            copies.folder.display()
        ));
    }
    steps.note(&format!(
        "set the permissions of folder {}: SYSTEM and Administrators; {} reads the files in it",
        copies.folder.display(),
        names.server
    ));
    write_copy(&copies.cert, &cert_bytes.0)?;
    steps.note(&format!(
        "copied the certificate {} to {}",
        cert.display(),
        copies.cert.display()
    ));
    write_copy(&copies.key, &key_bytes.0)?;
    steps.note(&format!(
        "copied the key {} to {}",
        key.display(),
        copies.key.display()
    ));
    if let Some(changes) = changes {
        let old = std::fs::read_to_string(&settings)
            .map_err(|e| format!("cannot read settings file {}: {e}", settings.display()))?;
        let changes: Vec<(&str, Option<&str>)> = changes
            .iter()
            .map(|(name, value)| (*name, Some(value.as_str())))
            .collect();
        let text = settings_file::updated_text(&old, &changes).map_err(|e| e.to_string())?;
        settings_file::write(&settings, &text).map_err(|e| e.to_string())?;
        settings_file::check_private(&settings).map_err(|e| e.to_string())?;
        steps.note(&format!(
            "pointed the settings in {} at the copies",
            settings.display()
        ));
    }
    Ok(copies)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn tls_files_copies_go_to_their_own_folder_not_acmes() {
        let state = Path::new(r"C:\ProgramData\ShareCraft");
        let copies = copies(state);
        assert_eq!(copies.folder, state.join("tls"));
        assert_eq!(copies.cert, state.join("tls").join("certificate.pem"));
        assert_eq!(copies.key, state.join("tls").join("key.pem"));
        assert_ne!(copies.folder, state.join("data").join("tls"));
    }

    #[test]
    fn tls_files_sddl_lets_in_system_administrators_and_the_server_only() {
        assert_eq!(
            tls_sddl("S-1-5-80-1"),
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;S-1-5-80-1)"
        );
        // Not Users (BU), Authenticated Users (AU) or Everyone (WD).
        for other in ["BU", "AU", "WD", "S-1-5-32-545"] {
            assert!(!tls_sddl("S-1-5-80-1").contains(&format!(";;;{other})")));
        }
    }

    #[test]
    fn tls_files_arguments() {
        assert_eq!(
            parse_args(&args(&["--cert", r"C:\a.pem", "--key", r"C:\b.pem"])),
            Ok(Args {
                cert: PathBuf::from(r"C:\a.pem"),
                key: PathBuf::from(r"C:\b.pem"),
                folders: Folders::default(),
            })
        );
        assert_eq!(
            parse_args(&args(&["--state", r"D:\S", "--key", "k", "--cert", "c"])),
            Ok(Args {
                cert: PathBuf::from("c"),
                key: PathBuf::from("k"),
                folders: Folders {
                    program: None,
                    state: Some(PathBuf::from(r"D:\S")),
                },
            })
        );
        for bad in [
            &[][..],
            &["--cert", "c"],
            &["--key", "k"],
            &["--cert", "", "--key", "k"],
            &["--cert", "c", "--key"],
            &["--cert", "a", "--cert", "b", "--key", "k"],
            &["--cert", "c", "--key", "k", "--program", "p"],
            &["--cert", "c", "--key", "k", "--state"],
            &["--cert", "c", "--key", "k", "--other"],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?}");
        }
        let error = super::super::run(&args(&["tls-files", "--wrong"])).unwrap_err();
        assert!(error.contains(USAGE), "{error}");
        assert!(USAGE.contains("tls-files --cert <file> --key <file>"));
    }

    #[test]
    fn tls_files_a_source_that_cannot_be_read_is_named_not_shown() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.pem");
        let error = read_source(&missing, "key").unwrap_err();
        assert!(error.starts_with("cannot read the key file "), "{error}");
        assert!(error.contains("missing.pem"), "{error}");
        let error = read_source(temp.path(), "certificate").unwrap_err();
        assert!(error.contains("it is not a file"), "{error}");
        let empty = temp.path().join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        assert!(read_source(&empty, "key").unwrap_err().contains("is empty"));
        let large = temp.path().join("large.pem");
        std::fs::write(&large, vec![b'k'; 1024 * 1024 + 1]).unwrap();
        let error = read_source(&large, "key").unwrap_err();
        assert!(error.contains("larger than 1 MiB"), "{error}");
        assert!(!error.contains("kkkk"), "{error}");
        let key = temp.path().join("key.pem");
        std::fs::write(&key, "-----BEGIN PRIVATE KEY-----\nsecret\n").unwrap();
        assert_eq!(
            read_source(&key, "key").unwrap(),
            b"-----BEGIN PRIVATE KEY-----\nsecret\n"
        );
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    // The copies' paths are joined with Windows' `\`; the Windows job runs this.
    #[cfg(windows)]
    #[test]
    fn tls_files_settings_point_at_the_copies_only_with_files() {
        let state = Path::new(r"C:\ProgramData\ShareCraft");
        let settings = state.join("sharecraft.env");
        let copies = copies(state);
        let values = pairs(&[
            ("SHARECRAFT_TLS", "files"),
            ("SHARECRAFT_TLS_CERT", r"C:\Users\admin\Downloads\cert.pem"),
            ("SHARECRAFT_TLS_KEY", r"C:\Users\admin\Downloads\key.pem"),
        ]);
        assert_eq!(
            settings_changes(&values, &settings, &copies),
            Ok(vec![
                (
                    "SHARECRAFT_TLS_CERT",
                    r"C:\ProgramData\ShareCraft\tls\certificate.pem".to_owned()
                ),
                (
                    "SHARECRAFT_TLS_KEY",
                    r"C:\ProgramData\ShareCraft\tls\key.pem".to_owned()
                ),
            ])
        );
        for values in [
            pairs(&[("SHARECRAFT_TLS", "acme")]),
            pairs(&[("SHARECRAFT_PUBLIC_URL", "http://127.0.0.1:8787")]),
        ] {
            let error = settings_changes(&values, &settings, &copies).unwrap_err();
            assert!(error.contains("do not use certificate files"), "{error}");
            assert!(error.contains("sharecraft.env"), "{error}");
        }
    }

    #[test]
    fn tls_files_sources_are_the_full_paths_of_files_settings() {
        let dir = std::env::temp_dir();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        let (cert_text, key_text) = (cert.display().to_string(), key.display().to_string());
        let files = |cert: &str, key: &str| {
            pairs(&[
                ("SHARECRAFT_TLS", "Files"),
                ("SHARECRAFT_TLS_CERT", cert),
                ("SHARECRAFT_TLS_KEY", key),
            ])
        };
        assert_eq!(
            sources(&files(&cert_text, &key_text)),
            Ok(Some((cert.clone(), key.clone())))
        );
        for values in [
            pairs(&[("SHARECRAFT_TLS", "acme")]),
            pairs(&[("SHARECRAFT_TLS_CERT", cert_text.as_str())]),
            Vec::new(),
        ] {
            assert_eq!(sources(&values), Ok(None), "{values:?}");
        }
        let error = sources(&files(&cert_text, "")).unwrap_err();
        assert!(error.contains("SHARECRAFT_TLS_KEY"), "{error}");
        let error = sources(&files("cert.pem", &key_text)).unwrap_err();
        assert!(error.contains("not a full path"), "{error}");
    }

    #[test]
    fn tls_files_a_copy_replaces_the_old_one_whole() {
        let temp = tempfile::tempdir().unwrap();
        let copy = temp.path().join("key.pem");
        write_copy(&copy, b"first").unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"first");
        write_copy(&copy, b"renewed").unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"renewed");
        // No new file is left behind.
        let names: Vec<_> = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("key.pem")]);
        let error = write_copy(&temp.path().join("missing").join("key.pem"), b"x").unwrap_err();
        assert!(error.starts_with("cannot write "), "{error}");
        assert!(!temp.path().join("missing").exists());
    }
}
