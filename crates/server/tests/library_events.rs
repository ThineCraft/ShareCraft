//! The library event stream: `GET /api/libraries/{id}/events`, against a real server and
//! database. The server keeps a keep-alive of 200 ms here.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;

mod common;

use std::time::{Duration, Instant};

use collab_core::ids::{NodeId, Seq};
use common::{
    Site, TestClient, TestServer, TestUser, new_doc, spawn_server,
    spawn_server_config_without_workers,
};
use fake_graph::{Config, FakeGraph, Spell};
use records::{Editor, NewGraphState, NewSource, SourceKind, SourceMode, SourceState};
use reqwest::{Method, StatusCode};
use revisions::BlobRef;
use serde_json::{Value, json};
use server::graph::GraphBases;
use server::library_events::LibraryEvent;
use uuid::Uuid;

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

// ---- Where events come from (D140) ----

/// Calls `method` on `path` as `user` with an optional body.
async fn send(
    server: &TestServer,
    user: &TestUser,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = server.http(Some(user)).request(method, server.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

/// Makes a folder `name` in `parent` as `user`; its id.
async fn make_folder(server: &TestServer, user: &TestUser, parent: NodeId, name: &str) -> NodeId {
    let (status, body) = send(
        server,
        user,
        Method::POST,
        &format!("/api/nodes/{}/children", parent.0),
        Some(json!({ "kind": "folder", "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    NodeId(body["id"].as_str().unwrap().parse().unwrap())
}

/// Opens a stream on `library` as `viewer` and waits until it is counted.
async fn watch(server: &TestServer, viewer: &TestUser, library: NodeId) -> Stream {
    let stream = Stream::open(server, Some(viewer), library).await;
    wait_for_watchers(server, library, 1, Duration::from_secs(2)).await;
    stream
}

#[tokio::test]
async fn renaming_a_file_sends_changed() {
    let (server, library, admin, viewer) = setup().await;
    let folder = make_folder(&server, &admin, library, "Plans").await;
    let mut stream = watch(&server, &viewer, library).await;
    let (status, body) = send(
        &server,
        &admin,
        Method::PATCH,
        &format!("/api/nodes/{}", folder.0),
        Some(json!({ "name": "Plans 2027" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (seen, _) = stream.events_for(Duration::from_millis(1500)).await;
    assert_eq!(seen, vec![changed_text(library)]);
}

#[tokio::test]
async fn deleting_a_folder_sends_changed() {
    let (server, library, admin, viewer) = setup().await;
    let folder = make_folder(&server, &admin, library, "Old").await;
    let mut stream = watch(&server, &viewer, library).await;
    let (status, body) = send(
        &server,
        &admin,
        Method::DELETE,
        &format!("/api/nodes/{}", folder.0),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let (seen, _) = stream.events_for(Duration::from_millis(1500)).await;
    assert_eq!(seen, vec![changed_text(library)]);
}

#[tokio::test]
async fn uploading_a_file_sends_changed() {
    let (server, library, admin, viewer) = setup().await;
    let content = b"some bytes to upload".to_vec();
    let (status, started) = send(
        &server,
        &admin,
        Method::POST,
        "/api/uploads",
        Some(json!({
            "parent": library.0.to_string(),
            "name": "notes.bin",
            "size": content.len(),
            "sha256": BlobRef::of(&content).hex(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let id = started["id"].as_str().unwrap().to_owned();
    let response = server
        .http(Some(&admin))
        .put(server.url(&format!("/api/uploads/{id}")))
        .header(
            reqwest::header::CONTENT_RANGE,
            format!("bytes 0-{}/{}", content.len() - 1, content.len()),
        )
        .body(content)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let mut stream = watch(&server, &viewer, library).await;
    let (status, body) = send(
        &server,
        &admin,
        Method::POST,
        &format!("/api/uploads/{id}/finish"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (seen, _) = stream.events_for(Duration::from_millis(1500)).await;
    assert_eq!(seen, vec![changed_text(library)]);
}

#[tokio::test]
async fn a_plain_upload_sends_changed() {
    let (server, library, admin, viewer) = setup().await;
    let mut stream = watch(&server, &viewer, library).await;
    let response = server
        .http(Some(&admin))
        .post(server.url(&format!(
            "/api/docs/upload?parent={}&name=plain.bin",
            library.0
        )))
        .body(b"plain bytes".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let (seen, _) = stream.events_for(Duration::from_millis(1500)).await;
    assert_eq!(seen, vec![changed_text(library)]);
}

#[tokio::test]
async fn a_saved_edit_sends_changed() {
    let (server, library, admin, viewer) = setup().await;
    let doc = new_doc();
    server
        .create_document(doc, "note.txt", Editor::Text, &admin)
        .await;
    let mut stream = watch(&server, &viewer, library).await;
    // The edit travels over a WebSocket room, not an HTTP write: only the room's save tells.
    let mut editor = TestClient::connect_as(&server, doc, &admin).await;
    editor.type_at(0, "hello").await;
    editor
        .pump_until(|c| c.pending() == 0 && c.seq() == Seq(1))
        .await;
    editor.wait_saved(Seq(1)).await;
    let (seen, _) = stream.events_for(Duration::from_millis(1500)).await;
    assert_eq!(seen, vec![changed_text(library)]);
}

#[tokio::test]
async fn a_change_in_another_library_sends_nothing() {
    let (server, library, admin, viewer) = setup().await;
    let (status, site) = send(
        &server,
        &admin,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Elsewhere" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    let (_, page) = send(
        &server,
        &admin,
        Method::GET,
        &format!("/api/nodes/{}/children", site["id"].as_str().unwrap()),
        None,
    )
    .await;
    let other = NodeId(page["items"][0]["id"].as_str().unwrap().parse().unwrap());
    assert_ne!(other, library);
    let mut stream = watch(&server, &viewer, library).await;
    make_folder(&server, &admin, other, "Away").await;
    let (seen, _) = stream.events_for(Duration::from_millis(1200)).await;
    assert!(seen.is_empty(), "{seen:?}");
}

#[tokio::test]
async fn a_refused_change_sends_nothing() {
    let (server, library, admin, viewer) = setup().await;
    let folder = make_folder(&server, &admin, library, "Plans").await;
    let mut stream = watch(&server, &viewer, library).await;
    let (status, _) = send(
        &server,
        &viewer,
        Method::PATCH,
        &format!("/api/nodes/{}", folder.0),
        Some(json!({ "name": "Mine now" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (seen, _) = stream.events_for(Duration::from_millis(1200)).await;
    assert!(seen.is_empty(), "{seen:?}");
}

/// A server with the fake Graph, a synced SharePoint library and a viewer of it. Of the
/// background workers only the sync worker runs: the fast checks of a watched library would see
/// a test's change by themselves and ask for a sync of their own beside "Update now".
struct Graph {
    server: TestServer,
    _syncer: server::source_sync::Worker,
    fake: FakeGraph,
    admin: TestUser,
    viewer: TestUser,
    library: NodeId,
    drive: String,
    root: String,
}

impl Graph {
    async fn open() -> Graph {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases);
        })
        .await;
        let syncer = server::source_sync::start_worker(server.state().await.clone());
        let admin = server.admin("Ada Admin").await;
        let viewer = server.user("Vic Viewer").await;
        let library = Site::library(&server).await;
        grant(&server, &admin, library, &viewer).await;
        let drive = fake.add_drive("team", "Documents").unwrap();
        let root = fake.root_id(&drive).unwrap();

        let tenant = Uuid::new_v4();
        let config = fake.config();
        let (status, answer) = send(
            &server,
            &admin,
            Method::PUT,
            &format!("/api/settings/microsoft365/tenants/{tenant}"),
            Some(json!({
                "name": "Fake Org",
                "address": "fake.sharepoint.com",
                "client_id": config.client_id,
                "client_secret": config.secret,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let (status, answer) = send(
            &server,
            &admin,
            Method::POST,
            "/api/settings/microsoft365/libraries",
            Some(json!({
                "tenant": tenant,
                "address": "https://fake.sharepoint.com/sites/team/Documents",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let approval: Uuid = answer["id"].as_str().unwrap().parse().unwrap();
        server
            .records_db()
            .connect_graph_source(
                &NewSource {
                    library,
                    kind: SourceKind::SharePoint,
                    owner: String::new(),
                    repo: String::new(),
                    branch: String::new(),
                    folder: String::new(),
                    location: None,
                    mode: SourceMode::ReadOnly,
                    token: None,
                    poll_seconds: 120,
                    connected_by: admin.id,
                },
                &NewGraphState {
                    approval,
                    folder_id: None,
                    show_restricted: false,
                },
            )
            .await
            .unwrap();
        let graph = Graph {
            server,
            _syncer: syncer,
            fake,
            admin,
            viewer,
            library,
            drive,
            root,
        };
        // The first sync, asked for and waited out, so what follows is a change after it.
        graph.update_now().await;
        graph.wait_synced().await;
        graph
    }

    /// `POST /api/libraries/{id}/source/sync`, "Update now".
    async fn update_now(&self) {
        let (status, body) = send(
            &self.server,
            &self.admin,
            Method::POST,
            &format!("/api/libraries/{}/source/sync", self.library.0),
            None,
        )
        .await;
        assert!(status.is_success(), "{status} {body}");
    }

    async fn wait_synced(&self) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let status = self
                .server
                .records_db()
                .source_of(self.library)
                .await
                .unwrap()
                .unwrap()
                .1;
            if status.state == SourceState::Ok && status.last_checked_at.is_some() {
                return;
            }
            assert!(Instant::now() < end, "the library did not sync");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test]
async fn a_sync_that_applies_changes_sends_updating_then_changed() {
    let graph = Graph::open().await;
    let mut stream = watch(&graph.server, &graph.viewer, graph.library).await;
    graph
        .fake
        .add_file(&graph.drive, &graph.root, "new.txt", b"fresh")
        .unwrap();
    graph.update_now().await;
    let (seen, _) = stream.events_for(Duration::from_secs(4)).await;
    let id = graph.library.0;
    assert_eq!(
        seen,
        vec![
            format!("event: updating\ndata: {{\"library\":\"{id}\",\"on\":true}}"),
            changed_text(graph.library),
            format!("event: updating\ndata: {{\"library\":\"{id}\",\"on\":false}}"),
        ]
    );
}

#[tokio::test]
async fn a_quiet_update_now_sends_updating_on_and_off_only() {
    let graph = Graph::open().await;
    let mut stream = watch(&graph.server, &graph.viewer, graph.library).await;
    graph.update_now().await;
    let (seen, _) = stream.events_for(Duration::from_secs(4)).await;
    let id = graph.library.0;
    assert_eq!(
        seen,
        vec![
            format!("event: updating\ndata: {{\"library\":\"{id}\",\"on\":true}}"),
            format!("event: updating\ndata: {{\"library\":\"{id}\",\"on\":false}}"),
        ]
    );
}

#[tokio::test]
async fn moving_a_file_to_another_library_notifies_both() {
    let (server, library, admin, _viewer) = setup().await;
    let (status, site) = send(
        &server,
        &admin,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Elsewhere" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    let (_, page) = send(
        &server,
        &admin,
        Method::GET,
        &format!("/api/nodes/{}/children", site["id"].as_str().unwrap()),
        None,
    )
    .await;
    let other = NodeId(page["items"][0]["id"].as_str().unwrap().parse().unwrap());
    let folder = make_folder(&server, &admin, library, "Travelling").await;
    let mut here = Stream::open(&server, Some(&admin), library).await;
    let mut there = Stream::open(&server, Some(&admin), other).await;
    wait_for_watchers(&server, library, 1, Duration::from_secs(2)).await;
    wait_for_watchers(&server, other, 1, Duration::from_secs(2)).await;
    let (status, body) = send(
        &server,
        &admin,
        Method::PATCH,
        &format!("/api/nodes/{}", folder.0),
        Some(json!({ "parent": other.0.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (left, _) = here.events_for(Duration::from_millis(1500)).await;
    let (arrived, _) = there.events_for(Duration::from_millis(500)).await;
    assert_eq!(left, vec![changed_text(library)]);
    assert_eq!(arrived, vec![changed_text(other)]);
}

#[tokio::test]
async fn purging_a_file_sends_changed() {
    let (server, library, admin, viewer) = setup().await;
    let folder = make_folder(&server, &admin, library, "Doomed").await;
    let (status, body) = send(
        &server,
        &admin,
        Method::DELETE,
        &format!("/api/nodes/{}", folder.0),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let mut stream = watch(&server, &viewer, library).await;
    let (status, body) = send(
        &server,
        &admin,
        Method::DELETE,
        &format!("/api/bin/{}", folder.0),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let (seen, _) = stream.events_for(Duration::from_millis(1500)).await;
    assert_eq!(seen, vec![changed_text(library)]);
}

/// Opens a stream for `viewer` that may stay open longer than the tests' usual time limit.
async fn watch_long(server: &TestServer, viewer: &TestUser, library: NodeId) -> Stream {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::ORIGIN,
        reqwest::header::HeaderValue::from_str(&server.origin()).unwrap(),
    );
    headers.insert(
        reqwest::header::COOKIE,
        reqwest::header::HeaderValue::from_str(&viewer.cookie).unwrap(),
    );
    let response = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap()
        .get(server.url(&format!("/api/libraries/{}/events", library.0)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    wait_for_watchers(server, library, 1, Duration::from_secs(2)).await;
    Stream {
        response,
        buffer: String::new(),
    }
}

/// Every event until the update ends (`on: false`), within 20 seconds.
async fn until_updating_ends(stream: &mut Stream) -> Vec<String> {
    let end = Instant::now() + Duration::from_secs(20);
    let mut seen = Vec::new();
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match stream.event(left).await {
            Frame::Text(text) => {
                let ended = text.contains("\"on\":false");
                seen.push(text);
                if ended {
                    return seen;
                }
            }
            other => panic!("the update did not end: {other:?} after {seen:?}"),
        }
    }
}

fn updating_text(library: NodeId, on: bool) -> String {
    format!(
        "event: updating\ndata: {{\"library\":\"{}\",\"on\":{on}}}",
        library.0
    )
}

#[tokio::test]
async fn a_failed_sync_sends_updating_off_and_changed() {
    let graph = Graph::open().await;
    let mut stream = watch_long(&graph.server, &graph.viewer, graph.library).await;
    graph.fake.throttle(503, 1, Spell::Next(1000));
    graph.update_now().await;
    let seen = until_updating_ends(&mut stream).await;
    assert_eq!(
        seen,
        vec![
            updating_text(graph.library, true),
            changed_text(graph.library),
            updating_text(graph.library, false),
        ]
    );
}

#[tokio::test]
async fn a_library_coming_back_sends_changed() {
    let graph = Graph::open().await;
    let mut stream = watch_long(&graph.server, &graph.viewer, graph.library).await;
    graph.fake.throttle(503, 1, Spell::Next(1000));
    graph.update_now().await;
    let _ = until_updating_ends(&mut stream).await;
    let _ = stream.events_for(Duration::from_millis(1200)).await;
    graph.fake.clear_throttle();
    graph.update_now().await;
    let seen = until_updating_ends(&mut stream).await;
    assert_eq!(
        seen,
        vec![
            updating_text(graph.library, true),
            changed_text(graph.library),
            updating_text(graph.library, false),
        ]
    );
}

/// A second library, made by `admin`.
async fn other_library(server: &TestServer, admin: &TestUser) -> NodeId {
    let (status, site) = send(
        server,
        admin,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Elsewhere" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    let (_, page) = send(
        server,
        admin,
        Method::GET,
        &format!("/api/nodes/{}/children", site["id"].as_str().unwrap()),
        None,
    )
    .await;
    NodeId(page["items"][0]["id"].as_str().unwrap().parse().unwrap())
}

async fn bulk(server: &TestServer, admin: &TestUser, body: Value) {
    let (status, answer) = send(server, admin, Method::POST, "/api/bulk", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(answer[0]["ok"].as_bool().unwrap(), "{answer}");
}

#[tokio::test]
async fn a_bulk_delete_sends_changed() {
    let (server, library, admin, viewer) = setup().await;
    let folder = make_folder(&server, &admin, library, "Doomed").await;
    let mut stream = watch(&server, &viewer, library).await;
    bulk(
        &server,
        &admin,
        json!({ "op": "delete", "items": [folder.0.to_string()] }),
    )
    .await;
    let (seen, _) = stream.events_for(Duration::from_millis(1500)).await;
    assert_eq!(seen, vec![changed_text(library)]);
}

#[tokio::test]
async fn a_bulk_move_to_another_library_tells_both() {
    let (server, library, admin, _viewer) = setup().await;
    let other = other_library(&server, &admin).await;
    let folder = make_folder(&server, &admin, library, "Travelling").await;
    let mut here = Stream::open(&server, Some(&admin), library).await;
    let mut there = Stream::open(&server, Some(&admin), other).await;
    wait_for_watchers(&server, library, 1, Duration::from_secs(2)).await;
    wait_for_watchers(&server, other, 1, Duration::from_secs(2)).await;
    bulk(
        &server,
        &admin,
        json!({ "op": "move", "items": [folder.0.to_string()], "parent": other.0.to_string() }),
    )
    .await;
    let (left, _) = here.events_for(Duration::from_millis(1500)).await;
    let (arrived, _) = there.events_for(Duration::from_millis(500)).await;
    assert_eq!(left, vec![changed_text(library)]);
    assert_eq!(arrived, vec![changed_text(other)]);
}

#[tokio::test]
async fn a_bulk_copy_into_another_library_tells_the_target() {
    let (server, library, admin, _viewer) = setup().await;
    let other = other_library(&server, &admin).await;
    let folder = make_folder(&server, &admin, library, "Original").await;
    let mut there = watch(&server, &admin, other).await;
    bulk(
        &server,
        &admin,
        json!({ "op": "copy", "items": [folder.0.to_string()], "parent": other.0.to_string() }),
    )
    .await;
    let (arrived, _) = there.events_for(Duration::from_millis(1500)).await;
    assert_eq!(arrived, vec![changed_text(other)]);
}

#[tokio::test]
async fn a_single_copy_into_another_library_tells_the_target() {
    let (server, library, admin, _viewer) = setup().await;
    let other = other_library(&server, &admin).await;
    let folder = make_folder(&server, &admin, library, "Original").await;
    let mut there = watch(&server, &admin, other).await;
    let (status, body) = send(
        &server,
        &admin,
        Method::POST,
        &format!("/api/nodes/{}/copy", folder.0),
        Some(json!({ "parent": other.0.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (arrived, _) = there.events_for(Duration::from_millis(1500)).await;
    assert_eq!(arrived, vec![changed_text(other)]);
}

#[tokio::test]
async fn a_new_blank_file_sends_changed() {
    let (server, library, admin, viewer) = setup().await;
    let mut stream = watch(&server, &viewer, library).await;
    let (status, body) = send(
        &server,
        &admin,
        Method::POST,
        "/api/docs",
        Some(json!({ "parent": library.0.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (seen, _) = stream.events_for(Duration::from_millis(1500)).await;
    assert_eq!(seen, vec![changed_text(library)]);
}

#[tokio::test]
async fn a_request_without_a_session_costs_no_lookup() {
    let (server, library, admin, viewer) = setup().await;
    let _stream = watch(&server, &viewer, library).await;
    let state = server.app_state().await;
    let before = state.library_events().lookups();
    let ids: Vec<String> = (0..50).map(|_| Uuid::new_v4().to_string()).collect();
    let response = server
        .http(None)
        .delete(server.url(&format!("/api/nodes/{}?parent={}", ids.join("/"), ids[0])))
        .send()
        .await
        .unwrap();
    assert!(!response.status().is_success());
    assert_eq!(state.library_events().lookups(), before);
    // With a session, at most two nodes are asked about before and after.
    let many: Vec<String> = (0..50).map(|_| Uuid::new_v4().to_string()).collect();
    let query: Vec<String> = many.iter().map(|id| format!("parent={id}")).collect();
    let _ = send(
        &server,
        &admin,
        Method::DELETE,
        &format!("/api/nodes/{}?{}", many.join("/"), query.join("&")),
        None,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let used = state.library_events().lookups() - before;
    assert!(used <= 2, "{used} lookups for one request");
}
