//! Structure changes in a read-and-write SharePoint library: a new folder, a rename or move, a
//! copy, a delete, a restore from ShareCraft's bin and a purge are made in ShareCraft at once
//! and queued; the queue worker sends them in order. A name SharePoint already has is numbered
//! `(2)` to `(20)`, and the item renamed in ShareCraft to match. Against the fake Graph only;
//! every id and secret here is made up.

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

use collab_core::ids::NodeId;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Config, FakeGraph};
use records::{AwayReason, NewGraphState, NewSource, SourceKind, SourceMode, VersionReason};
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

    /// The live child of `parent` called `name`.
    async fn child(&self, parent: NodeId, name: &str) -> NodeId {
        self.db()
            .live_children(parent)
            .await
            .unwrap()
            .into_iter()
            .find(|node| node.name == name)
            .unwrap_or_else(|| panic!("no node called {name}"))
            .id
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

    /// Uploads the new file `name` into `parent`; its node.
    async fn upload(&self, parent: NodeId, name: &str, bytes: &[u8]) -> NodeId {
        let parent = parent.0.to_string();
        let response = self
            .server
            .http(Some(&self.admin))
            .post(self.server.url("/api/docs/upload"))
            .query(&[("parent", parent.as_str()), ("name", name)])
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap();
        let (status, body) = answer(response).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        NodeId(body["id"].as_str().unwrap().parse().unwrap())
    }

    /// Makes the folder `name` in `parent` through the route; its node.
    async fn new_folder(&self, parent: NodeId, name: &str) -> NodeId {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/api/nodes/{}/children", parent.0),
                Some(json!({ "kind": "folder", "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        NodeId(body["id"].as_str().unwrap().parse().unwrap())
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

    /// Sends the queue until nothing more goes; how many entries were acted on.
    async fn drain(&self) -> usize {
        let later = OffsetDateTime::now_utc() + time::Duration::seconds(60);
        let mut acted = 0;
        for _ in 0..20 {
            let now = send_due(&self.state, later).await;
            if now == 0 {
                break;
            }
            acted += now;
        }
        acted
    }

    async fn queue_len(&self) -> usize {
        self.db()
            .sharepoint_queue(self.library)
            .await
            .unwrap()
            .len()
    }

    /// Requests of `method` the fake answered 2xx whose path ends with `tail`.
    fn requests(&self, method: &str, tail: &str) -> usize {
        self.fake
            .log()
            .iter()
            .filter(|e| e.method == method && e.path.ends_with(tail) && e.status < 300)
            .count()
    }

    fn patches(&self) -> usize {
        self.fake
            .log()
            .iter()
            .filter(|e| e.method == "PATCH" && e.status < 300)
            .count()
    }

    /// Purges the bin entry `entry`: to the second stage, then out of the bin.
    async fn purge(&self, entry: NodeId) {
        for _ in 0..2 {
            let (status, body) = self
                .call(Method::DELETE, &format!("/api/bin/{}", entry.0), None)
                .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        }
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

#[tokio::test]
async fn new_folder_then_file_inside_goes_out_in_order() {
    let env = Env::new().await;
    env.sync().await;
    let writes = env.fake.writes();
    let folder = env.new_folder(env.library, "Reports").await;
    let file = env.upload(folder, "q1.txt", b"first quarter").await;
    // Made in ShareCraft at once; nothing sent in the request.
    assert_eq!(env.names(folder).await, ["q1.txt"]);
    assert_eq!(env.fake.writes(), writes);
    let tracked = env.db().source_item_of(folder).await.unwrap().unwrap();
    assert_eq!(tracked.remote_id, None, "not in SharePoint yet");

    env.drain().await;
    let folder_id = env
        .fake
        .child(&env.drive, &env.root, "Reports")
        .expect("the folder was made");
    let file_id = env
        .fake
        .child(&env.drive, &folder_id, "q1.txt")
        .expect("the file was made inside it");
    assert_eq!(
        env.fake.content(&env.drive, &file_id).unwrap(),
        b"first quarter"
    );
    let log = env.fake.log();
    let made = log
        .iter()
        .position(|e| e.method == "POST" && e.path.ends_with("/children") && e.status < 300)
        .unwrap();
    let sent = log
        .iter()
        .position(|e| e.method == "PUT" && e.path.ends_with("/content") && e.status < 300)
        .unwrap();
    assert!(made < sent, "the folder goes before the file inside it");
    let tracked = env.db().source_item_of(folder).await.unwrap().unwrap();
    assert_eq!(tracked.remote_id.as_deref(), Some(folder_id.as_str()));
    let tracked = env.db().source_item_of(file).await.unwrap().unwrap();
    assert_eq!(tracked.remote_id.as_deref(), Some(file_id.as_str()));
    assert_eq!(env.queue_len().await, 0);
}

#[tokio::test]
async fn rename_and_move_by_id() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "a.txt", b"alpha")
        .unwrap();
    let dest_id = env.fake.add_folder(&env.drive, &env.root, "dest").unwrap();
    env.sync().await;
    let node = env.child(env.library, "a.txt").await;
    let dest = env.child(env.library, "dest").await;

    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", node.0),
            Some(json!({ "name": "b.txt", "parent": dest.0.to_string() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "b.txt");
    assert_eq!(body["parent"], dest.0.to_string());
    assert_eq!(env.patches(), 0, "nothing is sent in the request");
    let tracked = env.db().source_item_of(node).await.unwrap().unwrap();
    assert_eq!(tracked.repository_path, "dest/b.txt");

    env.drain().await;
    assert_eq!(
        env.fake.child(&env.drive, &dest_id, "b.txt"),
        Some(id.clone())
    );
    assert!(env.fake.child(&env.drive, &env.root, "a.txt").is_none());
    assert_eq!(env.patches(), 1, "one PATCH by id for name and parent");
    assert_eq!(env.queue_len().await, 0);
    // A listing afterwards agrees: the same node, nothing new.
    env.sync().await;
    assert_eq!(env.child(dest, "b.txt").await, node);
    assert_eq!(env.names(env.library).await, ["dest"]);
}

#[tokio::test]
async fn case_only_rename_goes_out_as_one_patch() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "report.txt", b"the report")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "report.txt").await;
    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", node.0),
            Some(json!({ "name": "Report.txt" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    env.drain().await;
    assert_eq!(env.patches(), 1);
    assert_eq!(
        env.fake.child(&env.drive, &env.root, "Report.txt"),
        Some(id)
    );
    assert!(
        env.fake
            .child(&env.drive, &env.root, "Report (2).txt")
            .is_none()
    );
    assert_eq!(env.queue_len().await, 0);
    env.sync().await;
    assert_eq!(env.names(env.library).await, ["Report.txt"]);
}

#[tokio::test]
async fn rename_of_unsent_file_is_folded_into_its_create() {
    let env = Env::new().await;
    env.sync().await;
    let node = env.upload(env.library, "draft.txt", b"draft bytes").await;
    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", node.0),
            Some(json!({ "name": "final.txt" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    env.drain().await;
    assert_eq!(env.patches(), 0, "the create took the new name");
    let id = env
        .fake
        .child(&env.drive, &env.root, "final.txt")
        .expect("made under its new name");
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"draft bytes");
    assert!(env.fake.child(&env.drive, &env.root, "draft.txt").is_none());
    assert_eq!(env.queue_len().await, 0);
}

#[tokio::test]
async fn folder_move_is_one_call_whatever_its_size() {
    let env = Env::new().await;
    let big = env.fake.add_folder(&env.drive, &env.root, "big").unwrap();
    for n in 0..1500 {
        env.fake
            .add_file(&env.drive, &big, &format!("f{n:04}.txt"), b"x")
            .unwrap();
    }
    let dest_id = env.fake.add_folder(&env.drive, &env.root, "dest").unwrap();
    env.sync().await;
    let folder = env.child(env.library, "big").await;
    let dest = env.child(env.library, "dest").await;
    let inside = env.child(folder, "f0042.txt").await;

    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", folder.0),
            Some(json!({ "parent": dest.0.to_string() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tracked = env.db().source_item_of(inside).await.unwrap().unwrap();
    assert_eq!(tracked.repository_path, "dest/big/f0042.txt");

    let writes = env.fake.writes();
    env.drain().await;
    assert_eq!(env.fake.writes(), writes + 1, "one call moves the folder");
    assert_eq!(env.patches(), 1);
    assert_eq!(env.fake.child(&env.drive, &dest_id, "big"), Some(big));
    assert_eq!(env.queue_len().await, 0);
}

#[tokio::test]
async fn copy_is_queued_as_new_items_with_bytes() {
    let env = Env::new().await;
    let src = env.fake.add_folder(&env.drive, &env.root, "src").unwrap();
    env.fake
        .add_file(&env.drive, &src, "a.txt", b"alpha")
        .unwrap();
    env.fake
        .add_file(&env.drive, &src, "b.txt", b"beta")
        .unwrap();
    env.sync().await;
    let folder = env.child(env.library, "src").await;

    let writes = env.fake.writes();
    let (status, body) = env
        .call(
            Method::POST,
            &format!("/api/nodes/{}/copy", folder.0),
            Some(json!({ "parent": env.library.0.to_string(), "name": "copy" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let copy = NodeId(body["node"]["id"].as_str().unwrap().parse().unwrap());
    assert_ne!(copy, folder);
    assert_eq!(env.names(copy).await, ["a.txt", "b.txt"]);
    assert_eq!(env.fake.writes(), writes, "nothing is sent in the request");

    env.drain().await;
    let copy_id = env
        .fake
        .child(&env.drive, &env.root, "copy")
        .expect("the copy was made");
    assert_ne!(copy_id, src);
    for (name, bytes) in [("a.txt", b"alpha".as_slice()), ("b.txt", b"beta")] {
        let id = env.fake.child(&env.drive, &copy_id, name).unwrap();
        assert_eq!(env.fake.content(&env.drive, &id).unwrap(), bytes);
        let original = env.fake.child(&env.drive, &src, name).unwrap();
        assert_ne!(id, original, "a new item");
    }
    assert_eq!(env.queue_len().await, 0);
}

#[tokio::test]
async fn copy_of_unheld_file_while_away_is_refused() {
    let env = Env::new().await;
    env.fake
        .add_file(&env.drive, &env.root, "far.txt", b"never read")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "far.txt").await;
    env.db()
        .set_away(
            env.library,
            AwayReason::Unreachable,
            OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    let (status, body) = env
        .call(
            Method::POST,
            &format!("/api/nodes/{}/copy", node.0),
            Some(json!({ "parent": env.library.0.to_string(), "name": "near.txt" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_item_not_held");
    assert_eq!(
        env.names(env.library).await,
        ["far.txt"],
        "nothing was made"
    );
    assert_eq!(env.queue_len().await, 0);
}

#[tokio::test]
async fn delete_goes_to_sharepoint_recycle_bin_and_bytes_stay_in_ours() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "old.txt", b"old bytes")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "old.txt").await;
    assert_eq!(env.read(node).await, b"old bytes");

    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", node.0), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(env.names(env.library).await.is_empty());
    assert!(env.fake.child(&env.drive, &env.root, "old.txt").is_some());

    env.drain().await;
    assert!(env.fake.child(&env.drive, &env.root, "old.txt").is_none());
    assert_eq!(env.fake.recycle_bin(&env.drive), [id]);
    assert_eq!(env.requests("DELETE", ""), 1);
    let versions = env.db().versions_of(node).await.unwrap();
    let binned = versions
        .iter()
        .find(|v| v.reason == VersionReason::Binned)
        .unwrap_or_else(|| panic!("no binned version: {versions:?}"));
    assert_eq!(binned.sha256, Some(BlobRef::of(b"old bytes").sha256));
    assert_eq!(env.queue_len().await, 0);
    // A listing afterwards brings nothing back.
    env.sync().await;
    assert!(env.names(env.library).await.is_empty());
}

#[tokio::test]
async fn restore_makes_a_new_sharepoint_item() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "back.txt", b"come back")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "back.txt").await;
    env.read(node).await;
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", node.0), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    env.drain().await;
    assert_eq!(env.fake.recycle_bin(&env.drive), std::slice::from_ref(&id));

    let (status, body) = env
        .call(Method::POST, &format!("/api/bin/{}/restore", node.0), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(env.names(env.library).await, ["back.txt"]);
    env.drain().await;
    let new_id = env
        .fake
        .child(&env.drive, &env.root, "back.txt")
        .expect("made again in SharePoint");
    assert_ne!(new_id, id, "a new SharePoint item");
    assert_eq!(
        env.fake.recycle_bin(&env.drive),
        [id],
        "the old one stays there"
    );
    assert_eq!(env.fake.content(&env.drive, &new_id).unwrap(), b"come back");
    let tracked = env.db().source_item_of(node).await.unwrap().unwrap();
    assert_eq!(tracked.remote_id.as_deref(), Some(new_id.as_str()));
    assert_eq!(env.queue_len().await, 0);
    env.sync().await;
    assert_eq!(env.child(env.library, "back.txt").await, node);
}

#[tokio::test]
async fn purge_drops_held_bytes_and_versions() {
    let env = Env::new().await;
    env.fake
        .add_file(&env.drive, &env.root, "gone.txt", b"gone bytes")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "gone.txt").await;
    env.read(node).await;
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", node.0), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    env.drain().await;
    assert!(!env.db().versions_of(node).await.unwrap().is_empty());

    env.purge(node).await;
    assert!(env.db().versions_of(node).await.unwrap().is_empty());
    assert!(env.db().source_item_of(node).await.unwrap().is_none());
    let holding = env.db().holding(env.library).await.unwrap();
    assert_eq!(holding.version_bytes, 0, "nothing is kept of it");
}

/// Controller ruling R5: a delete made while the library is away, purged from ShareCraft's
/// bin before it is sent, still reaches SharePoint, and nothing is left stuck.
#[tokio::test]
async fn delete_while_away_then_purge_still_reaches_sharepoint() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "away.txt", b"away bytes")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "away.txt").await;
    env.read(node).await;
    env.db()
        .set_away(
            env.library,
            AwayReason::Unreachable,
            OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", node.0), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    env.purge(node).await;
    assert_eq!(env.drain().await, 0, "nothing goes while away");

    env.db().clear_away(env.library).await.unwrap();
    env.drain().await;
    assert!(env.fake.child(&env.drive, &env.root, "away.txt").is_none());
    assert_eq!(env.fake.recycle_bin(&env.drive), [id]);
    assert_eq!(env.queue_len().await, 0, "nothing is stuck");
    assert!(env.db().source_item_of(node).await.unwrap().is_none());
    assert!(env.db().versions_of(node).await.unwrap().is_empty());
}

#[tokio::test]
async fn taken_name_is_numbered_and_renamed_here() {
    let env = Env::new().await;
    env.sync().await;
    let node = env.upload(env.library, "clash.txt", b"ours").await;
    let folder = env.new_folder(env.library, "Shared").await;
    // Meanwhile someone makes both names in SharePoint.
    let theirs = env
        .fake
        .add_file(&env.drive, &env.root, "clash.txt", b"theirs")
        .unwrap();
    let their_folder = env
        .fake
        .add_folder(&env.drive, &env.root, "Shared")
        .unwrap();

    env.drain().await;
    let ours = env
        .fake
        .child(&env.drive, &env.root, "clash (2).txt")
        .expect("ours went out numbered");
    assert_eq!(env.fake.content(&env.drive, &ours).unwrap(), b"ours");
    assert_eq!(env.fake.content(&env.drive, &theirs).unwrap(), b"theirs");
    let our_folder = env
        .fake
        .child(&env.drive, &env.root, "Shared (2)")
        .expect("our folder went out numbered");
    assert_ne!(our_folder, their_folder);
    let renamed = env.db().node(node).await.unwrap().unwrap();
    assert_eq!(renamed.name, "clash (2).txt", "renamed here to match");
    let renamed = env.db().node(folder).await.unwrap().unwrap();
    assert_eq!(renamed.name, "Shared (2)");
    assert_eq!(env.queue_len().await, 0);
}

/// Review I1: a move into a folder that is deleted before the move is sent never holds the
/// queue back: the item moved out again, so only what still matters goes out.
#[tokio::test]
async fn move_into_a_folder_deleted_before_it_is_sent_never_stalls_the_queue() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "x.txt", b"x bytes")
        .unwrap();
    env.sync().await;
    let x = env.child(env.library, "x.txt").await;
    let folder = env.new_folder(env.library, "F").await;
    for parent in [folder, env.library] {
        let (status, body) = env
            .call(
                Method::PATCH,
                &format!("/api/nodes/{}", x.0),
                Some(json!({ "parent": parent.0.to_string() })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", folder.0), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    // A structure change made after it must go too.
    env.new_folder(env.library, "After").await;

    env.drain().await;
    assert_eq!(env.queue_len().await, 0, "nothing is stuck");
    assert_eq!(env.fake.child(&env.drive, &env.root, "x.txt"), Some(id));
    assert!(env.fake.child(&env.drive, &env.root, "F").is_none());
    assert!(env.fake.child(&env.drive, &env.root, "After").is_some());
}

/// Review I1, followed by a restore of the folder: its create comes after the move into it,
/// and both go out.
#[tokio::test]
async fn move_into_a_deleted_folder_then_its_restore_both_go_out() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "x.txt", b"x bytes")
        .unwrap();
    env.sync().await;
    let x = env.child(env.library, "x.txt").await;
    let folder = env.new_folder(env.library, "F").await;
    for parent in [folder, env.library] {
        let (status, body) = env
            .call(
                Method::PATCH,
                &format!("/api/nodes/{}", x.0),
                Some(json!({ "parent": parent.0.to_string() })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", folder.0), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = env
        .call(
            Method::POST,
            &format!("/api/bin/{}/restore", folder.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    env.drain().await;
    assert_eq!(env.queue_len().await, 0, "nothing is stuck");
    assert_eq!(env.fake.child(&env.drive, &env.root, "x.txt"), Some(id));
    let made = env
        .fake
        .child(&env.drive, &env.root, "F")
        .expect("the restored folder was made");
    let tracked = env.db().source_item_of(folder).await.unwrap().unwrap();
    assert_eq!(tracked.remote_id.as_deref(), Some(made.as_str()));
}

/// Review I2: a restore made while the item's delete is being sent takes the delete as sent,
/// and the item is made again as a new SharePoint item; the next listing keeps it.
#[tokio::test]
async fn restore_while_its_delete_is_being_sent_makes_a_new_item() {
    let env = Env::new().await;
    let id = env
        .fake
        .add_file(&env.drive, &env.root, "race.txt", b"race bytes")
        .unwrap();
    env.sync().await;
    let node = env.child(env.library, "race.txt").await;
    env.read(node).await;
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", node.0), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // The delete is claimed and paused just before it is sent.
    let (reached, release) = server::sharepoint_queue::hold_next_delete_for_tests(env.library);
    let state = env.state.clone();
    let later = OffsetDateTime::now_utc() + time::Duration::seconds(60);
    let sender = tokio::spawn(async move { send_due(&state, later).await });
    reached.notified().await;
    let (status, body) = env
        .call(Method::POST, &format!("/api/bin/{}/restore", node.0), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    release.notify_one();
    sender.await.unwrap();

    env.drain().await;
    assert_eq!(env.queue_len().await, 0);
    assert_eq!(env.fake.recycle_bin(&env.drive), std::slice::from_ref(&id));
    let new_id = env
        .fake
        .child(&env.drive, &env.root, "race.txt")
        .expect("made again in SharePoint");
    assert_ne!(new_id, id);
    assert_eq!(
        env.fake.content(&env.drive, &new_id).unwrap(),
        b"race bytes"
    );
    let tracked = env.db().source_item_of(node).await.unwrap().unwrap();
    assert_eq!(tracked.remote_id.as_deref(), Some(new_id.as_str()));
    env.sync().await;
    assert_eq!(env.child(env.library, "race.txt").await, node);
}

/// Re-review: a folder create that fails for good holds back only what goes into it. A move into
/// it stays queued (held, not failed); an unrelated rename made after it still goes out.
#[tokio::test]
async fn failed_folder_create_holds_back_only_what_goes_into_it() {
    let env = Env::new().await;
    let x_id = env
        .fake
        .add_file(&env.drive, &env.root, "x.txt", b"x bytes")
        .unwrap();
    let y_id = env
        .fake
        .add_file(&env.drive, &env.root, "y.txt", b"y bytes")
        .unwrap();
    env.sync().await;
    let x = env.child(env.library, "x.txt").await;
    let y = env.child(env.library, "y.txt").await;
    // SharePoint refuses names with `_vti_` in them, so this create fails for good.
    let folder = env.new_folder(env.library, "bad_vti_folder").await;
    env.drain().await;
    let failed = |queue: &[records::QueueEntry], node: NodeId| {
        queue.iter().any(|e| {
            e.node == node
                && matches!(
                    e.what,
                    records::Queued::Op {
                        state: records::EntryState::Failed,
                        ..
                    }
                )
        })
    };
    let queue = env.db().sharepoint_queue(env.library).await.unwrap();
    assert!(failed(&queue, folder), "the folder create failed");

    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", x.0),
            Some(json!({ "parent": folder.0.to_string() })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", y.0),
            Some(json!({ "name": "y renamed.txt" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    env.drain().await;
    assert_eq!(
        env.fake.child(&env.drive, &env.root, "y renamed.txt"),
        Some(y_id),
        "the unrelated rename went out"
    );
    assert_eq!(
        env.fake.child(&env.drive, &env.root, "x.txt"),
        Some(x_id),
        "the move into the failed folder did not"
    );
    let queue = env.db().sharepoint_queue(env.library).await.unwrap();
    assert!(
        queue.iter().any(|e| e.node == x),
        "the move is still queued"
    );
    assert!(!failed(&queue, x), "the move is held, not failed");
    assert!(failed(&queue, folder));
}
