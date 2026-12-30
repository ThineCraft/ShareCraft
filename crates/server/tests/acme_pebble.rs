//! Let's Encrypt for ShareCraft's own HTTPS (`SHARECRAFT_TLS=acme`), against Pebble, Let's
//! Encrypt's test authority. No request ever goes to Let's Encrypt itself.
//!
//! The tests that need Pebble are skipped with a printed note unless `PEBBLE_DIRECTORY` (its
//! directory, `https://localhost:14000/dir` in CI) and `PEBBLE_CA` (the PEM file of the authority
//! of Pebble's own HTTPS) are set. Pebble checks the TLS-ALPN-01 challenge by connecting to
//! `sharecraft.test` (which CI maps to 127.0.0.1) at its `tlsPort`, `PEBBLE_TLS_PORT` (5001 when
//! unset); the test listener takes that port, one test at a time. The issuing root comes from
//! Pebble's management port (`PEBBLE_MANAGEMENT`, `https://localhost:15000` when unset).
//!
//! The failure test needs no Pebble and always runs: its directory is a closed loopback port.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::serve::Listener as _;
use server::acme::{self, HttpsStatus, Log, LogLevel};
use server::config::AcmeSettings;
use server::tls::{self, Resolver, TlsListener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::rustls::{self, pki_types::CertificateDer, pki_types::ServerName};

/// The public host the certificates are for.
const HOST: &str = "sharecraft.test";

/// Where Pebble is.
struct Pebble {
    directory: String,
    ca: PathBuf,
    tls_port: u16,
    management: String,
}

/// Pebble's settings, or `None` with a printed note when they are not set.
fn pebble(test: &str) -> Option<Pebble> {
    let directory = std::env::var("PEBBLE_DIRECTORY")
        .ok()
        .filter(|v| !v.is_empty());
    let ca = std::env::var("PEBBLE_CA").ok().filter(|v| !v.is_empty());
    let (Some(directory), Some(ca)) = (directory, ca) else {
        eprintln!(
            "{test}: skipped, PEBBLE_DIRECTORY and PEBBLE_CA are not set (Pebble runs in CI)"
        );
        return None;
    };
    let tls_port = std::env::var("PEBBLE_TLS_PORT")
        .ok()
        .map_or(5001, |port| port.parse().unwrap());
    let management = std::env::var("PEBBLE_MANAGEMENT")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://localhost:15000".to_owned());
    Some(Pebble {
        directory,
        ca: PathBuf::from(ca),
        tls_port,
        management,
    })
}

/// The log lines written.
type Lines = Arc<Mutex<Vec<(LogLevel, String)>>>;

/// The log lines written, for checking.
fn collecting_log() -> (Log, Lines) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    let log: Log = Arc::new(move |level, line| {
        eprintln!("{level:?}: {line}");
        sink.lock().unwrap().push((level, line.to_owned()));
    });
    (log, lines)
}

/// An HTTPS listener serving `resolver` on `tcp`, whose finished connections are taken and
/// dropped. Stops when the handle is aborted.
fn serve(tcp: TcpListener, resolver: &Arc<Resolver>) -> JoinHandle<()> {
    let config = tls::server_config(Arc::clone(resolver)).unwrap();
    let mut listener = TlsListener::new(tcp, config, server::limits::Limits::SERVING);
    tokio::spawn(async move {
        loop {
            let _ = listener.accept().await;
        }
    })
}

/// `127.0.0.1:port`, waiting while another test process holds it (each holds it while Pebble
/// checks its challenge).
async fn bind_validation_port(port: u16) -> TcpListener {
    let start = Instant::now();
    loop {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => return listener,
            Err(e) if start.elapsed() < Duration::from_secs(300) => {
                let _ = e;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => panic!("cannot listen on port {port}: {e}"),
        }
    }
}

/// A TLS connection to `addr` for `HOST`, trusting only `root`, offering HTTP/1.1.
async fn connect(
    addr: SocketAddr,
    root: Option<&CertificateDer<'static>>,
) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let mut roots = rustls::RootCertStore::empty();
    if let Some(root) = root {
        roots.add(root.clone()).unwrap();
    }
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tcp = TcpStream::connect(addr).await?;
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from(HOST).unwrap(), tcp)
        .await
}

/// The root Pebble issues under, from its management port.
async fn issuing_root(pebble: &Pebble) -> CertificateDer<'static> {
    use rustls::pki_types::pem::PemObject as _;
    let ca = reqwest::Certificate::from_pem(&std::fs::read(&pebble.ca).unwrap()).unwrap();
    let client = reqwest::Client::builder()
        .tls_certs_merge([ca])
        .build()
        .unwrap();
    let pem = client
        .get(format!("{}/roots/0", pebble.management))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    CertificateDer::from_pem_slice(&pem).unwrap()
}

/// A running ACME client and its listener.
struct Running {
    resolver: Arc<Resolver>,
    status: Arc<RwLock<HttpsStatus>>,
    lines: Lines,
    addr: SocketAddr,
    acme: JoinHandle<()>,
    listener: JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.acme.abort();
        self.listener.abort();
    }
}

/// Starts the ACME client for `HOST` with `directory`, keeping its files in `data`, behind a
/// listener on `tcp`.
fn start(tcp: TcpListener, data: &Path, directory: &str, extra_roots: Option<PathBuf>) -> Running {
    let addr = tcp.local_addr().unwrap();
    let resolver = Arc::new(Resolver::new());
    let status = Arc::new(RwLock::new(HttpsStatus::new("acme")));
    let (log, lines) = collecting_log();
    let listener = serve(tcp, &resolver);
    let acme = acme::spawn_acme_with_log(
        AcmeSettings {
            email: Some("admin@sharecraft.test".to_owned()),
            directory: directory.to_owned(),
        },
        HOST.to_owned(),
        data.to_owned(),
        Arc::clone(&resolver),
        Arc::clone(&status),
        extra_roots,
        log,
    );
    Running {
        resolver,
        status,
        lines,
        addr,
        acme,
        listener,
    }
}

/// Gets a first certificate from Pebble into `data`, within 60 seconds.
async fn first_certificate(pebble: &Pebble, data: &Path) -> Running {
    let tcp = bind_validation_port(pebble.tls_port).await;
    let running = start(tcp, data, &pebble.directory, Some(pebble.ca.clone()));
    let start = Instant::now();
    while running.resolver.cert.get().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no certificate within 60 s: {:?}; log {:?}",
            running.status.read().unwrap().last_error,
            running.lines.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    running
}

#[tokio::test]
async fn first_certificate_from_pebble() {
    let Some(pebble) = pebble("first_certificate_from_pebble") else {
        return;
    };
    let data = tempfile::tempdir().unwrap();
    let running = first_certificate(&pebble, data.path()).await;

    // A client trusting Pebble's issuing root gets a certificate for the public host.
    let root = issuing_root(&pebble).await;
    let tls = connect(running.addr, Some(&root)).await.unwrap();
    let presented = tls.get_ref().1.peer_certificates().unwrap();
    let (_, leaf) = x509_parser::parse_x509_certificate(presented[0].as_ref()).unwrap();
    let san = leaf.subject_alternative_name().unwrap().unwrap();
    assert!(san.value.general_names.iter().any(
        |name| matches!(name, x509_parser::extensions::GeneralName::DNSName(n) if *n == HOST)
    ));

    let status = running.status.read().unwrap().clone();
    assert_eq!(status.last_error, None);
    assert!(status.last_attempt.is_some());
    assert_eq!(status.expires, running.resolver.cert.expiry());
    let lines = running.lines.lock().unwrap().clone();
    assert!(
        lines.iter().any(|(level, line)| *level == LogLevel::Info
            && line.starts_with(&format!("HTTPS: certificate for {HOST} valid until "))),
        "{lines:?}"
    );

    // The files are in <data>/tls.
    let dir = acme::tls_dir(data.path());
    for name in ["account.json", "cert.pem", "key.pem"] {
        assert!(dir.join(name).is_file(), "{name}");
    }
    // No temporary file is left.
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
}

#[tokio::test]
async fn restart_uses_the_cache() {
    let Some(pebble) = pebble("restart_uses_the_cache") else {
        return;
    };
    let data = tempfile::tempdir().unwrap();
    let first = first_certificate(&pebble, data.path()).await;
    let served = first.resolver.cert.get().unwrap();
    drop(first);

    // A second start with the same data folder serves at once, from the cache.
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let again = start(tcp, data.path(), &pebble.directory, Some(pebble.ca.clone()));
    assert_eq!(
        again.resolver.cert.get().unwrap().cert,
        served.cert,
        "the cached certificate is served at once"
    );
    let root = issuing_root(&pebble).await;
    connect(again.addr, Some(&root)).await.unwrap();
    // ... and makes no new order.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(again.lines.lock().unwrap().is_empty());
    assert_eq!(again.status.read().unwrap().last_attempt, None);
}

#[cfg(unix)]
#[tokio::test]
async fn tls_dir_is_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(pebble) = pebble("tls_dir_is_private") else {
        return;
    };
    let data = tempfile::tempdir().unwrap();
    let _running = first_certificate(&pebble, data.path()).await;
    let dir = acme::tls_dir(data.path());
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    for name in ["account.json", "cert.pem", "key.pem"] {
        assert_eq!(mode(&dir.join(name)), 0o600, "{name}");
    }
}

// The authority cannot be reached: the error is shown, the attempt logged once with its retry,
// and the HTTPS port refuses ordinary handshakes; plain HTTP gets no answer either.
#[tokio::test]
async fn failure_is_shown_and_retried() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let directory = format!("https://{closed}/dir");
    let data = tempfile::tempdir().unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let running = start(tcp, data.path(), &directory, None);
    let start = Instant::now();
    while running.status.read().unwrap().last_error.is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no failure shown"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let status = running.status.read().unwrap().clone();
    assert!(status.last_attempt.is_some());
    assert_eq!(status.expires, None);
    let lines = running.lines.lock().unwrap().clone();
    assert_eq!(
        lines[0],
        (
            LogLevel::Info,
            // The authority is named by its host, as the settings read it.
            format!("HTTPS: asking {} for a certificate for {HOST}", closed.ip())
        )
    );
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[1].0, LogLevel::Problem);
    assert!(
        lines[1]
            .1
            .starts_with("HTTPS: certificate request failed: ")
            && lines[1].1.ends_with("; trying again in 5 minutes"),
        "{lines:?}"
    );
    assert!(lines[1].1.contains(status.last_error.as_deref().unwrap()));

    // No certificate: ordinary handshakes are refused ...
    assert!(connect(running.addr, None).await.is_err());
    assert!(running.resolver.cert.get().is_none());
    // ... and there is no plain-HTTP fallback.
    let mut plain = TcpStream::connect(running.addr).await.unwrap();
    plain
        .write_all(b"GET / HTTP/1.1\r\nHost: sharecraft.test\r\n\r\n")
        .await
        .unwrap();
    let mut seen = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(15), plain.read_to_end(&mut seen)).await;
    assert!(!seen.starts_with(b"HTTP/"));
}

/// A data folder only its owner (and, on Windows, the system and administrators) can open, with
/// what it holds inheriting the same.
fn private_data() -> tempfile::TempDir {
    let data = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(windows)]
    {
        let whoami = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let line = String::from_utf8_lossy(&whoami.stdout);
        let sid = line
            .trim()
            .rsplit(',')
            .next()
            .unwrap()
            .trim_matches('"')
            .to_owned();
        icacls(
            data.path(),
            &[
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
                &format!("*{sid}:(OI)(CI)F"),
            ],
        );
    }
    data
}

#[cfg(windows)]
fn icacls(path: &Path, args: &[&str]) {
    let done = std::process::Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(done.status.success(), "icacls failed: {done:?}");
}

// <data>/tls is made private and accepted; a file in it others can read is refused by name.
#[test]
fn tls_dir_others_can_read_is_refused() {
    let data = private_data();
    acme::check_tls_dir(data.path()).unwrap();
    let dir = acme::tls_dir(data.path());
    assert!(dir.is_dir());
    let key = dir.join("key.pem");
    std::fs::write(&key, "secret-line").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    acme::check_tls_dir(data.path()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    #[cfg(windows)]
    icacls(&key, &["/grant", "*S-1-5-32-545:R"]);
    let message = acme::check_tls_dir(data.path()).unwrap_err();
    assert!(message.contains(&key.display().to_string()), "{message}");
    assert!(!message.contains("secret-line"), "{message}");
}
