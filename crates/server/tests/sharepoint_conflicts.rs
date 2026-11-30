//! When a file or folder changed both in ShareCraft and in SharePoint before ShareCraft's queued
//! change went out (design section 7): ShareCraft's change goes on top after the version it
//! covers is fetched and kept; an edit beats a delete, in either direction; a rename of an item
//! deleted there is dropped; a folder deleted there is made again for what was added to it; and
//! ShareCraft's own write, echoed back, is never taken for a change made outside. Against the
//! fake Graph only; every id and secret here is made up.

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

use std::time::Duration;

use collab_core::ids::{DocId, NodeId};
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Config, FakeGraph};
use records::{
    EntryState, NewGraphState, NewSource, Queued, SourceKind, SourceMode, VersionReason,
};
use reqwest::{Method, StatusCode};
use revisions::BlobRef;
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::sharepoint_queue::send_due;
use server::source_sync::sync_once;
use time::OffsetDateTime;
use uuid::Uuid;

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    state: AppState,
    library: NodeId,
    drive: String,
    root: String,
}

impl Env {
    /// A server, the fake Graph with an empty library and the library connected read and write.
    async fn new() -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases.clone());
            config.max_file_bytes = 512 * 1024 * 1024;
        })
        .await;
        let admin = server.admin("Ada Admin").await;
        let state = server.app_state().await;
        state
            .graphs()
            .set_retries_for_tests(1, Duration::from_millis(1));
        let library = common::Site::library(&server).await;
        let drive = fake.add_drive("team", "Documents").unwrap();
        let root = fake.root_id(&drive).unwrap();
        assert!(fake.set_grant_role("team", "write"));

        let tenant = Uuid::new_v4();
        let config = fake.config();
        let (status, answer) = call(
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
        let (status, answer) = call(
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
        server
            .records_db()
            .set_source_mode(library, SourceMode::ReadWrite)
            .await
            .unwrap();
        Env {
            server,
            fake,
            admin,
            state,
            library,
            drive,
            root,
        }
    }

    fn db(&self) -> records::Db {
        self.server.records_db()
    }

    async fn sync(&self) {
        let _ = sync_once(&self.state, self.library, OffsetDateTime::now_utc())
            .await
            .unwrap();
    }

    /// `hours` listings, one per hour from now: past any grace a delete there waits.
    async fn syncs_over(&self, hours: i64) {
        let now = OffsetDateTime::now_utc();
        for hour in 1..=hours {
            let at = now + time::Duration::hours(hour);
            let _ = sync_once(&self.state, self.library, at).await.unwrap();
        }
    }

    /// Whether `node` is in ShareCraft's bin.
    async fn binned(&self, node: NodeId) -> bool {
        self.db()
            .node(node)
            .await
            .unwrap()
            .is_none_or(|n| n.deleted)
    }

    /// The live child of `parent` called `name`.
    async fn child(&self, parent: NodeId, name: &str) -> NodeId {
        self.find(parent, name)
            .await
            .unwrap_or_else(|| panic!("no node called {name}"))
    }

    async fn find(&self, parent: NodeId, name: &str) -> Option<NodeId> {
        self.db()
            .live_children(parent)
            .await
            .unwrap()
            .into_iter()
            .find(|node| node.name == name)
            .map(|node| node.id)
    }

    async fn names(&self, parent: NodeId) -> Vec<String> {
        let mut names: Vec<String> = self
            .db()
            .live_children(parent)
            .await
            .unwrap()
            .into_iter()
            .map(|node| node.name)
            .collect();
        names.sort();
        names
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        call(&self.server, &self.admin, method, path, body).await
    }

    /// Uploads `name` into `parent`, replacing a file of that name when `replace`; the node.
    async fn upload(&self, parent: NodeId, name: &str, bytes: &[u8], replace: bool) -> NodeId {
        let parent = parent.0.to_string();
        let mut query = vec![("parent", parent.as_str()), ("name", name)];
        if replace {
            query.push(("on_conflict", "replace"));
        }
        let response = self
            .server
            .http(Some(&self.admin))
            .post(self.server.url("/api/docs/upload"))
            .query(&query)
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap();
        let (status, body) = answer(response).await;
        assert!(status.is_success(), "{status} {body}");
        match body["id"].as_str() {
            Some(id) => NodeId(id.parse().unwrap()),
            None => self.child(NodeId(parent.parse().unwrap()), name).await,
        }
    }

    /// Reads the file through the content route, so ShareCraft holds its bytes.
    async fn read(&self, node: NodeId) -> Vec<u8> {
        let response = self
            .server
            .http(Some(&self.admin))
            .get(self.server.url(&format!("/api/docs/{}/content", node.0)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.bytes().await.unwrap().to_vec()
    }

    async fn rename(&self, node: NodeId, name: &str) {
        let (status, body) = self
            .call(
                Method::PATCH,
                &format!("/api/nodes/{}", node.0),
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn delete(&self, node: NodeId) {
        let (status, body) = self
            .call(Method::DELETE, &format!("/api/nodes/{}", node.0), None)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    /// Sends the queue until nothing more goes.
    async fn drain(&self) {
        let later = OffsetDateTime::now_utc() + time::Duration::seconds(60);
        for _ in 0..20 {
            if send_due(&self.state, later).await == 0 {
                break;
            }
        }
    }

    async fn queue(&self) -> Vec<records::QueueEntry> {
        self.db().sharepoint_queue(self.library).await.unwrap()
    }

    /// The events of `kind` recorded so far, waiting a moment for the writer.
    async fn events(&self, kind: &str) -> Vec<records::Event> {
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.db().events_of_kind(kind).await.unwrap()
    }

    /// Requests of `method` the fake was sent, whatever it answered.
    fn sent(&self, method: &str) -> usize {
        self.fake
            .log()
            .iter()
            .filter(|e| e.method == method)
            .count()
    }

    async fn versions(&self, node: NodeId) -> Vec<records::SharePointVersion> {
        self.db().versions_of(node).await.unwrap()
    }
}

async fn call(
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
    answer(request.send().await.unwrap()).await
}

async fn answer(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let text = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    BlobRef::of(bytes).sha256
}

fn on_file(events: &[records::Event], node: NodeId) -> usize {
    events
        .iter()
        .filter(|e| e.document == Some(DocId(node.0)))
        .count()
}

#[tokio::test]
async fn edited_both_sides_keeps_sharepoint_version_then_writes_ours() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;
    env.read(node).await;

    env.upload(env.library, "a.txt", b"ours, written here", true)
        .await;
    assert!(
        env.fake
            .set_content(&env.drive, &id, b"theirs, edited there")
    );
    env.drain().await;

    // Ours is on top; theirs is the version before it.
    assert_eq!(
        env.fake.content(&env.drive, &id).unwrap(),
        b"ours, written here"
    );
    let listed = env.fake.versions(&env.drive, &id);
    assert_eq!(
        listed[0].1,
        b"ours, written here".len() as u64,
        "{listed:?}"
    );
    assert_eq!(
        listed[1].1,
        b"theirs, edited there".len() as u64,
        "{listed:?}"
    );
    assert!(env.queue().await.is_empty());

    // ShareCraft holds the covered bytes, marked so.
    let versions = env.versions(node).await;
    let covered = versions
        .iter()
        .find(|v| v.reason == VersionReason::Covered)
        .unwrap_or_else(|| panic!("no covered version: {versions:?}"));
    assert!(covered.covered);
    assert_eq!(covered.sha256, Some(sha(b"theirs, edited there")));
    assert_eq!(covered.size, b"theirs, edited there".len() as u64);
    assert!(
        versions.iter().any(
            |v| v.reason == VersionReason::Sent && v.sha256 == Some(sha(b"ours, written here"))
        )
    );
    assert_eq!(on_file(&env.events("sharepoint.covered").await, node), 1);
}

#[tokio::test]
async fn covered_version_kept_even_when_sharepoint_trims_versions() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;
    env.read(node).await;
    env.upload(env.library, "a.txt", b"ours", true).await;
    assert!(env.fake.set_content(&env.drive, &id, b"theirs, kept"));
    env.drain().await;

    assert!(env.fake.trim_versions(&env.drive, &id, 1));
    assert_eq!(env.fake.versions(&env.drive, &id).len(), 1);
    env.sync().await;
    let versions = env.versions(node).await;
    let covered = versions
        .iter()
        .find(|v| v.covered)
        .unwrap_or_else(|| panic!("no covered version: {versions:?}"));
    assert_eq!(covered.sha256, Some(sha(b"theirs, kept")));
    // Its bytes are held by ShareCraft, not lent by SharePoint.
    let holding = env.db().holding(env.library).await.unwrap();
    assert!(
        holding.version_bytes >= b"theirs, kept".len() as u64,
        "{holding:?}"
    );
}

#[tokio::test]
async fn edit_written_where_sharepoint_moved_it() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    let archive = env
        .fake
        .add_folder(&env.drive, &env.root, "Archive")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;
    let archive_node = env.child(env.library, "Archive").await;

    env.upload(env.library, "a.txt", b"edited here", true).await;
    assert!(env.fake.move_to(&env.drive, &id, &archive));
    assert!(env.fake.rename(&env.drive, &id, "b.txt"));
    env.drain().await;

    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"edited here");
    assert_eq!(
        env.fake.child(&env.drive, &archive, "b.txt"),
        Some(id.clone())
    );
    assert!(env.fake.child(&env.drive, &env.root, "a.txt").is_none());
    // A move is not an edit: nothing was covered.
    assert!(env.versions(node).await.iter().all(|v| !v.covered));

    // The listing brings SharePoint's name and place.
    env.sync().await;
    assert_eq!(env.child(archive_node, "b.txt").await, node);
    assert_eq!(env.read(node).await, b"edited here");
}

#[tokio::test]
async fn edit_beats_sharepoint_delete() {
    let env = Env::new().await;
    let docs = env.fake.add_folder(&env.drive, &env.root, "Docs").unwrap();
    let id = env
        .fake
        .add_file(&env.drive, &docs, "a.txt", b"original")
        .unwrap();
    env.sync().await;
    let docs_node = env.child(env.library, "Docs").await;
    let node = env.child(docs_node, "a.txt").await;

    env.upload(docs_node, "a.txt", b"edited here", true).await;
    // SharePoint deletes the folder, and the file with it.
    assert!(env.fake.delete(&env.drive, &docs));
    env.drain().await;

    // Made again where it was, folder first, as new items.
    let new_docs = env
        .fake
        .child(&env.drive, &env.root, "Docs")
        .expect("the folder was made again");
    assert_ne!(new_docs, docs);
    let new_id = env
        .fake
        .child(&env.drive, &new_docs, "a.txt")
        .expect("the file was made again");
    assert_ne!(new_id, id);
    assert_eq!(
        env.fake.content(&env.drive, &new_id).unwrap(),
        b"edited here"
    );
    let item = env.db().source_item_of(node).await.unwrap().unwrap();
    assert_eq!(item.remote_id.as_deref(), Some(new_id.as_str()));
    let folder = env.db().source_item_of(docs_node).await.unwrap().unwrap();
    assert_eq!(folder.remote_id.as_deref(), Some(new_docs.as_str()));
    assert!(env.queue().await.is_empty());
    assert_eq!(on_file(&env.events("sharepoint.recreated").await, node), 1);

    // The listing keeps both, as the same nodes.
    env.sync().await;
    assert_eq!(env.child(env.library, "Docs").await, docs_node);
    assert_eq!(env.child(docs_node, "a.txt").await, node);
    assert_eq!(env.read(node).await, b"edited here");
}

#[tokio::test]
async fn sharepoint_edit_beats_our_delete() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;
    env.read(node).await;

    env.delete(node).await;
    assert!(
        env.fake
            .set_content(&env.drive, &id, b"theirs, edited there")
    );
    env.drain().await;

    // Nothing was deleted in SharePoint, and the file is back in ShareCraft.
    assert!(env.fake.recycle_bin(&env.drive).is_empty());
    assert_eq!(env.sent("DELETE"), 0);
    assert_eq!(
        env.fake.content(&env.drive, &id).unwrap(),
        b"theirs, edited there"
    );
    assert_eq!(env.find(env.library, "a.txt").await, Some(node));
    assert!(env.queue().await.is_empty(), "{:?}", env.queue().await);
    assert_eq!(
        on_file(&env.events("sharepoint.delete_dropped").await, node),
        1
    );

    // The listing brings SharePoint's version.
    env.sync().await;
    assert_eq!(env.read(node).await, b"theirs, edited there");
}

#[tokio::test]
async fn folder_delete_dropped_when_a_file_below_changed() {
    let env = Env::new().await;
    let folder = env.fake.add_folder(&env.drive, &env.root, "Team").unwrap();
    let x = env
        .fake
        .add_file(&env.drive, &folder, "x.txt", b"x original")
        .unwrap();
    env.fake
        .add_file(&env.drive, &folder, "y.txt", b"y original")
        .unwrap();
    env.sync().await;
    let folder_node = env.child(env.library, "Team").await;
    let x_node = env.child(folder_node, "x.txt").await;
    env.read(x_node).await;

    env.delete(folder_node).await;
    assert!(env.fake.set_content(&env.drive, &x, b"x edited there"));
    env.drain().await;

    assert_eq!(env.sent("DELETE"), 0);
    assert!(env.fake.recycle_bin(&env.drive).is_empty());
    assert_eq!(
        env.find(env.library, "Team").await,
        Some(folder_node),
        "the folder is back in ShareCraft"
    );
    assert_eq!(env.names(folder_node).await, ["x.txt", "y.txt"]);
    assert!(env.queue().await.is_empty(), "{:?}", env.queue().await);
    assert!(!env.events("sharepoint.delete_dropped").await.is_empty());

    env.sync().await;
    assert_eq!(env.read(x_node).await, b"x edited there");
}

#[tokio::test]
async fn our_rename_wins_over_theirs() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"bytes")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;

    env.rename(node, "ours.txt").await;
    assert!(env.fake.rename(&env.drive, &id, "theirs.txt"));
    env.drain().await;

    assert_eq!(
        env.fake.child(&env.drive, &env.root, "ours.txt"),
        Some(id.clone())
    );
    assert!(
        env.fake
            .child(&env.drive, &env.root, "theirs.txt")
            .is_none()
    );
    env.sync().await;
    assert_eq!(env.names(env.library).await, ["ours.txt"]);
    assert_eq!(env.child(env.library, "ours.txt").await, node);
}

#[tokio::test]
async fn rename_of_item_deleted_there_is_dropped() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"bytes")
        .unwrap();
    // A listing that finds nothing at all changes nothing: another file keeps it honest.
    env.fake
        .add_file(&env.drive, &env.root, "keep.txt", b"keep")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;

    env.rename(node, "b.txt").await;
    assert!(env.fake.delete(&env.drive, &id));
    env.drain().await;

    // Nothing is made again for a rename, and no rename is sent to an item that is gone.
    assert_eq!(env.sent("PATCH"), 0);
    assert!(env.fake.child(&env.drive, &env.root, "b.txt").is_none());
    assert!(env.queue().await.is_empty());
    assert_eq!(
        on_file(&env.events("sharepoint.rename_dropped").await, node),
        1
    );
    // The listing takes the delete from here, after its grace, as for any delete there.
    env.syncs_over(3).await;
    assert!(env.binned(node).await);
}

#[tokio::test]
async fn files_added_to_a_folder_deleted_there_recreate_it() {
    let env = Env::new().await;
    let folder = env.fake.add_folder(&env.drive, &env.root, "Inbox").unwrap();
    env.sync().await;
    let folder_node = env.child(env.library, "Inbox").await;

    let node = env
        .upload(folder_node, "new.txt", b"added here", false)
        .await;
    assert!(env.fake.delete(&env.drive, &folder));
    env.drain().await;

    let new_folder = env
        .fake
        .child(&env.drive, &env.root, "Inbox")
        .expect("the folder was made again");
    assert_ne!(new_folder, folder);
    let id = env
        .fake
        .child(&env.drive, &new_folder, "new.txt")
        .expect("the file went into it");
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"added here");
    assert!(env.queue().await.is_empty());
    assert!(!env.events("sharepoint.recreated").await.is_empty());

    env.sync().await;
    assert_eq!(env.child(env.library, "Inbox").await, folder_node);
    assert_eq!(env.child(folder_node, "new.txt").await, node);
}

#[tokio::test]
async fn files_added_to_a_folder_deleted_there_survive_a_listing() {
    let env = Env::new().await;
    let folder = env.fake.add_folder(&env.drive, &env.root, "Inbox").unwrap();
    // A listing that finds nothing at all changes nothing: another file keeps it honest.
    env.fake
        .add_file(&env.drive, &env.root, "keep.txt", b"keep")
        .unwrap();
    env.sync().await;
    let folder_node = env.child(env.library, "Inbox").await;

    let node = env
        .upload(folder_node, "new.txt", b"added here", false)
        .await;
    assert!(env.fake.delete(&env.drive, &folder));
    // The listing comes first: the folder holds a change waiting to go, so it stays.
    env.sync().await;
    assert_eq!(env.find(env.library, "Inbox").await, Some(folder_node));
    assert_eq!(env.find(folder_node, "new.txt").await, Some(node));
    env.drain().await;

    let new_folder = env
        .fake
        .child(&env.drive, &env.root, "Inbox")
        .expect("the folder was made again");
    let id = env
        .fake
        .child(&env.drive, &new_folder, "new.txt")
        .expect("the file went into it");
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"added here");
    env.sync().await;
    assert_eq!(env.child(folder_node, "new.txt").await, node);
}

#[tokio::test]
async fn same_name_used_there_takes_number_two() {
    let env = Env::new().await;
    env.sync().await;
    let node = env.upload(env.library, "report.txt", b"ours", false).await;
    env.fake
        .add_file(&env.drive, &env.root, "report.txt", b"theirs")
        .unwrap();
    env.drain().await;

    let ours = env
        .fake
        .child(&env.drive, &env.root, "report (2).txt")
        .expect("ours took the next name");
    assert_eq!(env.fake.content(&env.drive, &ours).unwrap(), b"ours");
    assert_eq!(env.child(env.library, "report (2).txt").await, node);
    env.sync().await;
    assert_eq!(
        env.names(env.library).await,
        ["report (2).txt", "report.txt"]
    );
}

#[tokio::test]
async fn own_write_echo_is_not_an_outside_change() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.docx", b"original")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.docx").await;
    env.read(node).await;

    // SharePoint answers the write with another hash than the listing later shows, as it does
    // when it rewrites an Office file.
    env.fake.rewrite_next_upload();
    env.upload(env.library, "a.docx", b"ours", true).await;
    env.drain().await;
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"ours");
    env.sync().await;

    let versions = env.versions(node).await;
    assert!(
        versions.iter().all(|v| !v.covered
            && v.reason != VersionReason::Covered
            && v.reason != VersionReason::Replaced),
        "{versions:?}"
    );
    assert!(env.events("sharepoint.covered").await.is_empty());
    // Still held as it was: nothing to fetch again.
    let item = env.db().external_item(node).await.unwrap().unwrap();
    assert_eq!(item.sha256, Some(sha(b"ours")));

    // A save after it is not covering anything either.
    env.upload(env.library, "a.docx", b"ours again", true).await;
    env.drain().await;
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"ours again");
    let versions = env.versions(node).await;
    assert!(versions.iter().all(|v| !v.covered), "{versions:?}");
}

#[tokio::test]
async fn lost_answer_of_our_write_is_not_covered() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;
    env.read(node).await;

    env.upload(env.library, "a.txt", b"ours, answer lost", true)
        .await;
    env.fake.lose_next_answer();
    let now = OffsetDateTime::now_utc();
    send_due(&env.state, now).await;
    assert_eq!(
        env.fake.content(&env.drive, &id).unwrap(),
        b"ours, answer lost"
    );
    let writes = env.fake.writes();
    // Tried again once the library is looked at again: SharePoint already has these bytes.
    send_due(&env.state, now + time::Duration::seconds(301)).await;
    assert!(env.queue().await.is_empty());
    assert_eq!(env.fake.writes(), writes, "nothing was sent twice");
    let versions = env.versions(node).await;
    assert!(versions.iter().all(|v| !v.covered), "{versions:?}");
    assert!(env.events("sharepoint.covered").await.is_empty());
}

#[tokio::test]
async fn edit_of_a_file_restricted_since_the_listing_is_held() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    env.sync().await;
    env.upload(env.library, "a.txt", b"ours", true).await;
    // Given its own permissions in SharePoint, with no listing since.
    assert!(env.fake.set_own_permissions(&env.drive, &id, true));
    let puts = env.sent("PUT");
    env.drain().await;

    assert_eq!(env.sent("PUT"), puts, "nothing written to it");
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"original");
    let queue = env.queue().await;
    let Queued::Content(write) = &queue[0].what else {
        panic!("{queue:?}");
    };
    assert_eq!(write.state, records::PendingState::Failed);
    assert!(
        write
            .error
            .as_deref()
            .is_some_and(|e| e.contains("its own permissions"))
    );
}

#[tokio::test]
async fn rename_and_delete_of_a_restricted_item_are_held() {
    let env = Env::new().await;
    let a = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"a")
        .unwrap();
    let b = env
        .fake
        .add_file(&env.drive, &env.root, "b.txt", b"b")
        .unwrap();
    env.sync().await;
    let a_node = env.child(env.library, "a.txt").await;
    let b_node = env.child(env.library, "b.txt").await;
    env.rename(a_node, "renamed.txt").await;
    env.delete(b_node).await;
    assert!(env.fake.set_own_permissions(&env.drive, &a, true));
    assert!(env.fake.set_own_permissions(&env.drive, &b, true));
    env.drain().await;

    assert_eq!(env.sent("PATCH"), 0);
    assert_eq!(env.sent("DELETE"), 0);
    assert!(env.fake.child(&env.drive, &env.root, "a.txt").is_some());
    assert!(env.fake.child(&env.drive, &env.root, "b.txt").is_some());
    let queue = env.queue().await;
    assert_eq!(queue.len(), 2, "{queue:?}");
    for entry in &queue {
        let Queued::Op { state, error, .. } = &entry.what else {
            panic!("{queue:?}");
        };
        assert_eq!(*state, EntryState::Failed);
        assert!(
            error
                .as_deref()
                .is_some_and(|e| e.contains("its own permissions"))
        );
    }
}

/// Review I1: SharePoint deletes a folder holding a file with a queued edit, and listings run
/// past their grace before the edit goes out. The folder is kept in ShareCraft, nothing goes to
/// its bin, and the edit makes the folder and the file again in SharePoint.
#[tokio::test]
async fn edited_file_survives_listings_after_its_folder_is_deleted_there() {
    let env = Env::new().await;
    let docs = env.fake.add_folder(&env.drive, &env.root, "Docs").unwrap();
    env.fake
        .add_file(&env.drive, &docs, "a.txt", b"original")
        .unwrap();
    env.fake
        .add_file(&env.drive, &env.root, "keep.txt", b"keep")
        .unwrap();
    env.sync().await;
    let docs_node = env.child(env.library, "Docs").await;
    let node = env.child(docs_node, "a.txt").await;
    env.read(node).await;

    env.upload(docs_node, "a.txt", b"edited here", true).await;
    assert!(env.fake.delete(&env.drive, &docs));
    env.syncs_over(3).await;
    assert!(!env.binned(docs_node).await, "the folder stays");
    assert!(!env.binned(node).await, "the edited file stays");
    assert!(env.queue().await.len() == 1, "{:?}", env.queue().await);

    env.drain().await;
    let new_docs = env
        .fake
        .child(&env.drive, &env.root, "Docs")
        .expect("the folder was made again");
    let id = env
        .fake
        .child(&env.drive, &new_docs, "a.txt")
        .expect("the file was made again");
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"edited here");
    assert!(env.queue().await.is_empty(), "{:?}", env.queue().await);
    assert_eq!(on_file(&env.events("sharepoint.recreated").await, node), 1);
    env.syncs_over(2).await;
    assert!(!env.binned(docs_node).await);
    assert_eq!(env.child(docs_node, "a.txt").await, node);
    assert_eq!(env.read(node).await, b"edited here");
}

/// Review I2: a write refused once with 412 (changed between the read and the write) starts
/// again from the top and goes.
#[tokio::test]
async fn one_412_is_tried_again_from_the_top() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;
    env.upload(env.library, "a.txt", b"ours", true).await;
    env.fake.answer_next_replaces(&[412]);
    send_due(&env.state, OffsetDateTime::now_utc()).await;

    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"ours");
    assert!(env.queue().await.is_empty(), "{:?}", env.queue().await);
    assert!(env.db().pending_write(node).await.unwrap().is_none());
}

/// Review I2: a second 412 in a row defers the entry 30 seconds; it is not failed.
#[tokio::test]
async fn two_412s_defer_the_entry_thirty_seconds() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    env.sync().await;
    env.upload(env.library, "a.txt", b"ours", true).await;
    env.fake.answer_next_replaces(&[412, 412]);
    let now = OffsetDateTime::now_utc();
    send_due(&env.state, now).await;

    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"original");
    let queue = env.queue().await;
    let Queued::Content(write) = &queue[0].what else {
        panic!("{queue:?}");
    };
    assert_ne!(write.state, records::PendingState::Failed, "{write:?}");
    let next = write.next_try_at.expect("deferred");
    assert!(next >= now + time::Duration::seconds(29), "{next} {now}");
    assert!(next <= now + time::Duration::seconds(31), "{next} {now}");
    // Not before then; then it goes.
    send_due(&env.state, now + time::Duration::seconds(20)).await;
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"original");
    send_due(&env.state, now + time::Duration::seconds(31)).await;
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"ours");
    assert!(env.queue().await.is_empty());
}

/// Review I2: an item deleted between the second read and its write is made again, as when it
/// was gone at the first read, not failed.
#[tokio::test]
async fn gone_on_the_second_try_is_made_again() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;
    env.upload(env.library, "a.txt", b"ours", true).await;
    env.fake.answer_next_replaces(&[412, 404]);
    send_due(&env.state, OffsetDateTime::now_utc()).await;

    assert!(env.fake.content(&env.drive, &id).is_none(), "deleted there");
    let new_id = env
        .fake
        .child(&env.drive, &env.root, "a.txt")
        .expect("made again");
    assert_ne!(new_id, id);
    assert_eq!(env.fake.content(&env.drive, &new_id).unwrap(), b"ours");
    assert!(env.queue().await.is_empty(), "{:?}", env.queue().await);
    let item = env.db().source_item_of(node).await.unwrap().unwrap();
    assert_eq!(item.remote_id.as_deref(), Some(new_id.as_str()));
    assert_eq!(on_file(&env.events("sharepoint.recreated").await, node), 1);
}

/// The state of fix round 2: a file with a queued edit is in ShareCraft's bin and gone in
/// SharePoint, its edit still queued (put back as it was), with or without its delete queued.
/// Answers the file's node.
async fn edit_left_in_the_bin(env: &Env, keep_delete: bool) -> NodeId {
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"original")
        .unwrap();
    env.fake
        .add_file(&env.drive, &env.root, "keep.txt", b"keep")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;
    env.read(node).await;
    env.upload(env.library, "a.txt", b"edited here", true).await;
    let edit = env.queue().await.remove(0);
    env.delete(node).await;
    assert!(env.fake.delete(&env.drive, &id));
    assert!(
        env.db().requeue(&edit).await.unwrap(),
        "the edit is put back"
    );
    if !keep_delete {
        let deletes: Vec<i64> = env
            .queue()
            .await
            .iter()
            .filter(|e| matches!(e.what, Queued::Op { .. }))
            .map(|e| e.seq)
            .collect();
        assert_eq!(deletes.len(), 1);
        env.db().drop_entries(&deletes).await.unwrap();
    }
    node
}

/// Fix round 2: an edit followed by the person's own delete is superseded by it: withdrawn, not
/// failed, and nothing is made again in SharePoint.
#[tokio::test]
async fn edit_of_a_file_deleted_here_goes_with_its_queued_delete() {
    let env = Env::new().await;
    let node = edit_left_in_the_bin(&env, true).await;
    env.drain().await;

    assert!(env.queue().await.is_empty(), "{:?}", env.queue().await);
    assert!(env.fake.child(&env.drive, &env.root, "a.txt").is_none());
    assert!(env.binned(node).await);
    assert!(env.events("sharepoint.recreated").await.is_empty());
}

/// Fix round 2: an edit of a file binned in ShareCraft with no delete queued (a listing binned
/// it) is never withdrawn quietly: it fails, for a person to restore the file or discard it.
#[tokio::test]
async fn edit_of_a_file_binned_without_a_delete_fails_for_a_person() {
    let env = Env::new().await;
    let node = edit_left_in_the_bin(&env, false).await;
    env.drain().await;

    let queue = env.queue().await;
    assert_eq!(queue.len(), 1, "{queue:?}");
    let Queued::Content(write) = &queue[0].what else {
        panic!("{queue:?}");
    };
    assert_eq!(write.node, node);
    assert_eq!(write.state, records::PendingState::Failed);
    assert!(
        write
            .error
            .as_deref()
            .is_some_and(|e| e.contains("is in the bin")),
        "{write:?}"
    );
    assert!(env.fake.child(&env.drive, &env.root, "a.txt").is_none());
}
