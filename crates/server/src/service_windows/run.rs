//! The service itself: what the service manager is told, the daily log file and serving.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Runs as the Windows service until it is stopped: the `service` command, with the settings
/// file `--settings` names on the command line. A failure inside the service is written to the
/// day's log and the event log and given to the service manager as the service's exit code.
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

/// The settings file of the command line `args`.
fn settings_of(args: Vec<String>) -> Result<PathBuf, String> {
    let (settings, rest) = settings_file::split_settings_arg(args)?;
    if rest != ["service"] {
        return Err("usage: sharecraft-server --settings <file> service".to_owned());
    }
    settings.ok_or_else(|| "the service command needs --settings <file>".to_owned())
}

/// What went wrong: `windows-service` keeps Windows' own message inside its error.
fn cause(error: &windows_service::Error) -> String {
    std::error::Error::source(error)
        .map_or_else(|| error.to_string(), std::string::ToString::to_string)
}

define_windows_service!(ffi_service_main, service_main);

/// The service, on the thread the service manager's dispatcher gives it.
fn service_main(_arguments: Vec<OsString>) {
    let Some(settings) = SETTINGS.get() else {
        return;
    };
    let (stop, stopping) = watch::channel(false);
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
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
    report(status, ServiceState::StartPending, 1, 0);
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
    report(status, ServiceState::Stopped, 0, exit);
}

/// Tells the service manager the service is in `state`. `exit` other than zero is the service's
/// own exit code.
fn report(status: ServiceStatusHandle, state: ServiceState, checkpoint: u32, exit: u32) {
    let pending = matches!(
        state,
        ServiceState::StartPending | ServiceState::StopPending
    );
    let told = status.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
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
    let logs = settings.parent().unwrap_or(Path::new(".")).join("logs");
    start_log(&logs)?;
    settings_file::load(settings).map_err(|e| e.to_string())?;
    let config = Config::from_env().map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the server: {e}"))?;
    let served = runtime.block_on(listen_and_serve(config, status, stopping));
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    served
}

/// Listens and serves, telling the service manager how far it is.
async fn listen_and_serve(
    config: Config,
    status: ServiceStatusHandle,
    mut stopping: watch::Receiver<bool>,
) -> Result<(), String> {
    let listener = TcpListener::bind(config.addr)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", config.addr))?;
    let running = AtomicBool::new(false);
    let ready = || {
        running.store(true, Ordering::Relaxed);
        report(status, ServiceState::Running, 0, 0);
    };
    let shutdown = async move {
        let _ = stopping.wait_for(|stop| *stop).await;
        report(status, ServiceState::StopPending, 1, 0);
        println!("ShareCraft is stopping");
    };
    let serving = crate::serve_announced(config, listener, ready, shutdown);
    let mut serving = std::pin::pin!(serving);
    let mut progress = tokio::time::interval(PROGRESS_EVERY);
    let mut checkpoint = 1;
    loop {
        tokio::select! {
            served = &mut serving => return served.map_err(|e| e.to_string()),
            _ = progress.tick(), if !running.load(Ordering::Relaxed) => {
                checkpoint += 1;
                report(status, ServiceState::StartPending, checkpoint, 0);
            }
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
        assert_eq!(
            line(&["service"]),
            Err("the service command needs --settings <file>".to_owned())
        );
        assert!(line(&["--settings", "x.env", "service", "extra"]).is_err());
    }
}
