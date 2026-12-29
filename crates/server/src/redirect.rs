//! The plain-HTTP listener beside ShareCraft's own HTTPS (`SHARECRAFT_REDIRECT_ADDR`, port 80 by
//! default). It serves nothing: `GET` and `HEAD` are sent on (`308`) to the same path and query
//! at the public address, everything else gets `400`, all with an empty body.

use axum::Router;
use axum::http::header::LOCATION;
use axum::http::{HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use tokio::net::TcpListener;

use crate::deployment::PublicUrl;

/// Answers every connection on `listener` with a redirect to `public` until the task is
/// stopped. A failure of the listener itself is printed; it never stops the HTTPS server.
pub async fn serve_redirect(listener: TcpListener, public: PublicUrl) {
    let origin = public.origin().to_owned();
    let app = Router::new().fallback(move |method: Method, uri: Uri| {
        let answer = redirect_answer(&origin, &method, &uri);
        async move { answer }
    });
    if let Err(e) = axum::serve(listener, app).await {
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

    #[test]
    fn everything_else_is_refused() {
        for method in [Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS] {
            assert_eq!(location(method, "/x"), (StatusCode::BAD_REQUEST, None));
        }
    }
}
