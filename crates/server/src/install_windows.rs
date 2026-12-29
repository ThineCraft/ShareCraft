//! `sharecraft-server install-windows <action>`: the system work of the Windows installer (ruling
//! Q1). NSIS gathers the answers and calls these actions; they are hidden from the main usage.
//!
//! Each action prints its steps and appends them to `<state>\logs\install-YYYY-MM-DD.log`,
//! naming folders and services, never the contents of a file. On failure it ends with the
//! message, which `main` prints last, and the program exits 1.
//!
//! - `prepare [--state <dir>] [--final]` makes the state folder (by default
//!   `%ProgramData%\ShareCraft`) and its `db`, `data` and `logs` folders, open to SYSTEM,
//!   Administrators and the service accounts only (D562). Without `--final` the installing
//!   administrator's own account may also use `db` (ruling Q5: `initdb` and `pg_ctl` run by an
//!   administrator use a restricted token in which Administrators is deny-only); `--final`
//!   takes that away again, before the services start.
//!
//! The permissions are worked out as text (SDDL) on every system, so they are tested on every
//! system; setting and reading them is Windows only.

use std::path::{Path, PathBuf};

use time::{Date, OffsetDateTime};

#[cfg(windows)]
mod acl;

/// How `install-windows` is used, shown with an error in its arguments.
pub const USAGE: &str =
    "usage: sharecraft-server install-windows prepare [--state <dir>] [--final]";

/// The names of ShareCraft's Windows services, whose virtual accounts (`NT SERVICE\<name>`) the
/// state folder is opened to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Names {
    /// The server's service.
    pub server: String,
    /// ShareCraft's own PostgreSQL's service.
    pub postgres: String,
    /// The stand-in scanner's service.
    pub scanner: String,
}

impl Names {
    /// The names the installer gives the services (D563).
    #[must_use]
    pub fn installed() -> Names {
        Names {
            server: "ShareCraft".to_owned(),
            postgres: "ShareCraftPostgreSQL".to_owned(),
            scanner: "ShareCraftScanner".to_owned(),
        }
    }
}

/// A folder of the state folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatePart {
    /// The state folder itself, which holds the settings file.
    Root,
    /// PostgreSQL's cluster.
    Db,
    /// The server's data folder.
    Data,
    /// The logs of the server and of these actions.
    Logs,
}

impl StatePart {
    /// The folders inside the state folder, in the order they are made.
    pub const INSIDE: [StatePart; 3] = [StatePart::Db, StatePart::Data, StatePart::Logs];

    /// The part's folder under the state folder `state`.
    #[must_use]
    pub fn folder(self, state: &Path) -> PathBuf {
        match self {
            StatePart::Root => state.to_owned(),
            StatePart::Db => state.join("db"),
            StatePart::Data => state.join("data"),
            StatePart::Logs => state.join("logs"),
        }
    }
}

/// The permissions of `part` as SDDL, given the identifiers of the server's and PostgreSQL's
/// service accounts and, while setup runs, of the installing administrator (used for `db`
/// only).
///
/// The state folder is owned by Administrators and inherits nothing: SYSTEM and Administrators
/// have full control of everything in it, the server may read the files directly in it (the
/// settings file) but not the folders below, and PostgreSQL may look into it to reach `db`. The
/// parts inherit that and add: PostgreSQL full control of `db`, the server change rights on
/// `data` and `logs`.
#[must_use]
pub fn state_sddl(
    part: StatePart,
    server: &str,
    postgres: &str,
    installer: Option<&str>,
) -> String {
    match part {
        StatePart::Root => format!(
            "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OINP;0x1200a9;;;{server})\
             (A;;0x1200a9;;;{postgres})"
        ),
        StatePart::Db => {
            let mut sddl = format!("D:(A;OICI;FA;;;{postgres})");
            if let Some(installer) = installer {
                sddl.push_str(&format!("(A;OICI;FA;;;{installer})"));
            }
            sddl
        }
        StatePart::Data | StatePart::Logs => format!("D:(A;OICI;0x1301bf;;;{server})"),
    }
}

/// The state folder the installer uses: `%ProgramData%\ShareCraft`.
#[must_use]
pub fn default_state() -> PathBuf {
    std::env::var_os("ProgramData")
        .filter(|folder| !folder.is_empty())
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
        .join("ShareCraft")
}

/// Runs `install-windows` with `args` (what follows `install-windows`).
///
/// # Errors
/// An unknown action or argument (with [`USAGE`]), or the action's failure.
pub fn run(args: &[String]) -> Result<(), String> {
    match args.split_first() {
        Some((action, rest)) if action == "prepare" => {
            let (state, installer_access) = parse_prepare(rest)?;
            prepare(&state, &Names::installed(), installer_access)
        }
        Some((other, _)) => Err(format!(
            "unknown install-windows action{}; {USAGE}",
            crate::cli::shown_argument(other)
        )),
        None => Err(format!("install-windows needs an action; {USAGE}")),
    }
}

/// The state folder and whether the installing administrator keeps access to `db` (no
/// `--final`), from the arguments of `prepare`: `[--state <dir>] [--final]`.
fn parse_prepare(args: &[String]) -> Result<(PathBuf, bool), String> {
    let mut state = None;
    let mut last = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--state" => {
                let folder = args
                    .next()
                    .filter(|folder| !folder.is_empty())
                    .ok_or("--state needs a folder")?;
                if state.replace(PathBuf::from(folder)).is_some() {
                    return Err("--state is given twice".to_owned());
                }
            }
            "--final" => last = true,
            other => {
                return Err(format!(
                    "unknown argument{}; {USAGE}",
                    crate::cli::shown_argument(other)
                ));
            }
        }
    }
    Ok((state.unwrap_or_else(default_state), !last))
}

/// The install log in the folder `logs` for the day `date`: `install-YYYY-MM-DD.log`.
#[must_use]
pub fn install_log_for(logs: &Path, date: Date) -> PathBuf {
    logs.join(format!(
        "install-{:04}-{:02}-{:02}.log",
        date.year(),
        u8::from(date.month()),
        date.day()
    ))
}

/// Now where the computer is, or in UTC if that cannot be told.
#[cfg(windows)]
fn now() -> OffsetDateTime {
    OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc())
}

/// Now in UTC: off Windows the local offset is not read.
#[cfg(not(windows))]
fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// The steps of one action: each is printed as it is taken, and all of them, with the failure
/// if there is one, are appended to the day's install log when the action ends.
struct Steps {
    action: &'static str,
    lines: Vec<String>,
}

impl Steps {
    fn new(action: &'static str) -> Steps {
        Steps {
            action,
            lines: Vec::new(),
        }
    }

    /// Prints `step` and keeps it for the log.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn note(&mut self, step: &str) {
        let line = format!("{}: {step}", self.action);
        println!("{line}");
        self.lines.push(line);
    }

    /// Appends the steps, and `failure` if the action failed, to the install log in the state
    /// folder `state`'s `logs` folder, if that folder is there. The failure is not printed here:
    /// `main` prints it last.
    fn finish(mut self, state: &Path, failure: Option<&String>) {
        use std::io::Write;
        if let Some(message) = failure {
            self.lines
                .push(format!("{}: failed: {message}", self.action));
        }
        let logs = StatePart::Logs.folder(state);
        if !logs.is_dir() {
            return;
        }
        let now = now();
        let stamp = format!(
            "{} {:02}:{:02}:{:02}",
            now.date(),
            now.hour(),
            now.minute(),
            now.second()
        );
        let path = install_log_for(&logs, now.date());
        let mut text = String::new();
        for line in &self.lines {
            text.push_str(&format!("{stamp} {line}\r\n"));
        }
        let written = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .and_then(|mut file| file.write_all(text.as_bytes()));
        if let Err(e) = written {
            eprintln!("sharecraft-server: cannot write {}: {e}", path.display());
        }
    }
}

/// Makes the state folder `state` and its parts, and sets their permissions (see
/// [`state_sddl`]) for the services `names`, with the installing administrator (the user of this
/// process) given full access to `db` when `installer_access`. Folders and files already there
/// are kept, and their permissions set again: running it twice gives the same permissions.
///
/// # Errors
/// If a folder cannot be made or its permissions set, or this is not Windows.
pub fn prepare(state: &Path, names: &Names, installer_access: bool) -> Result<(), String> {
    let mut steps = Steps::new("prepare");
    let done = prepare_steps(state, names, installer_access, &mut steps);
    steps.finish(state, done.as_ref().err());
    done
}

#[cfg(windows)]
fn prepare_steps(
    state: &Path,
    names: &Names,
    installer_access: bool,
    steps: &mut Steps,
) -> Result<(), String> {
    use crate::settings_file::acl_windows::{current_user_sid, service_sid};
    let account = |name: &str| {
        service_sid(name).map_err(|e| format!("cannot work out the account of service {name}: {e}"))
    };
    let server = account(&names.server)?;
    let postgres = account(&names.postgres)?;
    let installer = if installer_access {
        Some(current_user_sid().map_err(|e| format!("cannot tell who runs this: {e}"))?)
    } else {
        None
    };
    for part in [StatePart::Root].into_iter().chain(StatePart::INSIDE) {
        let folder = part.folder(state);
        if folder.is_dir() {
            steps.note(&format!("folder {} is there already", folder.display()));
        } else {
            std::fs::create_dir_all(&folder)
                .map_err(|e| format!("cannot make folder {}: {e}", folder.display()))?;
            steps.note(&format!("made folder {}", folder.display()));
        }
        let sddl = state_sddl(part, &server, &postgres, installer.as_deref());
        acl::apply(&folder, &sddl).map_err(|e| {
            format!(
                "cannot set the permissions of folder {}: {e}",
                folder.display()
            )
        })?;
        steps.note(&format!(
            "set the permissions of folder {}: {}",
            folder.display(),
            who_may(part, names, installer_access)
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn prepare_steps(
    _state: &Path,
    _names: &Names,
    _installer_access: bool,
    _steps: &mut Steps,
) -> Result<(), String> {
    Err("install-windows is for Windows".to_owned())
}

/// Who `part`'s permissions let in, for the log.
#[cfg_attr(not(windows), allow(dead_code))]
fn who_may(part: StatePart, names: &Names, installer_access: bool) -> String {
    match part {
        StatePart::Root => format!(
            "SYSTEM and Administrators; {} reads the files in it, {} may pass through",
            names.server, names.postgres
        ),
        StatePart::Db if installer_access => format!(
            "SYSTEM, Administrators, {} and the installing account until prepare --final",
            names.postgres
        ),
        StatePart::Db => format!("SYSTEM, Administrators and {}", names.postgres),
        StatePart::Data | StatePart::Logs => {
            format!("SYSTEM, Administrators and {}", names.server)
        }
    }
}

/// The entries of `path`'s access list: the account's identifier, the access mask and the entry's
/// flags, in order. For tests.
///
/// # Errors
/// If the access list cannot be read, holds an entry that does not allow (deny, audit, object
/// entries), or this is not Windows.
#[cfg(windows)]
pub fn dacl_entries(path: &Path) -> std::io::Result<Vec<(String, u32, u8)>> {
    acl::dacl_entries(path)
}

/// The entries of `path`'s access list: none off Windows.
///
/// # Errors
/// Always: this is not Windows.
#[cfg(not(windows))]
pub fn dacl_entries(_path: &Path) -> std::io::Result<Vec<(String, u32, u8)>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Whether this process runs elevated (as an administrator past UAC).
#[cfg(windows)]
#[must_use]
pub fn is_elevated() -> bool {
    acl::is_elevated()
}

/// Whether this process runs elevated: never off Windows.
#[cfg(not(windows))]
#[must_use]
pub fn is_elevated() -> bool {
    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const SERVER: &str = "S-1-5-80-1";
    const POSTGRES: &str = "S-1-5-80-2";
    const ADMIN: &str = "S-1-5-21-1-2-3-500";

    #[test]
    fn install_windows_state_sddl_is_the_text_of_the_plan() {
        for installer in [None, Some(ADMIN)] {
            assert_eq!(
                state_sddl(StatePart::Root, SERVER, POSTGRES, installer),
                "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OINP;0x1200a9;;;S-1-5-80-1)\
                 (A;;0x1200a9;;;S-1-5-80-2)"
            );
            for part in [StatePart::Data, StatePart::Logs] {
                assert_eq!(
                    state_sddl(part, SERVER, POSTGRES, installer),
                    "D:(A;OICI;0x1301bf;;;S-1-5-80-1)"
                );
            }
        }
        assert_eq!(
            state_sddl(StatePart::Db, SERVER, POSTGRES, None),
            "D:(A;OICI;FA;;;S-1-5-80-2)"
        );
        assert_eq!(
            state_sddl(StatePart::Db, SERVER, POSTGRES, Some(ADMIN)),
            "D:(A;OICI;FA;;;S-1-5-80-2)(A;OICI;FA;;;S-1-5-21-1-2-3-500)"
        );
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn install_windows_prepare_arguments() {
        assert_eq!(parse_prepare(&[]), Ok((default_state(), true)));
        assert_eq!(
            parse_prepare(&args(&["--final", "--state", r"D:\State"])),
            Ok((PathBuf::from(r"D:\State"), false))
        );
        for bad in [
            &["--state"][..],
            &["--state", ""],
            &["--state", "a", "--state", "b"],
            &["--other"],
        ] {
            assert!(parse_prepare(&args(bad)).is_err(), "{bad:?}");
        }
        let error = run(&args(&["prepare", "--wrong"])).unwrap_err();
        assert!(error.contains(USAGE), "{error}");
        let error = run(&args(&["unknown"])).unwrap_err();
        assert!(
            error.contains("unknown install-windows action \"unknown\""),
            "{error}"
        );
        assert!(error.contains(USAGE), "{error}");
        assert!(run(&[]).unwrap_err().contains(USAGE));
    }

    #[test]
    fn install_windows_default_state_is_under_program_data() {
        let state = default_state();
        assert!(state.ends_with("ShareCraft"), "{}", state.display());
    }

    #[test]
    fn install_windows_log_is_named_after_its_day() {
        let date = Date::from_calendar_date(2026, time::Month::December, 9).unwrap();
        assert_eq!(
            install_log_for(Path::new("C:/x/logs"), date),
            Path::new("C:/x/logs/install-2026-12-09.log")
        );
    }

    #[test]
    fn install_windows_log_holds_the_steps_and_the_failure() {
        let state = tempfile::tempdir().unwrap();
        // Without a logs folder nothing is written, and no folder is made.
        let mut steps = Steps::new("test");
        steps.note("first");
        steps.finish(state.path(), None);
        assert!(!state.path().join("logs").exists());

        std::fs::create_dir(state.path().join("logs")).unwrap();
        let mut steps = Steps::new("test");
        steps.note("made folder x");
        steps.finish(state.path(), Some(&"cannot do y".to_owned()));
        let log = install_log_for(&state.path().join("logs"), now().date());
        let text = std::fs::read_to_string(log).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(
            lines.first().unwrap().ends_with(" test: made folder x"),
            "{text}"
        );
        assert!(
            lines
                .last()
                .unwrap()
                .ends_with(" test: failed: cannot do y"),
            "{text}"
        );
    }
}
