//! Serving the router over HTTP/1.1 with a time limit on every request head, for the listeners
//! that face the internet with nothing in front: ShareCraft's own HTTPS and the plain-HTTP
//! redirect.
//!
//! `axum::serve` gives hyper no timer, so hyper's header-read limit never fires there: a client
//! that sends half a request line, or keeps an idle keep-alive connection open, would hold its
//! socket and task for ever. Here each connection is served by hyper's HTTP/1 server with a
//! Tokio timer and [`HEADER_READ_TIMEOUT`], which bounds both the first request head and the wait
//! for each next request on a kept-alive connection. Upgrades (WebSockets) still work, and the
//! router gets `ConnectInfo<SocketAddr>` as under `axum::serve`.

use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use axum::serve::Listener;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::sync::watch;
use tower_service::Service as _;

use crate::SHUTDOWN_GRACE;

/// How long a client has to send a whole request head, and how long a kept-alive connection may
/// wait for its next request.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Serves `app` on `listener` with [`HEADER_READ_TIMEOUT`] until the future is dropped.
///
/// # Errors
/// None at present: accepting retries by itself.
pub async fn serve_bounded<L>(listener: L, app: Router) -> std::io::Result<()>
where
    L: Listener<Addr = SocketAddr>,
{
    serve_bounded_until(listener, app, std::future::pending()).await
}

/// [`serve_bounded`] until `shutdown` resolves, as `axum::serve`'s graceful shutdown does: the
/// listener is closed, idle connections are closed, and requests in progress are waited for, but
/// no longer than [`SHUTDOWN_GRACE`]. Upgraded connections (WebSockets) are not waited for.
///
/// # Errors
/// As [`serve_bounded`].
pub async fn serve_bounded_until<L>(
    listener: L,
    app: Router,
    shutdown: impl Future<Output = ()>,
) -> std::io::Result<()>
where
    L: Listener<Addr = SocketAddr>,
{
    serve_with_limit(listener, app, HEADER_READ_TIMEOUT, shutdown).await
}

/// [`serve_bounded_until`] with the header-read limit `limit` (shorter in tests).
pub(crate) async fn serve_with_limit<L>(
    mut listener: L,
    app: Router,
    limit: Duration,
    shutdown: impl Future<Output = ()>,
) -> std::io::Result<()>
where
    L: Listener<Addr = SocketAddr>,
{
    let mut shutdown = std::pin::pin!(shutdown);
    // Sent to when serving ends; each connection holds a receiver until it is done.
    let (closing, open) = watch::channel(());
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(limit);
    loop {
        let (io, peer) = tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => accepted,
        };
        let app = app.clone();
        let service = hyper::service::service_fn(move |mut request: hyper::Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            let mut app = app.clone();
            async move { app.call(request).await }
        });
        let connection = http
            .serve_connection(TokioIo::new(io), service)
            .with_upgrades();
        let mut closing = open.clone();
        tokio::spawn(async move {
            // A connection that times out or breaks is simply closed.
            let mut connection = std::pin::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => return,
                _ = closing.changed() => {}
            }
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        });
    }
    drop(listener);
    drop(open);
    // With no connection open there is no receiver, and nothing to tell.
    let _ = closing.send(());
    let _ = tokio::time::timeout(SHUTDOWN_GRACE, closing.closed()).await;
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
pub(crate) mod tests {
    use super::*;
    use axum::routing::get;
    use std::time::Instant;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// The limit the tests use.
    pub(crate) const LIMIT: Duration = Duration::from_millis(800);

    /// Reads `stream` until it closes; returns what was read and how long closing took, or
    /// panics if it is still open after `within`.
    pub(crate) async fn closes_within<S: AsyncRead + Unpin>(
        stream: &mut S,
        within: Duration,
    ) -> (Vec<u8>, Duration) {
        let start = Instant::now();
        let mut seen = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match tokio::time::timeout(
                within.saturating_sub(start.elapsed()),
                stream.read(&mut buf),
            )
            .await
            {
                Err(_) => panic!("still open after {within:?}"),
                Ok(Ok(0)) | Ok(Err(_)) => return (seen, start.elapsed()),
                Ok(Ok(n)) => seen.extend_from_slice(&buf[..n]),
            }
        }
    }

    fn app() -> Router {
        Router::new().route(
            "/peer",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
        )
    }

    /// Sends half a request line and stalls: closed once the limit has passed.
    pub(crate) async fn half_request_is_cut_off<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S) {
        stream.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        let (seen, took) = closes_within(stream, LIMIT + Duration::from_secs(3)).await;
        assert!(
            took >= LIMIT - Duration::from_millis(200),
            "closed after {took:?}"
        );
        assert!(!seen.starts_with(b"HTTP/1.1 2"));
    }

    #[tokio::test]
    async fn a_stalled_request_head_is_cut_off() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let serving = tokio::spawn(serve_with_limit(tcp, app(), LIMIT, std::future::pending()));
        let mut stream = TcpStream::connect(addr).await.unwrap();
        half_request_is_cut_off(&mut stream).await;
        serving.abort();
    }

    #[tokio::test]
    async fn an_idle_keep_alive_connection_is_closed_and_connect_info_is_set() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let serving = tokio::spawn(serve_with_limit(tcp, app(), LIMIT, std::future::pending()));
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let me = stream.local_addr().unwrap().to_string();
        stream
            .write_all(b"GET /peer HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        // The answer comes at once; the connection then stays open no longer than the limit.
        let (seen, took) = closes_within(&mut stream, LIMIT + Duration::from_secs(3)).await;
        let seen = String::from_utf8_lossy(&seen);
        assert!(seen.starts_with("HTTP/1.1 200"), "{seen}");
        assert!(seen.ends_with(&me), "{seen}");
        assert!(
            took >= LIMIT - Duration::from_millis(200),
            "closed after {took:?}"
        );
        serving.abort();
    }

    #[tokio::test]
    async fn a_stalled_request_head_over_tls_is_cut_off() {
        let pki = crate::tls::test_pki::make("localhost");
        let resolver = crate::tls::Resolver::new();
        resolver
            .cert
            .set(crate::tls::load_files(&pki.cert, &pki.key).unwrap());
        let config = crate::tls::server_config(std::sync::Arc::new(resolver)).unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let listener = crate::tls::TlsListener::new(tcp, config, crate::limits::Limits::SERVING);
        let serving = tokio::spawn(serve_with_limit(
            listener,
            app(),
            LIMIT,
            std::future::pending(),
        ));
        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut stream = crate::tls::test_pki::client(Some(&pki.ca), &[crate::tls::HTTP_1_1])
            .connect(
                rustls_pki_types::ServerName::try_from("localhost").unwrap(),
                tcp,
            )
            .await
            .unwrap();
        half_request_is_cut_off(&mut stream).await;
        serving.abort();
    }

    // A shutdown closes an idle kept-alive connection at once and lets a request in progress
    // finish.
    #[tokio::test]
    async fn a_shutdown_waits_for_the_request_in_progress_only() {
        let app = app().route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                "done"
            }),
        );
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let serving = tokio::spawn(serve_bounded_until(tcp, app, async {
            let _ = stopped.await;
        }));
        let mut idle = TcpStream::connect(addr).await.unwrap();
        idle.write_all(b"GET /peer HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 1024];
        assert!(idle.read(&mut buf).await.unwrap() > 0);
        let mut slow = TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        stop.send(()).unwrap();
        // Well inside the header-read limit, which would close the idle one anyway.
        closes_within(&mut idle, Duration::from_secs(3)).await;
        let (seen, _) = closes_within(&mut slow, Duration::from_secs(3)).await;
        assert!(String::from_utf8_lossy(&seen).ends_with("done"));
        tokio::time::timeout(Duration::from_secs(3), serving)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(std::net::TcpListener::bind(addr).is_ok());
    }
}
