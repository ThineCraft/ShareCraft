//! `install-windows bring-over --from <folder> [--user <account>] [--check-only] [--program <dir>]
//! [--state <dir>]`: brings a ShareCraft installed from the zip (run by hand, or at sign-in from a
//! Startup shortcut, out of `%LOCALAPPDATA%\ShareCraft`) over into the installed layout, so its
//! database, files and settings carry into the services (D565, D584, D586, ruling Q10).
//!
//! The steps, of which `--check-only` takes the first three:
//! 1. refuse a folder that is not a zip install, a state folder that already holds an install,
//!    and links anywhere in what is to be copied; work out the settings and check them;
//! 2. refuse a database made by another PostgreSQL major version than the installer carries;
//! 3. list the file-share libraries without a stored share login (D586), which stop working
//!    under the service's account; this never stops the bringing over;
//! 4. stop the old ShareCraft with its own `stop.ps1` and wait for its database to stop;
//! 5. copy `db\` and `data\` into the state folder and compare the copies;
//! 6. copy the certificate and key the settings name, when they use certificate files, into the
//!    state folder's `tls` folder (ruling S12c, as `tls-files` does: the service cannot read
//!    them in the user's profile), then write the settings file pointing at the copies, checked
//!    by the server's own rules first (ruling R1). Both files are read in step 1, so one that
//!    cannot be read refuses before anything changes;
//! 7. move the user's start-at-sign-in shortcut into the old folder, as
//!    `ShareCraft-startup.lnk.off` (Q10).
//!
//! The data is copied, never moved, and the old folders are kept (D565): copying lets a failure
//! go back without touching anything of the old install. A failure from step 4 on removes only
//! what this run copied or wrote and moves the shortcut back, so the old install can run as
//! before. It is never started from here, which would give it this process's administrator
//! rights (ruling S8); the message says what could not be put back, and to start ShareCraft from
//! the Start menu if it was running.
//!
//! Only the account running this brings its own ShareCraft over (ruling S8): another account's
//! scripts never run with this process's rights, and its files are narrowed to it anyway.
//! `--user`, if given, must name that same account.
//!
//! No value of `.env`, `settings.cmd` or the user's variables is printed or logged, only names.

// Off Windows only the pure parts and the tests' stand-in use the steps: `bring_over` refuses.
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::tls_files::{self, Copies, Wiped};
use super::{Folders, SETTINGS_FILE, StatePart, Steps, USAGE, is_reparse_point, plain_folder};
use crate::config::Config;
use crate::settings_file::{self, value_of};
use crate::setup::{PG_BIN, PG_DATA, SCANNER_PORT};

const DATABASE_URL: &str = "DATABASE_URL";
const DATA: &str = "SHARECRAFT_DATA";
const ICAP_PORT: &str = "SHARECRAFT_ICAP_PORT";
/// Settings of the zip that the installed layout sets itself or does without.
const NOT_CARRIED: [&str; 4] = [
    "SHARECRAFT_WEB",
    "SHARECRAFT_EDITORS_DIR",
    "SHARECRAFT_PG_PORT",
    ICAP_PORT,
];
/// The name the start-at-sign-in shortcut is kept under in the old folder (Q10).
pub const SHORTCUT_OFF: &str = "ShareCraft-startup.lnk.off";
/// How long the old database has to stop.
const STOP_WAIT: Duration = Duration::from_secs(60);
/// The start of each line naming a file-share library without a share login.
pub const WITHOUT_LOGIN: &str = "file-share library without a share login: ";

/// The variables `settings.cmd` sets, in order (a name set twice keeps its first place and its
/// last value, as `cmd` would leave it), from `text`, its contents. Its lines are
/// `@set "NAME=value"`, `@rem` remarks and blank lines; `%LOCALAPPDATA%` (any case) becomes
/// `local_app_data`, and any other `%NAME%` is left as it is.
///
/// # Errors
/// A line of another form, named by its number only: it may hold a secret.
pub fn parse_settings_cmd(
    text: &str,
    local_app_data: &Path,
) -> Result<Vec<(String, String)>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let local = local_app_data.display().to_string();
    let local = local.trim_end_matches(['\\', '/']);
    let mut values: Vec<(String, String)> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        let bad = || format!("settings.cmd: line {} is not understood", index + 1);
        let lower = line.to_ascii_lowercase();
        let body = lower.strip_prefix('@').unwrap_or(&lower);
        if body.is_empty() || body == "rem" || body.starts_with("rem ") || body.starts_with("::") {
            continue;
        }
        let rest = line.strip_prefix('@').unwrap_or(line);
        let inner = rest
            .get(..4)
            .filter(|word| word.eq_ignore_ascii_case("set "))
            .and_then(|_| rest.get(4..))
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix('"'))
            .and_then(|rest| rest.strip_suffix('"'))
            .ok_or_else(bad)?;
        let (name, value) = inner.split_once('=').ok_or_else(bad)?;
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(bad());
        }
        let value = replace_ignoring_case(value, "%LOCALAPPDATA%", local);
        match values.iter_mut().find(|(known, _)| known == name) {
            Some((_, old)) => *old = value,
            None => values.push((name.to_owned(), value)),
        }
    }
    Ok(values)
}

/// `text` with each `pattern` (upper-case ASCII), in any case, replaced by `with`.
fn replace_ignoring_case(text: &str, pattern: &str, with: &str) -> String {
    // Upper-casing ASCII keeps every byte where it was.
    let upper = text.to_ascii_uppercase();
    let mut out = String::new();
    let mut start = 0;
    while let Some(at) = upper.get(start..).and_then(|rest| rest.find(pattern)) {
        let at = start + at;
        out.push_str(text.get(start..at).unwrap_or_default());
        out.push_str(with);
        start = at + pattern.len();
    }
    out.push_str(text.get(start..).unwrap_or_default());
    out
}

/// The settings the installed ShareCraft keeps from the zip install, in the order they are
/// written: `DATABASE_URL` from the old `.env` as it is; `SHARECRAFT_PG_BIN`,
/// `SHARECRAFT_PG_DATA` and `SHARECRAFT_DATA` for the program folder `program` and the state
/// folder `state`; `SHARECRAFT_SCANNER_PORT` = the old `SHARECRAFT_ICAP_PORT`; then every other
/// `SHARECRAFT_*` of `settings.cmd` (`old`), then those of the user's variables (`user_vars`,
/// names in any case) that `settings.cmd` does not set. `SHARECRAFT_WEB`,
/// `SHARECRAFT_EDITORS_DIR`, `SHARECRAFT_PG_PORT` and `SHARECRAFT_ICAP_PORT` are never carried.
#[must_use]
pub fn carried_settings(
    old: &[(String, String)],
    user_vars: &[(String, String)],
    database_url: &str,
    program: &Path,
    state: &Path,
) -> Vec<(String, String)> {
    let mut out = vec![
        (DATABASE_URL.to_owned(), database_url.to_owned()),
        (
            PG_BIN.to_owned(),
            program.join("pgsql").join("bin").display().to_string(),
        ),
        (
            PG_DATA.to_owned(),
            StatePart::Db.folder(state).display().to_string(),
        ),
        (
            DATA.to_owned(),
            StatePart::Data.folder(state).display().to_string(),
        ),
    ];
    if let Some(port) = value_of(old, ICAP_PORT) {
        out.push((SCANNER_PORT.to_owned(), port.to_owned()));
    }
    for (name, value) in old.iter().chain(user_vars) {
        let name = name.to_ascii_uppercase();
        if !name.starts_with("SHARECRAFT_")
            || name == SCANNER_PORT
            || NOT_CARRIED.contains(&name.as_str())
            || out.iter().any(|(known, _)| *known == name)
        {
            continue;
        }
        out.push((name, value.clone()));
    }
    out
}

/// Something in a folder tree: a folder, or a file of the size given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Folder,
    File(u64),
}

/// Everything in the folder `root`, by path relative to it, sorted (so a folder comes before
/// what it holds). Nothing is followed: a junction, a link or anything but a file or a folder is
/// refused, and so is a `root` that is not a real folder.
fn walk(root: &Path) -> Result<Vec<(PathBuf, Item)>, String> {
    if !plain_folder(root) {
        return Err(format!(
            "refusing {}: it is not a folder, or it is a junction or link",
            root.display()
        ));
    }
    let mut out = Vec::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        let full = root.join(&folder);
        let entries =
            std::fs::read_dir(&full).map_err(|e| format!("cannot read {}: {e}", full.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read {}: {e}", full.display()))?;
            let relative = folder.join(entry.file_name());
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            if is_reparse_point(&metadata) {
                return Err(format!(
                    "refusing {}: it is a junction or link, which is never followed",
                    path.display()
                ));
            }
            if metadata.is_dir() {
                folders.push(relative.clone());
                out.push((relative, Item::Folder));
            } else if metadata.is_file() {
                out.push((relative, Item::File(metadata.len())));
            } else {
                return Err(format!(
                    "refusing {}: it is not a file or a folder",
                    path.display()
                ));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// The number of files in `items` and their bytes.
fn totals(items: &[(PathBuf, Item)]) -> (u64, u64) {
    items
        .iter()
        .fold((0, 0), |(files, bytes), (_, item)| match item {
            Item::File(size) => (files + 1, bytes + size),
            Item::Folder => (files, bytes),
        })
}

/// Whether the folder trees `from` and `to` hold the same folders and files, each file of the
/// same size: the number of files and their bytes.
///
/// # Errors
/// Which path differs (relative to both, with both sizes for a file), or a tree that cannot be
/// read or holds a junction or link.
pub fn compare_trees(from: &Path, to: &Path) -> Result<(u64, u64), String> {
    let old = walk(from)?;
    let new: std::collections::BTreeMap<PathBuf, Item> = walk(to)?.into_iter().collect();
    for (path, item) in &old {
        match (item, new.get(path)) {
            (_, None) => {
                return Err(format!(
                    "{} is in {} but not in {}",
                    path.display(),
                    from.display(),
                    to.display()
                ));
            }
            (Item::File(a), Some(Item::File(b))) if a != b => {
                return Err(format!(
                    "{} is {a} bytes in {} but {b} bytes in {}",
                    path.display(),
                    from.display(),
                    to.display()
                ));
            }
            (a, Some(b)) if a != b && (*a == Item::Folder || *b == Item::Folder) => {
                return Err(format!(
                    "{} is a file in one of {} and {} and a folder in the other",
                    path.display(),
                    from.display(),
                    to.display()
                ));
            }
            _ => {}
        }
    }
    let known: std::collections::BTreeSet<&PathBuf> = old.iter().map(|(path, _)| path).collect();
    if let Some(extra) = new.keys().find(|path| !known.contains(path)) {
        return Err(format!(
            "{} is in {} but not in {}",
            extra.display(),
            to.display(),
            from.display()
        ));
    }
    Ok(totals(&old))
}

/// The names of the file-share libraries in the database at `database_url` whose file server has
/// no stored share login (D586). The zip ran as the signed-in user, who could reach those
/// shares with their own Windows sign-in; the service cannot.
///
/// # Errors
/// "the old database could not be reached", or could not be read. The address is never shown.
pub async fn share_libraries_without_login(database_url: &str) -> Result<Vec<String>, String> {
    let unreachable = "the old database could not be reached".to_owned();
    let db = tokio::time::timeout(Duration::from_secs(30), records::Db::connect(database_url))
        .await
        .map_err(|_| unreachable.clone())?
        .map_err(|_| unreachable)?;
    let unreadable = |_| "the old database's file-share libraries could not be read".to_owned();
    let sources = db.share_sources().await.map_err(unreadable)?;
    let logins = db.share_logins().await.map_err(unreadable)?;
    let mut names = Vec::new();
    for (library, location) in sources {
        // A drive-letter share needs no login of a file server.
        let Some(server) = records::SharePath::parse(&location)
            .ok()
            .and_then(|path| path.server())
        else {
            continue;
        };
        if logins.iter().any(|login| login.server == server) {
            continue;
        }
        match db.node(library).await.map_err(unreadable)? {
            Some(node) if node.deleted => {}
            Some(node) => names.push(node.name),
            None => names.push(format!("a library on {server} whose name was not found")),
        }
    }
    names.sort();
    Ok(names)
}

/// Brings the zip install in `from` (`%LOCALAPPDATA%\ShareCraft` of the account running this,
/// which `user`, if given, must name) over into the state folder `state`, for the program in
/// `program`; with `check_only`, only checks that it can (see the module's steps). Logs its steps
/// in `<state>\logs` when that folder is there.
///
/// # Errors
/// A refusal, or a failure, with what was put back.
#[cfg(windows)]
pub async fn bring_over(
    from: &Path,
    user: Option<&str>,
    program: &Path,
    state: &Path,
    check_only: bool,
) -> Result<String, String> {
    let mut steps = Steps::new("bring-over");
    let done = bring_over_with(
        &windows::System,
        from,
        user,
        program,
        state,
        check_only,
        STOP_WAIT,
        &mut steps,
    )
    .await;
    if let Ok(summary) = &done {
        steps.note(summary.lines().next().unwrap_or_default());
    }
    steps.finish(state, done.as_ref().err());
    done
}

/// Bringing over is for Windows.
///
/// # Errors
/// Always: this is not Windows.
#[cfg(not(windows))]
#[allow(clippy::unused_async)]
pub async fn bring_over(
    _from: &Path,
    _user: Option<&str>,
    _program: &Path,
    _state: &Path,
    _check_only: bool,
) -> Result<String, String> {
    Err(super::NOT_WINDOWS.to_owned())
}

/// The arguments of `bring-over`.
#[derive(Debug)]
pub(super) struct Args {
    pub(super) from: PathBuf,
    pub(super) user: Option<String>,
    pub(super) check_only: bool,
    pub(super) folders: Folders,
}

/// The arguments of `bring-over`: `--from <folder> [--user <account>] [--check-only]
/// [--program <dir>] [--state <dir>]`.
pub(super) fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut from = None;
    let mut user = None;
    let mut check_only = false;
    let mut folders = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--check-only" => {
                check_only = true;
                continue;
            }
            "--from" => &mut from,
            "--user" => &mut user,
            "--program" | "--state" => {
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
            .ok_or_else(|| format!("{arg} needs a value"))?;
        if slot.replace(value.clone()).is_some() {
            return Err(format!("{arg} is given twice"));
        }
    }
    let folders = super::parse_folders(&folders, &["--program", "--state"])?;
    let from = from.ok_or_else(|| format!("bring-over needs --from <folder>; {USAGE}"))?;
    Ok(Args {
        from: PathBuf::from(from),
        user,
        check_only,
        folders,
    })
}

/// The account running this, whose zip install is brought over (ruling S8), as the registry and
/// Windows know it.
#[derive(Debug, Clone)]
pub(crate) struct UserPlace {
    /// The account's name, for messages.
    pub(crate) account: String,
    /// The account's identifier.
    pub(crate) sid: String,
    /// The account's own environment variables (`HKU\<SID>\Environment`), values not expanded.
    pub(crate) variables: Vec<(String, String)>,
    /// The account's `APPDATA` (roaming) folder, if the registry names it.
    pub(crate) roaming: Option<PathBuf>,
    /// The account's own Local AppData folder (`Shell Folders\Local AppData`), if the registry
    /// names it: the only place a zip install is brought over from (ruling S9).
    pub(crate) local_app_data: Option<PathBuf>,
}

/// Administrators and SYSTEM: owners of a folder that name no account of their own.
const NO_ONES_OWN: [&str; 2] = ["S-1-5-32-544", "S-1-5-18"];

/// What bringing over needs from outside the folders: Windows, the old install's scripts and
/// its database. Tests stand in for it.
pub(crate) trait Host {
    /// The account running this.
    fn user(&self) -> Result<UserPlace, String>;
    /// The identifier of the account `name`.
    fn account_sid(&self, name: &str) -> Result<String, String>;
    /// The owner of `path`: its identifier and, if Windows knows it, its name.
    fn owner(&self, path: &Path) -> Result<(String, Option<String>), String>;
    /// What `pg_ctl --version` prints.
    fn pg_ctl_version(&self, pg_ctl: &Path) -> Result<String, String>;
    /// Makes the folder `folder` for the copies of the certificate and key, which only SYSTEM,
    /// Administrators and the server's service may read, or sets those permissions again on the
    /// one there (see [`tls_files::private_folder`]): whether this made it.
    fn private_tls_folder(&self, folder: &Path) -> Result<bool, String>;
    /// See [`share_libraries_without_login`].
    async fn libraries_without_login(&self, database_url: &str) -> Result<Vec<String>, String>;
    /// Runs the old install's PowerShell script `script` with `args`, for the account whose
    /// `LOCALAPPDATA` is `local` and `APPDATA` is `roaming`.
    fn run_script(
        &self,
        script: &Path,
        local: &Path,
        roaming: &Path,
        args: &[&str],
    ) -> Result<(), String>;
}

/// The PostgreSQL major version in `text`: the first word starting with a digit (`18.1` of
/// `pg_ctl (PostgreSQL) 18.1`, or `PG_VERSION`'s `17`); two numbers before version 10.
fn major_version(text: &str) -> Option<String> {
    let word = text
        .split_whitespace()
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut numbers = word
        .split(|c: char| !c.is_ascii_digit())
        .filter(|number| !number.is_empty());
    let first = numbers.next()?;
    if first.parse::<u32>().ok()? < 10 {
        Some(format!("{first}.{}", numbers.next()?))
    } else {
        Some(first.to_owned())
    }
}

/// The path `relative` (written with backslashes, as Windows does) under `root`, joined part by
/// part so that it means the same on every system the tests run on.
fn under(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('\\')
        .fold(root.to_owned(), |path, part| path.join(part))
}

/// Whether `path` is there (a link counts, and is not followed).
fn there(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Whether `path` is a real file, not reached through a link.
fn plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// The certificate and key the old settings name, read, and where they are copied to.
struct TlsCopy {
    cert: PathBuf,
    key: PathBuf,
    cert_bytes: Wiped,
    key_bytes: Wiped,
    copies: Copies,
}

/// What is known once the checks have passed.
struct Checked {
    local: PathBuf,
    roaming: PathBuf,
    shortcut: PathBuf,
    /// The settings to write; with certificate files, naming the copies.
    settings: Vec<(String, String)>,
    tls: Option<TlsCopy>,
}

/// The certificate and key `settings` name when they use certificate files, read now so that
/// one that cannot be read refuses before anything changes (ruling S12c); `settings` then name
/// the copies in the state folder `state`.
fn tls_copy(settings: &mut [(String, String)], state: &Path) -> Result<Option<TlsCopy>, String> {
    use crate::setup::{TLS_CERT, TLS_KEY};
    let Some((cert, key)) = tls_files::sources(settings)? else {
        return Ok(None);
    };
    let cert_bytes = Wiped(tls_files::read_source(&cert, "certificate")?);
    let key_bytes = Wiped(tls_files::read_source(&key, "key")?);
    let copies = tls_files::copies(state);
    for (name, value) in settings.iter_mut() {
        let copy = match name.as_str() {
            TLS_CERT => &copies.cert,
            TLS_KEY => &copies.key,
            _ => continue,
        };
        *value = copy.display().to_string();
    }
    Ok(Some(TlsCopy {
        cert,
        key,
        cert_bytes,
        key_bytes,
        copies,
    }))
}

/// Steps 1 to 3: everything is checked, nothing is changed.
async fn check(
    host: &impl Host,
    from: &Path,
    account: Option<&str>,
    program: &Path,
    state: &Path,
    check_only: bool,
    steps: &mut Steps,
) -> Result<(Checked, String), String> {
    if !plain_folder(from) {
        return Err(format!(
            "refusing {}: it is not a folder, or it is a junction or link",
            from.display()
        ));
    }
    let not_zip = |what: &str| {
        format!(
            "{} does not hold a ShareCraft that can be brought over: {what} is missing",
            from.display()
        )
    };
    for file in [".env", "settings.cmd", r"db\PG_VERSION"] {
        if !plain_file(&under(from, file)) {
            return Err(not_zip(&under(from, file).display().to_string()));
        }
    }
    for folder in ["db", "data"] {
        if !plain_folder(&from.join(folder)) {
            return Err(not_zip(&format!("folder {}", from.join(folder).display())));
        }
    }
    if state.starts_with(from) || from.starts_with(state) {
        return Err(format!(
            "{} and {} must not lie in each other",
            from.display(),
            state.display()
        ));
    }
    // State: nothing of an install there already.
    let holds = || format!("{} already holds an install", state.display());
    if there(&state.join(SETTINGS_FILE)) {
        return Err(holds());
    }
    for part in [StatePart::Db, StatePart::Data] {
        let folder = part.folder(state);
        if !there(&folder) {
            continue;
        }
        if !plain_folder(&folder) {
            return Err(format!(
                "{}: {} is not a folder, or it is a junction or link",
                holds(),
                folder.display()
            ));
        }
        let mut entries = std::fs::read_dir(&folder)
            .map_err(|e| format!("cannot read {}: {e}", folder.display()))?;
        if entries.next().is_some() {
            return Err(holds());
        }
    }
    // Only the account running this may bring its own ShareCraft over (ruling S8): another
    // account's scripts are never run with this process's administrator rights, and its files
    // are narrowed to it anyway.
    let user = host.user()?;
    let belongs = |account: &str| {
        format!(
            "the ShareCraft in {} belongs to {account}. Sign in to Windows as {account} (an \
             administrator) and run the installer there.",
            from.display()
        )
    };
    if let Some(account) = account
        && host.account_sid(account)? != user.sid
    {
        return Err(belongs(account));
    }
    let (owner, owner_name) = host.owner(from)?;
    if owner != user.sid && !NO_ONES_OWN.contains(&owner.as_str()) {
        return Err(belongs(&owner_name.unwrap_or(owner)));
    }
    let local = from
        .parent()
        .ok_or_else(|| format!("cannot tell the LOCALAPPDATA folder of {}", from.display()))?
        .to_owned();
    // Ruling S9: the old install, and the scripts that stop it, lie in the running account's
    // own Local AppData, with no link on the way down, and the scripts are its own (or
    // Administrators' or SYSTEM's). Otherwise someone else could have planted or changed them,
    // and they would run with this process's rights.
    let own_local = user.local_app_data.as_deref().ok_or_else(|| {
        format!(
            "cannot tell the Local AppData folder of {}, so {} cannot be checked",
            user.account,
            from.display()
        )
    })?;
    let someone_else = |path: &Path| -> String {
        let account = host
            .owner(path)
            .map(|(sid, name)| name.unwrap_or(sid))
            .unwrap_or_else(|_| "another account".to_owned());
        belongs(&account)
    };
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    let same_folder = match (real(&local), real(own_local)) {
        (Some(a), Some(b)) => a
            .display()
            .to_string()
            .eq_ignore_ascii_case(&b.display().to_string()),
        _ => false,
    };
    if !same_folder || !plain_folder(&local) {
        return Err(someone_else(&local));
    }
    let scripts = under(&local, r"Programs\ShareCraft\scripts");
    for folder in [
        from.to_owned(),
        local.join("Programs"),
        under(&local, r"Programs\ShareCraft"),
        scripts.clone(),
    ] {
        if !plain_folder(&folder) {
            return Err(format!(
                "refusing {}: it is not a folder, or it is a junction or link",
                folder.display()
            ));
        }
    }
    for script in ["stop.ps1", "common.ps1"] {
        let path = scripts.join(script);
        if !plain_file(&path) {
            return Err(format!(
                "cannot find {}, which stops the old ShareCraft",
                path.display()
            ));
        }
        let (owner, owner_name) = host.owner(&path)?;
        if owner != user.sid && !NO_ONES_OWN.contains(&owner.as_str()) {
            return Err(belongs(&owner_name.unwrap_or(owner)));
        }
    }
    let roaming = match &user.roaming {
        Some(roaming) => roaming.clone(),
        None => local
            .parent()
            .map(|profile| profile.join("Roaming"))
            .ok_or_else(|| format!("cannot tell the APPDATA folder of {}", user.account))?,
    };
    let shortcut = under(
        &roaming,
        r"Microsoft\Windows\Start Menu\Programs\Startup\ShareCraft.lnk",
    );
    if there(&shortcut) && there(&from.join(SHORTCUT_OFF)) {
        return Err(format!(
            "{} is there already; move it away first",
            from.join(SHORTCUT_OFF).display()
        ));
    }

    // What is to be copied: no link anywhere in it.
    let (db_files, db_bytes) = totals(&walk(&from.join("db"))?);
    let (data_files, data_bytes) = totals(&walk(&from.join("data"))?);
    steps.note(&format!(
        "{} holds a database of {db_files} files ({db_bytes} bytes) and {data_files} data files \
         ({data_bytes} bytes)",
        from.display()
    ));

    // The settings: names only are ever shown.
    let env_path = from.join(".env");
    let env_text = std::fs::read_to_string(&env_path)
        .map_err(|e| format!("cannot read {}: {e}", env_path.display()))?;
    let env = settings_file::parse_values(&env_path, &env_text).map_err(|e| e.to_string())?;
    let database_url = value_of(&env, DATABASE_URL)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| format!("{} does not set DATABASE_URL", env_path.display()))?
        .to_owned();
    let cmd_path = from.join("settings.cmd");
    let cmd_text = std::fs::read_to_string(&cmd_path)
        .map_err(|e| format!("cannot read {}: {e}", cmd_path.display()))?;
    let old = parse_settings_cmd(&cmd_text, &local)
        .map_err(|e| format!("{}: {e}", cmd_path.display()))?;
    if value_of(&old, ICAP_PORT).is_none() {
        return Err(format!(
            "{} does not set {ICAP_PORT}, the stand-in scanner's port",
            cmd_path.display()
        ));
    }
    if let Some(data) = value_of(&old, DATA) {
        let wanted = from.join("data").display().to_string();
        let plain = |path: &str| path.replace('/', "\\").trim_end_matches('\\').to_owned();
        if !plain(data).eq_ignore_ascii_case(&plain(&wanted)) {
            return Err(format!(
                "{} keeps the data in another folder than {wanted}, and only {wanted} is brought \
                 over",
                cmd_path.display()
            ));
        }
    }
    let mut settings = carried_settings(&old, &user.variables, &database_url, program, state);
    let tls = tls_copy(&mut settings, state)?;
    if let Some(tls) = &tls {
        steps.note(&format!(
            "the certificate {} and the key {} are copied into {}",
            tls.cert.display(),
            tls.key.display(),
            tls.copies.folder.display()
        ));
    }
    for (name, value) in &settings {
        let from_user = value_of(&old, name).is_none()
            && user
                .variables
                .iter()
                .any(|(variable, _)| variable.eq_ignore_ascii_case(name));
        if from_user && value.contains('%') {
            steps.note(&format!(
                "warning: {name}, from the variables of {}, holds a % and is carried as it is, \
                 not expanded",
                user.account
            ));
        }
    }
    settings_text(&settings)?;
    steps.note(&format!(
        "settings to carry: {}",
        settings
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));

    // Step 2: the same PostgreSQL major version.
    let pg_ctl = under(program, r"pgsql\bin\pg_ctl.exe");
    let version_path = under(from, r"db\PG_VERSION");
    let made_by = std::fs::read_to_string(&version_path)
        .ok()
        .as_deref()
        .and_then(major_version)
        .ok_or_else(|| format!("cannot read the version in {}", version_path.display()))?;
    let carries = major_version(&host.pg_ctl_version(&pg_ctl)?)
        .ok_or_else(|| format!("cannot tell the version of {}", pg_ctl.display()))?;
    if made_by != carries {
        return Err(format!(
            "the database was made by PostgreSQL {made_by}; this installer carries {carries}"
        ));
    }

    // Step 3: libraries that lose their access to a share (D586); never a refusal.
    let mut said = String::new();
    match host.libraries_without_login(&database_url).await {
        Ok(names) => {
            for name in names {
                let line = format!("{WITHOUT_LOGIN}{name}");
                steps.keep(&line);
                said.push_str(&format!("\n{line}"));
            }
        }
        Err(e) => {
            let line = format!(
                "could not check the file-share libraries for share logins: {e}; any that has \
                 none stops working until it has one"
            );
            steps.keep(&line);
            said.push_str(&format!("\n{line}"));
        }
    }
    // Copying needs the folders `prepare` makes, with their permissions.
    if !check_only {
        for part in [StatePart::Root, StatePart::Db, StatePart::Data] {
            if !plain_folder(&part.folder(state)) {
                return Err(format!(
                    "{} is missing; run install-windows prepare first",
                    part.folder(state).display()
                ));
            }
        }
    }
    Ok((
        Checked {
            local,
            roaming,
            shortcut,
            settings,
            tls,
        },
        said,
    ))
}

/// The settings file's text for `settings`, if the server would take it (ruling R1).
fn settings_text(settings: &[(String, String)]) -> Result<String, String> {
    let changes: Vec<(&str, Option<&str>)> = settings
        .iter()
        .map(|(name, value)| (name.as_str(), Some(value.as_str())))
        .collect();
    let text = settings_file::updated_text("", &changes).map_err(|e| e.to_string())?;
    let values =
        settings_file::parse_values(Path::new(SETTINGS_FILE), &text).map_err(|e| e.to_string())?;
    Config::from_lookup(&|name| value_of(&values, name).map(str::to_owned))
        .map_err(|e| format!("the server would refuse the settings brought over: {e}"))?;
    Ok(text)
}

/// What this run has changed, so a failure can put it back.
#[derive(Default)]
struct Done {
    /// Files and folders copied into the state folder, in the order they were made.
    made: Vec<PathBuf>,
    /// The settings file, once written.
    settings: Option<PathBuf>,
    /// Where the shortcut was moved from and to.
    shortcut: Option<(PathBuf, PathBuf)>,
    /// Whether the old ShareCraft was running when this run stopped it.
    was_running: bool,
}

/// Moves the file `from` to `to` with `rename`, or, where that fails (another volume, a share,
/// a redirected folder), by copying it and deleting the original; a copy whose original cannot
/// be deleted is taken away again.
fn move_file(
    from: &Path,
    to: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let Err(renaming) = rename(from, to) else {
        return Ok(());
    };
    let failed = |e: &dyn std::fmt::Display| {
        format!(
            "cannot move {} to {}: {renaming}; nor copy it: {e}",
            from.display(),
            to.display()
        )
    };
    if there(to) {
        return Err(failed(&"the place it goes to is taken"));
    }
    std::fs::copy(from, to).map_err(|e| failed(&e))?;
    if let Err(e) = std::fs::remove_file(from) {
        let _ = std::fs::remove_file(to);
        return Err(failed(&e));
    }
    Ok(())
}

/// Copies the tree `from` into the empty folder `to`, noting each file and folder made in
/// `made`. Files are written anew (never with `CopyFile`), so each takes the permissions of the
/// state folder; nothing there is ever overwritten.
fn copy_tree(from: &Path, to: &Path, made: &mut Vec<PathBuf>) -> Result<(), String> {
    for (path, item) in walk(from)? {
        let (source, target) = (from.join(&path), to.join(&path));
        match item {
            Item::Folder => {
                std::fs::create_dir(&target)
                    .map_err(|e| format!("cannot make folder {}: {e}", target.display()))?;
                made.push(target);
            }
            Item::File(_) => {
                let mut input = std::fs::File::open(&source)
                    .map_err(|e| format!("cannot read {}: {e}", source.display()))?;
                let mut output = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(|e| format!("cannot make {}: {e}", target.display()))?;
                made.push(target.clone());
                std::io::copy(&mut input, &mut output)
                    .and_then(|_| output.sync_all())
                    .map_err(|e| {
                        format!(
                            "cannot copy {} to {}: {e}",
                            source.display(),
                            target.display()
                        )
                    })?;
            }
        }
    }
    Ok(())
}

/// Steps 4 to 7, noting in `done` what was changed.
async fn switch(
    host: &impl Host,
    from: &Path,
    state: &Path,
    checked: &Checked,
    stop_wait: Duration,
    done: &mut Done,
    steps: &mut Steps,
) -> Result<String, String> {
    let scripts = under(&checked.local, r"Programs\ShareCraft\scripts");
    let pid = under(from, r"db\postmaster.pid");
    done.was_running = there(&pid) || there(&under(from, r"run\server.pid"));
    host.run_script(
        &scripts.join("stop.ps1"),
        &checked.local,
        &checked.roaming,
        &[],
    )?;
    let started = Instant::now();
    while there(&pid) {
        if started.elapsed() >= stop_wait {
            return Err(format!(
                "the old database did not stop within {} s: {} is still there. The old database \
                 may have stopped unexpectedly earlier and left it behind: start ShareCraft and \
                 then stop it from the Start menu (start.ps1, then stop.ps1 in {}), and bring it \
                 over again",
                stop_wait.as_secs(),
                pid.display(),
                scripts.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    steps.note("stopped the old ShareCraft");

    let mut counts = Vec::new();
    for part in [StatePart::Db, StatePart::Data] {
        let name = if part == StatePart::Db { "db" } else { "data" };
        let (source, target) = (from.join(name), part.folder(state));
        copy_tree(&source, &target, &mut done.made)?;
        let (files, bytes) =
            compare_trees(&source, &target).map_err(|e| format!("the copy does not match: {e}"))?;
        steps.note(&format!(
            "copied {} to {}: {files} files, {bytes} bytes, the same as the old",
            source.display(),
            target.display()
        ));
        counts.push((files, bytes));
    }

    if let Some(tls) = &checked.tls {
        let folder = &tls.copies.folder;
        if host.private_tls_folder(folder)? {
            done.made.push(folder.clone());
        }
        for (what, source, copy, bytes) in [
            ("certificate", &tls.cert, &tls.copies.cert, &tls.cert_bytes),
            ("key", &tls.key, &tls.copies.key, &tls.key_bytes),
        ] {
            tls_files::write_copy(copy, &bytes.0)?;
            done.made.push(copy.clone());
            steps.note(&format!(
                "copied the {what} {} to {}",
                source.display(),
                copy.display()
            ));
        }
    }

    let settings = state.join(SETTINGS_FILE);
    let text = settings_text(&checked.settings)?;
    if there(&settings) {
        return Err(format!(
            "{} appeared while the data was copied; it is left alone",
            settings.display()
        ));
    }
    settings_file::write(&settings, &text).map_err(|e| e.to_string())?;
    done.settings = Some(settings.clone());
    settings_file::check_private(&settings).map_err(|e| e.to_string())?;
    steps.note(&format!("wrote the settings file {}", settings.display()));

    let off = from.join(SHORTCUT_OFF);
    if there(&checked.shortcut) {
        move_file(&checked.shortcut, &off, |a, b| std::fs::rename(a, b))?;
        done.shortcut = Some((checked.shortcut.clone(), off.clone()));
        steps.note(&format!(
            "moved the start-at-sign-in shortcut {} to {}",
            checked.shortcut.display(),
            off.display()
        ));
    } else {
        steps.note(&format!(
            "there is no start-at-sign-in shortcut {}",
            checked.shortcut.display()
        ));
    }
    let (db, data) = match counts.as_slice() {
        [db, data] => (*db, *data),
        _ => ((0, 0), (0, 0)),
    };
    Ok(format!(
        "brought over {} into {}: the database ({} files, {} bytes), the data ({} files, {} \
         bytes) and the settings; the old folders are kept",
        from.display(),
        state.display(),
        db.0,
        db.1,
        data.0,
        data.1
    ))
}

/// Puts back what `done` lists: what could not be put back, for the message. The old ShareCraft
/// is never started from here: this process's administrator rights would go with it (ruling S8).
fn put_back(done: &Done, steps: &mut Steps) -> Vec<String> {
    let mut left = Vec::new();
    if let Some(settings) = &done.settings
        && let Err(e) = std::fs::remove_file(settings)
    {
        left.push(format!("cannot remove {}: {e}", settings.display()));
    }
    for path in done.made.iter().rev() {
        let removed = if plain_folder(path) {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        };
        if let Err(e) = removed {
            left.push(format!("cannot remove {}: {e}", path.display()));
        }
    }
    if left.is_empty() {
        steps.note("removed what was copied and written");
    }
    if let Some((shortcut, off)) = &done.shortcut {
        match move_file(off, shortcut, |a, b| std::fs::rename(a, b)) {
            Ok(()) => steps.note(&format!(
                "moved the start-at-sign-in shortcut back to {}",
                shortcut.display()
            )),
            Err(e) => left.push(e),
        }
    }
    left
}

/// [`bring_over`] with `host` for the world outside the folders, waiting up to `stop_wait` for
/// the old database to stop.
#[allow(clippy::too_many_arguments)]
async fn bring_over_with(
    host: &impl Host,
    from: &Path,
    user: Option<&str>,
    program: &Path,
    state: &Path,
    check_only: bool,
    stop_wait: Duration,
    steps: &mut Steps,
) -> Result<String, String> {
    let (checked, said) = check(host, from, user, program, state, check_only, steps).await?;
    if check_only {
        return Ok(format!(
            "{} can be brought over into {}{said}",
            from.display(),
            state.display()
        ));
    }
    let mut done = Done::default();
    match switch(host, from, state, &checked, stop_wait, &mut done, steps).await {
        Ok(summary) => Ok(format!("{summary}{said}")),
        Err(failure) => {
            let left = put_back(&done, steps);
            let mut message = if left.is_empty() {
                format!(
                    "{failure}. Nothing was brought over: what was copied was removed, and the \
                     old folders are as they were."
                )
            } else {
                format!(
                    "{failure}. Nothing was brought over, but not all could be put back: {}.",
                    left.join("; ")
                )
            };
            if done.was_running {
                message.push_str(" Start ShareCraft again from the Start menu.");
            }
            Err(message)
        }
    }
}

/// Windows as bringing over sees it.
#[cfg(windows)]
mod windows {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use super::{Host, UserPlace};
    use crate::install_windows::registry;
    use crate::settings_file::acl_windows::current_user_sid;

    /// This computer.
    pub(super) struct System;

    impl Host for System {
        fn user(&self) -> Result<UserPlace, String> {
            let account = std::env::var("USERNAME").unwrap_or_else(|_| "this user".to_owned());
            let sid = current_user_sid().map_err(|e| format!("cannot tell who runs this: {e}"))?;
            let unreadable = |e: std::io::Error| {
                format!("cannot read the settings of {account} in the registry: {e}")
            };
            let variables = registry::user_values(&sid, "Environment")
                .map_err(unreadable)?
                .ok_or_else(|| {
                    format!(
                        "the settings of {account} cannot be read while {account} is not signed \
                         in: sign in once as {account}, or run the installer as {account}"
                    )
                })?;
            let folders = registry::user_values(
                &sid,
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders",
            )
            .map_err(unreadable)?
            .unwrap_or_default();
            let folder = |wanted: &str| {
                folders
                    .iter()
                    .find(|(name, value)| name.eq_ignore_ascii_case(wanted) && !value.is_empty())
                    .map(|(_, value)| PathBuf::from(value))
            };
            Ok(UserPlace {
                roaming: folder("AppData"),
                local_app_data: folder("Local AppData"),
                account,
                sid,
                variables,
            })
        }

        fn account_sid(&self, name: &str) -> Result<String, String> {
            registry::account_sid(name).map_err(|e| format!("cannot find the account {name}: {e}"))
        }

        fn owner(&self, path: &Path) -> Result<(String, Option<String>), String> {
            crate::install_windows::acl::owner(path)
                .map_err(|e| format!("cannot read the owner of {}: {e}", path.display()))
        }

        fn private_tls_folder(&self, folder: &Path) -> Result<bool, String> {
            crate::install_windows::tls_files::private_folder(
                folder,
                &crate::install_windows::Names::installed().server,
            )
        }

        fn pg_ctl_version(&self, pg_ctl: &Path) -> Result<String, String> {
            let output = Command::new(pg_ctl)
                .arg("--version")
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("cannot run {}: {e}", pg_ctl.display()))?;
            if !output.status.success() {
                return Err(format!("{} --version failed", pg_ctl.display()));
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }

        async fn libraries_without_login(&self, database_url: &str) -> Result<Vec<String>, String> {
            super::share_libraries_without_login(database_url).await
        }

        fn run_script(
            &self,
            script: &Path,
            local: &Path,
            roaming: &Path,
            args: &[&str],
        ) -> Result<(), String> {
            let windows = std::env::var_os("SystemRoot")
                .filter(|root| !root.is_empty())
                .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
            let powershell = windows.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
            let output = Command::new(&powershell)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(script)
                .args(args)
                .env("LOCALAPPDATA", local)
                .env("APPDATA", roaming)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("cannot run {}: {e}", powershell.display()))?;
            if output.status.success() {
                return Ok(());
            }
            // The scripts print no secret (common.ps1 says so); their last words say why.
            let mut said = String::from_utf8_lossy(&output.stdout).into_owned();
            said.push_str(&String::from_utf8_lossy(&output.stderr));
            let last: Vec<&str> = said
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            let last = last
                .get(last.len().saturating_sub(3)..)
                .unwrap_or_default()
                .join(" ");
            Err(format!(
                "{} failed ({}): {last}",
                script.display(),
                output.status.code().map_or_else(
                    || "no exit code".to_owned(),
                    |code| format!("exit code {code}")
                )
            ))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::settings_file::value_of;
    use std::sync::Mutex;

    /// What `Write-SettingsFile` in `packaging/windows/scripts/common.ps1` writes.
    const ZIP_SETTINGS: &str = "@rem ShareCraft settings, written by the installer. The Start \
shortcut reads them;\r\n\
@rem \"call\" this file from a Command Prompt to run sharecraft-server.exe by hand.\r\n\
@rem The database password is in .env next to this file: never share or print it.\r\n\
@set \"SHARECRAFT_ADDR=127.0.0.1:8787\"\r\n\
@set \"SHARECRAFT_DATA=%LOCALAPPDATA%\\ShareCraft\\data\"\r\n\
@set \"SHARECRAFT_WEB=%LOCALAPPDATA%\\Programs\\ShareCraft\\web\"\r\n\
@set \"SHARECRAFT_EDITORS_DIR=%LOCALAPPDATA%\\Programs\\ShareCraft\\editors\"\r\n\
@set \"SHARECRAFT_PG_PORT=5433\"\r\n\
@set \"SHARECRAFT_ICAP_PORT=1345\"\r\n\
@set \"SHARECRAFT_PUBLIC_URL=https://share.example.com\"\r\n";

    const URL: &str = "postgres://sharecraft:pa%25ss@127.0.0.1:5433/sharecraft";

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn bring_over_reads_the_settings_the_zip_writes() {
        let local = Path::new(r"C:\Users\Ann\AppData\Local");
        let values = parse_settings_cmd(ZIP_SETTINGS, local).unwrap();
        assert_eq!(value_of(&values, "SHARECRAFT_ADDR"), Some("127.0.0.1:8787"));
        assert_eq!(
            value_of(&values, "SHARECRAFT_DATA"),
            Some(r"C:\Users\Ann\AppData\Local\ShareCraft\data")
        );
        assert_eq!(value_of(&values, "SHARECRAFT_PG_PORT"), Some("5433"));
        assert_eq!(value_of(&values, "SHARECRAFT_ICAP_PORT"), Some("1345"));
        assert_eq!(
            value_of(&values, "SHARECRAFT_PUBLIC_URL"),
            Some("https://share.example.com")
        );
        assert_eq!(values.len(), 7, "{values:?}");
        // A trailing backslash on the folder makes no double one.
        let values = parse_settings_cmd(ZIP_SETTINGS, Path::new(r"D:\Local\")).unwrap();
        assert_eq!(
            value_of(&values, "SHARECRAFT_DATA"),
            Some(r"D:\Local\ShareCraft\data")
        );
    }

    #[test]
    fn bring_over_a_bad_settings_line_is_named_by_its_number_only() {
        let text = "@rem fine\r\n@set \"SHARECRAFT_ADDR=127.0.0.1:1\"\r\nhunter2-secret here\r\n";
        let error = parse_settings_cmd(text, Path::new(r"C:\L")).unwrap_err();
        assert!(error.contains("line 3"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
        for bad in ["@set SHARECRAFT_ADDR=1", "@set \"=x\"", "@set \"A B=x\""] {
            assert!(
                parse_settings_cmd(bad, Path::new(r"C:\L")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn bring_over_carries_the_settings_by_the_rules() {
        let old = parse_settings_cmd(ZIP_SETTINGS, Path::new(r"C:\L")).unwrap();
        let mut old = old;
        old.push(("OTHER".to_owned(), "x".to_owned()));
        let user = pairs(&[
            ("SHARECRAFT_ADDR", "0.0.0.0:9999"),
            ("SHARECRAFT_LIVE_EDITORS", "gridcraft"),
            ("Sharecraft_Max_File_Bytes", "1000"),
            ("SHARECRAFT_WEB", r"C:\web"),
            ("PATH", r"C:\bin"),
        ]);
        let program = Path::new(r"C:\Program Files\ShareCraft");
        let state = Path::new(r"C:\ProgramData\ShareCraft");
        let carried = carried_settings(&old, &user, URL, program, state);
        let value = |name| value_of(&carried, name);
        assert_eq!(value("DATABASE_URL"), Some(URL));
        assert_eq!(value("SHARECRAFT_ADDR"), Some("127.0.0.1:8787"));
        assert_eq!(value("SHARECRAFT_LIVE_EDITORS"), Some("gridcraft"));
        assert_eq!(value("SHARECRAFT_MAX_FILE_BYTES"), Some("1000"));
        assert_eq!(
            value("SHARECRAFT_PUBLIC_URL"),
            Some("https://share.example.com")
        );
        let shown = |root: &Path, relative| under(root, relative).display().to_string();
        assert_eq!(
            value("SHARECRAFT_PG_BIN"),
            Some(shown(program, r"pgsql\bin").as_str())
        );
        assert_eq!(
            value("SHARECRAFT_PG_DATA"),
            Some(shown(state, "db").as_str())
        );
        assert_eq!(
            value("SHARECRAFT_DATA"),
            Some(shown(state, "data").as_str())
        );
        #[cfg(windows)]
        assert_eq!(
            value("SHARECRAFT_PG_BIN"),
            Some(r"C:\Program Files\ShareCraft\pgsql\bin")
        );
        assert_eq!(value("SHARECRAFT_SCANNER_PORT"), Some("1345"));
        for gone in [
            "SHARECRAFT_WEB",
            "SHARECRAFT_EDITORS_DIR",
            "SHARECRAFT_PG_PORT",
            "SHARECRAFT_ICAP_PORT",
            "OTHER",
            "PATH",
        ] {
            assert_eq!(value(gone), None, "{gone}");
        }
        // Each name once.
        let mut names: Vec<&str> = carried.iter().map(|(name, _)| name.as_str()).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "{carried:?}");
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn bring_over_compares_trees_by_their_files() {
        let temp = tempfile::tempdir().unwrap();
        let (a, b) = (temp.path().join("a"), temp.path().join("b"));
        for root in [&a, &b] {
            write(&root.join("PG_VERSION"), "18\n");
            write(&under(root, r"base\1\1259"), "0123456789");
            std::fs::create_dir_all(root.join("empty")).unwrap();
        }
        assert_eq!(compare_trees(&a, &b), Ok((2, 13)));
        write(&under(&b, r"base\1\1259"), "01234");
        let error = compare_trees(&a, &b).unwrap_err();
        let shown = Path::new("base").join("1").join("1259");
        assert_eq!(
            error,
            format!(
                "{} is 10 bytes in {} but 5 bytes in {}",
                shown.display(),
                a.display(),
                b.display()
            )
        );
        write(&under(&b, r"base\1\1259"), "0123456789");
        write(&b.join("extra"), "");
        assert!(compare_trees(&a, &b).unwrap_err().contains("extra"));
        std::fs::remove_file(b.join("extra")).unwrap();
        std::fs::remove_file(b.join("PG_VERSION")).unwrap();
        assert!(compare_trees(&a, &b).unwrap_err().contains("PG_VERSION"));
    }

    /// A stand-in for Windows, the old scripts and the old database.
    struct Fake {
        user: UserPlace,
        pg_ctl: String,
        libraries: Result<Vec<String>, String>,
        /// The scripts run, by file name.
        ran: Mutex<Vec<String>>,
        /// Done when the old ShareCraft is stopped.
        on_stop: Box<dyn Fn() + Send + Sync>,
        /// The owner of every file and folder not named in `owners`.
        owner: (String, Option<String>),
        /// Owners of single files and folders.
        owners: Vec<(PathBuf, (String, Option<String>))>,
    }

    /// The account running the tests' bringing over, and another.
    const ANN: &str = "S-1-5-21-1-2-3-1001";
    const BOB: &str = "S-1-5-21-1-2-3-1002";

    impl Host for Fake {
        fn user(&self) -> Result<UserPlace, String> {
            Ok(self.user.clone())
        }
        fn account_sid(&self, name: &str) -> Result<String, String> {
            match name {
                "ann" => Ok(ANN.to_owned()),
                "bob" => Ok(BOB.to_owned()),
                other => Err(format!("cannot find the account {other}")),
            }
        }
        fn owner(&self, path: &Path) -> Result<(String, Option<String>), String> {
            Ok(self
                .owners
                .iter()
                .find(|(known, _)| known == path)
                .map_or_else(|| self.owner.clone(), |(_, owner)| owner.clone()))
        }
        fn pg_ctl_version(&self, _pg_ctl: &Path) -> Result<String, String> {
            Ok(self.pg_ctl.clone())
        }
        fn private_tls_folder(&self, folder: &Path) -> Result<bool, String> {
            if folder.is_dir() {
                return Ok(false);
            }
            std::fs::create_dir(folder).map_err(|e| e.to_string())?;
            Ok(true)
        }
        async fn libraries_without_login(&self, _url: &str) -> Result<Vec<String>, String> {
            self.libraries.clone()
        }
        fn run_script(
            &self,
            script: &Path,
            _local: &Path,
            _roaming: &Path,
            _args: &[&str],
        ) -> Result<(), String> {
            let name = script.file_name().unwrap().to_string_lossy().into_owned();
            if name == "stop.ps1" {
                (self.on_stop)();
            }
            self.ran.lock().unwrap().push(name);
            Ok(())
        }
    }

    /// A zip install in `root`: `Local\ShareCraft` (returned), its scripts, and its
    /// start-at-sign-in shortcut under `Roaming`.
    fn zip_install(root: &Path, pg_version: &str) -> PathBuf {
        let from = under(root, r"Local\ShareCraft");
        write(&from.join(".env"), &format!("DATABASE_URL={URL}\n"));
        write(&from.join("settings.cmd"), ZIP_SETTINGS);
        write(&under(&from, r"db\PG_VERSION"), pg_version);
        write(&under(&from, r"db\base\1\1259"), "0123456789");
        write(&under(&from, r"data\blobs\ab\cd"), "hello");
        let scripts = under(root, r"Local\Programs\ShareCraft\scripts");
        write(&scripts.join("stop.ps1"), "");
        write(&scripts.join("start.ps1"), "");
        write(&scripts.join("common.ps1"), "");
        write(&shortcut(root), "link");
        from
    }

    /// Gives the zip install `from` HTTPS with certificate files kept in the user's profile
    /// under `root`, as the zip's settings.cmd names them: the certificate and the key.
    fn with_tls_files(root: &Path, from: &Path) -> (PathBuf, PathBuf) {
        let certs = under(root, r"Profile\certs");
        let (cert, key) = (certs.join("cert.pem"), certs.join("key.pem"));
        write(&cert, "certificate");
        write(&key, "private key");
        let mut text = std::fs::read_to_string(from.join("settings.cmd")).unwrap();
        text.push_str(&format!(
            "@set \"SHARECRAFT_TLS=files\"\r\n@set \"SHARECRAFT_TLS_CERT={}\"\r\n\
             @set \"SHARECRAFT_TLS_KEY={}\"\r\n",
            cert.display(),
            key.display()
        ));
        write(&from.join("settings.cmd"), &text);
        (cert, key)
    }

    fn shortcut(root: &Path) -> PathBuf {
        under(
            root,
            r"Roaming\Microsoft\Windows\Start Menu\Programs\Startup\ShareCraft.lnk",
        )
    }

    fn fake(root: &Path, pg_ctl: &str) -> Fake {
        Fake {
            user: UserPlace {
                account: "ann".to_owned(),
                sid: ANN.to_owned(),
                variables: pairs(&[("SHARECRAFT_ZZ_NOTE", r"%USERPROFILE%\x")]),
                roaming: Some(root.join("Roaming")),
                local_app_data: Some(root.join("Local")),
            },
            pg_ctl: pg_ctl.to_owned(),
            libraries: Ok(vec!["Team files".to_owned()]),
            ran: Mutex::new(Vec::new()),
            on_stop: Box::new(|| {}),
            owner: (ANN.to_owned(), Some(r"PC\ann".to_owned())),
            owners: Vec::new(),
        }
    }

    fn ran(host: &Fake) -> Vec<String> {
        host.ran.lock().unwrap().clone()
    }

    async fn run(
        host: &Fake,
        from: &Path,
        state: &Path,
        check_only: bool,
    ) -> Result<String, String> {
        run_as(host, from, None, state, check_only).await
    }

    async fn run_as(
        host: &Fake,
        from: &Path,
        user: Option<&str>,
        state: &Path,
        check_only: bool,
    ) -> Result<String, String> {
        let program = from.parent().unwrap().join("NewProgram");
        let mut steps = Steps::new("bring-over");
        bring_over_with(
            host,
            from,
            user,
            &program,
            state,
            check_only,
            Duration::ZERO,
            &mut steps,
        )
        .await
    }

    #[tokio::test]
    async fn bring_over_refuses_state_with_install() {
        let temp = tempfile::tempdir().unwrap();
        let from = zip_install(temp.path(), "18\n");
        let host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = temp.path().join("State");
        for made in ["sharecraft.env", r"db\PG_VERSION", r"data\x"] {
            let _ = std::fs::remove_dir_all(&state);
            std::fs::create_dir_all(state.join("db")).unwrap();
            std::fs::create_dir_all(state.join("data")).unwrap();
            write(&under(&state, made), "x");
            for check_only in [true, false] {
                let error = run(&host, &from, &state, check_only).await.unwrap_err();
                assert!(
                    error.contains(&format!("{} already holds an install", state.display())),
                    "{made}: {error}"
                );
            }
        }
        assert!(ran(&host).is_empty());
        assert!(shortcut(temp.path()).exists());
    }

    #[tokio::test]
    async fn bring_over_refuses_other_major() {
        let temp = tempfile::tempdir().unwrap();
        let from = zip_install(temp.path(), "17\n");
        let host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1\n");
        let state = temp.path().join("State");
        for check_only in [true, false] {
            assert_eq!(
                run(&host, &from, &state, check_only).await,
                Err("the database was made by PostgreSQL 17; this installer carries 18".to_owned())
            );
        }
        assert!(ran(&host).is_empty());
        assert!(!state.exists());
    }

    #[tokio::test]
    async fn bring_over_check_only_lists_libraries_and_stops_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let from = zip_install(temp.path(), "18\n");
        let mut host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = temp.path().join("State");
        let said = run(&host, &from, &state, true).await.unwrap();
        // Each line once, at the start of a line (NSIS looks for it there).
        assert_eq!(
            said.matches("\nfile-share library without a share login: Team files")
                .count(),
            1,
            "{said}"
        );
        assert!(!said.contains("pa%25ss"), "{said}");
        host.libraries = Err("the old database could not be reached".to_owned());
        let said = run(&host, &from, &state, true).await.unwrap();
        assert_eq!(said.matches("\ncould not check").count(), 1, "{said}");
        assert!(ran(&host).is_empty());
        assert!(shortcut(temp.path()).exists());
        assert!(!state.exists());
    }

    #[tokio::test]
    async fn bring_over_refuses_tls_files_it_cannot_read_before_any_change() {
        let temp = tempfile::tempdir().unwrap();
        let from = zip_install(temp.path(), "18\n");
        let host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = temp.path().join("State");
        let (cert, key) = with_tls_files(temp.path(), &from);
        // Both readable: check-only says it can be done.
        let said = run(&host, &from, &state, true).await.unwrap();
        assert!(!said.contains("private key"), "{said}");
        for (gone, what) in [(&cert, "certificate"), (&key, "key")] {
            std::fs::rename(gone, gone.with_extension("away")).unwrap();
            for check_only in [true, false] {
                let error = run(&host, &from, &state, check_only).await.unwrap_err();
                assert!(
                    error.starts_with(&format!("cannot read the {what} file {}", gone.display())),
                    "{error}"
                );
            }
            std::fs::rename(gone.with_extension("away"), gone).unwrap();
        }
        assert!(ran(&host).is_empty());
        assert!(shortcut(temp.path()).exists());
        assert!(!state.exists());
    }

    #[tokio::test]
    async fn bring_over_a_refusal_names_tls_paths_that_are_not_full() {
        let temp = tempfile::tempdir().unwrap();
        let from = zip_install(temp.path(), "18\n");
        let host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let mut text = std::fs::read_to_string(from.join("settings.cmd")).unwrap();
        text.push_str(
            "@set \"SHARECRAFT_TLS=files\"\r\n@set \"SHARECRAFT_TLS_CERT=cert.pem\"\r\n\
             @set \"SHARECRAFT_TLS_KEY=key.pem\"\r\n",
        );
        write(&from.join("settings.cmd"), &text);
        let error = run(&host, &from, &temp.path().join("State"), true)
            .await
            .unwrap_err();
        assert!(error.contains("not a full path"), "{error}");
        assert!(ran(&host).is_empty());
    }

    #[tokio::test]
    async fn bring_over_refuses_a_folder_that_is_not_a_zip_install() {
        let temp = tempfile::tempdir().unwrap();
        let from = zip_install(temp.path(), "18\n");
        let host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = temp.path().join("State");
        std::fs::remove_file(under(&from, r"db\PG_VERSION")).unwrap();
        let error = run(&host, &from, &state, true).await.unwrap_err();
        assert!(error.contains("PG_VERSION"), "{error}");
        assert!(ran(&host).is_empty());
    }

    /// A folder for tests that need real permissions: on H:\ (NTFS) when there is one.
    #[cfg(windows)]
    fn ntfs_temp() -> tempfile::TempDir {
        if Path::new(r"H:\").is_dir() {
            tempfile::tempdir_in(r"H:\").unwrap()
        } else {
            tempfile::tempdir().unwrap()
        }
    }

    /// The state folder as `prepare` leaves it, but open to this user instead of the
    /// services: SYSTEM, Administrators and the user only.
    #[cfg(windows)]
    fn prepared_state(root: &Path) -> PathBuf {
        let state = root.join("State");
        std::fs::create_dir_all(&state).unwrap();
        let me = crate::settings_file::acl_windows::current_user_sid().unwrap();
        super::super::acl::apply(
            &state,
            &format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{me})"),
        )
        .unwrap();
        for part in ["db", "data", "logs"] {
            std::fs::create_dir(state.join(part)).unwrap();
        }
        state
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn bring_over_copies_writes_the_settings_and_moves_the_shortcut() {
        let temp = ntfs_temp();
        let from = zip_install(temp.path(), "18\n");
        let host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = prepared_state(temp.path());
        let said = run(&host, &from, &state, false).await.unwrap();
        assert!(!said.contains("pa%25ss"), "{said}");
        assert_eq!(ran(&host), ["stop.ps1"]);
        assert_eq!(
            compare_trees(&from.join("db"), &state.join("db")),
            Ok((2, 13))
        );
        assert_eq!(
            compare_trees(&from.join("data"), &state.join("data")),
            Ok((1, 5))
        );
        let values = super::super::read_settings(&state).unwrap();
        assert_eq!(value_of(&values, "DATABASE_URL"), Some(URL));
        assert_eq!(
            value_of(&values, "SHARECRAFT_DATA"),
            Some(state.join("data").display().to_string().as_str())
        );
        assert_eq!(value_of(&values, "SHARECRAFT_SCANNER_PORT"), Some("1345"));
        assert_eq!(
            value_of(&values, "SHARECRAFT_ZZ_NOTE"),
            Some(r"%USERPROFILE%\x")
        );
        crate::settings_file::check_private(&state.join(super::super::SETTINGS_FILE)).unwrap();
        assert!(!shortcut(temp.path()).exists());
        assert_eq!(
            std::fs::read_to_string(from.join("ShareCraft-startup.lnk.off")).unwrap(),
            "link"
        );
        // The old folders are kept (D565).
        assert!(under(&from, r"db\PG_VERSION").exists());
        assert!(under(&from, r"data\blobs\ab\cd").exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn bring_over_copies_tls_files_and_points_the_settings_at_them() {
        let temp = ntfs_temp();
        let from = zip_install(temp.path(), "18\n");
        let host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = prepared_state(temp.path());
        let (cert, key) = with_tls_files(temp.path(), &from);
        let said = run(&host, &from, &state, false).await.unwrap();
        assert!(!said.contains("private key"), "{said}");
        let copies = tls_files::copies(&state);
        assert_eq!(std::fs::read(&copies.cert).unwrap(), b"certificate");
        assert_eq!(std::fs::read(&copies.key).unwrap(), b"private key");
        let values = super::super::read_settings(&state).unwrap();
        assert_eq!(value_of(&values, "SHARECRAFT_TLS"), Some("files"));
        assert_eq!(
            value_of(&values, "SHARECRAFT_TLS_CERT"),
            Some(copies.cert.display().to_string().as_str())
        );
        assert_eq!(
            value_of(&values, "SHARECRAFT_TLS_KEY"),
            Some(copies.key.display().to_string().as_str())
        );
        // The user's own files are kept.
        assert!(cert.exists() && key.exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn bring_over_a_failure_after_stopping_removes_the_tls_copies() {
        let temp = ntfs_temp();
        let from = zip_install(temp.path(), "18\n");
        let mut host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = prepared_state(temp.path());
        with_tls_files(temp.path(), &from);
        let blocker = state.join(super::super::SETTINGS_FILE);
        host.on_stop = Box::new(move || std::fs::create_dir(&blocker).unwrap());
        let error = run(&host, &from, &state, false).await.unwrap_err();
        assert!(error.contains("what was copied was removed"), "{error}");
        assert!(!tls_files::copies(&state).folder.exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn bring_over_a_failure_after_stopping_puts_the_old_back() {
        for was_running in [false, true] {
            failure_after_stopping(was_running).await;
        }
    }

    #[cfg(windows)]
    async fn failure_after_stopping(was_running: bool) {
        let temp = ntfs_temp();
        let from = zip_install(temp.path(), "18\n");
        let mut host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = prepared_state(temp.path());
        let server_pid = under(&from, r"run\server.pid");
        if was_running {
            write(&server_pid, "1");
        }
        // Something else takes the settings file's place while the old ShareCraft stops: the
        // settings cannot be written after the copy.
        let blocker = state.join(super::super::SETTINGS_FILE);
        host.on_stop = Box::new(move || {
            let _ = std::fs::remove_file(&server_pid);
            std::fs::create_dir(&blocker).unwrap();
        });
        let error = run(&host, &from, &state, false).await.unwrap_err();
        assert!(error.contains("Nothing was brought over"), "{error}");
        assert_eq!(
            error.ends_with(" Start ShareCraft again from the Start menu."),
            was_running,
            "{error}"
        );
        assert!(!error.contains("Start menu") || was_running, "{error}");
        // The old ShareCraft is never started from here (ruling S8).
        assert_eq!(ran(&host), ["stop.ps1"]);
        // Only what this run made is gone: the copies, not the folder it did not make.
        for part in ["db", "data"] {
            assert_eq!(
                std::fs::read_dir(state.join(part)).unwrap().count(),
                0,
                "{part}"
            );
        }
        assert!(state.join(super::super::SETTINGS_FILE).is_dir());
        assert_eq!(
            std::fs::read_to_string(shortcut(temp.path())).unwrap(),
            "link"
        );
        assert!(!from.join("ShareCraft-startup.lnk.off").exists());
        assert!(under(&from, r"db\base\1\1259").exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn bring_over_waits_for_the_old_database_to_stop() {
        let temp = ntfs_temp();
        let from = zip_install(temp.path(), "18\n");
        let mut host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = prepared_state(temp.path());
        let pid = under(&from, r"db\postmaster.pid");
        host.on_stop = Box::new(move || std::fs::write(&pid, "1").unwrap());
        let error = run(&host, &from, &state, false).await.unwrap_err();
        assert!(error.contains("postmaster.pid"), "{error}");
        assert!(error.contains("stopped unexpectedly"), "{error}");
        assert_eq!(ran(&host), ["stop.ps1"]);
        assert_eq!(std::fs::read_dir(state.join("db")).unwrap().count(), 0);
        assert!(shortcut(temp.path()).exists());
    }

    #[tokio::test]
    async fn bring_over_refuses_another_accounts_install() {
        let temp = tempfile::tempdir().unwrap();
        let from = zip_install(temp.path(), "18\n");
        let mut host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = temp.path().join("State");
        let belongs = |account: &str| {
            format!(
                "the ShareCraft in {} belongs to {account}. Sign in to Windows as {account} (an \
                 administrator) and run the installer there.",
                from.display()
            )
        };
        for check_only in [true, false] {
            // --user naming someone else.
            assert_eq!(
                run_as(&host, &from, Some("bob"), &state, check_only).await,
                Err(belongs("bob"))
            );
        }
        // --user naming the account running this is fine.
        assert!(
            run_as(&host, &from, Some("ann"), &state, true)
                .await
                .is_ok()
        );
        // The folder owned by someone else (a standard user's install, an administrator's
        // name typed at the UAC prompt).
        host.owner = (BOB.to_owned(), Some(r"PC\bob".to_owned()));
        for check_only in [true, false] {
            assert_eq!(
                run(&host, &from, &state, check_only).await,
                Err(belongs(r"PC\bob"))
            );
        }
        // Owned by Administrators (made elevated): the account running this brings it over.
        host.owner = ("S-1-5-32-544".to_owned(), None);
        assert!(run(&host, &from, &state, true).await.is_ok());
        assert!(ran(&host).is_empty());
        assert!(shortcut(temp.path()).exists());
    }

    #[tokio::test]
    async fn bring_over_only_from_the_running_accounts_own_local_app_data() {
        let temp = tempfile::tempdir().unwrap();
        let from = zip_install(temp.path(), "18\n");
        let state = temp.path().join("State");
        let belongs = |account: &str| {
            format!(
                "the ShareCraft in {} belongs to {account}. Sign in to Windows as {account} (an \
                 administrator) and run the installer there.",
                from.display()
            )
        };
        // The normal case.
        let host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        assert!(run(&host, &from, &state, true).await.is_ok());

        // An Administrators-owned ShareCraft in a folder that is not the running account's Local
        // AppData (a shared folder others can write to, or another user's profile).
        let mut host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        host.user.local_app_data = Some(temp.path().join("AnnsLocal"));
        std::fs::create_dir(temp.path().join("AnnsLocal")).unwrap();
        host.owner = ("S-1-5-32-544".to_owned(), None);
        host.owners = vec![(
            temp.path().join("Local"),
            (BOB.to_owned(), Some(r"PC\bob".to_owned())),
        )];
        for check_only in [true, false] {
            assert_eq!(
                run(&host, &from, &state, check_only).await,
                Err(belongs(r"PC\bob"))
            );
        }
        assert!(ran(&host).is_empty());

        // A script the old ShareCraft runs, owned by another account.
        for script in ["stop.ps1", "common.ps1"] {
            let mut host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
            host.owners = vec![(
                under(temp.path(), r"Local\Programs\ShareCraft\scripts").join(script),
                (BOB.to_owned(), Some(r"PC\bob".to_owned())),
            )];
            for check_only in [true, false] {
                assert_eq!(
                    run(&host, &from, &state, check_only).await,
                    Err(belongs(r"PC\bob")),
                    "{script}"
                );
            }
            assert!(ran(&host).is_empty());
        }

        // Administrators or SYSTEM owning the scripts is fine; a missing common.ps1 is not.
        let mut host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        host.owner = ("S-1-5-18".to_owned(), None);
        assert!(run(&host, &from, &state, true).await.is_ok());
        std::fs::remove_file(under(
            temp.path(),
            r"Local\Programs\ShareCraft\scripts\common.ps1",
        ))
        .unwrap();
        assert!(
            run(&host, &from, &state, true)
                .await
                .unwrap_err()
                .contains("common.ps1")
        );
        assert!(shortcut(temp.path()).exists());
    }

    #[test]
    fn bring_over_moves_the_shortcut_by_copying_when_renaming_fails() {
        let temp = tempfile::tempdir().unwrap();
        let (a, b) = (temp.path().join("a.lnk"), temp.path().join("b.lnk.off"));
        write(&a, "link");
        let cannot = |_: &Path, _: &Path| Err(std::io::Error::other("another volume"));
        move_file(&a, &b, cannot).unwrap();
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "link");
        // And back, the same way.
        move_file(&b, &a, cannot).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "link");
        assert!(!b.exists());
        // Nothing is overwritten.
        write(&b, "other");
        assert!(move_file(&a, &b, cannot).is_err());
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "other");
        assert!(a.exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn bring_over_refuses_scripts_reached_through_a_junction() {
        let temp = ntfs_temp();
        let from = zip_install(temp.path(), "18\n");
        let host = fake(temp.path(), "pg_ctl (PostgreSQL) 18.1");
        let state = temp.path().join("State");
        // Local\Programs becomes a junction to a folder holding the same scripts.
        let programs = temp.path().join(r"Local\Programs");
        let elsewhere = temp.path().join("Elsewhere");
        std::fs::rename(&programs, &elsewhere).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&programs)
            .arg(&elsewhere)
            .output()
            .unwrap();
        assert!(made.status.success());
        let error = run(&host, &from, &state, true).await.unwrap_err();
        assert!(error.contains("junction or link"), "{error}");
        assert!(ran(&host).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn bring_over_never_follows_a_junction() {
        let temp = ntfs_temp();
        let (a, b) = (temp.path().join("a"), temp.path().join("b"));
        write(&a.join("file"), "x");
        write(&b.join("file"), "x");
        let target = temp.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(a.join("link"))
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success());
        let error = compare_trees(&a, &b).unwrap_err();
        assert!(error.contains("junction or link"), "{error}");
    }

    #[tokio::test]
    async fn bring_over_an_unreachable_database_is_said_without_its_address() {
        // Port 1 on this computer: nothing listens, so the connection is refused at once.
        let error = share_libraries_without_login("postgres://u:hunter2@127.0.0.1:1/sharecraft")
            .await
            .unwrap_err();
        assert_eq!(error, "the old database could not be reached");
    }

    #[test]
    fn bring_over_finds_the_postgresql_major_version() {
        assert_eq!(
            major_version("pg_ctl (PostgreSQL) 18.1\r\n").as_deref(),
            Some("18")
        );
        assert_eq!(major_version("17\n").as_deref(), Some("17"));
        assert_eq!(
            major_version("pg_ctl (PostgreSQL) 19beta2").as_deref(),
            Some("19")
        );
        assert_eq!(major_version("9.6\n").as_deref(), Some("9.6"));
        assert_eq!(major_version("no version"), None);
    }

    #[test]
    fn bring_over_arguments() {
        let args =
            |list: &[&str]| -> Vec<String> { list.iter().map(|arg| (*arg).to_owned()).collect() };
        let parsed = parse_args(&args(&[
            "--from",
            r"C:\Users\Ann\AppData\Local\ShareCraft",
            "--user",
            "ann",
            "--check-only",
            "--state",
            r"D:\S",
        ]))
        .unwrap();
        assert_eq!(
            parsed.from,
            PathBuf::from(r"C:\Users\Ann\AppData\Local\ShareCraft")
        );
        assert_eq!(parsed.user.as_deref(), Some("ann"));
        assert!(parsed.check_only);
        assert_eq!(parsed.folders.state, Some(PathBuf::from(r"D:\S")));
        for bad in [
            &[][..],
            &["--check-only"],
            &["--from"],
            &["--from", ""],
            &["--from", "a", "--from", "b"],
            &["--from", "a", "--user"],
            &["--from", "a", "--final"],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?}");
        }
    }
}
