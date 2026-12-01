//! The library event stream: `GET /api/libraries/{id}/events`, against a real server and
//! database. The server keeps a keep-alive of 200 ms here.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::time::{Duration, Instant};

use collab_core::ids::NodeId;
use common::{Site, TestServer, TestUser, spawn_server};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::library_events::LibraryEvent;

/// One thing the stream sent, or how it stopped.
#[derive(Debug, PartialEq)]
enum Frame {
    /// A blank-line-ended block of lines, without the blank line.
    Text(String),
    /// The server ended the stream.
    Closed,
    /// Nothing arrived in time.
    Quiet,
}

/// An open event stream.
struct Stream {
    response: reqwest::Response,
    buffer: String,
}

impl Stream {
    async fn open(server: &TestServer, user: Option<&TestUser>, library: NodeId) -> Stream {
        let response = server
            .http(user)
            .get(server.url(&format!("/api/libraries/{}/events", library.0)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        Stream {
            response,
            buffer: String::new(),
        }
    }

    /// The next block of lines, or why there is none.
    async fn frame(&mut self, within: Duration) -> Frame {
        let end = Instant::now() + within;
        loop {
            if let Some(at) = self.buffer.find("\n\n") {
                let block = self.buffer[..at].to_owned();
                self.buffer.drain(..at + 2);
                return Frame::Text(block);
            }
            let left = end.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.response.chunk()).await {
                Err(_) => return Frame::Quiet,
                Ok(Ok(Some(bytes))) => self.buffer.push_str(&String::from_utf8_lossy(&bytes)),
                Ok(Ok(None) | Err(_)) => return Frame::Closed,
            }
        }
    }

    /// The next block that is not a keep-alive comment.
    async fn event(&mut self, within: Duration) -> Frame {
        let end = Instant::now() + within;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.frame(left).await {
                Frame::Text(text) if text.starts_with(':') => {}
                other => return other,
            }
        }
    }

    /// Every event within `within`, or until the stream ends.
    async fn events_for(&mut self, within: Duration) -> (Vec<String>, bool) {
        let end = Instant::now() + within;
        let mut seen = Vec::new();
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.event(left).await {
                Frame::Text(text) => seen.push(text),
                Frame::Quiet => return (seen, false),
                Frame::Closed => return (seen, true),
            }
        }
    }
}

async fn wait_for_watchers(server: &TestServer, library: NodeId, count: usize, within: Duration) {
    let state = server.app_state().await;
    let end = Instant::now() + within;
    while state.library_events().watchers(library) != count {
        assert!(
            Instant::now() < end,
            "watchers stayed at {}, wanted {count}",
            state.library_events().watchers(library)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn grant(server: &TestServer, admin: &TestUser, library: NodeId, user: &TestUser) {
    let response = server
        .http(Some(admin))
        .put(server.url(&format!("/api/nodes/{}/access", library.0)))
        .json(&json!({ "email": user.email, "role": "viewer" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

async fn revoke(server: &TestServer, admin: &TestUser, library: NodeId, user: &TestUser) {
    let response = server
        .http(Some(admin))
        .delete(server.url(&format!(
            "/api/nodes/{}/access/user/{}",
            library.0, user.id.0
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

/// A server with a library, its administrator, and a viewer who may open the library.
async fn setup() -> (TestServer, NodeId, TestUser, TestUser) {
    let server = spawn_server().await;
    let library = Site::library(&server).await;
    let admin = server.admin("Ada Admin").await;
    let viewer = server.user("Vic Viewer").await;
    grant(&server, &admin, library, &viewer).await;
    (server, library, admin, viewer)
}

fn changed_text(library: NodeId) -> String {
    format!("event: changed\ndata: {{\"library\":\"{}\"}}", library.0)
}

#[tokio::test]
async fn stream_answers_like_the_library_for_outsiders() {
    let (server, library, _admin, _viewer) = setup().await;
    let outsider = server.user("Olly Outsider").await;
    let url = server.url(&format!("/api/libraries/{}/events", library.0));
    let node = server.url(&format!("/api/libraries/{}", library.0));

    let signed_out = server.http(None).get(&url).send().await.unwrap().status();
    let signed_out_node = server.http(None).get(&node).send().await.unwrap().status();
    assert_eq!(signed_out, signed_out_node);
    assert_eq!(signed_out, StatusCode::UNAUTHORIZED);

    let denied = server
        .http(Some(&outsider))
        .get(&url)
        .send()
        .await
        .unwrap()
        .status();
    let denied_node = server
        .http(Some(&outsider))
        .get(&node)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(denied, denied_node);
    assert_eq!(denied, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn stream_has_the_event_stream_headers() {
    let (server, library, _admin, viewer) = setup().await;
    let stream = Stream::open(&server, Some(&viewer), library).await;
    let headers = stream.response.headers();
    assert_eq!(headers["content-type"], "text/event-stream");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["x-accel-buffering"], "no");
}

#[tokio::test]
async fn stream_sends_changed_after_notify() {
    let (server, library, _admin, viewer) = setup().await;
    let mut stream = Stream::open(&server, Some(&viewer), library).await;
    wait_for_watchers(&server, library, 1, Duration::from_secs(2)).await;
    server
        .app_state()
        .await
        .library_events()
        .notify(library, LibraryEvent::Changed);
    assert_eq!(
        stream.event(Duration::from_secs(2)).await,
        Frame::Text(changed_text(library))
    );
}

#[tokio::test]
async fn changed_is_sent_at_most_once_a_second() {
    let (server, library, _admin, viewer) = setup().await;
    let mut stream = Stream::open(&server, Some(&viewer), library).await;
    wait_for_watchers(&server, library, 1, Duration::from_secs(2)).await;
    let hub = server.app_state().await.library_events().clone();
    // The arrival times are measured, so no window races the one-second deadline.
    hub.notify(library, LibraryEvent::Changed);
    let first = stream.event(Duration::from_secs(2)).await;
    let first_at = Instant::now();
    assert_eq!(first, Frame::Text(changed_text(library)));
    for _ in 0..4 {
        hub.notify(library, LibraryEvent::Changed);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let second = stream.event(Duration::from_millis(2500)).await;
    let gap = first_at.elapsed();
    assert_eq!(second, Frame::Text(changed_text(library)));
    // Five notifies made exactly two events: had they come together the gap would be near 0.
    assert!(
        gap >= Duration::from_millis(900),
        "the second changed came {gap:?} after the first"
    );
    // Nothing more was owed.
    let (rest, _) = stream.events_for(Duration::from_millis(1200)).await;
    assert!(rest.is_empty(), "{rest:?}");
}

#[tokio::test]
async fn updating_is_sent_at_once() {
    let (server, library, _admin, viewer) = setup().await;
    let mut stream = Stream::open(&server, Some(&viewer), library).await;
    wait_for_watchers(&server, library, 1, Duration::from_secs(2)).await;
    let hub = server.app_state().await.library_events().clone();
    hub.notify(library, LibraryEvent::Updating(true));
    hub.notify(library, LibraryEvent::Updating(false));
    let (seen, _) = stream.events_for(Duration::from_millis(600)).await;
    let id = library.0;
    assert_eq!(
        seen,
        vec![
            format!("event: updating\ndata: {{\"library\":\"{id}\",\"on\":true}}"),
            format!("event: updating\ndata: {{\"library\":\"{id}\",\"on\":false}}"),
        ]
    );
}

#[tokio::test]
async fn stream_sends_keep_alive() {
    let (server, library, _admin, viewer) = setup().await;
    let mut stream = Stream::open(&server, Some(&viewer), library).await;
    assert_eq!(
        stream.frame(Duration::from_secs(1)).await,
        Frame::Text(": keep-alive".to_owned())
    );
}

#[tokio::test]
async fn stream_closes_when_access_is_removed() {
    let (server, library, admin, viewer) = setup().await;
    let mut stream = Stream::open(&server, Some(&viewer), library).await;
    wait_for_watchers(&server, library, 1, Duration::from_secs(2)).await;
    revoke(&server, &admin, library, &viewer).await;
    server
        .app_state()
        .await
        .library_events()
        .notify(library, LibraryEvent::Changed);
    // No event, and the stream ends within two keep-alives (400 ms) and some slack.
    let (seen, closed) = stream.events_for(Duration::from_millis(1500)).await;
    assert!(seen.is_empty(), "{seen:?}");
    assert!(closed, "the stream stayed open");
    wait_for_watchers(&server, library, 0, Duration::from_secs(1)).await;
}

#[tokio::test]
async fn stream_closes_after_sign_out() {
    let (server, library, _admin, viewer) = setup().await;
    let mut stream = Stream::open(&server, Some(&viewer), library).await;
    wait_for_watchers(&server, library, 1, Duration::from_secs(2)).await;
    let (status, _) = call(&server, &viewer, Method::DELETE, "/api/session").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    server
        .app_state()
        .await
        .library_events()
        .notify(library, LibraryEvent::Changed);
    let (seen, closed) = stream.events_for(Duration::from_millis(1500)).await;
    assert!(seen.is_empty(), "{seen:?}");
    assert!(closed, "the stream stayed open");
}

async fn call(
    server: &TestServer,
    user: &TestUser,
    method: Method,
    path: &str,
) -> (StatusCode, Value) {
    let response = server
        .http(Some(user))
        .request(method, server.url(path))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn stream_counts_as_a_watcher() {
    let (server, library, _admin, viewer) = setup().await;
    let state = server.app_state().await;
    assert_eq!(state.library_events().watchers(library), 0);
    let stream = Stream::open(&server, Some(&viewer), library).await;
    wait_for_watchers(&server, library, 1, Duration::from_secs(2)).await;
    drop(stream);
    wait_for_watchers(&server, library, 0, Duration::from_secs(1)).await;
}
