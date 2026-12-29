//! `serve_until`, which the Windows service stops the server with, and the `service` command's
//! answer where there is no service to run. No service is installed or started here.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::net::SocketAddr;
use std::process::Command;
use std::time::Duration;

use common::config_at;
use records::test_support::TestDb;
use server::config::TlsSetting;
use server::deployment::Deployment;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// How long stopping may take.
const STOPS_WITHIN: Duration = Duration::from_secs(5);

/// Whether `addr` can be listened on again, waiting up to [`STOPS_WITHIN`].
async fn port_is_free(addr: SocketAddr) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < STOPS_WITHIN {
        if std::net::TcpListener::bind(addr).is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// `GET url`, retried while the server is still starting: the status.
async fn get_when_up(client: &reqwest::Client, url: &str) -> reqwest::StatusCode {
    let start = std::time::Instant::now();
    loop {
        match client.get(url).timeout(Duration::from_secs(5)).send().await {
            Ok(response) => {
                let status = response.status();
                // Read the body, so that the connection is kept for the next request.
                response.bytes().await.unwrap();
                return status;
            }
            Err(e) => assert!(start.elapsed() < Duration::from_secs(60), "{e}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn serve_until_stops_on_signal() {
    let data_dir = tempfile::tempdir().unwrap();
    let db = TestDb::create().await;
    let config = config_at(data_dir.path(), &db);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let serving = tokio::spawn(server::serve_until(config, listener, async {
        let _ = stopped.await;
    }));
    // The client keeps its connection open, as a browser does: it must not hold the stop.
    let client = reqwest::Client::new();
    let status = get_when_up(&client, &format!("http://{addr}/healthz")).await;
    assert_eq!(status, reqwest::StatusCode::OK);

    stop.send(()).unwrap();
    tokio::time::timeout(STOPS_WITHIN, serving)
        .await
        .expect("still serving after the signal")
        .unwrap()
        .unwrap();
    assert!(port_is_free(addr).await, "the port is still in use");
}

// With ShareCraft's own HTTPS the signal stops the TLS listener and the plain-HTTP redirect.
#[tokio::test]
async fn serve_until_stops_https_and_the_redirect() {
    let data_dir = tempfile::tempdir().unwrap();
    let db = TestDb::create().await;
    let signed = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = data_dir.path().join("sharecraft.crt");
    let key = data_dir.path().join("sharecraft.key");
    std::fs::write(&cert, signed.cert.pem()).unwrap();
    std::fs::write(&key, signed.signing_key.serialize_pem()).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let redirect = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let public = format!("https://localhost:{}", addr.port());
    let mut config = config_at(data_dir.path(), &db);
    config.deployment = Deployment::from_values(Some(&public), None, None, true).unwrap();
    config.tls = TlsSetting::Files { cert, key };
    config.redirect_addr = Some(redirect);

    let (stop, stopped) = oneshot::channel::<()>();
    let serving = tokio::spawn(server::serve_until(config, listener, async {
        let _ = stopped.await;
    }));
    let client = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(signed.cert.pem().as_bytes()).unwrap())
        .resolve("localhost", addr)
        .build()
        .unwrap();
    let status = get_when_up(&client, &format!("{public}/healthz")).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let plain = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let status = get_when_up(&plain, &format!("http://{redirect}/healthz")).await;
    assert_eq!(status, reqwest::StatusCode::PERMANENT_REDIRECT);

    stop.send(()).unwrap();
    tokio::time::timeout(STOPS_WITHIN, serving)
        .await
        .expect("still serving after the signal")
        .unwrap()
        .unwrap();
    assert!(port_is_free(addr).await, "the HTTPS port is still in use");
    assert!(
        port_is_free(redirect).await,
        "the redirect port is still in use"
    );
}

/// `sharecraft-server` run with `args`: whether it succeeded, and what it wrote to standard
/// error.
fn run(args: &[&str]) -> (bool, String) {
    let done = Command::new(env!("CARGO_BIN_EXE_sharecraft-server"))
        .args(args)
        .output()
        .unwrap();
    (
        done.status.success(),
        String::from_utf8_lossy(&done.stderr).into_owned(),
    )
}

#[cfg(not(windows))]
#[test]
fn the_service_command_is_refused_off_windows() {
    for args in [
        &["service"][..],
        &["--settings", "/nowhere/sharecraft.env", "service"],
    ] {
        let (ok, error) = run(args);
        assert!(!ok);
        assert!(
            error.contains("the service command is for Windows; use systemd on Linux"),
            "{error}"
        );
    }
}

// With `--settings` the command would register with Windows' service manager: not done here.
#[cfg(windows)]
#[test]
fn the_service_command_needs_a_settings_file() {
    let (ok, error) = run(&["service"]);
    assert!(!ok);
    assert!(
        error.contains("the service command needs --settings <file>"),
        "{error}"
    );
}
