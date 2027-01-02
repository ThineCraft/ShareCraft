//! The stand-in ICAP scanner, run by `sharecraft-server scanner` and, as the Windows service
//! [`SCANNER_SERVICE_NAME`], by `sharecraft-server scanner-service` (see
//! [`service_windows`](crate::service_windows)). It is the server of `cargo xtask fake-icap`: it
//! finds only the EICAR test string, so it stands in for a real scanner and protects nothing.
//! It listens on 127.0.0.1 only.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::ops::RangeInclusive;
use std::time::Duration;

// The server's tests include the same file, and use more of it than the program does.
#[path = "../../../xtask/src/fake_icap.rs"]
#[allow(dead_code)]
mod icap;

pub use icap::FakeIcap;

/// The name of the scanner's Windows service.
pub const SCANNER_SERVICE_NAME: &str = "ShareCraftScanner";

/// The ports the scanner is given one of.
pub const SCANNER_PORTS: RangeInclusive<u16> = 1344..=1354;

/// The port `scanner` listens on without `--port`: ICAP's own.
const DEFAULT_PORT: u16 = 1344;

/// How long a port is waited on to answer before it is taken to have no listener.
const PROBE_TIMEOUT: Duration = Duration::from_millis(200);

/// The address of the scanner listening on `port`: `icap://127.0.0.1:<port>/scan`.
#[must_use]
pub fn scanner_url(port: u16) -> String {
    format!("icap://{}:{port}/{}", Ipv4Addr::LOCALHOST, icap::SERVICE)
}

/// Starts the scanner on `port` of 127.0.0.1 (0 for any free port), as `cargo xtask fake-icap`
/// does with no options. It stops when the answer is dropped.
///
/// # Errors
/// The port cannot be listened on.
pub fn start_scanner(port: u16) -> io::Result<FakeIcap> {
    let behaviour = icap::Behaviour {
        preview: Some(icap::DEFAULT_PREVIEW),
        ..icap::Behaviour::default()
    };
    FakeIcap::start(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), behaviour)
}

/// The first of [`SCANNER_PORTS`] that is free now.
#[must_use]
pub fn first_free_scanner_port() -> Option<u16> {
    SCANNER_PORTS.into_iter().find(|&port| is_free(port))
}

/// Whether nothing answers on `port` at 127.0.0.1 and it can be bound there. The connection
/// finds a listener on every address (0.0.0.0) too, which Windows lets 127.0.0.1 be bound
/// beside. Nothing is listened on at any other address: that would raise a firewall prompt.
fn is_free(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, PROBE_TIMEOUT).is_err()
        && TcpListener::bind(address).is_ok()
}

/// The port the options of `scanner` name: `[--port <port>]`, else 1344.
///
/// # Errors
/// An argument it does not know, or `--port` without a port number from 1 to 65535.
pub fn parse_scanner_args(args: &[String]) -> Result<u16, String> {
    let mut port = DEFAULT_PORT;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg != "--port" {
            let shown = crate::cli::shown_argument(arg);
            return Err(format!(
                "unknown argument{shown}; usage: sharecraft-server scanner [--port <port>]"
            ));
        }
        port = args
            .next()
            .and_then(|p| p.parse().ok())
            .filter(|&p| p != 0)
            .ok_or("--port needs a port number from 1 to 65535")?;
    }
    Ok(port)
}

/// Runs `scanner` with the options `args`: until the process ends, as with Ctrl+C.
///
/// # Errors
/// As [`parse_scanner_args`], or the port cannot be listened on.
pub fn run_scanner(args: &[String]) -> Result<(), String> {
    let port = parse_scanner_args(args)?;
    let scanner = start_scanner(port)
        .map_err(|e| format!("cannot listen on {}:{port}: {e}", Ipv4Addr::LOCALHOST))?;
    println!("stand-in ICAP scanner listening on {}", scanner.url());
    println!("only the EICAR test string is found: this does not protect against malware");
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::time::Duration;

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|&a| a.to_owned()).collect()
    }

    #[test]
    fn the_url_is_the_service_on_loopback() {
        assert_eq!(scanner_url(1344), "icap://127.0.0.1:1344/scan");
    }

    #[test]
    fn the_scanner_answers_options_on_loopback_only() {
        let scanner = start_scanner(0).unwrap();
        let addr = scanner.addr();
        assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let request = format!(
            "OPTIONS {} ICAP/1.0\r\nHost: {addr}\r\n\r\n",
            scanner_url(addr.port())
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut head).unwrap() > 0, "{head}");
        }
        assert!(head.starts_with("ICAP/1.0 200"), "{head}");
        // As `cargo xtask fake-icap` with no options.
        assert!(head.contains("\r\nPreview: 1024\r\n"), "{head}");
    }

    #[test]
    fn the_first_free_port_passes_over_one_in_use() {
        let first = first_free_scanner_port().unwrap();
        assert!(SCANNER_PORTS.contains(&first));
        let _held = start_scanner(first).unwrap();
        assert_ne!(first_free_scanner_port(), Some(first));
    }

    // Listening on every address raises a firewall prompt on a desktop: only CI does.
    #[test]
    fn a_port_held_on_every_address_is_not_free() {
        if std::env::var_os("CI").is_none() {
            eprintln!("skipped: listens on 0.0.0.0, so runs only when CI is set");
            return;
        }
        // A port of its own, not one the test above may be holding.
        let held = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        // Windows lets 127.0.0.1 be bound all the same.
        assert!(!is_free(held.local_addr().unwrap().port()));
    }

    #[test]
    fn the_port_is_read_from_the_command_line() {
        assert_eq!(parse_scanner_args(&args(&[])), Ok(1344));
        assert_eq!(parse_scanner_args(&args(&["--port", "1350"])), Ok(1350));
        for bad in [
            &["--port", "x"][..],
            &["--port"],
            &["--port", "70000"],
            &["--port", "0"],
        ] {
            let error = parse_scanner_args(&args(bad)).unwrap_err();
            assert_eq!(error, "--port needs a port number from 1 to 65535");
        }
        let error = parse_scanner_args(&args(&["--slow"])).unwrap_err();
        assert!(error.contains("unknown argument"), "{error}");
    }
}
