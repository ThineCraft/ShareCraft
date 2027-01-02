#![forbid(unsafe_code)]
//! `sharecraft-server`: reads its settings from the environment (and `.env`, if present) and
//! serves until stopped.
//!
//! `sharecraft-server add-user --email <email> --name <name> [--admin]` creates an account
//! instead, and `sharecraft-server rebuild` rebuilds the revisions recorded in the database
//! from Git; see [`server::cli`].
//!
//! With `--settings <file>`, as the installers start it, the settings are read from that file
//! instead of `.env`; see [`server::settings_file`]. `sharecraft-server setup …` writes that
//! file (by default the system's), readies the database and creates the first administrator;
//! see [`server::setup`].
//!
//! With `SHARECRAFT_TLS=files` it serves HTTPS itself on `SHARECRAFT_ADDR` (`0.0.0.0:443` by
//! default) with the certificate and key in `SHARECRAFT_TLS_CERT` and `SHARECRAFT_TLS_KEY`, and
//! redirects plain HTTP on `SHARECRAFT_REDIRECT_ADDR` (`0.0.0.0:80` by default) to the public
//! address; see [`server::tls`] and [`server::redirect`]. With `SHARECRAFT_TLS=acme` it gets and
//! renews its own certificate from Let's Encrypt (or the authority at `SHARECRAFT_ACME_DIRECTORY`)
//! through the TLS-ALPN-01 challenge on that listener, keeping it in `<data>/tls`; see
//! [`server::acme`].
//!
//! `sharecraft-server --settings <file> service` is what the Windows installer's service runs;
//! see [`server::service_windows`].
//!
//! `sharecraft-server scanner [--port <port>]` runs the stand-in malware scanner, and
//! `sharecraft-server scanner-service --port <port>` is its Windows service; see
//! [`server::standin_scanner`].
//!
//! `sharecraft-server install-windows <action>` is the system work the Windows installer calls;
//! it is left out of the usage line. See [`server::install_windows`].

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use server::{Config, cli, install_windows, serve, settings_file, setup, standin_scanner};
use tokio::net::TcpListener;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The service brings its own runtime, on the thread the service manager gives it, and loads
    // its settings there, once its output goes to the log. The stand-in scanner has no settings
    // and needs no runtime.
    if let Ok((_, rest)) = settings_file::split_settings_arg(args.clone())
        && let Some((command, options)) = rest.split_first()
    {
        match command.as_str() {
            "service" => return run_service(),
            "scanner" => return finished(standin_scanner::run_scanner(options)),
            "scanner-service" => return run_scanner_service(options),
            "install-windows" => return finished(install_windows::run(options)),
            _ => {}
        }
    }
    command_line(args)
}

/// Runs `service`: see [`server::service_windows`].
fn run_service() -> ExitCode {
    #[cfg(windows)]
    let done = server::service_windows::run_service();
    #[cfg(not(windows))]
    let done: Result<(), String> =
        Err("the service command is for Windows; use systemd on Linux".to_owned());
    finished(done)
}

/// Runs `scanner-service`: see [`server::service_windows`].
fn run_scanner_service(options: &[String]) -> ExitCode {
    #[cfg(windows)]
    let done = server::service_windows::run_scanner_service(options);
    #[cfg(not(windows))]
    let done: Result<(), String> = {
        let _ = options;
        Err("the scanner-service command is for Windows; use scanner".to_owned())
    };
    finished(done)
}

/// Says what went wrong, if anything did, and how the program ends.
fn finished(done: Result<(), String>) -> ExitCode {
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("sharecraft-server: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Every command but `service` and the scanner's.
#[tokio::main]
async fn command_line(args: Vec<String>) -> ExitCode {
    // `setup` reads and writes the settings file itself and loads nothing into the environment.
    let (settings, rest) = match settings_file::split_settings_arg(args.clone()) {
        Ok(split) => split,
        Err(message) => {
            eprintln!("sharecraft-server: {message}");
            return ExitCode::FAILURE;
        }
    };
    if let Some((command, options)) = rest.split_first()
        && command == "setup"
    {
        return run_setup(settings, options).await;
    }
    let args = match load_settings(args) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("sharecraft-server: {message}");
            return ExitCode::FAILURE;
        }
    };
    match args.split_first() {
        None => run_server().await,
        Some((command, rest)) if command == "add-user" => match cli::add_user(rest).await {
            Ok(done) => {
                println!("{done}");
                ExitCode::SUCCESS
            }
            Err(message) => {
                eprintln!("sharecraft-server: {message}");
                ExitCode::FAILURE
            }
        },
        Some((command, rest)) if command == "rebuild" => match cli::rebuild(rest).await {
            Ok(report) => {
                println!("Rebuilt revisions from Git: {report}");
                for (doc, error) in &report.failed {
                    eprintln!("sharecraft-server: document {} failed: {error}", doc.0);
                }
                if report.failed.is_empty() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(message) => {
                eprintln!("sharecraft-server: {message}");
                ExitCode::FAILURE
            }
        },
        Some((other, _)) => {
            let shown = cli::shown_argument(other);
            eprintln!("sharecraft-server: unknown command{shown}");
            eprintln!(
                "usage: sharecraft-server [--settings <file>] [add-user … | rebuild | setup … \
                 | service | scanner [--port <port>] | scanner-service --port <port>]"
            );
            ExitCode::FAILURE
        }
    }
}

/// Runs `setup` with `options`, the settings file `--settings` named (else the system's), and
/// standard input for passwords and, at a terminal, missing answers.
async fn run_setup(settings: Option<PathBuf>, options: &[String]) -> ExitCode {
    let mut wanted = match setup::parse_setup(options) {
        Ok(wanted) => wanted,
        Err(message) => {
            eprintln!("sharecraft-server: {message}");
            return ExitCode::FAILURE;
        }
    };
    if settings.is_some() {
        if wanted.settings.is_some() {
            eprintln!("sharecraft-server: --settings is given twice");
            return ExitCode::FAILURE;
        }
        wanted.settings = settings;
    }
    let terminal = std::io::stdin().is_terminal();
    let mut input = std::io::stdin().lock();
    match setup::run_setup(wanted, &mut input, terminal).await {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("sharecraft-server: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Loads the settings file `--settings` names, or else `.env`, and returns the other arguments.
fn load_settings(args: Vec<String>) -> Result<Vec<String>, String> {
    let (path, args) = settings_file::split_settings_arg(args)?;
    match path {
        Some(path) => settings_file::load(&path).map_err(|e| e.to_string())?,
        None => load_env()?,
    }
    Ok(args)
}

/// Loads `.env` from the current directory or a parent, if there is one. Variables already set
/// win.
fn load_env() -> Result<(), String> {
    match dotenvy::dotenv() {
        Ok(_) => Ok(()),
        Err(e) if e.not_found() => Ok(()),
        // Never show the error itself: for a malformed line it prints the line, and so a secret.
        Err(dotenvy::Error::LineParse(_, index)) => {
            Err(format!("cannot read .env: line {index} is malformed"))
        }
        Err(dotenvy::Error::Io(e)) => Err(format!("cannot read .env: {}", e.kind())),
        Err(_) => Err("cannot read .env".to_owned()),
    }
}

async fn run_server() -> ExitCode {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("sharecraft-server: {err}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match TcpListener::bind(config.addr).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("sharecraft-server: cannot listen on {}: {err}", config.addr);
            return ExitCode::FAILURE;
        }
    };
    // `serve` says where it listens once the database is ready and the revisions reconciled.
    match serve(config, listener).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("sharecraft-server: {err}");
            ExitCode::FAILURE
        }
    }
}
