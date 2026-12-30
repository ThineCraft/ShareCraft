//! ShareCraft's Windows services (D563): ShareCraft, ShareCraftPostgreSQL (own PostgreSQL only,
//! registered with `pg_ctl register`) and ShareCraftScanner, each under its virtual account
//! `NT SERVICE\<name>`, started automatically and restarted after a failure (ruling Q11); the
//! event source (ruling Q12); starting, stopping and removing them.
//!
//! Only services whose program is ShareCraft's (`sharecraft-server.exe`, or `pg_ctl.exe` for
//! PostgreSQL) are changed, stopped or removed: a service of the same name that runs something
//! else is left alone. A service, event source or rule that is not there is passed over.
//!
//! What each service is made with is worked out on every system, so it is tested on every
//! system; making, starting and removing them is Windows only.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::Names;
#[cfg(windows)]
use super::Steps;

/// The program the server's and the scanner's services run.
pub const PROGRAM: &str = "sharecraft-server.exe";
/// The program PostgreSQL's service runs.
pub const PG_CTL: &str = "pg_ctl.exe";
/// What the server's service is shown as.
pub const SERVER_DISPLAY: &str = "ShareCraft";
/// What PostgreSQL's service is shown as.
pub const POSTGRES_DISPLAY: &str = "ShareCraft PostgreSQL";
/// What the scanner's service is shown as (D580).
pub const SCANNER_DISPLAY: &str = "ShareCraft Scanner (stand-in)";
const SERVER_DESCRIPTION: &str =
    "ShareCraft's server: libraries, documents and co-authoring in the browser.";
// Only the Windows registration uses it (the others are in the service plans on every system).
#[cfg(windows)]
const POSTGRES_DESCRIPTION: &str =
    "ShareCraft's own PostgreSQL database, reached from this computer only.";
const SCANNER_DESCRIPTION: &str = "A stand-in malware scanner for ShareCraft: it finds only the \
     EICAR test file and protects nothing. Replace it with a real ICAP scanner.";

/// The waits before each restart after a failure (ruling Q11); later failures repeat the last.
pub const RESTART_DELAYS: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(10),
    Duration::from_secs(60),
];
/// After this long without a failure the count of failures starts again.
pub const FAILURE_RESET: Duration = Duration::from_secs(86_400);
/// How long Windows waits for the server at shutdown (ruling Q11).
pub const PRESHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the services are waited for to stop.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(120);
/// How long `unregister` (the uninstaller) waits for each service to stop (D566).
pub const UNREGISTER_STOP_TIMEOUT: Duration = Duration::from_secs(60);
/// The message file of the event source (ruling Q12): in-box, it shows every event's text.
pub const EVENT_MESSAGE_FILE: &str =
    r"%SystemRoot%\Microsoft.NET\Framework64\v4.0.30319\EventLogMessages.dll";

/// A service as it is registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePlan {
    /// The service's name.
    pub name: String,
    /// What it is shown as.
    pub display_name: String,
    /// What it does, shown in Services.
    pub description: String,
    /// The program and its arguments, the paths quoted.
    pub command_line: String,
    /// The account it runs as: its virtual account.
    pub account: String,
    /// The services that must run first.
    pub dependencies: Vec<String>,
}

/// The virtual account of the service `name`.
#[must_use]
pub fn account(name: &str) -> String {
    format!(r"NT SERVICE\{name}")
}

/// What the service `name` is shown as: `fixed` for the installed name, and with the name added
/// for any other (tests), as Windows refuses two services shown alike.
fn display(fixed: &str, name: &str, installed: &str) -> String {
    if name == installed {
        fixed.to_owned()
    } else {
        format!("{fixed} ({name})")
    }
}

/// `sharecraft-server.exe` in the program folder `program`, quoted.
fn quoted_program(program: &Path) -> String {
    let folder = program.display().to_string();
    format!("\"{}\\{PROGRAM}\"", folder.trim_end_matches(['\\', '/']))
}

/// The server's service: `sharecraft-server.exe --settings <settings> service` from the program
/// folder `program`. It needs the scanner, and ShareCraft's own PostgreSQL when `own_postgres`.
#[must_use]
pub fn server_service(
    names: &Names,
    program: &Path,
    settings: &Path,
    own_postgres: bool,
) -> ServicePlan {
    let installed = Names::installed();
    let mut dependencies = Vec::new();
    if own_postgres {
        dependencies.push(names.postgres.clone());
    }
    dependencies.push(names.scanner.clone());
    ServicePlan {
        name: names.server.clone(),
        display_name: display(SERVER_DISPLAY, &names.server, &installed.server),
        description: SERVER_DESCRIPTION.to_owned(),
        command_line: format!(
            "{} --settings \"{}\" service",
            quoted_program(program),
            settings.display()
        ),
        account: account(&names.server),
        dependencies,
    }
}

/// The scanner's service: `sharecraft-server.exe scanner-service --port <port>` from the program
/// folder `program`.
#[must_use]
pub fn scanner_service(names: &Names, program: &Path, port: u16) -> ServicePlan {
    ServicePlan {
        name: names.scanner.clone(),
        display_name: display(SCANNER_DISPLAY, &names.scanner, &Names::installed().scanner),
        description: SCANNER_DESCRIPTION.to_owned(),
        command_line: format!("{} scanner-service --port {port}", quoted_program(program)),
        account: account(&names.scanner),
        dependencies: Vec::new(),
    }
}

/// The program of the service command line `command`: the quoted first part, or up to the first
/// space.
fn program_of(command: &str) -> &str {
    let command = command.trim_start();
    match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => command.split(' ').next().unwrap_or(command),
    }
}

/// The arguments of the service command line `command`: what follows the program.
fn arguments_of(command: &str) -> &str {
    let command = command.trim_start();
    match command.strip_prefix('"') {
        Some(rest) => rest.split_once('"').map_or("", |(_, after)| after),
        None => command.split_once(' ').map_or("", |(_, after)| after),
    }
}

/// Whether the service command line `command` runs the program called `file` (in any folder,
/// whatever its case): how ShareCraft's services are told from others of the same name.
#[must_use]
pub fn runs_program(command: &str, file: &str) -> bool {
    let program = program_of(command);
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program);
    name.eq_ignore_ascii_case(file)
}

/// The command line of PostgreSQL's service `command` with its `pg_ctl.exe` replaced by
/// `pg_ctl`, the arguments kept: an upgrade points the service at the new program folder.
#[must_use]
pub fn repoint_pg_ctl(command: &str, pg_ctl: &Path) -> String {
    let arguments = arguments_of(command);
    if arguments.is_empty() {
        format!("\"{}\"", pg_ctl.display())
    } else {
        format!("\"{}\" {}", pg_ctl.display(), arguments.trim_start())
    }
}

/// Whether the file called `name` is one of the server's own logs (`sharecraft-*.log`), not an
/// install log.
#[must_use]
pub fn is_server_log(name: &str) -> bool {
    use crate::service_windows::{LOG_PREFIX, LOG_SUFFIX};
    name.len() > LOG_PREFIX.len() + LOG_SUFFIX.len()
        && name.starts_with(LOG_PREFIX)
        && name.ends_with(LOG_SUFFIX)
}

/// The newest of the server's own log files in `logs`, which a failed start names.
#[must_use]
pub fn newest_file(logs: &Path) -> Option<PathBuf> {
    std::fs::read_dir(logs)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(is_server_log))
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            let modified = metadata.modified().ok()?;
            metadata.is_file().then(|| (modified, entry.path()))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, path)| path)
}

/// What stopping a service does next, given its state (the `SERVICE_*` state number Windows
/// reports).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopStep {
    /// It is stopped.
    Done,
    /// It is starting or stopping, and takes no control until that ends: wait and ask again.
    Wait,
    /// Ask it to stop.
    Stop,
}

/// What to do to stop a service in the state `state`: 1 stopped; 2 start pending, 3 stop
/// pending, 5 continue pending, 6 pause pending; anything else (running, paused) takes Stop.
#[must_use]
pub fn stop_step(state: u32) -> StopStep {
    match state {
        1 => StopStep::Done,
        2 | 3 | 5 | 6 => StopStep::Wait,
        _ => StopStep::Stop,
    }
}

/// What came of stopping one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopping {
    /// There is no service of that name.
    Absent,
    /// The service of that name runs another program: left alone.
    NotOurs,
    /// Ours, and stopped.
    Stopped,
    /// Ours, and still not stopped when the time was up: why.
    StillRunning(String),
}

/// What `unregister` removes once the services are stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal<'a> {
    /// ShareCraft's services, in the order they were stopped.
    pub services: Vec<&'a str>,
    /// Whether the event source goes too: not when a service of the server's name runs another
    /// program, as the event source of that name is then that program's.
    pub event_source: bool,
}

/// What `unregister` removes, given how stopping each service (`name`, what came of it) went,
/// for the server's service `server`. Nothing is removed while a service of ours still runs: the
/// error names it.
///
/// # Errors
/// If a service of ours had not stopped.
pub fn removal<'a>(server: &str, stopped: &[(&'a str, Stopping)]) -> Result<Removal<'a>, String> {
    let mut removal = Removal {
        services: Vec::new(),
        event_source: true,
    };
    for (name, outcome) in stopped {
        match outcome {
            Stopping::Absent => {}
            Stopping::NotOurs => removal.event_source &= *name != server,
            Stopping::Stopped => removal.services.push(name),
            Stopping::StillRunning(why) => {
                return Err(format!(
                    "{why}, so nothing was removed: stop service {name} in Services, or restart \
                     Windows, and try again"
                ));
            }
        }
    }
    Ok(removal)
}

/// The `pg_ctl.exe` to remove PostgreSQL's service with, whose command line is `command`, when
/// `unregister` runs as `exe`: the one in `exe`'s folder (`pgsql\bin\pg_ctl.exe`), and only if
/// the service runs that one. No other program is run as the administrator.
#[must_use]
pub fn pg_ctl_to_unregister(command: &str, exe: &Path) -> Option<PathBuf> {
    let own = exe.parent()?.join("pgsql").join("bin").join(PG_CTL);
    let runs = program_of(command);
    (runs_program(command, PG_CTL) && runs.eq_ignore_ascii_case(&own.display().to_string()))
        .then_some(own)
}

/// Whether PostgreSQL's service, running as `account`, is still under an account `pg_ctl
/// register` gives (LocalSystem, or NetworkService) and so must be moved to its virtual
/// account: a switch that failed before.
#[must_use]
pub fn needs_virtual_account(account: Option<&str>) -> bool {
    let Some(account) = account.map(str::trim).filter(|a| !a.is_empty()) else {
        // No account is LocalSystem.
        return true;
    };
    [
        "LocalSystem",
        r".\LocalSystem",
        r"NT AUTHORITY\SYSTEM",
        r"NT AUTHORITY\NetworkService",
        r"NT AUTHORITY\Network Service",
    ]
    .iter()
    .any(|known| account.eq_ignore_ascii_case(known))
}

/// Where to look when the server did not start: the newest file in `logs`.
#[cfg_attr(not(windows), allow(dead_code))]
fn see_log(logs: &Path) -> String {
    match newest_file(logs) {
        Some(file) => format!("see {}", file.display()),
        None => format!("there is no log file in {}", logs.display()),
    }
}

/// The registry key of the event source `name`, below `HKEY_LOCAL_MACHINE`.
#[must_use]
pub fn event_source_key(name: &str) -> String {
    format!(r"SYSTEM\CurrentControlSet\Services\EventLog\Application\{name}")
}

/// Makes the service `plan`, or updates the one of that name if it runs the same program, and
/// sets its description, failure actions (restart after 10 s, 10 s and 60 s, the count reset
/// after a day, also when it stops with an error of its own) and its service identifier; with
/// `preshutdown`, Windows also waits up to 30 s for it at shutdown.
///
/// # Errors
/// If a service of that name runs another program, or Windows refuses a step.
pub fn register(plan: &ServicePlan, preshutdown: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::register(plan, preshutdown, &mut Steps::new("register"))
    }
    #[cfg(not(windows))]
    {
        let _ = (plan, preshutdown);
        Err(super::NOT_WINDOWS.to_owned())
    }
}

/// Registers PostgreSQL's service for the cluster `db` with `pg_ctl register` from `pg_bin`
/// and moves it to its virtual account; if it is there already (an upgrade), points it at
/// `pg_bin`'s `pg_ctl.exe` and keeps its account.
///
/// # Errors
/// If `pg_ctl register` fails, the service runs another program, or Windows refuses a step.
pub fn register_postgres(names: &Names, pg_bin: &Path, db: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::register_postgres(names, pg_bin, db, &mut Steps::new("register"))
    }
    #[cfg(not(windows))]
    {
        let _ = (names, pg_bin, db);
        Err(super::NOT_WINDOWS.to_owned())
    }
}

/// Starts PostgreSQL (with `own_postgres`), the scanner and then ShareCraft, waiting up to
/// `timeout` in all for each to run. If one stops instead the error says so, and for ShareCraft
/// names the newest file in `logs`.
///
/// # Errors
/// If a service is not there, stops instead of running, or is not running in time.
pub fn start_all(
    names: &Names,
    own_postgres: bool,
    logs: &Path,
    timeout: Duration,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::start_all(names, own_postgres, logs, timeout, &mut Steps::new("start"))
    }
    #[cfg(not(windows))]
    {
        let _ = (names, own_postgres, logs, timeout);
        Err(super::NOT_WINDOWS.to_owned())
    }
}

/// Stops ShareCraft, the scanner and PostgreSQL, those that are there and running.
///
/// # Errors
/// If one does not stop in time, or Windows refuses.
pub fn stop_all(names: &Names) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::stop_all(names, &mut Steps::new("stop"))
    }
    #[cfg(not(windows))]
    {
        let _ = names;
        Err(super::NOT_WINDOWS.to_owned())
    }
}

/// Stops and removes the services, the event source and the firewall rules of this program,
/// those that are there and ShareCraft's (D566). Each service is waited for up to
/// [`UNREGISTER_STOP_TIMEOUT`]; all are stopped before anything is removed, and one that does
/// not stop ends it with nothing removed. PostgreSQL's is removed with `pg_ctl unregister` when
/// its `pg_ctl.exe` is there, otherwise by the service manager.
///
/// # Errors
/// If one does not stop in time (naming it), or Windows refuses a step.
pub fn unregister_all(names: &Names) -> Result<(), String> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
        windows::unregister_all(names, &exe, &mut Steps::new("unregister"))
    }
    #[cfg(not(windows))]
    {
        let _ = names;
        Err(super::NOT_WINDOWS.to_owned())
    }
}

/// Registers the event source `name` in the Application log, or sets it again.
///
/// # Errors
/// If the registry refuses.
pub fn register_event_source(name: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::register_event_source(name, &mut Steps::new("register"))
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err(super::NOT_WINDOWS.to_owned())
    }
}

#[cfg(windows)]
pub(super) mod windows {
    //! The Windows side: the service manager through `windows-service`, and `scm` where the
    //! command line must be taken exactly.

    use std::path::Path;
    use std::time::{Duration, Instant};

    use windows_service::service::{
        Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceExitCode,
        ServiceFailureActions, ServiceFailureResetPeriod, ServiceSidType, ServiceState,
    };
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    use super::super::{Names, Steps, firewall, scm};
    use super::{
        EVENT_MESSAGE_FILE, FAILURE_RESET, PG_CTL, POSTGRES_DESCRIPTION, POSTGRES_DISPLAY,
        PRESHUTDOWN_TIMEOUT, PROGRAM, RESTART_DELAYS, STOP_TIMEOUT, ServicePlan, StopStep,
        Stopping, account, display, event_source_key, needs_virtual_account, repoint_pg_ctl,
        runs_program, see_log, stop_step,
    };

    const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
    const ERROR_SERVICE_CANNOT_ACCEPT_CTRL: i32 = 1061;
    const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
    const ERROR_SERVICE_NOT_ACTIVE: i32 = 1062;
    const ERROR_SERVICE_MARKED_FOR_DELETE: i32 = 1072;

    /// How often a service's state is asked while waiting.
    const POLL: Duration = Duration::from_millis(500);

    /// What went wrong: `windows-service` keeps Windows' own message inside its error.
    fn why(error: &windows_service::Error) -> String {
        std::error::Error::source(error)
            .map_or_else(|| error.to_string(), std::string::ToString::to_string)
    }

    /// Windows' error code inside `error`.
    fn code(error: &windows_service::Error) -> Option<i32> {
        match error {
            windows_service::Error::Winapi(e) => e.raw_os_error(),
            _ => None,
        }
    }

    fn manager(access: ServiceManagerAccess) -> Result<ServiceManager, String> {
        ServiceManager::local_computer(None::<&str>, access)
            .map_err(|e| format!("cannot open the service manager: {}", why(&e)))
    }

    /// The service `name`, or `None` if there is none.
    fn open(
        manager: &ServiceManager,
        name: &str,
        access: ServiceAccess,
    ) -> Result<Option<Service>, String> {
        match manager.open_service(name, access) {
            Ok(service) => Ok(Some(service)),
            Err(e) if code(&e) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
            Err(e) => Err(format!("cannot open service {name}: {}", why(&e))),
        }
    }

    /// The command line of the open service `service` called `name`.
    fn command_line(service: &Service, name: &str) -> Result<String, String> {
        service
            .query_config()
            .map(|config| config.executable_path.to_string_lossy().into_owned())
            .map_err(|e| format!("cannot read service {name}: {}", why(&e)))
    }

    /// The failure actions of every service (ruling Q11).
    pub(in super::super) fn failure_actions() -> ServiceFailureActions {
        ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(FAILURE_RESET),
            reboot_msg: None,
            command: None,
            actions: Some(
                RESTART_DELAYS
                    .iter()
                    .map(|&delay| ServiceAction {
                        action_type: ServiceActionType::Restart,
                        delay,
                    })
                    .collect(),
            ),
        }
    }

    /// Sets the description, failure actions, service identifier and, with `preshutdown`, the
    /// preshutdown time of the service `name`, opened with change and start rights.
    fn configure(
        service: &Service,
        name: &str,
        description: &str,
        preshutdown: bool,
        steps: &mut Steps,
    ) -> Result<(), String> {
        let failed = |what: &str, e: &windows_service::Error| {
            format!("cannot set the {what} of service {name}: {}", why(e))
        };
        service
            .set_description(description)
            .map_err(|e| failed("description", &e))?;
        service
            .update_failure_actions(failure_actions())
            .map_err(|e| failed("failure actions", &e))?;
        service
            .set_failure_actions_on_non_crash_failures(true)
            .map_err(|e| failed("failure flag", &e))?;
        steps.note(&format!(
            "service {name} restarts after a failure: after 10 s, 10 s, then 60 s; the count \
             starts again after a day"
        ));
        service
            .set_config_service_sid_info(ServiceSidType::Unrestricted)
            .map_err(|e| failed("service identifier", &e))?;
        if preshutdown {
            service
                .set_preshutdown_timeout(PRESHUTDOWN_TIMEOUT)
                .map_err(|e| failed("preshutdown time", &e))?;
            steps.note(&format!(
                "Windows waits up to 30 s for service {name} at shutdown"
            ));
        }
        Ok(())
    }

    const CHANGE: ServiceAccess = ServiceAccess::QUERY_CONFIG
        .union(ServiceAccess::CHANGE_CONFIG)
        .union(ServiceAccess::START);

    pub(in super::super) fn register(
        plan: &ServicePlan,
        preshutdown: bool,
        steps: &mut Steps,
    ) -> Result<(), String> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        let settings = scm::Settings {
            command_line: Some(&plan.command_line),
            account: Some(&plan.account),
            display_name: Some(&plan.display_name),
            dependencies: Some(&plan.dependencies),
            automatic: true,
        };
        let name = &plan.name;
        match open(&manager, name, CHANGE)? {
            Some(service) => {
                let old = command_line(&service, name)?;
                let program = super::program_of(&plan.command_line);
                let program = program.rsplit('\\').next().unwrap_or(program);
                if !runs_program(&old, program) {
                    return Err(format!(
                        "a service named {name} is there already and does not run {program}; \
                         it is left alone: remove it first"
                    ));
                }
                scm::change(service.raw_handle(), &settings)
                    .map_err(|e| format!("cannot change service {name}: {e}"))?;
                steps.note(&format!(
                    "updated service {name}: its program, account {} and dependencies",
                    plan.account
                ));
            }
            None => {
                scm::create(name, &settings)
                    .map_err(|e| format!("cannot make service {name}: {e}"))?;
                steps.note(&format!(
                    "made service {name} ({}), started automatically, as {}",
                    plan.display_name, plan.account
                ));
            }
        }
        if !plan.dependencies.is_empty() {
            steps.note(&format!(
                "service {name} starts after {}",
                plan.dependencies.join(" and ")
            ));
        }
        let service =
            open(&manager, name, CHANGE)?.ok_or_else(|| format!("service {name} is gone again"))?;
        configure(&service, name, &plan.description, preshutdown, steps)
    }

    pub(in super::super) fn register_postgres(
        names: &Names,
        pg_bin: &Path,
        db: &Path,
        steps: &mut Steps,
    ) -> Result<(), String> {
        let name = &names.postgres;
        let pg_ctl = pg_bin.join(PG_CTL);
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        if let Some(service) = open(&manager, name, CHANGE)? {
            let config = service
                .query_config()
                .map_err(|e| format!("cannot read service {name}: {}", why(&e)))?;
            let old = config.executable_path.to_string_lossy().into_owned();
            if !runs_program(&old, PG_CTL) {
                return Err(format!(
                    "a service named {name} is there already and does not run {PG_CTL}; it is \
                     left alone: remove it first"
                ));
            }
            let command = repoint_pg_ctl(&old, &pg_ctl);
            // A switch to the virtual account that failed before is made now.
            let old_account = config
                .account_name
                .as_ref()
                .map(|a| a.to_string_lossy().into_owned());
            let move_account = needs_virtual_account(old_account.as_deref());
            let account = account(name);
            let display_name = display(POSTGRES_DISPLAY, name, &Names::installed().postgres);
            let settings = scm::Settings {
                command_line: Some(&command),
                account: move_account.then_some(account.as_str()),
                display_name: move_account.then_some(display_name.as_str()),
                dependencies: None,
                automatic: false,
            };
            scm::change(service.raw_handle(), &settings)
                .map_err(|e| format!("cannot change service {name}: {e}"))?;
            if move_account {
                steps.note(&format!(
                    "pointed service {name} at the {PG_CTL} of the new programs, and moved it \
                     from {} to {account}",
                    old_account.as_deref().unwrap_or("LocalSystem")
                ));
            } else {
                steps.note(&format!(
                    "pointed service {name} at the {PG_CTL} of the new programs; its account is \
                     kept"
                ));
            }
        } else {
            let done = std::process::Command::new(&pg_ctl)
                .arg("register")
                .args(["-N", name])
                .arg("-D")
                .arg(db)
                .args(["-S", "auto", "-w"])
                .output()
                .map_err(|e| format!("cannot run {}: {e}", pg_ctl.display()))?;
            if !done.status.success() {
                return Err(format!(
                    "pg_ctl register failed for service {name} ({}): {}",
                    done.status,
                    String::from_utf8_lossy(&done.stderr).trim()
                ));
            }
            steps.note(&format!("made service {name} with pg_ctl register"));
            let service = open(&manager, name, CHANGE)?
                .ok_or_else(|| format!("pg_ctl register made no service {name}"))?;
            let account = account(name);
            let display_name = display(POSTGRES_DISPLAY, name, &Names::installed().postgres);
            let settings = scm::Settings {
                command_line: None,
                account: Some(&account),
                display_name: Some(&display_name),
                dependencies: None,
                automatic: true,
            };
            scm::change(service.raw_handle(), &settings)
                .map_err(|e| format!("cannot change service {name}: {e}"))?;
            steps.note(&format!(
                "service {name} ({display_name}) runs as {account}"
            ));
        }
        let service =
            open(&manager, name, CHANGE)?.ok_or_else(|| format!("service {name} is gone again"))?;
        configure(&service, name, POSTGRES_DESCRIPTION, false, steps)
    }

    pub(in super::super) fn is_installed(name: &str) -> Result<bool, String> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        open(&manager, name, ServiceAccess::QUERY_STATUS).map(|service| service.is_some())
    }

    pub(in super::super) fn register_event_source(
        name: &str,
        steps: &mut Steps,
    ) -> Result<(), String> {
        scm::set_event_source(&event_source_key(name), EVENT_MESSAGE_FILE)
            .map_err(|e| format!("cannot register event source {name}: {e}"))?;
        steps.note(&format!(
            "registered event source {name} in the Application log"
        ));
        Ok(())
    }

    /// Why a service did not come to run.
    enum NotStarted {
        /// It stopped instead, with this exit code.
        Stopped(ServiceExitCode),
        /// It was still not running when the time was up.
        TimedOut,
        /// Anything else.
        Failed(String),
    }

    /// The exit code `exit` in words.
    fn exit_text(exit: ServiceExitCode) -> String {
        match exit {
            ServiceExitCode::Win32(code) => format!("Windows error {code}"),
            ServiceExitCode::ServiceSpecific(code) => format!("exit code {code}"),
        }
    }

    /// Waits until the service is in a state `done` accepts, or `deadline`; its last state.
    fn wait(
        service: &Service,
        name: &str,
        deadline: Instant,
        done: impl Fn(ServiceState) -> bool,
    ) -> Result<(ServiceState, ServiceExitCode), String> {
        loop {
            let status = service
                .query_status()
                .map_err(|e| format!("cannot ask service {name} how it is: {}", why(&e)))?;
            if done(status.current_state) || Instant::now() >= deadline {
                return Ok((status.current_state, status.exit_code));
            }
            std::thread::sleep(POLL);
        }
    }

    /// Starts the service `name` unless it runs, and waits for it to run.
    fn start_one(
        manager: &ServiceManager,
        name: &str,
        deadline: Instant,
        steps: &mut Steps,
    ) -> Result<(), NotStarted> {
        let service = open(
            manager,
            name,
            ServiceAccess::QUERY_STATUS | ServiceAccess::START,
        )
        .map_err(NotStarted::Failed)?
        .ok_or_else(|| NotStarted::Failed(format!("service {name} is not installed")))?;
        // One that is stopping is let stop first.
        let (state, _) = wait(&service, name, deadline, |state| {
            state != ServiceState::StopPending
        })
        .map_err(NotStarted::Failed)?;
        if state == ServiceState::Running {
            steps.note(&format!("service {name} is running already"));
            return Ok(());
        }
        if state == ServiceState::Stopped {
            match service.start::<&str>(&[]) {
                Ok(()) => {}
                Err(e) if code(&e) == Some(ERROR_SERVICE_ALREADY_RUNNING) => {}
                Err(e) => {
                    return Err(NotStarted::Failed(format!(
                        "cannot start service {name}: {}",
                        why(&e)
                    )));
                }
            }
            steps.note(&format!("starting service {name}"));
        }
        let (state, exit) = wait(&service, name, deadline, |state| {
            matches!(state, ServiceState::Running | ServiceState::Stopped)
        })
        .map_err(NotStarted::Failed)?;
        match state {
            ServiceState::Running => {
                steps.note(&format!("service {name} is running"));
                Ok(())
            }
            ServiceState::Stopped => Err(NotStarted::Stopped(exit)),
            _ => Err(NotStarted::TimedOut),
        }
    }

    pub(in super::super) fn start_all(
        names: &Names,
        own_postgres: bool,
        logs: &Path,
        timeout: Duration,
        steps: &mut Steps,
    ) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        let mut order = Vec::new();
        if own_postgres {
            order.push(&names.postgres);
        }
        order.push(&names.scanner);
        order.push(&names.server);
        for name in order {
            let hint = |message: String| {
                if *name == names.server {
                    format!("{message}; {}", see_log(logs))
                } else {
                    format!("{message}; see the Application event log")
                }
            };
            match start_one(&manager, name, deadline, steps) {
                Ok(()) => {}
                Err(NotStarted::Failed(message)) => return Err(message),
                Err(NotStarted::Stopped(exit)) => {
                    return Err(hint(format!(
                        "service {name} stopped instead of starting ({})",
                        exit_text(exit)
                    )));
                }
                Err(NotStarted::TimedOut) => {
                    return Err(hint(format!(
                        "service {name} was not running after {} s",
                        timeout.as_secs()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Stops the service `name` if it is there and ShareCraft's (runs `program`), and waits for
    /// it. One that is starting or stopping takes no control until that ends, so it is waited
    /// for, and asked again, until `timeout` has passed.
    fn stop_one(
        manager: &ServiceManager,
        name: &str,
        program: &str,
        timeout: Duration,
        steps: &mut Steps,
    ) -> Result<Stopping, String> {
        let access =
            ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG | ServiceAccess::STOP;
        let Some(service) = open(manager, name, access)? else {
            steps.note(&format!("service {name} is not installed"));
            return Ok(Stopping::Absent);
        };
        if !runs_program(&command_line(&service, name)?, program) {
            steps.note(&format!(
                "service {name} does not run {program}; it is left alone"
            ));
            return Ok(Stopping::NotOurs);
        }
        let deadline = Instant::now() + timeout;
        let mut asked = false;
        loop {
            let status = service
                .query_status()
                .map_err(|e| format!("cannot ask service {name} how it is: {}", why(&e)))?;
            match stop_step(status.current_state as u32) {
                StopStep::Done if asked => {
                    steps.note(&format!("stopped service {name}"));
                    return Ok(Stopping::Stopped);
                }
                StopStep::Done => {
                    steps.note(&format!("service {name} is stopped already"));
                    return Ok(Stopping::Stopped);
                }
                StopStep::Wait => {}
                StopStep::Stop => match service.stop() {
                    Ok(_) => asked = true,
                    // Stopped meanwhile, or between states: asked again on the next round.
                    Err(e)
                        if matches!(
                            code(&e),
                            Some(ERROR_SERVICE_NOT_ACTIVE | ERROR_SERVICE_CANNOT_ACCEPT_CTRL)
                        ) =>
                    {
                        asked = true;
                    }
                    Err(e) => return Err(format!("cannot stop service {name}: {}", why(&e))),
                },
            }
            if Instant::now() >= deadline {
                return Ok(Stopping::StillRunning(format!(
                    "service {name} had not stopped after {} s",
                    timeout.as_secs()
                )));
            }
            std::thread::sleep(POLL);
        }
    }

    /// ShareCraft's services in the order they stop (the server needs the others), with their
    /// programs.
    fn stop_order(names: &Names) -> [(&str, &str); 3] {
        [
            (names.server.as_str(), PROGRAM),
            (names.scanner.as_str(), PROGRAM),
            (names.postgres.as_str(), PG_CTL),
        ]
    }

    pub(in super::super) fn stop_all(names: &Names, steps: &mut Steps) -> Result<(), String> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        for (name, program) in stop_order(names) {
            if let Stopping::StillRunning(message) =
                stop_one(&manager, name, program, STOP_TIMEOUT, steps)?
            {
                return Err(message);
            }
        }
        Ok(())
    }

    /// Removes PostgreSQL's service `name` with `pg_ctl unregister`, from the `pg_ctl.exe` in
    /// `exe`'s folder that it runs, when that program is there. Whatever comes of it, the
    /// service manager removes what is left after.
    fn pg_ctl_unregister(manager: &ServiceManager, name: &str, exe: &Path, steps: &mut Steps) {
        let command = match open(manager, name, ServiceAccess::QUERY_CONFIG) {
            Ok(Some(service)) => command_line(&service, name).ok(),
            _ => None,
        };
        let Some(pg_ctl) = command
            .as_deref()
            .and_then(|command| super::pg_ctl_to_unregister(command, exe))
        else {
            steps.note(&format!(
                "service {name} does not run the pg_ctl.exe of {}; the service manager removes it",
                exe.display()
            ));
            return;
        };
        if !pg_ctl.is_file() {
            steps.note(&format!(
                "{} is not there; service {name} is removed by the service manager",
                pg_ctl.display()
            ));
            return;
        }
        match std::process::Command::new(&pg_ctl)
            .arg("unregister")
            .args(["-N", name])
            .output()
        {
            Ok(done) if done.status.success() => {
                steps.note(&format!("removed service {name} with pg_ctl unregister"));
            }
            Ok(done) => steps.note(&format!(
                "pg_ctl unregister did not remove service {name} ({}): {}; the service manager \
                 removes it",
                done.status,
                String::from_utf8_lossy(&done.stderr).trim()
            )),
            Err(e) => steps.note(&format!(
                "cannot run {}: {e}; the service manager removes service {name}",
                pg_ctl.display()
            )),
        }
    }

    pub(in super::super) fn unregister_all(
        names: &Names,
        exe: &Path,
        steps: &mut Steps,
    ) -> Result<(), String> {
        use super::UNREGISTER_STOP_TIMEOUT;
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        // Every service is stopped before anything is removed; one that does not stop ends it.
        let mut stopped = Vec::new();
        for (name, program) in stop_order(names) {
            let outcome = stop_one(&manager, name, program, UNREGISTER_STOP_TIMEOUT, steps)?;
            let running = matches!(outcome, Stopping::StillRunning(_));
            stopped.push((name, outcome));
            if running {
                break;
            }
        }
        let removal = super::removal(&names.server, &stopped)?;
        for name in removal.services {
            if name == names.postgres {
                pg_ctl_unregister(&manager, name, exe, steps);
            }
            let Some(service) = open(&manager, name, ServiceAccess::DELETE)? else {
                // pg_ctl unregister took it away.
                continue;
            };
            match service.delete() {
                Ok(()) => {}
                Err(e) if code(&e) == Some(ERROR_SERVICE_MARKED_FOR_DELETE) => {}
                Err(e) => return Err(format!("cannot remove service {name}: {}", why(&e))),
            }
            steps.note(&format!("removed service {name}"));
        }
        let source = &names.server;
        if !removal.event_source {
            // The event source of that name belongs with the other program's service.
            steps.note(&format!(
                "event source {source} is left alone, as the service {source} is not ShareCraft's"
            ));
        } else {
            match scm::remove_key(&event_source_key(source)) {
                Ok(true) => steps.note(&format!("removed event source {source}")),
                Ok(false) => steps.note(&format!("event source {source} is not registered")),
                Err(e) => return Err(format!("cannot remove event source {source}: {e}")),
            }
        }
        firewall::remove_rules(exe, steps)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const PROGRAM_FOLDER: &str = r"C:\Program Files\ShareCraft";
    const SETTINGS: &str = r"C:\ProgramData\ShareCraft\sharecraft.env";

    #[test]
    fn install_windows_server_service_quotes_both_paths() {
        let names = Names::installed();
        let own = server_service(&names, Path::new(PROGRAM_FOLDER), Path::new(SETTINGS), true);
        assert_eq!(own.name, "ShareCraft");
        assert_eq!(own.display_name, "ShareCraft");
        assert_eq!(
            own.command_line,
            r#""C:\Program Files\ShareCraft\sharecraft-server.exe" --settings "C:\ProgramData\ShareCraft\sharecraft.env" service"#
        );
        assert_eq!(own.account, r"NT SERVICE\ShareCraft");
        assert_eq!(
            own.dependencies,
            ["ShareCraftPostgreSQL", "ShareCraftScanner"]
        );
        let existing = server_service(
            &names,
            Path::new(r"C:\Program Files\ShareCraft\"),
            Path::new(SETTINGS),
            false,
        );
        assert_eq!(existing.dependencies, ["ShareCraftScanner"]);
        assert_eq!(existing.command_line, own.command_line);
    }

    #[test]
    fn install_windows_scanner_service() {
        let scanner = scanner_service(&Names::installed(), Path::new(PROGRAM_FOLDER), 1345);
        assert_eq!(scanner.name, "ShareCraftScanner");
        assert_eq!(scanner.display_name, "ShareCraft Scanner (stand-in)");
        assert_eq!(
            scanner.command_line,
            r#""C:\Program Files\ShareCraft\sharecraft-server.exe" scanner-service --port 1345"#
        );
        assert_eq!(scanner.account, r"NT SERVICE\ShareCraftScanner");
        assert!(scanner.dependencies.is_empty());
        // Other names (tests) are shown with their name, as Windows refuses two alike.
        let other = Names {
            scanner: "ShareCraftTestScan1".to_owned(),
            ..Names::installed()
        };
        let other = scanner_service(&other, Path::new(PROGRAM_FOLDER), 1345);
        assert_eq!(
            other.display_name,
            "ShareCraft Scanner (stand-in) (ShareCraftTestScan1)"
        );
        assert_eq!(other.account, r"NT SERVICE\ShareCraftTestScan1");
    }

    #[test]
    fn install_windows_services_are_told_by_their_program() {
        let server =
            r#""C:\Program Files\ShareCraft\sharecraft-server.exe" --settings "x" service"#;
        assert!(runs_program(server, PROGRAM));
        assert!(runs_program(
            r"C:\SC\SHARECRAFT-SERVER.EXE scanner-service",
            PROGRAM
        ));
        assert!(!runs_program(server, PG_CTL));
        assert!(!runs_program(
            r#""C:\Other\other.exe" sharecraft-server.exe"#,
            PROGRAM
        ));
        assert!(!runs_program("", PROGRAM));
        let pg = r#""C:\Program Files\ShareCraft\pgsql\bin\pg_ctl.exe" runservice -N "ShareCraftPostgreSQL" -D "C:\ProgramData\ShareCraft\db" -w"#;
        assert!(runs_program(pg, PG_CTL));
    }

    #[test]
    fn install_windows_upgrade_points_postgres_at_the_new_pg_ctl() {
        let new = Path::new(r"C:\Program Files\ShareCraft\pgsql\bin\pg_ctl.exe");
        assert_eq!(
            repoint_pg_ctl(
                r#""C:\Old Place\pgsql\bin\pg_ctl.exe" runservice -N "ShareCraftPostgreSQL" -D "C:\ProgramData\ShareCraft\db" -w"#,
                new
            ),
            r#""C:\Program Files\ShareCraft\pgsql\bin\pg_ctl.exe" runservice -N "ShareCraftPostgreSQL" -D "C:\ProgramData\ShareCraft\db" -w"#
        );
        assert_eq!(
            repoint_pg_ctl(r"C:\old\pg_ctl.exe runservice -N x", new),
            r#""C:\Program Files\ShareCraft\pgsql\bin\pg_ctl.exe" runservice -N x"#
        );
    }

    #[test]
    fn install_windows_a_failed_start_names_the_newest_log() {
        let logs = tempfile::tempdir().unwrap();
        assert_eq!(newest_file(logs.path()), None);
        assert!(see_log(logs.path()).starts_with("there is no log file in "));
        std::fs::write(logs.path().join("sharecraft-2026-12-28.log"), "old").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let newest = logs.path().join("sharecraft-2026-12-29.log");
        std::fs::write(&newest, "new").unwrap();
        std::fs::create_dir(logs.path().join("folder")).unwrap();
        // The install log, written after, is never the one named.
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(logs.path().join("install-2026-12-29.log"), "steps").unwrap();
        std::fs::write(logs.path().join("notes.txt"), "x").unwrap();
        assert_eq!(newest_file(logs.path()), Some(newest.clone()));
        assert_eq!(see_log(logs.path()), format!("see {}", newest.display()));
    }

    #[test]
    fn install_windows_only_the_servers_own_logs_are_named() {
        assert!(is_server_log("sharecraft-2026-12-29.log"));
        for name in [
            "install-2026-12-29.log",
            "sharecraft-.log",
            "sharecraft-2026-12-29.txt",
            "other.log",
            "",
        ] {
            assert!(!is_server_log(name), "{name}");
        }
    }

    #[test]
    fn install_windows_a_service_is_stopped_only_once_it_takes_controls() {
        // SERVICE_STOPPED, START_PENDING, STOP_PENDING, RUNNING, CONTINUE_PENDING,
        // PAUSE_PENDING, PAUSED.
        assert_eq!(stop_step(1), StopStep::Done);
        for pending in [2, 3, 5, 6] {
            assert_eq!(stop_step(pending), StopStep::Wait, "{pending}");
        }
        assert_eq!(stop_step(4), StopStep::Stop);
        assert_eq!(stop_step(7), StopStep::Stop);
    }

    #[test]
    fn install_windows_unregister_waits_a_minute_for_each() {
        assert_eq!(UNREGISTER_STOP_TIMEOUT.as_secs(), 60);
    }

    #[test]
    fn install_windows_unregister_removes_only_what_is_ours_and_stopped() {
        let ours = removal(
            "ShareCraft",
            &[
                ("ShareCraft", Stopping::Stopped),
                ("ShareCraftScanner", Stopping::Absent),
                ("ShareCraftPostgreSQL", Stopping::Stopped),
            ],
        )
        .unwrap();
        assert_eq!(ours.services, ["ShareCraft", "ShareCraftPostgreSQL"]);
        assert!(ours.event_source);

        // Nothing there at all (a failed install, or a second uninstall): nothing to do, and
        // the event source is still taken away if it is there.
        let nothing = removal(
            "ShareCraft",
            &[
                ("ShareCraft", Stopping::Absent),
                ("ShareCraftScanner", Stopping::Absent),
                ("ShareCraftPostgreSQL", Stopping::Absent),
            ],
        )
        .unwrap();
        assert!(nothing.services.is_empty());
        assert!(nothing.event_source);

        // A service of the server's name that is another program's keeps its event source.
        let foreign = removal(
            "ShareCraft",
            &[
                ("ShareCraft", Stopping::NotOurs),
                ("ShareCraftScanner", Stopping::Stopped),
                ("ShareCraftPostgreSQL", Stopping::NotOurs),
            ],
        )
        .unwrap();
        assert_eq!(foreign.services, ["ShareCraftScanner"]);
        assert!(!foreign.event_source);
        let scanner_foreign = removal("ShareCraft", &[("ShareCraftScanner", Stopping::NotOurs)]);
        assert!(scanner_foreign.unwrap().event_source);
    }

    #[test]
    fn install_windows_unregister_removes_nothing_while_one_runs() {
        let error = removal(
            "ShareCraft",
            &[
                ("ShareCraft", Stopping::Stopped),
                (
                    "ShareCraftScanner",
                    Stopping::StillRunning(
                        "service ShareCraftScanner had not stopped after 60 s".to_owned(),
                    ),
                ),
            ],
        )
        .unwrap_err();
        assert_eq!(
            error,
            "service ShareCraftScanner had not stopped after 60 s, so nothing was removed: stop \
             service ShareCraftScanner in Services, or restart Windows, and try again"
        );
    }

    // Windows paths (drive, `\`, any case): they are only parsed so on Windows, and the
    // Windows job runs this.
    #[cfg(windows)]
    #[test]
    fn install_windows_postgres_is_unregistered_with_its_own_pg_ctl() {
        let exe = Path::new(r"C:\Program Files\ShareCraft\sharecraft-server.exe");
        let own = PathBuf::from(r"C:\Program Files\ShareCraft\pgsql\bin\pg_ctl.exe");
        let pg = r#""C:\Program Files\ShareCraft\pgsql\bin\pg_ctl.exe" runservice -N "ShareCraftPostgreSQL" -D "C:\ProgramData\ShareCraft\db" -w"#;
        assert_eq!(pg_ctl_to_unregister(pg, exe), Some(own.clone()));
        assert_eq!(
            pg_ctl_to_unregister(
                r#""C:\PROGRAM FILES\SHARECRAFT\PGSQL\BIN\PG_CTL.EXE" runservice -N x"#,
                exe
            ),
            Some(own)
        );
        // Another folder's pg_ctl.exe, or another program, is never run: the service manager
        // removes the service instead.
        assert_eq!(
            pg_ctl_to_unregister(r#""C:\Elsewhere\pgsql\bin\pg_ctl.exe" runservice"#, exe),
            None
        );
        assert_eq!(
            pg_ctl_to_unregister(
                r#""C:\Program Files\ShareCraft\pgsql\bin\postgres.exe""#,
                exe
            ),
            None
        );
        assert_eq!(pg_ctl_to_unregister("", exe), None);
    }

    #[test]
    fn install_windows_postgres_left_under_pg_ctls_account_is_moved() {
        for account in [
            None,
            Some(""),
            Some("LocalSystem"),
            Some("localsystem"),
            Some(r".\LocalSystem"),
            Some(r"NT AUTHORITY\SYSTEM"),
            Some(r"NT AUTHORITY\NetworkService"),
        ] {
            assert!(needs_virtual_account(account), "{account:?}");
        }
        for account in [
            r"NT SERVICE\ShareCraftPostgreSQL",
            r"NT AUTHORITY\LocalService",
            r".\postgres",
        ] {
            assert!(!needs_virtual_account(Some(account)), "{account}");
        }
    }

    #[test]
    fn install_windows_failure_actions_and_event_source_values() {
        assert_eq!(RESTART_DELAYS.map(|delay| delay.as_secs()), [10, 10, 60]);
        assert_eq!(FAILURE_RESET.as_secs(), 86_400);
        assert_eq!(PRESHUTDOWN_TIMEOUT.as_millis(), 30_000);
        assert_eq!(
            event_source_key("ShareCraft"),
            r"SYSTEM\CurrentControlSet\Services\EventLog\Application\ShareCraft"
        );
        assert_eq!(
            EVENT_MESSAGE_FILE,
            r"%SystemRoot%\Microsoft.NET\Framework64\v4.0.30319\EventLogMessages.dll"
        );
    }

    #[cfg(windows)]
    #[test]
    fn install_windows_failure_actions_restart_three_times() {
        use windows_service::service::{ServiceActionType, ServiceFailureResetPeriod};
        let actions = windows::failure_actions();
        assert_eq!(
            actions.reset_period,
            ServiceFailureResetPeriod::After(Duration::from_secs(86_400))
        );
        let actions = actions.actions.unwrap();
        assert_eq!(actions.len(), 3);
        assert!(
            actions
                .iter()
                .all(|action| action.action_type == ServiceActionType::Restart)
        );
        let delays: Vec<u64> = actions.iter().map(|a| a.delay.as_secs()).collect();
        assert_eq!(delays, [10, 10, 60]);
    }
}
