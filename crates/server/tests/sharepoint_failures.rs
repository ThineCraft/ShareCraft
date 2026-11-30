//! A change SharePoint refuses for good, in a read-and-write SharePoint library: it fails with
//! its reason and holds back only what depends on it (later changes of the same item, and what
//! goes into a folder whose create failed); everything else goes out. Retry sends it, then its
//! dependents; Discard asks first, naming how many dependents go with it, and undoes them all in
//! ShareCraft. A file given permissions of its own in SharePoint (so hidden) is held as failed,
//! never written. Against the fake Graph only; every id and secret here is made up.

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
use records::{
    EntryState, NewGraphState, NewSource, PendingState, Principal, QueueEntry, Queued, SourceKind,
    SourceMode,
};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::sharepoint_queue::send_due;
use server::source_sync::sync_once;
use time::OffsetDateTime;
use uuid::Uuid;

const BAD_NAME: &str = "SharePoint does not allow that name.";
const TOO_LARGE: &str = "The file is larger than SharePoint allows.";
const RESTRICTED: &str = "This file now has its own permissions in SharePoint, so ShareCraft did \
                          not write to it. An owner can discard the change or save it elsewhere.";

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

    fn file(&self, name: &str, bytes: &[u8]) -> String {
        self.fake
            .add_file(&self.drive, &self.root, name, bytes)
            .unwrap()
    }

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

    async fn doc(&self, node: NodeId) -> Value {
        let (status, body) = self
            .call(Method::GET, &format!("/api/docs/{}", node.0), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Uploads `name` into `parent`, replacing a file of that name when `replace`; its node.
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

    async fn patch(&self, node: NodeId, change: Value) {
        let (status, body) = self
            .call(
                Method::PATCH,
                &format!("/api/nodes/{}", node.0),
                Some(change),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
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

    async fn queue(&self) -> Vec<QueueEntry> {
        self.db().sharepoint_queue(self.library).await.unwrap()
    }

    fn writes_path(&self, node: NodeId) -> String {
        format!("/api/libraries/{}/source/writes/{}", self.library.0, node.0)
    }

    /// A person with `role` on the library.
    async fn person(&self, name: &str, role: &str) -> TestUser {
        let user = self.server.user(name).await;
        self.db()
            .set_node_access(
                self.admin.id,
                self.library,
                Principal::User(user.id),
                Some(role),
            )
            .await
            .unwrap();
        user
    }

    async fn events_of(&self, kind: &str) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + common::TIMEOUT;
        loop {
            let found = self.db().events_of_kind(kind).await.unwrap();
            if !found.is_empty() {
                return found.into_iter().map(|e| e.detail).collect();
            }
            assert!(tokio::time::Instant::now() < deadline, "no {kind} event");
            tokio::time::sleep(Duration::from_millis(20)).await;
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

/// The state and reason of each entry of `node`, in order: `failed` with its error, `waiting`,
/// or `ready` (a content change that is neither).
fn entries_of(queue: &[QueueEntry], node: NodeId) -> Vec<(&'static str, Option<String>)> {
    queue
        .iter()
        .filter(|e| e.node == node)
        .map(|e| match &e.what {
            Queued::Content(write) => match write.state {
                PendingState::Failed => ("failed", write.error.clone()),
                PendingState::Waiting => ("waiting", write.waiting.clone()),
                _ => ("ready", None),
            },
            Queued::Op { state, error, .. } => match state {
                EntryState::Failed => ("failed", error.clone()),
                EntryState::Waiting => ("waiting", error.clone()),
                EntryState::Ready => ("ready", None),
            },
        })
        .collect()
}

/// Four changes, the first of which fails for good: a folder SharePoint refuses the name of
/// (`_vti_`), a new file in it, a folder in it, and the file `x.txt` moved into it. Answers the
/// folder and the three items.
async fn four_changes(env: &Env) -> (NodeId, NodeId, NodeId, NodeId) {
    env.file("x.txt", b"x bytes");
    env.sync().await;
    let x = env.child(env.library, "x.txt").await;
    let folder = env.new_folder(env.library, "bad_vti_folder").await;
    let inside = env.upload(folder, "inside.txt", b"inside", false).await;
    let sub = env.new_folder(folder, "Sub").await;
    env.patch(x, json!({ "parent": folder.0.to_string() }))
        .await;
    env.drain().await;
    let queue = env.queue().await;
    assert_eq!(
        entries_of(&queue, folder),
        [("failed", Some(BAD_NAME.to_owned()))]
    );
    for node in [inside, sub, x] {
        assert_eq!(
            entries_of(&queue, node),
            [("ready", None)],
            "held, not failed"
        );
    }
    (folder, inside, sub, x)
}

/// Review Focus: names ShareCraft allows but SharePoint forbids. A new file `.lock` and a
/// rename to a `_vti_` name fail, each with its reason; a later save of the renamed file is held
/// behind its rename; an unrelated save goes out. A trailing dot is refused by ShareCraft itself,
/// before anything is queued.
#[tokio::test]
async fn forbidden_name_fails_only_its_entry_and_dependents() {
    let env = Env::new().await;
    let a_id = env.file("a.txt", b"a in sharepoint");
    let b_id = env.file("b.txt", b"b in sharepoint");
    env.sync().await;
    let a = env.child(env.library, "a.txt").await;

    let notes = env.upload(env.library, ".lock", b"lock notes", false).await;
    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", a.0),
            Some(json!({ "name": "draft." })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_name");
    assert!(
        env.queue().await.iter().all(|e| e.node != a),
        "nothing queued"
    );
    env.patch(a, json!({ "name": "draft_vti_.txt" })).await;
    env.upload(env.library, "draft_vti_.txt", b"a edited", true)
        .await;
    env.upload(env.library, "b.txt", b"b edited", true).await;

    env.drain().await;
    // The unrelated save went out.
    assert_eq!(env.fake.content(&env.drive, &b_id).unwrap(), b"b edited");
    // The two refused ones failed, each with its reason; nothing of them reached SharePoint.
    let queue = env.queue().await;
    assert_eq!(
        entries_of(&queue, notes),
        [("failed", Some(BAD_NAME.to_owned()))]
    );
    assert!(env.fake.child(&env.drive, &env.root, ".lock").is_none());
    assert_eq!(
        entries_of(&queue, a),
        [("failed", Some(BAD_NAME.to_owned())), ("ready", None)],
        "the rename failed; the save after it is held, not failed"
    );
    assert_eq!(
        env.fake.child(&env.drive, &env.root, "a.txt"),
        Some(a_id.clone())
    );
    assert_eq!(
        env.fake.content(&env.drive, &a_id).unwrap(),
        b"a in sharepoint"
    );
    assert_eq!(queue.len(), 3);
    let doc = env.doc(a).await;
    assert_eq!(doc["external"]["failed"], BAD_NAME, "{doc}");
    assert_eq!(doc["external"]["dependents"], 1, "{doc}");
    assert_eq!(doc["external"]["may_resolve"], true, "{doc}");
}

#[tokio::test]
async fn failed_folder_holds_back_everything_inside_only() {
    let env = Env::new().await;
    let x_id = env.file("x.txt", b"x bytes");
    let y_id = env.file("y.txt", b"y bytes");
    env.sync().await;
    let x = env.child(env.library, "x.txt").await;
    let y = env.child(env.library, "y.txt").await;
    let folder = env.new_folder(env.library, "bad_vti_folder").await;
    let inside = env.upload(folder, "inside.txt", b"inside", false).await;
    let sub = env.new_folder(folder, "Sub").await;
    let deep = env.upload(sub, "deep.txt", b"deep", false).await;
    env.patch(x, json!({ "parent": folder.0.to_string() }))
        .await;
    env.patch(y, json!({ "name": "y2.txt" })).await;
    let outside = env
        .upload(env.library, "outside.txt", b"outside", false)
        .await;

    env.drain().await;
    // What is outside the folder went out.
    assert_eq!(
        env.fake.child(&env.drive, &env.root, "y2.txt"),
        Some(y_id),
        "the unrelated rename went out"
    );
    let made = env
        .fake
        .child(&env.drive, &env.root, "outside.txt")
        .expect("the unrelated file was made");
    assert_eq!(env.fake.content(&env.drive, &made).unwrap(), b"outside");
    // Nothing of what goes into the folder did.
    assert!(
        env.fake
            .child(&env.drive, &env.root, "bad_vti_folder")
            .is_none()
    );
    assert_eq!(env.fake.child(&env.drive, &env.root, "x.txt"), Some(x_id));
    let queue = env.queue().await;
    assert_eq!(
        entries_of(&queue, folder),
        [("failed", Some(BAD_NAME.to_owned()))]
    );
    for node in [inside, sub, deep, x] {
        assert_eq!(
            entries_of(&queue, node),
            [("ready", None)],
            "held, not failed"
        );
    }
    assert!(entries_of(&queue, y).is_empty());
    assert!(entries_of(&queue, outside).is_empty());
    assert_eq!(queue.len(), 5);
}

#[tokio::test]
async fn retry_sends_the_entry_then_its_dependents() {
    let env = Env::new().await;
    let a_id = env.file("a.txt", b"small");
    env.sync().await;
    let a = env.child(env.library, "a.txt").await;
    env.fake.set_max_file_size(10);
    env.upload(env.library, "a.txt", b"twenty bytes, at least", true)
        .await;
    env.patch(a, json!({ "name": "a2.txt" })).await;
    env.drain().await;
    let queue = env.queue().await;
    assert_eq!(
        entries_of(&queue, a),
        [("failed", Some(TOO_LARGE.to_owned())), ("ready", None)]
    );
    assert_eq!(
        env.fake.child(&env.drive, &env.root, "a.txt"),
        Some(a_id.clone()),
        "the rename waits behind the failed save"
    );

    env.fake.set_max_file_size(1024 * 1024);
    let (status, body) = env
        .call(Method::POST, &format!("{}/retry", env.writes_path(a)), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    env.drain().await;
    assert!(env.queue().await.is_empty(), "both went");
    assert_eq!(
        env.fake.child(&env.drive, &env.root, "a2.txt"),
        Some(a_id.clone())
    );
    assert_eq!(
        env.fake.content(&env.drive, &a_id).unwrap(),
        b"twenty bytes, at least"
    );
    let log = env.fake.log();
    let put = log
        .iter()
        .position(|e| e.method == "PUT" && e.path.ends_with("/content") && e.status < 300)
        .expect("the save went");
    let patch = log
        .iter()
        .position(|e| e.method == "PATCH" && e.status < 300)
        .expect("the rename went");
    assert!(
        put < patch,
        "the failed entry first, then what depends on it"
    );
}

#[tokio::test]
async fn discard_asks_with_the_count_first() {
    let env = Env::new().await;
    let (folder, _, _, _) = four_changes(&env).await;
    let before = env.queue().await;
    let names = env.names(folder).await;
    assert_eq!(names, ["Sub", "inside.txt", "x.txt"]);

    for path in [
        env.writes_path(folder),
        format!("{}?dependents=2", env.writes_path(folder)),
    ] {
        let (status, body) = env.call(Method::DELETE, &path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "discard_has_dependents", "{body}");
        assert_eq!(body["count"], 3, "{body}");
    }
    // Nothing changed.
    assert_eq!(env.queue().await, before);
    assert_eq!(env.names(folder).await, names);
    assert_eq!(env.names(env.library).await, ["bad_vti_folder"]);
}

#[tokio::test]
async fn discard_with_count_undoes_all_here() {
    let env = Env::new().await;
    let (folder, inside, sub, x) = four_changes(&env).await;
    let x_id = env.fake.child(&env.drive, &env.root, "x.txt").unwrap();

    let (status, body) = env
        .call(
            Method::DELETE,
            &format!("{}?dependents=3", env.writes_path(folder)),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    // The tree as before the four changes.
    assert_eq!(env.names(env.library).await, ["x.txt"]);
    assert_eq!(env.child(env.library, "x.txt").await, x);
    for gone in [folder, inside, sub] {
        let node = env.db().node(gone).await.unwrap();
        assert!(node.is_none_or(|n| n.deleted), "{gone:?} is gone");
    }
    let tracked = env.db().source_item_of(x).await.unwrap().unwrap();
    assert_eq!(tracked.repository_path, "x.txt");
    assert!(env.queue().await.is_empty());
    let events = env.events_of("source.write_discarded").await;
    assert_eq!(events[0]["node"], folder.0.to_string());
    assert_eq!(events[0]["count"], 4);

    // Nothing goes to SharePoint, and a listing agrees.
    let writes = env.fake.writes();
    env.drain().await;
    assert_eq!(env.fake.writes(), writes);
    assert_eq!(env.fake.child(&env.drive, &env.root, "x.txt"), Some(x_id));
    env.sync().await;
    assert_eq!(env.names(env.library).await, ["x.txt"]);
    assert_eq!(env.child(env.library, "x.txt").await, x);
}

#[tokio::test]
async fn discard_by_someone_else_is_403() {
    let env = Env::new().await;
    let (folder, _, _, _) = four_changes(&env).await;
    let before = env.queue().await;
    let eve = env.person("Eve Editor", "editor").await;
    for (method, path) in [
        (
            Method::DELETE,
            format!("{}?dependents=3", env.writes_path(folder)),
        ),
        (Method::POST, format!("{}/retry", env.writes_path(folder))),
    ] {
        let (status, body) = call(&env.server, &eve, method, &path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    assert_eq!(env.queue().await, before);
    assert_eq!(env.names(folder).await, ["Sub", "inside.txt", "x.txt"]);
    // She is not told why it failed, nor offered the buttons.
    let (status, doc) = call(
        &env.server,
        &eve,
        Method::GET,
        &format!("/api/docs/{}", four_inside(&env, folder).await.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_ne!(doc["external"]["may_resolve"], true, "{doc}");
}

/// The new file inside the folder of [`four_changes`].
async fn four_inside(env: &Env, folder: NodeId) -> NodeId {
    env.child(folder, "inside.txt").await
}

#[tokio::test]
async fn too_large_for_sharepoint_fails_with_reason() {
    let env = Env::new().await;
    env.sync().await;
    env.fake.set_max_file_size(10);
    let big = env.upload(env.library, "big.bin", &[7; 11], false).await;
    let small = env.upload(env.library, "small.bin", &[7; 10], false).await;
    env.drain().await;
    let queue = env.queue().await;
    assert_eq!(
        entries_of(&queue, big),
        [("failed", Some(TOO_LARGE.to_owned()))]
    );
    assert!(entries_of(&queue, small).is_empty(), "the other one went");
    assert!(env.fake.child(&env.drive, &env.root, "big.bin").is_none());
    let doc = env.doc(big).await;
    assert_eq!(doc["writes"]["state"], "failed", "{doc}");
    assert_eq!(doc["external"]["failed"], TOO_LARGE, "{doc}");
    assert_eq!(doc["external"]["dependents"], 0, "{doc}");
}

/// Design section 7, last row: a file given permissions of its own in SharePoint while a save
/// of it waits (and so hidden, as the library does not show restricted items) is never written;
/// the save is held as failed, for an owner to discard or save elsewhere.
#[tokio::test]
async fn restricted_item_is_held_as_failed() {
    let env = Env::new().await;
    let id = env.file("secret.txt", b"before");
    let open = env.file("open.txt", b"open before");
    env.sync().await;
    let secret = env.child(env.library, "secret.txt").await;
    env.upload(env.library, "secret.txt", b"edited here", true)
        .await;
    env.upload(env.library, "open.txt", b"open edited", true)
        .await;
    assert!(env.fake.set_own_permissions(&env.drive, &id, true));
    env.sync().await;

    let writes = env.fake.writes();
    env.drain().await;
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"before");
    assert_eq!(env.fake.content(&env.drive, &open).unwrap(), b"open edited");
    assert_eq!(
        env.fake.writes(),
        writes + 1,
        "only the open file was written"
    );
    let queue = env.queue().await;
    assert_eq!(
        entries_of(&queue, secret),
        [("failed", Some(RESTRICTED.to_owned()))]
    );
    let events = env.events_of("sharepoint.restricted").await;
    assert_eq!(events[0]["node"], secret.0.to_string());
    // Never written, however often it is tried.
    env.drain().await;
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"before");
}

// ---- fix round 1: discard under the lock, and each kind of undo ----------------------------

/// A change made inside the failed folder while a discard is on its way to the lock: the first
/// count (3) matched the person's, but the count judged again under the lock is 4. The answer
/// names the new count, and nothing changes.
#[tokio::test]
async fn discard_count_changed_since_the_question_is_asked_again() {
    let env = Env::new().await;
    let (folder, _, _, _) = four_changes(&env).await;
    let (reached, release) = server::sharepoint_queue::hold_next_recount_for_tests(env.library);
    let request = env.server.http(Some(&env.admin)).delete(
        env.server
            .url(&format!("{}?dependents=3", env.writes_path(folder))),
    );
    let discard = tokio::spawn(async move {
        let response = request.send().await.unwrap();
        answer(response).await
    });
    reached.notified().await;
    env.upload(folder, "late.txt", b"late", false).await;
    let before = env.queue().await;
    release.notify_one();
    let (status, body) = discard.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "discard_has_dependents", "{body}");
    assert_eq!(body["count"], 4, "{body}");
    assert_eq!(env.queue().await, before);
    assert_eq!(
        env.names(folder).await,
        ["Sub", "inside.txt", "late.txt", "x.txt"]
    );
}

/// The old name of a refused rename is taken twenty times over: the undo is judged before
/// anything is withdrawn, so the discard is refused and the change stays queued as it was.
#[tokio::test]
async fn discard_refused_when_the_old_name_cannot_come_back() {
    let env = Env::new().await;
    env.file("a.txt", b"a bytes");
    env.sync().await;
    let a = env.child(env.library, "a.txt").await;
    env.patch(a, json!({ "name": "draft_vti_.txt" })).await;
    env.drain().await;
    for n in 1..=20 {
        let name = if n == 1 {
            "a.txt".to_owned()
        } else {
            format!("a ({n}).txt")
        };
        env.upload(env.library, &name, b"taken", false).await;
    }
    let before: Vec<QueueEntry> = env.queue().await;

    let (status, body) = env.call(Method::DELETE, &env.writes_path(a), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "name_taken", "{body}");
    assert_eq!(env.queue().await, before, "nothing withdrawn");
    assert_eq!(
        env.db().node(a).await.unwrap().unwrap().name,
        "draft_vti_.txt"
    );
}

/// An undo that still fails once its change was withdrawn (the old name was taken twenty times
/// over meanwhile) puts that change back in the queue as it was; what was undone before it
/// stays undone, and the answer says the discard stopped part way.
#[tokio::test]
async fn undo_that_fails_puts_its_change_back() {
    let env = Env::new().await;
    env.file("a.txt", b"a bytes");
    env.sync().await;
    let a = env.child(env.library, "a.txt").await;
    env.patch(a, json!({ "name": "draft_vti_.txt" })).await;
    env.upload(env.library, "draft_vti_.txt", b"a edited", true)
        .await;
    env.drain().await;
    let queue = env.queue().await;
    assert_eq!(
        entries_of(&queue, a),
        [("failed", Some(BAD_NAME.to_owned())), ("ready", None)]
    );
    let rename = queue
        .iter()
        .find(|e| e.node == a && matches!(e.what, Queued::Op { .. }))
        .unwrap()
        .clone();

    let (reached, release) = server::sharepoint_queue::hold_next_discard_for_tests(env.library);
    let request = env.server.http(Some(&env.admin)).delete(
        env.server
            .url(&format!("{}?dependents=1", env.writes_path(a))),
    );
    let discard = tokio::spawn(async move {
        let response = request.send().await.unwrap();
        answer(response).await
    });
    reached.notified().await;
    for n in 1..=20 {
        let name = if n == 1 {
            "a.txt".to_owned()
        } else {
            format!("a ({n}).txt")
        };
        env.upload(env.library, &name, b"taken", false).await;
    }
    release.notify_one();
    let (status, body) = discard.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "discard_incomplete", "{body}");
    assert_eq!(body["undone"], 1, "{body}");
    assert_eq!(body["left"], 1, "{body}");

    // The save was undone; the rename is back, exactly as it was, and the tree agrees with it.
    let queue = env.queue().await;
    let back: Vec<&QueueEntry> = queue.iter().filter(|e| e.node == a).collect();
    assert_eq!(back, [&rename]);
    assert!(env.db().pending_write(a).await.unwrap().is_none());
    assert_eq!(
        env.db().node(a).await.unwrap().unwrap().name,
        "draft_vti_.txt"
    );
    let tracked = env.db().source_item_of(a).await.unwrap().unwrap();
    assert_eq!(tracked.repository_path, "draft_vti_.txt");
}
/// A save that lands while a discard of the file's failed change is deciding restamps the
/// change: the discard withdraws nothing (404), the file is not deleted, and the newer save is
/// sent.
#[tokio::test]
async fn save_racing_a_discard_is_kept() {
    let env = Env::new().await;
    env.sync().await;
    env.fake.set_max_file_size(10);
    let node = env
        .upload(env.library, "n.txt", b"twenty bytes, at least", false)
        .await;
    env.drain().await;
    assert_eq!(
        entries_of(&env.queue().await, node),
        [("failed", Some(TOO_LARGE.to_owned()))]
    );

    let (reached, release) = server::sharepoint_queue::hold_next_discard_for_tests(env.library);
    let request = env
        .server
        .http(Some(&env.admin))
        .delete(env.server.url(&env.writes_path(node)));
    let discard = tokio::spawn(async move { request.send().await.unwrap().status() });
    reached.notified().await;
    env.upload(env.library, "n.txt", b"newer", true).await;
    release.notify_one();
    assert_eq!(discard.await.unwrap(), StatusCode::NOT_FOUND);

    assert_eq!(env.child(env.library, "n.txt").await, node, "not deleted");
    assert_eq!(entries_of(&env.queue().await, node), [("ready", None)]);
    env.fake.set_max_file_size(1024 * 1024);
    env.drain().await;
    let id = env
        .fake
        .child(&env.drive, &env.root, "n.txt")
        .expect("the newer save went out");
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"newer");
    assert!(env.queue().await.is_empty());
}

/// A delete waiting in SharePoint (the file is checked out there) is discarded by restoring the
/// file from ShareCraft's bin; SharePoint keeps the same item.
#[tokio::test]
async fn discard_of_a_delete_restores_it_from_the_bin() {
    let env = Env::new().await;
    let id = env.file("d.txt", b"d bytes");
    env.sync().await;
    let d = env.child(env.library, "d.txt").await;
    assert!(env.fake.set_checked_out_by(&env.drive, &id, Some("Sam")));
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", d.0), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    env.drain().await;
    assert_eq!(entries_of(&env.queue().await, d)[0].0, "waiting");
    assert!(env.names(env.library).await.is_empty());

    let (status, body) = env.call(Method::DELETE, &env.writes_path(d), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(env.names(env.library).await, ["d.txt"]);
    assert_eq!(env.child(env.library, "d.txt").await, d);
    assert!(
        env.queue().await.iter().all(|e| !matches!(
            e.what,
            Queued::Op {
                kind: records::OpKind::Delete,
                ..
            }
        )),
        "the delete is withdrawn"
    );
    assert!(env.fake.set_checked_out_by(&env.drive, &id, None));
    env.drain().await;
    assert_eq!(env.fake.child(&env.drive, &env.root, "d.txt"), Some(id));
    assert!(env.fake.recycle_bin(&env.drive).is_empty());
    assert!(env.queue().await.is_empty());
}

/// A changed file whose save failed shows SharePoint's bytes again, with a new revision.
#[tokio::test]
async fn discard_of_a_changed_file_shows_sharepoint_bytes_again() {
    let env = Env::new().await;
    let id = env.file("a.txt", b"small");
    env.sync().await;
    let a = env.child(env.library, "a.txt").await;
    env.fake.set_max_file_size(10);
    env.upload(env.library, "a.txt", b"twenty bytes, at least", true)
        .await;
    env.drain().await;
    let failed_revision = env.doc(a).await["revision"].as_str().unwrap().to_owned();

    let (status, body) = env.call(Method::DELETE, &env.writes_path(a), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(env.queue().await.is_empty());
    assert!(env.db().pending_write(a).await.unwrap().is_none());
    let doc = env.doc(a).await;
    assert_ne!(doc["revision"], failed_revision.as_str(), "{doc}");
    let response = env
        .server
        .http(Some(&env.admin))
        .get(env.server.url(&format!("/api/docs/{}/content", a.0)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"small");
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"small");
}

/// A send that ends after a newer save was queued: the file still knows what SharePoint holds now
/// (the sent bytes), so a discard of the newer save shows them without asking SharePoint.
#[tokio::test]
async fn newer_save_during_a_send_keeps_the_sent_bytes_held() {
    let env = Env::new().await;
    env.file("a.txt", b"small");
    env.sync().await;
    let a = env.child(env.library, "a.txt").await;
    env.upload(env.library, "a.txt", b"first save", true).await;
    env.upload(env.library, "a.txt", b"second save", true).await;
    // The send of the first save ends now, as when the second landed while it was on its way.
    let sent_at = OffsetDateTime::now_utc();
    let tag = format!("m10-{}", sent_at.unix_timestamp_nanos());
    let finished = env
        .db()
        .finish_write_as(
            a,
            &revisions::BlobRef::of(b"first save").sha256,
            &tag,
            10,
            sent_at,
            None,
        )
        .await
        .unwrap();
    assert!(!finished, "the newer save stays queued");
    let item = env.db().external_item(a).await.unwrap().unwrap();
    assert_eq!(
        item.sha256,
        Some(revisions::BlobRef::of(b"first save").sha256),
        "SharePoint holds the sent bytes, and ShareCraft knows it"
    );
}

/// A change held as failed for a file in ShareCraft's bin never expires with the bin: the
/// scheduled purge leaves the file until a person retries or discards the change.
#[tokio::test]
async fn scheduled_purge_keeps_a_queued_change() {
    let env = Env::new().await;
    env.file("a.txt", b"small");
    env.sync().await;
    let a = env.child(env.library, "a.txt").await;
    env.upload(env.library, "a.txt", b"a change", true).await;
    // The file went to the bin long ago with its change still queued (as when a listing binned
    // it: no delete of it is queued, and its change is held as failed, "in the bin").
    let id = a.0;
    // A uuid of the test's own, so nothing here comes from outside.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create table saved_writes as select * from source_writes where node_id = '{id}'"
    )))
    .execute(env.db().test_pool())
    .await
    .unwrap();
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{id}"), None)
        .await;
    assert!(status.is_success(), "{status} {body}");
    for statement in [
        "delete from sharepoint_ops where node_id = $1",
        "delete from source_writes where node_id = $1",
        "insert into source_writes select * from saved_writes where node_id = $1",
        "update source_writes set state = 'failed', error = 'in the bin' where node_id = $1",
        "update nodes set deleted_at = deleted_at - interval '100 days' where id = $1",
    ] {
        sqlx::query(statement)
            .bind(id)
            .execute(env.db().test_pool())
            .await
            .unwrap();
    }
    assert!(env.db().pending_write(a).await.unwrap().is_some());
    server::tree::purge_due(&env.state, OffsetDateTime::now_utc()).await;
    assert!(
        env.db().pending_write(a).await.unwrap().is_some(),
        "the queued change is kept"
    );
    let purged: Option<OffsetDateTime> =
        sqlx::query_scalar("select purged_at from nodes where id = $1")
            .bind(a.0)
            .fetch_one(env.db().test_pool())
            .await
            .unwrap();
    assert!(purged.is_none(), "the file stays in the bin");
}

/// A rename SharePoint refused is put back under its old name, tracking included.
#[tokio::test]
async fn discard_of_a_rename_puts_the_old_name_back() {
    let env = Env::new().await;
    let id = env.file("a.txt", b"a bytes");
    env.sync().await;
    let a = env.child(env.library, "a.txt").await;
    env.patch(a, json!({ "name": "draft_vti_.txt" })).await;
    env.drain().await;
    assert_eq!(
        entries_of(&env.queue().await, a),
        [("failed", Some(BAD_NAME.to_owned()))]
    );

    let (status, body) = env.call(Method::DELETE, &env.writes_path(a), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(env.names(env.library).await, ["a.txt"]);
    let tracked = env.db().source_item_of(a).await.unwrap().unwrap();
    assert_eq!(tracked.repository_path, "a.txt");
    assert!(env.queue().await.is_empty());
    let writes = env.fake.writes();
    env.drain().await;
    assert_eq!(env.fake.writes(), writes, "nothing is sent");
    assert_eq!(env.fake.child(&env.drive, &env.root, "a.txt"), Some(id));
}

/// An owner may discard a change someone else made.
#[tokio::test]
async fn owner_discards_someone_elses_change() {
    let env = Env::new().await;
    env.sync().await;
    let eve = env.person("Eve Editor", "editor").await;
    env.fake.set_max_file_size(10);
    let library = env.library.0.to_string();
    let response = env
        .server
        .http(Some(&eve))
        .post(env.server.url("/api/docs/upload"))
        .query(&[("parent", library.as_str()), ("name", "eve.bin")])
        .body(vec![7u8; 11])
        .send()
        .await
        .unwrap();
    let (status, body) = answer(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let node = NodeId(body["id"].as_str().unwrap().parse().unwrap());
    env.drain().await;
    assert_eq!(
        entries_of(&env.queue().await, node),
        [("failed", Some(TOO_LARGE.to_owned()))]
    );

    let (status, body) = env.call(Method::DELETE, &env.writes_path(node), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(env.queue().await.is_empty());
    assert!(env.names(env.library).await.is_empty(), "the new file went");
}
