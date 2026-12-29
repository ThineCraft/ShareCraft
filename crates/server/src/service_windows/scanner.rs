//! The stand-in scanner's service (see [`standin_scanner`](crate::standin_scanner)). A failure
//! is written to the event log, under the source [`SERVICE_NAME`].

use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::sync::OnceLock;
use std::sync::mpsc;

use windows_service::service::{ServiceControl, ServiceControlAccept, ServiceState};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

use super::run::{cause, report};
use super::{SERVICE_NAME, win32};
use crate::standin_scanner::{SCANNER_SERVICE_NAME, parse_scanner_args, start_scanner};

/// What the scanner's service accepts while it runs: it stops in a moment, so Shutdown will do.
const ACCEPTS: ServiceControlAccept =
    ServiceControlAccept::STOP.union(ServiceControlAccept::SHUTDOWN);

/// The port, for the thread the service manager runs the service on.
static PORT: OnceLock<u16> = OnceLock::new();

const USAGE: &str = "usage: sharecraft-server scanner-service --port <port>";

/// Runs the scanner as its Windows service until it is stopped: the `scanner-service` command,
/// `args` being what follows it. A failure inside the service is written to the event log and
/// given to the service manager as the service's exit code.
///
/// # Errors
/// If `--port` is missing or wrong, or this process was not started by the service manager.
pub fn run_scanner_service(args: &[String]) -> Result<(), String> {
    let _ = PORT.set(port_of(args)?);
    service_dispatcher::start(SCANNER_SERVICE_NAME, ffi_service_main).map_err(|e| {
        format!(
            "cannot run as a Windows service ({}): the scanner-service command is for Windows to \
             start, as the {SCANNER_SERVICE_NAME} service",
            cause(&e)
        )
    })
}

/// The port of the options `args`, which must name it: the installer registers the service with
/// the port ShareCraft is set to ask.
fn port_of(args: &[String]) -> Result<u16, String> {
    if args.is_empty() {
        return Err(USAGE.to_owned());
    }
    parse_scanner_args(args)
}

// As in `run`: the macro's own unsafe block reads the arguments Windows passes.
define_windows_service!(ffi_service_main, service_main);

/// The service, on the thread the service manager's dispatcher gives it.
fn service_main(_arguments: Vec<OsString>) {
    let Some(&port) = PORT.get() else {
        return;
    };
    let (stop, stopped) = mpsc::channel::<()>();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            // Fails only once the service is stopping already.
            let _ = stop.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = match service_control_handler::register(SCANNER_SERVICE_NAME, handler) {
        Ok(status) => status,
        Err(e) => {
            let message = format!(
                "ShareCraft's scanner cannot register with the service manager: {}",
                cause(&e)
            );
            win32::report_error(SERVICE_NAME, &message);
            return;
        }
    };
    report(status, ServiceState::StartPending, 1, 0, ACCEPTS);
    let exit = match start_scanner(port) {
        Ok(mut scanner) => {
            report(status, ServiceState::Running, 0, 0, ACCEPTS);
            // Ends on Stop or Shutdown, or if the handler, which holds the sender, is gone.
            let _ = stopped.recv();
            report(status, ServiceState::StopPending, 1, 0, ACCEPTS);
            scanner.stop();
            0
        }
        Err(e) => {
            let message = format!(
                "ShareCraft's scanner stopped: cannot listen on {}:{port}: {e}",
                Ipv4Addr::LOCALHOST
            );
            win32::report_error(SERVICE_NAME, &message);
            // Not zero, so that the restart-on-failure the installer sets applies.
            1
        }
    };
    report(status, ServiceState::Stopped, 0, exit, ACCEPTS);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_needs_the_port() {
        let port = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|&a| a.to_owned()).collect();
            port_of(&args)
        };
        assert_eq!(port(&["--port", "1345"]), Ok(1345));
        assert_eq!(port(&[]), Err(USAGE.to_owned()));
        assert!(port(&["--port"]).is_err());
    }
}
