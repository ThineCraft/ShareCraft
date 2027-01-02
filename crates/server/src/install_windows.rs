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
//! - `register [--program <dir>] [--state <dir>]` registers the services (see [`services`]) for
//!   the program folder (by default this program's) and the settings file in the state folder,
//!   and the event source. `SHARECRAFT_PG_BIN` in the settings file means ShareCraft's own
//!   PostgreSQL; `SHARECRAFT_SCANNER_PORT` must be there.
//! - `start` starts them and waits up to 300 s for ShareCraft to run; `stop` stops them;
//!   `unregister` stops and removes them, the event source and the firewall rules.
//! - `firewall [--state <dir>]` sets the firewall rules the settings need (see [`firewall`]).
//! - `open-address [--state <dir>]` prints the address to open in a browser.
//! - `bring-over --from <folder> [--user <account>] [--check-only] [--program <dir>]
//!   [--state <dir>]` brings a ShareCraft installed from the zip over into the state folder
//!   (see [`bring_over`]).
//! - `tls-files --cert <file> --key <file> [--state <dir>]` copies the certificate and key into
//!   the state folder's `tls` folder, which only SYSTEM, Administrators and the server may read,
//!   and points the settings at the copies (see [`tls_files`]).
//!
//! The permissions are worked out as text (SDDL) on every system, so they are tested on every
//! system; setting and reading them is Windows only. The same holds for the services' command
//! lines and the firewall rules.

use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::time::Duration;

use time::{Date, OffsetDateTime};

#[cfg(windows)]
mod acl;
#[cfg(all(windows, test))]
pub(crate) use acl::apply as apply_for_tests;
#[cfg(windows)]
pub(crate) use acl::create_private_file;
pub mod bring_over;
pub mod firewall;
#[cfg(windows)]
mod registry;
#[cfg(windows)]
mod scm;
pub mod services;
pub mod tls_files;

pub use firewall::{firewall_rules, open_address};
pub use services::{
    ServicePlan, register, register_event_source, register_postgres, scanner_service,
    server_service, start_all, stop_all, unregister_all,
};

/// How `install-windows` is used, shown with an error in its arguments.
pub const USAGE: &str = "usage: sharecraft-server install-windows prepare [--state <dir>] \
     [--final] | register [--program <dir>] [--state <dir>] | start | stop | unregister \
     | firewall [--state <dir>] | open-address [--state <dir>] | bring-over --from <folder> \
     [--user <account>] [--check-only] [--program <dir>] [--state <dir>] | tls-files \
     --cert <file> --key <file> [--state <dir>]";

/// The error of every action off Windows.
#[cfg(not(windows))]
const NOT_WINDOWS: &str = "install-windows is for Windows";

/// The settings file's name in the state folder.
pub const SETTINGS_FILE: &str = "sharecraft.env";

/// How long `start` waits for the services to run.
#[cfg(windows)]
const START_TIMEOUT: Duration = Duration::from_secs(300);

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
            postgres: crate::setup::own_postgres::POSTGRES_SERVICE.to_owned(),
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
/// settings file) but not the folders below, and PostgreSQL may only pass through it to reach
/// `db` (`FILE_TRAVERSE`; listing it would fail setup's check of the folder, final review C1). The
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
             (A;;0x100020;;;{postgres})"
        ),
        StatePart::Db => {
            let mut sddl = format!("O:BAD:(A;OICI;FA;;;{postgres})");
            if let Some(installer) = installer {
                sddl.push_str(&format!("(A;OICI;FA;;;{installer})"));
            }
            sddl
        }
        StatePart::Data | StatePart::Logs => format!("O:BAD:(A;OICI;0x1301bf;;;{server})"),
    }
}

/// Administrators, SYSTEM and TrustedInstaller: the owners a folder of the state folder may
/// already have besides the services' accounts.
const TRUSTED_OWNERS: [&str; 3] = [
    "S-1-5-32-544",
    "S-1-5-18",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// Whether a state folder or part that is already there may be used with the owner `owner`
/// (ruling S6): Administrators, SYSTEM, TrustedInstaller or one of the `services`' accounts. Any
/// other owner (a user who made the folder before the install) could always change its
/// permissions back, so the folder is refused.
#[must_use]
pub fn trusted_owner(owner: &str, services: &[&str]) -> bool {
    TRUSTED_OWNERS.contains(&owner) || services.contains(&owner)
}

/// Whether `metadata` (from [`std::fs::symlink_metadata`]) is a reparse point: a junction, a
/// symbolic link or a mount point, which would lead the permissions somewhere else.
#[cfg(windows)]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // FILE_ATTRIBUTE_REPARSE_POINT
    metadata.file_attributes() & 0x400 != 0 || metadata.file_type().is_symlink()
}

/// Whether `metadata` (from [`std::fs::symlink_metadata`]) is a symbolic link.
#[cfg(not(windows))]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

/// Whether `path` is a real folder, not reached through a reparse point.
fn plain_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !is_reparse_point(&meta))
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
    let Some((action, rest)) = args.split_first() else {
        return Err(format!("install-windows needs an action; {USAGE}"));
    };
    match action.as_str() {
        "prepare" => {
            let (state, installer_access) = parse_prepare(rest)?;
            prepare(&state, &Names::installed(), installer_access)
        }
        "register" => system_action("register", parse_folders(rest, &["--program", "--state"])?),
        "start" => system_action("start", parse_folders(rest, &[])?),
        "stop" => system_action("stop", parse_folders(rest, &[])?),
        "unregister" => system_action("unregister", parse_folders(rest, &[])?),
        "firewall" => system_action("firewall", parse_folders(rest, &["--state"])?),
        "open-address" => {
            let state = parse_folders(rest, &["--state"])?.state_or_default()?;
            println!("{}", open_address(&read_settings(&state)?));
            Ok(())
        }
        "bring-over" => bring_over_action(bring_over::parse_args(rest)?),
        "tls-files" => {
            let args = tls_files::parse_args(rest)?;
            let state = args.folders.state_or_default()?;
            tls_files::copy_tls_files(&args.cert, &args.key, &state, &Names::installed())
                .map(|_| ())
        }
        other => Err(format!(
            "unknown install-windows action{}; {USAGE}",
            crate::cli::shown_argument(other)
        )),
    }
}

/// The folders an action is given: `--program <dir>` and `--state <dir>`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Folders {
    #[cfg_attr(not(windows), allow(dead_code))]
    program: Option<PathBuf>,
    state: Option<PathBuf>,
}

impl Folders {
    /// The state folder, absolute: by default [`default_state`].
    fn state_or_default(&self) -> Result<PathBuf, String> {
        self.state.as_deref().map_or_else(
            || Ok(default_state()),
            |state| {
                std::path::absolute(state)
                    .map_err(|e| format!("cannot find folder {}: {e}", state.display()))
            },
        )
    }

    /// The program folder, absolute: by default this program's own.
    #[cfg(windows)]
    fn program_or_own(&self) -> Result<PathBuf, String> {
        match self.program.as_deref() {
            Some(program) => std::path::absolute(program)
                .map_err(|e| format!("cannot find folder {}: {e}", program.display())),
            None => own_program()?
                .parent()
                .map(Path::to_owned)
                .ok_or_else(|| "cannot tell this program's folder".to_owned()),
        }
    }
}

/// The folder options `args`, of which only those in `allowed` may be given, each once.
fn parse_folders(args: &[String], allowed: &[&str]) -> Result<Folders, String> {
    let mut folders = Folders::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--program" if allowed.contains(&"--program") => &mut folders.program,
            "--state" if allowed.contains(&"--state") => &mut folders.state,
            other => {
                return Err(format!(
                    "unknown argument{}; {USAGE}",
                    crate::cli::shown_argument(other)
                ));
            }
        };
        let folder = args
            .next()
            .filter(|folder| !folder.is_empty())
            .ok_or_else(|| format!("{arg} needs a folder"))?;
        if slot.replace(PathBuf::from(folder)).is_some() {
            return Err(format!("{arg} is given twice"));
        }
    }
    Ok(folders)
}

/// The settings in the settings file of the state folder `state`. Its values are never shown.
///
/// # Errors
/// If the file cannot be read or has a malformed line (named by its number only).
pub fn read_settings(state: &Path) -> Result<Vec<(String, String)>, String> {
    let path = state.join(SETTINGS_FILE);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read settings file {}: {e}", path.display()))?;
    crate::settings_file::parse_values(&path, &text).map_err(|e| e.to_string())
}

/// This program's own path.
#[cfg(windows)]
fn own_program() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))
}

/// Runs the action `action` (`register`, `start`, `stop`, `unregister` or `firewall`), logging
/// its steps in the state folder.
#[cfg(windows)]
fn system_action(action: &'static str, folders: Folders) -> Result<(), String> {
    use services::windows;
    let state = folders.state_or_default()?;
    let names = Names::installed();
    let mut steps = Steps::new(action);
    let done = match action {
        "register" => folders
            .program_or_own()
            .and_then(|program| register_steps(&program, &state, &names, &mut steps)),
        "start" => windows::is_installed(&names.postgres).and_then(|own_postgres| {
            windows::start_all(
                &names,
                own_postgres,
                &StatePart::Logs.folder(&state),
                START_TIMEOUT,
                &mut steps,
            )
        }),
        "stop" => windows::stop_all(&names, &mut steps),
        "unregister" => {
            own_program().and_then(|exe| windows::unregister_all(&names, &exe, &mut steps))
        }
        "firewall" => own_program().and_then(|exe| {
            read_settings(&state).and_then(|values| firewall::set_rules(&values, &exe, &mut steps))
        }),
        other => Err(format!("unknown install-windows action {other}")),
    };
    steps.finish(&state, done.as_ref().err());
    done
}

/// The system actions off Windows: refused.
#[cfg(not(windows))]
fn system_action(_action: &'static str, _folders: Folders) -> Result<(), String> {
    Err(NOT_WINDOWS.to_owned())
}

/// `bring-over`: see [`bring_over`]. What it says is printed at the end.
#[cfg(windows)]
fn bring_over_action(args: bring_over::Args) -> Result<(), String> {
    let from = std::path::absolute(&args.from)
        .map_err(|e| format!("cannot find folder {}: {e}", args.from.display()))?;
    let program = args.folders.program_or_own()?;
    let state = args.folders.state_or_default()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start: {e}"))?;
    let said = runtime.block_on(bring_over::bring_over(
        &from,
        args.user.as_deref(),
        &program,
        &state,
        args.check_only,
    ))?;
    println!("{said}");
    Ok(())
}

/// `bring-over` off Windows: refused.
#[cfg(not(windows))]
fn bring_over_action(_args: bring_over::Args) -> Result<(), String> {
    Err(NOT_WINDOWS.to_owned())
}

/// `register`: PostgreSQL's service when the settings name ShareCraft's own, the scanner's,
/// the server's for the settings file in `state`, all running the programs in `program`, and
/// the event source.
#[cfg(windows)]
fn register_steps(
    program: &Path,
    state: &Path,
    names: &Names,
    steps: &mut Steps,
) -> Result<(), String> {
    use crate::settings_file::value_of;
    use crate::setup::{PG_BIN, PG_DATA, SCANNER_PORT};
    use services::windows;
    let settings = state.join(SETTINGS_FILE);
    let values = read_settings(state)?;
    let set = |name: &str| {
        value_of(&values, name)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let port = set(SCANNER_PORT)
        .ok_or_else(|| {
            format!(
                "{SCANNER_PORT} is not set in {}; run setup first",
                settings.display()
            )
        })?
        .parse::<u16>()
        .ok()
        .filter(|&port| port != 0)
        .ok_or_else(|| format!("{SCANNER_PORT} in {} is not a port", settings.display()))?;
    let pg_bin = set(PG_BIN);
    if let Some(pg_bin) = pg_bin {
        let db = set(PG_DATA).map_or_else(|| StatePart::Db.folder(state), PathBuf::from);
        windows::register_postgres(names, Path::new(pg_bin), &db, steps)?;
    }
    windows::register(&scanner_service(names, program, port), false, steps)?;
    steps.note(&format!("service {} listens on port {port}", names.scanner));
    windows::register(
        &server_service(names, program, &settings, pg_bin.is_some()),
        true,
        steps,
    )?;
    windows::register_event_source(&names.server, steps)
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

    /// Keeps `step` for the log without printing it: for a line the action prints itself at the
    /// end, so that it is printed once.
    fn keep(&mut self, step: &str) {
        self.lines.push(format!("{}: {step}", self.action));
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
        // A junction is not followed: the log goes only into a real logs folder.
        if !plain_folder(state) || !plain_folder(&logs) {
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
/// A folder still to be made is made with its permissions; every folder is owned by
/// Administrators.
///
/// Before anything changes, a folder already there is refused if it is a junction or link, or
/// is owned by anyone but Administrators, SYSTEM, TrustedInstaller or the services (ruling S6).
///
/// # Errors
/// If a folder is refused, cannot be made or its permissions set, or this is not Windows.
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
    let scanner = account(&names.scanner)?;
    let installer = if installer_access {
        Some(current_user_sid().map_err(|e| format!("cannot tell who runs this: {e}"))?)
    } else {
        None
    };
    let parts = || [StatePart::Root].into_iter().chain(StatePart::INSIDE);
    // Before anything changes: every folder already there must be a real folder (not a junction
    // that would lead the permissions elsewhere) owned by no one but Windows, Administrators or
    // the services (ruling S6).
    let mut there = Vec::new();
    for part in parts() {
        if check_folder(&part.folder(state), &[&server, &postgres, &scanner])? {
            there.push(part);
        }
    }
    for part in parts() {
        let folder = part.folder(state);
        let sddl = state_sddl(part, &server, &postgres, installer.as_deref());
        if there.contains(&part) {
            steps.note(&format!("folder {} is there already", folder.display()));
        } else {
            // Made with its permissions, never open to more for a moment.
            acl::create(&folder, &sddl)
                .map_err(|e| format!("cannot make folder {}: {e}", folder.display()))?;
            steps.note(&format!("made folder {}", folder.display()));
        }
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

/// Whether the folder `folder` is there, refusing one that is a junction or link, is not a
/// folder, or is owned by anyone but Windows, Administrators or the `services`' accounts
/// (ruling S6).
#[cfg(windows)]
fn check_folder(folder: &Path, services: &[&str]) -> Result<bool, String> {
    let metadata = match std::fs::symlink_metadata(folder) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot read folder {}: {e}", folder.display())),
    };
    if is_reparse_point(&metadata) {
        return Err(format!(
            "refusing {}: it is a junction or link, not a folder",
            folder.display()
        ));
    }
    if !metadata.is_dir() {
        return Err(format!("refusing {}: it is not a folder", folder.display()));
    }
    let (owner, owner_name) = acl::owner(folder)
        .map_err(|e| format!("cannot read the owner of folder {}: {e}", folder.display()))?;
    if !trusted_owner(&owner, services) {
        return Err(format!(
            "refusing {}: it is owned by {}, not by Administrators, SYSTEM or ShareCraft's \
             services; remove it or give it to Administrators first",
            folder.display(),
            owner_name.unwrap_or(owner)
        ));
    }
    Ok(true)
}

#[cfg(not(windows))]
fn prepare_steps(
    _state: &Path,
    _names: &Names,
    _installer_access: bool,
    _steps: &mut Steps,
) -> Result<(), String> {
    Err(NOT_WINDOWS.to_owned())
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
                 (A;;0x100020;;;S-1-5-80-2)"
            );
            for part in [StatePart::Data, StatePart::Logs] {
                assert_eq!(
                    state_sddl(part, SERVER, POSTGRES, installer),
                    "O:BAD:(A;OICI;0x1301bf;;;S-1-5-80-1)"
                );
            }
        }
        // Ruling S6: every part is owned by Administrators too.
        assert_eq!(
            state_sddl(StatePart::Db, SERVER, POSTGRES, None),
            "O:BAD:(A;OICI;FA;;;S-1-5-80-2)"
        );
        assert_eq!(
            state_sddl(StatePart::Db, SERVER, POSTGRES, Some(ADMIN)),
            "O:BAD:(A;OICI;FA;;;S-1-5-80-2)(A;OICI;FA;;;S-1-5-21-1-2-3-500)"
        );
    }

    // Final review C1: PostgreSQL may pass through the state folder to reach `db`, but neither
    // list it nor read the settings file, so setup's check of the folder accepts it.
    #[test]
    fn install_windows_postgres_only_passes_through_the_state_folder() {
        let root = state_sddl(StatePart::Root, SERVER, POSTGRES, None);
        let entry = root
            .split('(')
            .find(|entry| entry.ends_with(";S-1-5-80-2)"))
            .unwrap();
        // FILE_TRAVERSE and SYNCHRONIZE, no inheritance: nothing that reads.
        assert_eq!(entry, "A;;0x100020;;;S-1-5-80-2)");
    }

    #[test]
    fn install_windows_only_windows_administrators_and_the_services_may_own() {
        let services = [SERVER, POSTGRES, "S-1-5-80-3"];
        for owner in [
            "S-1-5-32-544",
            "S-1-5-18",
            "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
            SERVER,
            POSTGRES,
            "S-1-5-80-3",
        ] {
            assert!(trusted_owner(owner, &services), "{owner}");
        }
        for owner in [
            "S-1-5-32-545",
            "S-1-1-0",
            "S-1-5-11",
            ADMIN,
            "S-1-5-80-4",
            "S-1-5-32-5440",
            "",
        ] {
            assert!(!trusted_owner(owner, &services), "{owner}");
        }
    }

    #[test]
    fn install_windows_the_log_never_follows_a_link_or_a_missing_folder() {
        let temp = tempfile::tempdir().unwrap();
        assert!(plain_folder(temp.path()));
        assert!(!plain_folder(&temp.path().join("missing")));
        let file = temp.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(!plain_folder(&file));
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
    fn install_windows_folder_arguments() {
        assert_eq!(
            parse_folders(
                &args(&["--state", r"D:\S", "--program", r"D:\P"]),
                &["--program", "--state"]
            ),
            Ok(Folders {
                program: Some(PathBuf::from(r"D:\P")),
                state: Some(PathBuf::from(r"D:\S")),
            })
        );
        assert_eq!(parse_folders(&[], &[]), Ok(Folders::default()));
        for (bad, allowed) in [
            (&["--program", "x"][..], &["--state"][..]),
            (&["--state", "x"], &[]),
            (&["--state"], &["--state"]),
            (&["--state", ""], &["--state"]),
            (&["--state", "a", "--state", "b"], &["--state"]),
            (&["--final"], &["--program", "--state"]),
        ] {
            assert!(parse_folders(&args(bad), allowed).is_err(), "{bad:?}");
        }
        for bad in [
            &["register", "--final"][..],
            &["start", "--state", "x"],
            &["stop", "extra"],
            &["unregister", "--program", "x"],
            &["firewall", "--program", "x"],
            &["open-address", "--program", "x"],
        ] {
            let error = run(&args(bad)).unwrap_err();
            assert!(error.contains(USAGE), "{bad:?}: {error}");
        }
    }

    #[test]
    fn install_windows_open_address_reads_the_settings_file() {
        let state = tempfile::tempdir().unwrap();
        let folder = state.path().to_str().unwrap();
        let error = run(&args(&["open-address", "--state", folder])).unwrap_err();
        assert!(error.contains("cannot read settings file"), "{error}");
        std::fs::write(
            state.path().join(SETTINGS_FILE),
            "SHARECRAFT_ADDR=0.0.0.0:8787\r\nDATABASE_URL=postgres://u:p@h/d\r\n",
        )
        .unwrap();
        assert_eq!(
            read_settings(state.path()).map(|values| open_address(&values)),
            Ok("http://127.0.0.1:8787".to_owned())
        );
        assert_eq!(run(&args(&["open-address", "--state", folder])), Ok(()));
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
