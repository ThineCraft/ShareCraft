//! ShareCraft's own HTTPS with the company's own certificate files (`SHARECRAFT_TLS=files`), and
//! the plain-HTTP listener that only redirects to the public address.
//!
//! Each server listens on `127.0.0.1:0` with a test database and a certificate for `localhost`
//! made here by `rcgen`, signed by a test authority the clients trust. Session cookies are kept
//! in variables and never printed.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use collab_core::ids::DocId;
use common::{TestServer, TestUser, spawn_server_on};
use reqwest::StatusCode;
use reqwest::header::{COOKIE, LOCATION, ORIGIN, SET_COOKIE, STRICT_TRANSPORT_SECURITY};
use server::config::TlsSetting;
use server::deployment::{Deployment, PublicUrl};
use server::tls::HANDSHAKE_TIMEOUT;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::{self, pki_types::CertificateDer, pki_types::ServerName};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use uuid::Uuid;

/// A test certificate authority and a certificate for `localhost` it signed, in PEM files.
struct Pki {
    /// The authority's certificate, which the test clients trust.
    ca_pem: String,
    ca_der: CertificateDer<'static>,
    cert: PathBuf,
    key: PathBuf,
    _dir: TempDir,
}

fn make_pki() -> Pki {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    };
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "ShareCraft test authority");
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "localhost");
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("sharecraft.crt");
    let key = dir.path().join("sharecraft.key");
    std::fs::write(&cert, leaf.pem()).unwrap();
    std::fs::write(&key, leaf_key.serialize_pem()).unwrap();
    Pki {
        ca_pem: ca_cert.pem(),
        ca_der: ca_cert.der().clone(),
        cert,
        key,
        _dir: dir,
    }
}

/// `https://localhost:<port>`, the public address of a test server on `addr`.
fn public_of(addr: SocketAddr) -> String {
    format!("https://localhost:{}", addr.port())
}

/// A server serving HTTPS itself on `127.0.0.1:0` with `pki`'s certificate, its public address
/// `https://localhost:<port>`, with no redirect listener unless `edit` sets one.
async fn tls_server(pki: &Pki, edit: impl FnOnce(&mut server::Config, SocketAddr)) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (cert, key) = (pki.cert.clone(), pki.key.clone());
    spawn_server_on(listener, move |config| {
        config.deployment =
            Deployment::from_values(Some(&public_of(addr)), None, None, true).unwrap();
        config.tls = TlsSetting::Files { cert, key };
        config.redirect_addr = None;
        edit(config, addr);
    })
    .await
}

/// An HTTPS client trusting only `pki`'s authority, reaching `localhost` at `addr`, sending the
/// public origin, following no redirect.
fn https_client(pki: &Pki, addr: SocketAddr) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(ORIGIN, HeaderValue::from_str(&public_of(addr)).unwrap());
    reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(pki.ca_pem.as_bytes()).unwrap())
        .resolve("localhost", addr)
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

/// `GET /healthz` over HTTPS: the status, within `within`.
async fn healthz(pki: &Pki, addr: SocketAddr, within: Duration) -> StatusCode {
    let url = format!("{}/healthz", public_of(addr));
    tokio::time::timeout(within, https_client(pki, addr).get(url).send())
        .await
        .expect("no answer in time")
        .unwrap()
        .status()
}

/// A TLS connection to `addr` as a client trusting `pki`'s authority, offering ALPN `alpn`.
async fn tls_connect(
    pki: &Pki,
    addr: SocketAddr,
    alpn: &[&[u8]],
) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(pki.ca_der.clone()).unwrap();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let tcp = TcpStream::connect(addr).await?;
    connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
}

/// Reads `stream` until it closes or `within` passes; returns what was read and whether it
/// closed (end of stream or a reset) in time.
async fn read_until_closed(stream: &mut TcpStream, within: Duration) -> (Vec<u8>, bool) {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + within;
    let mut buf = [0u8; 1024];
    loop {
        match tokio::time::timeout_at(deadline, stream.read(&mut buf)).await {
            Err(_) => return (seen, false),
            Ok(Ok(0)) | Ok(Err(_)) => return (seen, true),
            Ok(Ok(n)) => seen.extend_from_slice(&buf[..n]),
        }
    }
}

#[tokio::test]
async fn serves_https_with_own_files() {
    let pki = make_pki();
    let server = tls_server(&pki, |_, _| {}).await;
    let response = https_client(&pki, server.addr)
        .get(format!("{}/healthz", public_of(server.addr)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let hsts = response.headers().get(STRICT_TRANSPORT_SECURITY).unwrap();
    assert!(hsts.to_str().unwrap().starts_with("max-age="));
    assert_eq!(response.text().await.unwrap(), "ok");
}

// Own HTTPS never offers HTTP/2: the origin check reads the host from `Host`, which HTTP/2 does
// not send. A browser offering both gets HTTP/1.1.
#[tokio::test]
async fn alpn_is_http_1_1_only() {
    let pki = make_pki();
    let server = tls_server(&pki, |_, _| {}).await;
    let stream = tls_connect(&pki, server.addr, &[b"h2", b"http/1.1"])
        .await
        .unwrap();
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
}

#[tokio::test]
async fn plain_http_on_tls_port_fails() {
    let pki = make_pki();
    let server = tls_server(&pki, |_, _| {}).await;
    let mut tcp = TcpStream::connect(server.addr).await.unwrap();
    tcp.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let (seen, closed) = read_until_closed(&mut tcp, Duration::from_secs(5)).await;
    assert!(closed, "the plain connection was left open");
    assert!(
        !seen.starts_with(b"HTTP/"),
        "a plain HTTP request was answered in clear"
    );
}

#[tokio::test]
async fn stalled_handshake_does_not_block() {
    let pki = make_pki();
    let server = tls_server(&pki, |_, _| {}).await;
    let opened = Instant::now();
    let mut stalled = TcpStream::connect(server.addr).await.unwrap();
    // A second person is answered at once while the first connection says nothing.
    assert_eq!(
        healthz(&pki, server.addr, Duration::from_secs(2)).await,
        StatusCode::OK
    );
    let (seen, closed) = read_until_closed(&mut stalled, HANDSHAKE_TIMEOUT * 2).await;
    assert!(closed, "the stalled connection was never closed");
    assert!(seen.is_empty() || !seen.starts_with(b"HTTP/"));
    let waited = opened.elapsed();
    assert!(
        waited >= HANDSHAKE_TIMEOUT - Duration::from_millis(500),
        "closed after {waited:?}, before the handshake limit"
    );
}

#[tokio::test]
async fn garbage_handshake_does_not_block() {
    let pki = make_pki();
    let server = tls_server(&pki, |_, _| {}).await;
    let mut garbage = Vec::with_capacity(1024);
    while garbage.len() < 1024 {
        garbage.extend_from_slice(Uuid::new_v4().as_bytes());
    }
    let mut hostile = TcpStream::connect(server.addr).await.unwrap();
    // A failed handshake may reset the connection before every byte is written.
    let _ = hostile.write_all(&garbage).await;
    let (seen, _) = read_until_closed(&mut hostile, Duration::from_secs(2)).await;
    assert!(!seen.starts_with(b"HTTP/"));
    assert_eq!(
        healthz(&pki, server.addr, Duration::from_secs(2)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn websocket_upgrade_over_tls() {
    let pki = make_pki();
    let server = tls_server(&pki, |_, _| {}).await;
    let client = https_client(&pki, server.addr);
    let (response, id, email) = server
        .sign_in_through(
            "Wanda",
            false,
            &client,
            &format!("{}/api/session", public_of(server.addr)),
        )
        .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let cookie = response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .find(|pair| pair.starts_with("__Host-sharecraft_session="))
        .expect("no session cookie")
        .to_owned();
    let user = TestUser {
        id,
        email,
        cookie: cookie.clone(),
    };
    let doc = DocId(Uuid::new_v4());
    server.give_access(doc, &user).await;

    let tls = tls_connect(&pki, server.addr, &[b"http/1.1"])
        .await
        .unwrap();
    let url = format!("wss://localhost:{}/ws/docs/{}", server.addr.port(), doc.0);
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert(
        ORIGIN,
        HeaderValue::from_str(&public_of(server.addr)).unwrap(),
    );
    request
        .headers_mut()
        .insert(COOKIE, HeaderValue::from_str(&cookie).unwrap());
    let (_socket, response) = tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::client_async(request, tls),
    )
    .await
    .expect("the upgrade timed out")
    .unwrap();
    assert_eq!(response.status().as_u16(), 101);
}

/// Answers `GET` and `HEAD` with a redirect to the public address, everything else with 400.
#[tokio::test]
async fn redirect_get_and_head() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let public = PublicUrl::parse("https://share.example.com").unwrap();
    let serving = tokio::spawn(server::redirect::serve_redirect(listener, public));
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let url = format!("http://{addr}/s/abc?x=1");
    for method in [reqwest::Method::GET, reqwest::Method::HEAD] {
        let response = client.request(method.clone(), &url).send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::PERMANENT_REDIRECT,
            "{method}"
        );
        assert_eq!(
            response.headers().get(LOCATION).unwrap(),
            "https://share.example.com/s/abc?x=1"
        );
        assert!(response.text().await.unwrap().is_empty());
    }
    let response = client.post(&url).body("x").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.text().await.unwrap();
    assert!(!body.contains('<'), "page content over plain HTTP: {body}");
    for path in ["/healthz", "/api/session", "/index.html"] {
        let response = client
            .get(format!("http://{addr}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
        assert!(response.text().await.unwrap().is_empty());
    }
    serving.abort();
}

/// With a redirect address set, `serve` starts the redirect beside the HTTPS listener.
#[tokio::test]
async fn serve_starts_the_redirect() {
    let pki = make_pki();
    // A port that was free a moment ago.
    let redirect = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let server = tls_server(&pki, move |config, _| {
        config.redirect_addr = Some(redirect);
    })
    .await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let response = loop {
        match client
            .get(format!("http://{redirect}/l/x?y=2"))
            .send()
            .await
        {
            Ok(response) => break response,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("the redirect never answered: {e}"),
        }
    };
    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        response.headers().get(LOCATION).unwrap().to_str().unwrap(),
        format!("{}/l/x?y=2", public_of(server.addr))
    );
}

/// A redirect address on the HTTPS listener's own port cannot be bound: the server says so and
/// carries on serving HTTPS.
#[tokio::test]
async fn redirect_on_the_https_port_is_skipped() {
    let pki = make_pki();
    let server = tls_server(&pki, |config, addr| {
        config.redirect_addr = Some(addr);
    })
    .await;
    assert_eq!(
        healthz(&pki, server.addr, Duration::from_secs(5)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn bad_files_named_at_start() {
    let pki = make_pki();
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing-key.pem");
    let garbled = dir.path().join("garbled-key.pem");
    std::fs::write(&garbled, "not a key: hunter2-secret-line\n").unwrap();
    let cases = [
        (pki.cert.clone(), missing.clone(), missing),
        (pki.cert.clone(), garbled.clone(), garbled),
        (pki.key.clone(), pki.key.clone(), pki.key.clone()),
    ];
    for (cert, key, named) in cases {
        let mut config =
            server::Config::from_values(None, None, None, Some("postgres://local"), None, None)
                .unwrap();
        config.deployment =
            Deployment::from_values(Some("https://share.example.com"), None, None, true).unwrap();
        config.tls = TlsSetting::Files { cert, key };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err = tokio::time::timeout(Duration::from_secs(5), server::serve(config, listener))
            .await
            .expect("serve did not stop")
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains(&named.display().to_string()),
            "{message:?} does not name {}",
            named.display()
        );
        assert!(!message.contains("hunter2"), "{message:?} shows the file");
        assert!(!message.contains("BEGIN"), "{message:?} shows the file");
        assert!(!message.contains("database"), "{message:?}");
    }
}
