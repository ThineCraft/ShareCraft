//! The plain-HTTP listener beside ShareCraft's own HTTPS (`SHARECRAFT_REDIRECT_ADDR`, port 80 by
//! default). It serves nothing: `GET` and `HEAD` are sent on (`308`) to the same path and query
//! at the public address, everything else gets `400`, all with an empty body.

use axum::Router;
use axum::http::header::LOCATION;
use axum::http::{HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use std::time::Duration;

use tokio::net::TcpListener;

use crate::deployment::PublicUrl;
use crate::limits::{LimitedListener, Limits};

/// Answers every connection on `listener` with a redirect to `public` until the task is
/// stopped, with each request head limited to [`HEADER_READ_TIMEOUT`] and connections taken
/// under `limits` (open connections per address and idle time; see [`crate::limits`]). A
/// failure of the listener itself is printed; it never stops the HTTPS server.
///
/// [`HEADER_READ_TIMEOUT`]: crate::http_server::HEADER_READ_TIMEOUT
pub async fn serve_redirect(listener: TcpListener, public: PublicUrl, limits: Limits) {
    serve_redirect_until(listener, public, limits, std::future::pending()).await;
}

/// [`serve_redirect`] until `shutdown` resolves (see
/// [`serve_bounded_until`](crate::http_server::serve_bounded_until)).
pub async fn serve_redirect_until(
    listener: TcpListener,
    public: PublicUrl,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
) {
    let limit = crate::http_server::HEADER_READ_TIMEOUT;
    serve_redirect_with_limit(listener, public, limits, limit, shutdown).await;
}

/// [`serve_redirect_until`] with the header-read limit `limit` (shorter in tests).
async fn serve_redirect_with_limit(
    listener: TcpListener,
    public: PublicUrl,
    limits: Limits,
    limit: Duration,
    shutdown: impl Future<Output = ()>,
) {
    let listener = LimitedListener::new(listener, limits);
    let origin = public.origin().to_owned();
    let app = Router::new().fallback(move |method: Method, uri: Uri| {
        let answer = redirect_answer(&origin, &method, &uri);
        async move { answer }
    });
    let served = crate::http_server::serve_with_limit(listener, app, limit, shutdown).await;
    if let Err(e) = served {
        eprintln!("sharecraft-server: the HTTPS redirect stopped: {e}");
    }
}

/// The answer to `method` on `uri` over plain HTTP: `308` to `origin` plus the path and query
/// for `GET` and `HEAD`, else `400`. The host always comes from `origin`, never the request.
fn redirect_answer(origin: &str, method: &Method, uri: &Uri) -> Response {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let target = uri
        .path_and_query()
        .map_or("/", |pq| pq.as_str())
        .trim_start_matches(|c| c != '/');
    let target = if target.is_empty() { "/" } else { target };
    match HeaderValue::from_str(&format!("{origin}{target}")) {
        Ok(location) => (StatusCode::PERMANENT_REDIRECT, [(LOCATION, location)]).into_response(),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn location(method: Method, uri: &str) -> (StatusCode, Option<String>) {
        let response = redirect_answer(
            "https://share.example.com",
            &method,
            &uri.parse::<Uri>().unwrap(),
        );
        let location = response
            .headers()
            .get(LOCATION)
            .map(|v| v.to_str().unwrap().to_owned());
        (response.status(), location)
    }

    #[test]
    fn get_and_head_go_to_the_public_address() {
        for method in [Method::GET, Method::HEAD] {
            assert_eq!(
                location(method, "/s/abc?x=1"),
                (
                    StatusCode::PERMANENT_REDIRECT,
                    Some("https://share.example.com/s/abc?x=1".to_owned())
                )
            );
        }
        // An absolute-form request target cannot change the host.
        assert_eq!(
            location(Method::GET, "http://evil.example/x?y").1.unwrap(),
            "https://share.example.com/x?y"
        );
        assert_eq!(
            location(Method::GET, "//evil.example/x").1.unwrap(),
            "https://share.example.com//evil.example/x"
        );
    }

    // Half a request line, then nothing: the redirect closes the connection at the limit.
    #[tokio::test]
    async fn a_stalled_request_head_is_cut_off() {
        use crate::http_server::tests::{LIMIT, half_request_is_cut_off};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let public = PublicUrl::parse("https://share.example.com").unwrap();
        let never = std::future::pending();
        let serving = tokio::spawn(serve_redirect_with_limit(
            listener,
            public,
            Limits::SERVING,
            LIMIT,
            never,
        ));
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        half_request_is_cut_off(&mut stream).await;
        serving.abort();
    }

    #[test]
    fn everything_else_is_refused() {
        for method in [Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS] {
            assert_eq!(location(method, "/x"), (StatusCode::BAD_REQUEST, None));
        }
    }
}
