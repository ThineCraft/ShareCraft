//! The service itself: what the service manager is told, the daily log file and serving.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

use time::{Date, OffsetDateTime};
use tokio::net::TcpListener;
use tokio::sync::watch;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::{define_windows_service, service_dispatcher};

use super::{SERVICE_NAME, log_file_for, sweep_logs, win32};
use crate::{Config, SHUTDOWN_GRACE, settings_file};

/// The settings file, for the thread the service manager runs the service on.
static SETTINGS: OnceLock<PathBuf> = OnceLock::new();

/// How long the service manager is asked to wait for the next sign of progress.
const WAIT_HINT: Duration = Duration::from_secs(30);

/// How often it is told that start-up is still going on.
const PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// What the server's service accepts while it runs: Stop, and PRESHUTDOWN rather than Shutdown,
/// so that Windows waits for it at shutdown up to the preshutdown time the installer sets (ruling
/// Q11) instead of about 5 s, less than the server's grace.
pub(super) const SERVER_ACCEPTS: ServiceControlAccept =
    ServiceControlAccept::STOP.union(ServiceControlAccept::PRESHUTDOWN);

/// Whether the service manager's `control` stops the service: Stop, Shutdown and PRESHUTDOWN.
pub(super) fn stops_on(control: ServiceControl) -> bool {
    matches!(
        control,
        ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown
    )
}

/// Runs as the Windows service until it is stopped: the `service` command, with the settings
/// file `--settings` names on the command line. A failure inside the service is written to the
/// day's log and the event log and given to the service manager as the service's exit code.
///
/// Windows starts a service in `System32`, so the service works from the program's own folder,
/// where the relative defaults (`./data`, `./web`, `./editors`) lie: the installer puts the exe,
/// `web\`, `editors\` and `pgsql\` in that one folder (D562). A relative
/// `--settings` is taken from the folder the process was started in.
///
/// # Errors
/// If `--settings` is missing, or this process was not started by the service manager.
pub fn run_service() -> Result<(), String> {
    let settings = settings_of(std::env::args().skip(1).collect())?;
    let _ = SETTINGS.set(settings);
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).map_err(|e| {
        format!(
            "cannot run as a Windows service ({}): the service command is for Windows to start, \
             as the {SERVICE_NAME} service",
            cause(&e)
        )
    })
}

/// The settings file of the command line `args`, as an absolute path: the service changes the
/// current folder before it reads the file.
fn settings_of(args: Vec<String>) -> Result<PathBuf, String> {
    let (settings, rest) = settings_file::split_settings_arg(args)?;
    if rest != ["service"] {
        return Err("usage: sharecraft-server --settings <file> service".to_owned());
    }
    let settings =
        settings.ok_or_else(|| "the service command needs --settings <file>".to_owned())?;
    std::path::absolute(&settings)
        .map_err(|e| format!("cannot find settings file {}: {e}", settings.display()))
}

/// The folder holding the program `exe`.
fn program_folder(exe: &Path) -> Result<&Path, String> {
    exe.parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .ok_or_else(|| format!("cannot tell the folder of {}", exe.display()))
}

/// Makes the program's own folder the current one.
fn work_in_program_folder() -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot find this program's folder: {e}"))?;
    let folder = program_folder(&exe)?;
    std::env::set_current_dir(folder)
        .map_err(|e| format!("cannot work in the folder {}: {e}", folder.display()))
}

/// What went wrong: `windows-service` keeps Windows' own message inside its error.
pub(super) fn cause(error: &windows_service::Error) -> String {
    std::error::Error::source(error)
        .map_or_else(|| error.to_string(), std::string::ToString::to_string)
}

// The macro, from `windows-service`, expands to an `extern "system"` function with an unsafe block
// that reads the arguments Windows passes. This module's own code has no unsafe.
define_windows_service!(ffi_service_main, service_main);

/// The service, on the thread the service manager's dispatcher gives it.
fn service_main(_arguments: Vec<OsString>) {
    let Some(settings) = SETTINGS.get() else {
        return;
    };
    let (stop, stopping) = watch::channel(false);
    let handler = move |control| match control {
        control if stops_on(control) => {
            stop.send_replace(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = match service_control_handler::register(SERVICE_NAME, handler) {
        Ok(status) => status,
        Err(e) => {
            let message = format!("cannot register with the service manager: {}", cause(&e));
            win32::report_error(SERVICE_NAME, &message);
            return;
        }
    };
    report(status, ServiceState::StartPending, 1, 0, SERVER_ACCEPTS);
    let served = serve(settings, status, stopping);
    let exit = match served {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("sharecraft-server: {message}");
            win32::report_error(SERVICE_NAME, &format!("ShareCraft stopped: {message}"));
            // Not zero, so that the restart-on-failure the installer sets applies.
            1
        }
    };
    report(status, ServiceState::Stopped, 0, exit, SERVER_ACCEPTS);
}

/// Tells the service manager the service is in `state`. `exit` other than zero is the service's
/// own exit code. While it runs it accepts the controls `accepts`.
pub(super) fn report(
    status: ServiceStatusHandle,
    state: ServiceState,
    checkpoint: u32,
    exit: u32,
    accepts: ServiceControlAccept,
) {
    let pending = matches!(
        state,
        ServiceState::StartPending | ServiceState::StopPending
    );
    let told = status.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            accepts
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: if exit == 0 {
            ServiceExitCode::Win32(0)
        } else {
            ServiceExitCode::ServiceSpecific(exit)
        },
        checkpoint,
        wait_hint: if pending { WAIT_HINT } else { Duration::ZERO },
        process_id: None,
    });
    if let Err(e) = told {
        eprintln!(
            "sharecraft-server: cannot tell the service manager: {}",
            cause(&e)
        );
    }
}

/// Serves until `stopping` holds `true`: the log first, so that all that follows is in it.
fn serve(
    settings: &Path,
    status: ServiceStatusHandle,
    stopping: watch::Receiver<bool>,
) -> Result<(), String> {
    // Held until the server is ready, or start-up fails.
    let heartbeat = Heartbeat::start(PROGRESS_EVERY, move |beat| {
        // The first report, made already, was checkpoint 1.
        report(
            status,
            ServiceState::StartPending,
            beat + 1,
            0,
            SERVER_ACCEPTS,
        );
    })
    .map_err(|e| format!("cannot start the server: {e}"))?;
    let logs = settings.parent().unwrap_or(Path::new(".")).join("logs");
    start_log(&logs)?;
    work_in_program_folder()?;
    settings_file::load(settings).map_err(|e| e.to_string())?;
    let config = Config::from_env().map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the server: {e}"))?;
    let served = runtime.block_on(listen_and_serve(config, status, stopping, heartbeat));
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    served
}

/// Listens and serves, telling the service manager when it is ready and when it is stopping.
async fn listen_and_serve(
    config: Config,
    status: ServiceStatusHandle,
    mut stopping: watch::Receiver<bool>,
    heartbeat: Heartbeat,
) -> Result<(), String> {
    let listener = TcpListener::bind(config.addr)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", config.addr))?;
    let ready = move || {
        // Ended first, so that no "starting" can follow "running".
        drop(heartbeat);
        report(status, ServiceState::Running, 0, 0, SERVER_ACCEPTS);
    };
    let shutdown = async move {
        let _ = stopping.wait_for(|stop| *stop).await;
        report(status, ServiceState::StopPending, 1, 0, SERVER_ACCEPTS);
        println!("ShareCraft is stopping");
    };
    crate::serve_announced(config, listener, ready, shutdown)
        .await
        .map_err(|e| e.to_string())
}

/// Calls `beat` with 1, 2, 3 and so on, once every `every`, on a thread of its own, so that
/// start-up work which blocks cannot hold it back. Dropping this ends the thread and waits for
/// it: `beat` is not called afterwards.
struct Heartbeat {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Heartbeat {
    fn start(every: Duration, mut beat: impl FnMut(u32) + Send + 'static) -> std::io::Result<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("start-up".to_owned())
            .spawn(move || {
                let mut count = 0;
                while stopped.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                    count += 1;
                    beat(count);
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        // Without its sender the thread ends at once.
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Today where the server is, or in UTC if that cannot be told.
fn today() -> Date {
    OffsetDateTime::now_local()
        .unwrap_or_else(|_| OffsetDateTime::now_utc())
        .date()
}

/// The log file standard output and error point at.
struct DailyLog {
    logs: PathBuf,
    date: Date,
    current: File,
    /// The day before's file, kept open: a thread that was printing when the day turned may
    /// still hold its handle.
    previous: Option<File>,
}

impl DailyLog {
    /// Opens the file of `date` in `logs`, makes the folder if needed, points the output there
    /// and removes old files.
    fn open(logs: &Path, date: Date) -> std::io::Result<Self> {
        std::fs::create_dir_all(logs)?;
        let current = append_to(&log_file_for(logs, date))?;
        win32::point_output_at(&current)?;
        sweep_logs(logs, date);
        Ok(Self {
            logs: logs.to_owned(),
            date,
            current,
            previous: None,
        })
    }

    /// Changes to the file of `date`, unless it is the one in use.
    fn turn_to(&mut self, date: Date) -> std::io::Result<()> {
        if date == self.date {
            return Ok(());
        }
        let next = append_to(&log_file_for(&self.logs, date))?;
        win32::point_output_at(&next)?;
        self.previous = Some(std::mem::replace(&mut self.current, next));
        self.date = date;
        sweep_logs(&self.logs, date);
        Ok(())
    }
}

fn append_to(file: &Path) -> std::io::Result<File> {
    File::options().append(true).create(true).open(file)
}

/// Sends the output to today's file in `logs`, and to a new one each midnight.
fn start_log(logs: &Path) -> Result<(), String> {
    let cannot = |e: std::io::Error| format!("cannot write the log in {}: {e}", logs.display());
    let mut log = DailyLog::open(logs, today()).map_err(cannot)?;
    std::thread::Builder::new()
        .name("log".to_owned())
        .spawn(move || {
            let mut failed = false;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                match log.turn_to(today()) {
                    Ok(()) => failed = false,
                    // Said once; the day before's file goes on until a new one can be made.
                    Err(e) if !failed => {
                        failed = true;
                        eprintln!("sharecraft-server: cannot start a new log file: {e}");
                    }
                    Err(_) => {}
                }
            }
        })
        .map_err(cannot)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use time::Month;

    /// Set for the copy of this test program whose output is redirected.
    const LOGS: &str = "SHARECRAFT_TEST_LOGS";

    // The output of a whole process is redirected, so a second copy of the test program does it.
    #[test]
    fn output_goes_to_the_days_log_and_on_to_the_next() {
        let first = Date::from_calendar_date(2026, Month::December, 31).unwrap();
        let second = Date::from_calendar_date(2027, Month::January, 1).unwrap();
        if let Some(logs) = std::env::var_os(LOGS) {
            let mut log = DailyLog::open(Path::new(&logs), first).unwrap();
            println!("printed on the first day");
            eprintln!("complained on the first day");
            log.turn_to(second).unwrap();
            println!("printed on the second day");
            eprintln!("complained on the second day");
            // Before the test harness prints its own lines into the log.
            std::process::exit(0);
        }
        let folder = tempfile::tempdir().unwrap();
        let logs = folder.path().join("logs");
        let done = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "service_windows::run::tests::output_goes_to_the_days_log_and_on_to_the_next",
                "--nocapture",
            ])
            .env(LOGS, &logs)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
        let read = |date| std::fs::read_to_string(log_file_for(&logs, date)).unwrap();
        for (date, this, other) in [(first, "first", "second"), (second, "second", "first")] {
            let log = read(date);
            assert!(log.contains(&format!("printed on the {this} day")), "{log}");
            assert!(
                log.contains(&format!("complained on the {this} day")),
                "{log}"
            );
            assert!(!log.contains(&format!("on the {other} day")), "{log}");
        }
    }

    #[test]
    fn the_command_line_needs_the_settings_file_and_nothing_else() {
        let line = |args: &[&str]| settings_of(args.iter().map(|&a| a.to_owned()).collect());
        assert_eq!(
            line(&["--settings", "C:/s/sharecraft.env", "service"]),
            Ok(PathBuf::from("C:/s/sharecraft.env"))
        );
        // A bare name is taken from the current folder, not left to the program's folder.
        assert_eq!(
            line(&["--settings", "x.env", "service"]),
            Ok(std::env::current_dir().unwrap().join("x.env"))
        );
        assert_eq!(
            line(&["service"]),
            Err("the service command needs --settings <file>".to_owned())
        );
        assert!(line(&["--settings", "x.env", "service", "extra"]).is_err());
    }

    #[test]
    fn the_server_waits_for_preshutdown_and_stops_on_it() {
        assert!(SERVER_ACCEPTS.contains(ServiceControlAccept::PRESHUTDOWN));
        assert!(SERVER_ACCEPTS.contains(ServiceControlAccept::STOP));
        // Windows sends one or the other, never both.
        assert!(!SERVER_ACCEPTS.contains(ServiceControlAccept::SHUTDOWN));
        for control in [
            ServiceControl::Stop,
            ServiceControl::Shutdown,
            ServiceControl::Preshutdown,
        ] {
            assert!(stops_on(control), "{control:?}");
        }
        assert!(!stops_on(ServiceControl::Interrogate));
    }

    #[test]
    fn the_program_folder_is_the_one_holding_the_program() {
        assert_eq!(
            program_folder(Path::new(
                "C:/Program Files/ShareCraft/sharecraft-server.exe"
            )),
            Ok(Path::new("C:/Program Files/ShareCraft"))
        );
        assert!(program_folder(Path::new("sharecraft-server.exe")).is_err());
        assert!(program_folder(Path::new("C:/")).is_err());
    }

    // The test thread sleeps, as start-up work that blocks would.
    #[test]
    fn the_heartbeat_beats_while_start_up_blocks_and_ends_when_dropped() {
        let (beats, seen) = mpsc::channel();
        let heartbeat = Heartbeat::start(Duration::from_millis(10), move |beat| {
            let _ = beats.send(beat);
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        drop(heartbeat);
        // The thread is gone, and its sender with it: this ends.
        let seen: Vec<u32> = seen.iter().collect();
        assert!(seen.len() >= 2, "{seen:?}");
        let counted: Vec<u32> = (1..).take(seen.len()).collect();
        assert_eq!(seen, counted);
    }
}
