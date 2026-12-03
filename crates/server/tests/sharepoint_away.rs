//! A read-and-write SharePoint library that SharePoint cannot take changes from now (it cannot
//! be reached, asks for a long wait, refuses the sign-in or the write role) is away: nothing is
//! lost, editing carries on, the queue is tried again every five minutes and at once when a sync
//! succeeds. A file checked out in SharePoint holds back only its own changes, naming who has it;
//! a strict setting turned on later stops the queue until it is turned off. Against the fake
//! Graph only, on a test clock (the `now` given to `send_due`); every id and secret here is made
//! up.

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

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use collab_core::ids::{DocId, NodeId};
use common::{FileClient, TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{AwayMode, Config, FakeGraph, FakeSettings, Spell};
use records::{NewGraphState, NewSource, NodeKind, OpKind, Queued, SourceKind, SourceMode};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::sharepoint_hold::hold_due;
use server::sharepoint_queue::send_due;
use server::source_sync::sync_once;
use time::OffsetDateTime;
use uuid::Uuid;

const SEAT: &str = "x-sharecraft-seat";

struct Env {
    server: TestServer,
    fake: FakeGraph,
    admin: TestUser,
    state: AppState,
    library: NodeId,
    drive: String,
    root: String,
    tenant: Uuid,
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
            tenant,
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

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        call(&self.server, &self.admin, method, path, body).await
    }

    async fn revision(&self, node: NodeId) -> String {
        let (status, body) = self
            .call(Method::GET, &format!("/api/docs/{}", node.0), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["revision"].as_str().unwrap().to_owned()
    }

    async fn doc(&self, node: NodeId) -> Value {
        let (status, body) = self
            .call(Method::GET, &format!("/api/docs/{}", node.0), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn source(&self) -> Value {
        let (status, body) = self
            .call(
                Method::GET,
                &format!("/api/libraries/{}/source", self.library.0),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// A save by the seat holder `editor` from `base`; the answer's status and revision.
    async fn save(
        &self,
        editor: &FileClient,
        node: NodeId,
        base: &str,
        bytes: &[u8],
    ) -> (StatusCode, Value) {
        let token = editor.token().expect("the editor holds the seat");
        let response = self
            .server
            .http(Some(&self.admin))
            .put(self.server.url(&format!("/api/docs/{}/content", node.0)))
            .header(SEAT, token)
            .query(&[("base", base)])
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap();
        answer(response).await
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
            // A replacement answers the file as it is now, by name.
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

    async fn delete(&self, node: NodeId) {
        let (status, body) = self
            .call(Method::DELETE, &format!("/api/nodes/{}", node.0), None)
            .await;
        assert!(status.is_success(), "{status} {body}");
    }

    async fn queue_len(&self) -> usize {
        self.db()
            .sharepoint_queue(self.library)
            .await
            .unwrap()
            .len()
    }

    /// The bytes ShareCraft gives for `node`, or its refusal (so a tree that differs shows
    /// where).
    async fn read_any(&self, node: NodeId) -> Vec<u8> {
        let response = self
            .server
            .http(Some(&self.admin))
            .get(self.server.url(&format!("/api/docs/{}/content", node.0)))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.bytes().await.unwrap().to_vec();
        if status == StatusCode::OK {
            bytes
        } else {
            format!("refused {status}: {}", String::from_utf8_lossy(&bytes)).into_bytes()
        }
    }

    /// ShareCraft's tree below the library: each path, with a file's bytes.
    async fn tree(&self) -> BTreeMap<String, Option<String>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![(self.library, String::new())];
        while let Some((folder, path)) = stack.pop() {
            for node in self.db().live_children(folder).await.unwrap() {
                let at = if path.is_empty() {
                    node.name.clone()
                } else {
                    format!("{path}/{}", node.name)
                };
                if node.kind == NodeKind::Folder {
                    out.insert(at.clone(), None);
                    stack.push((node.id, at));
                } else {
                    let bytes = self.read_any(node.id).await;
                    out.insert(at, Some(String::from_utf8_lossy(&bytes).into_owned()));
                }
            }
        }
        out
    }

    /// Drops the Graph client, so the wait a throttle asked for is not waited out in real time.
    fn forget_client(&self) {
        self.state.graphs().forget(self.tenant);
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

fn seconds(n: i64) -> time::Duration {
    time::Duration::seconds(n)
}

/// Moves the test clock on seven minutes; the new time.
fn tick(clock: &mut OffsetDateTime) -> OffsetDateTime {
    *clock += time::Duration::minutes(7);
    *clock
}

/// One synced file `name` with an editor holding its seat, and its revision.
async fn editing(env: &Env, name: &str, bytes: &[u8]) -> (NodeId, FileClient, String) {
    env.file(name, bytes);
    env.sync().await;
    let node = env.child(env.library, name).await;
    let editor = FileClient::connect_as(&env.server, DocId(node.0), &env.admin).await;
    assert!(editor.can_edit);
    let base = env.revision(node).await;
    (node, editor, base)
}

#[tokio::test]
async fn unreachable_marks_away_and_editing_carries_on() {
    let env = Env::new().await;
    let (node, editor, base) = editing(&env, "sheet.xlsx", b"in sharepoint").await;
    env.fake.set_away(Some(AwayMode::Unreachable));

    let (status, body) = env.save(&editor, node, &base, b"edited while away").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision = body["revision"].as_str().unwrap().to_owned();
    assert_ne!(revision, base, "the revision moves at once");
    assert_eq!(env.revision(node).await, revision);

    let now = OffsetDateTime::now_utc();
    send_due(&env.state, now + seconds(31)).await;
    let source = env.source().await;
    assert_eq!(source["write_state"], "away", "{source}");
    assert_eq!(source["away_reason"], "unreachable", "{source}");
    assert!(source["away_since"].is_string(), "{source}");
    assert_eq!(source["writes"]["saving"], 1, "{source}");
    assert_eq!(source["writes"]["failed"], 0, "{source}");
    // Nothing lost: the change waits, not failed, and editing carries on.
    let pending = env.db().pending_write(node).await.unwrap().unwrap();
    assert_ne!(pending.state, records::PendingState::Failed);
    let (status, body) = env.save(&editor, node, &revision, b"and again").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let doc = env.doc(node).await;
    assert_eq!(doc["external"]["waiting"], true, "{doc}");
}

#[tokio::test]
async fn away_is_retried_every_five_minutes_not_sooner() {
    let env = Env::new().await;
    let (node, editor, base) = editing(&env, "sheet.xlsx", b"in sharepoint").await;
    env.fake.set_away(Some(AwayMode::Unreachable));
    let (status, body) = env.save(&editor, node, &base, b"edited").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let start = OffsetDateTime::now_utc() + seconds(31);
    send_due(&env.state, start).await;
    assert_eq!(env.source().await["write_state"], "away");

    let heard = env.fake.seen().unanswered;
    send_due(&env.state, start + seconds(4 * 60 + 59)).await;
    assert_eq!(
        env.fake.seen().unanswered,
        heard,
        "nothing is tried before five minutes"
    );
    send_due(&env.state, start + seconds(5 * 60)).await;
    assert_eq!(
        env.fake.seen().unanswered,
        heard + 1,
        "one entry is tried at five minutes"
    );
    // And again five minutes after that try, not before.
    send_due(&env.state, start + seconds(9 * 60)).await;
    assert_eq!(env.fake.seen().unanswered, heard + 1);
    env.fake.set_away(None);
    send_due(&env.state, start + seconds(10 * 60)).await;
    assert!(env.db().pending_write(node).await.unwrap().is_none());
    assert_eq!(env.source().await["write_state"], "ok");
}

#[tokio::test]
async fn successful_sync_brings_it_back_at_once() {
    let env = Env::new().await;
    let (node, editor, base) = editing(&env, "sheet.xlsx", b"in sharepoint").await;
    env.fake.set_away(Some(AwayMode::Unreachable));
    env.save(&editor, node, &base, b"edited").await;
    let start = OffsetDateTime::now_utc() + seconds(31);
    send_due(&env.state, start).await;
    assert_eq!(env.source().await["write_state"], "away");

    env.fake.set_away(None);
    env.sync().await;
    let source = env.source().await;
    assert_eq!(source["write_state"], "ok", "{source}");
    assert!(source["away_since"].is_null(), "{source}");
    // No five minutes to wait: the queue flows at once.
    send_due(&env.state, start + seconds(1)).await;
    assert!(env.db().pending_write(node).await.unwrap().is_none());
    let id = env.fake.child(&env.drive, &env.root, "sheet.xlsx").unwrap();
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"edited");
}

#[tokio::test]
async fn lost_write_role_is_away_not_failed() {
    let env = Env::new().await;
    let (node, editor, base) = editing(&env, "sheet.xlsx", b"in sharepoint").await;
    assert!(env.fake.set_grant_role("team", "read"));
    env.save(&editor, node, &base, b"edited").await;
    let start = OffsetDateTime::now_utc() + seconds(31);
    send_due(&env.state, start).await;
    let source = env.source().await;
    assert_eq!(source["write_state"], "away", "{source}");
    assert_eq!(source["away_reason"], "forbidden", "{source}");
    assert_eq!(source["writes"]["failed"], 0, "{source}");
    let pending = env.db().pending_write(node).await.unwrap().unwrap();
    assert_ne!(pending.state, records::PendingState::Failed);
    assert_eq!(pending.error, None);

    // The role given back: the next try, five minutes on, sends it.
    assert!(env.fake.set_grant_role("team", "write"));
    send_due(&env.state, start + seconds(5 * 60)).await;
    assert!(env.db().pending_write(node).await.unwrap().is_none());
    assert_eq!(env.source().await["write_state"], "ok");
}

#[tokio::test]
async fn expired_secret_is_away() {
    let env = Env::new().await;
    let (node, editor, base) = editing(&env, "sheet.xlsx", b"in sharepoint").await;
    env.fake.set_secret("a-secret-nobody-has");
    env.fake.expire_tokens();
    env.save(&editor, node, &base, b"edited").await;
    send_due(&env.state, OffsetDateTime::now_utc() + seconds(31)).await;
    let source = env.source().await;
    assert_eq!(source["write_state"], "away", "{source}");
    assert_eq!(source["away_reason"], "sign_in", "{source}");
    assert_eq!(source["writes"]["failed"], 0, "{source}");
    assert!(env.db().pending_write(node).await.unwrap().is_some());
}

#[tokio::test]
async fn checked_out_file_holds_only_its_entries() {
    let env = Env::new().await;
    let a = env.file("a.docx", b"a in sharepoint");
    env.file("b.docx", b"b in sharepoint");
    env.sync().await;
    let a_node = env.child(env.library, "a.docx").await;
    let b_node = env.child(env.library, "b.docx").await;
    assert!(env.fake.set_checked_out_by(&env.drive, &a, Some("Sam")));
    env.upload(env.library, "a.docx", b"a edited", true).await;
    env.upload(env.library, "b.docx", b"b edited", true).await;

    let start = OffsetDateTime::now_utc() + seconds(31);
    send_due(&env.state, start).await;
    // The other file went out; the checked-out one waits, naming who has it.
    let b = env.fake.child(&env.drive, &env.root, "b.docx").unwrap();
    assert_eq!(env.fake.content(&env.drive, &b).unwrap(), b"b edited");
    assert!(env.db().pending_write(b_node).await.unwrap().is_none());
    assert_eq!(
        env.fake.content(&env.drive, &a).unwrap(),
        b"a in sharepoint"
    );
    let pending = env.db().pending_write(a_node).await.unwrap().unwrap();
    assert_eq!(pending.state, records::PendingState::Waiting);
    let doc = env.doc(a_node).await;
    assert_eq!(doc["external"]["waiting"], true, "{doc}");
    assert_eq!(
        doc["external"]["waiting_reason"], "Checked out in SharePoint by Sam.",
        "{doc}"
    );
    assert!(doc["external"]["failed"].is_null(), "{doc}");
    // The library is not away: SharePoint answered.
    assert_eq!(env.source().await["write_state"], "ok");

    // Checked in again: it goes on the next try, five minutes on.
    assert!(env.fake.set_checked_out_by(&env.drive, &a, None));
    send_due(&env.state, start + seconds(4 * 60)).await;
    assert!(env.db().pending_write(a_node).await.unwrap().is_some());
    send_due(&env.state, start + seconds(5 * 60)).await;
    assert!(env.db().pending_write(a_node).await.unwrap().is_none());
    assert_eq!(env.fake.content(&env.drive, &a).unwrap(), b"a edited");
}

#[tokio::test]
async fn strict_setting_turned_on_later_stops_the_queue() {
    let env = Env::new().await;
    let (node, editor, base) = editing(&env, "sheet.xlsx", b"in sharepoint").await;
    let fresh = env
        .upload(env.library, "new.txt", b"a new file", false)
        .await;
    assert!(env.fake.set_library_settings(
        &env.drive,
        FakeSettings {
            check_out: true,
            ..FakeSettings::default()
        }
    ));
    env.save(&editor, node, &base, b"edited").await;

    let start = OffsetDateTime::now_utc() + seconds(31);
    send_due(&env.state, start).await;
    let source = env.source().await;
    assert_eq!(source["write_state"], "away", "{source}");
    assert_eq!(source["away_reason"], "check_out", "{source}");
    let error = source["write_error"].as_str().unwrap();
    assert!(
        error.starts_with("This library requires files to be checked out"),
        "{error}"
    );
    assert!(
        error.ends_with(
            "Turn the setting off in SharePoint, or discard the waiting changes and switch the \
             library back to read-only."
        ),
        "{error}"
    );
    // Both entries are still queued: the one written stays to be sent again.
    assert!(env.db().pending_write(node).await.unwrap().is_some());
    assert!(env.db().pending_write(fresh).await.unwrap().is_some());

    // Still on five minutes later: still away, still queued.
    send_due(&env.state, start + seconds(5 * 60)).await;
    assert_eq!(env.source().await["away_reason"], "check_out");
    assert!(env.db().pending_write(fresh).await.unwrap().is_some());
    assert!(env.db().pending_write(node).await.unwrap().is_some());

    // Turned off: sent on the next try.
    assert!(
        env.fake
            .set_library_settings(&env.drive, FakeSettings::default())
    );
    let writes = env.fake.writes();
    send_due(&env.state, start + seconds(10 * 60)).await;
    send_due(&env.state, start + seconds(10 * 60 + 1)).await;
    assert_eq!(env.source().await["write_state"], "ok");
    assert!(env.db().pending_write(node).await.unwrap().is_none());
    assert!(env.db().pending_write(fresh).await.unwrap().is_none());
    assert!(
        env.fake.writes() >= writes + 2,
        "both were written again, now published"
    );
    let id = env.fake.child(&env.drive, &env.root, "sheet.xlsx").unwrap();
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"edited");
    assert!(
        env.fake
            .child(&env.drive, &env.root, "new (2).txt")
            .is_none()
    );
}

#[tokio::test]
async fn nothing_expires_after_a_week() {
    let env = Env::new().await;
    let (node, editor, base) = editing(&env, "sheet.xlsx", b"in sharepoint").await;
    env.fake.set_away(Some(AwayMode::Unreachable));
    env.save(&editor, node, &base, b"edited").await;
    let start = OffsetDateTime::now_utc() + seconds(31);
    // Tried every five minutes for eight days, never reached.
    let mut at = start;
    while at < start + time::Duration::days(8) {
        send_due(&env.state, at).await;
        at += time::Duration::hours(6);
    }
    send_due(&env.state, start + time::Duration::days(8)).await;
    let pending = env.db().pending_write(node).await.unwrap().unwrap();
    assert_ne!(pending.state, records::PendingState::Failed);
    let source = env.source().await;
    assert_eq!(source["write_state"], "away");
    assert_eq!(source["writes"]["saving"], 1);
    assert_eq!(source["writes"]["failed"], 0);

    env.fake.set_away(None);
    send_due(
        &env.state,
        start + time::Duration::days(8) + time::Duration::minutes(5),
    )
    .await;
    assert!(env.db().pending_write(node).await.unwrap().is_none());
    let id = env.fake.child(&env.drive, &env.root, "sheet.xlsx").unwrap();
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"edited");
}

type Tree = BTreeMap<String, Option<String>>;

/// The fake's tree of the test drive, its bytes as text.
fn fake_tree(env: &Env) -> Tree {
    env.fake
        .tree(&env.drive)
        .into_iter()
        .map(|(path, bytes)| {
            (
                path,
                bytes.map(|b| String::from_utf8_lossy(&b).into_owned()),
            )
        })
        .collect()
}

/// Each path where `a` and `b` differ, with what each has there.
/// One path that differs, with what each tree has there.
type Difference<'t> = (
    &'t String,
    Option<&'t Option<String>>,
    Option<&'t Option<String>>,
);

fn differences<'t>(a: &'t Tree, b: &'t Tree) -> Vec<Difference<'t>> {
    let mut paths: Vec<&String> = a.keys().chain(b.keys()).collect();
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter(|path| a.get(*path) != b.get(*path))
        .map(|path| (path, a.get(path), b.get(path)))
        .collect()
}
/// What a queued entry is, for matching the fake's writes against it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Content,
    Folder,
    Rename,
    Delete,
}

#[tokio::test]
async fn week_away_then_drain_in_order_under_throttle() {
    let env = Env::new().await;
    env.fake
        .add_folder(&env.drive, &env.root, "Archive")
        .unwrap();
    let projects = env
        .fake
        .add_folder(&env.drive, &env.root, "Projects")
        .unwrap();
    for n in 0..40 {
        env.file(&format!("f{n:02}.txt"), format!("file {n}").as_bytes());
    }
    env.fake
        .add_file(&env.drive, &projects, "plan.txt", b"the plan")
        .unwrap();
    env.sync().await;
    hold_due(&env.state).await;
    let archive_node = env.child(env.library, "Archive").await;
    let projects_node = env.child(env.library, "Projects").await;

    // A week away: changes made each day, the worker trying every few minutes.
    env.fake.set_away(Some(AwayMode::Unreachable));
    let start = OffsetDateTime::now_utc() + time::Duration::minutes(1);
    let mut clock = start;
    let mut day_folders = Vec::new();
    for day in 0..8i64 {
        clock = start + time::Duration::days(day);
        let folder = env.new_folder(env.library, &format!("Day{day}")).await;
        day_folders.push(folder);
        send_due(&env.state, tick(&mut clock)).await;
        for n in 0..16 {
            env.upload(
                folder,
                &format!("d{day}-{n:02}.txt"),
                format!("day {day} file {n}").as_bytes(),
                false,
            )
            .await;
            send_due(&env.state, tick(&mut clock)).await;
        }
        let base = usize::try_from(day).unwrap() * 5;
        for n in base..base + 3 {
            env.upload(
                env.library,
                &format!("f{n:02}.txt"),
                format!("file {n} edited on day {day}").as_bytes(),
                true,
            )
            .await;
            send_due(&env.state, tick(&mut clock)).await;
        }
        let renamed = env
            .child(env.library, &format!("f{:02}.txt", base + 3))
            .await;
        env.patch(renamed, json!({ "name": format!("renamed-{day}.txt") }))
            .await;
        send_due(&env.state, tick(&mut clock)).await;
        // A sibling deleted.
        let gone = env
            .child(env.library, &format!("f{:02}.txt", base + 4))
            .await;
        env.delete(gone).await;
        send_due(&env.state, tick(&mut clock)).await;
        if day < 4 {
            for n in 0..5 {
                env.upload(
                    projects_node,
                    &format!("p{day}-{n}.txt"),
                    format!("project {day} {n}").as_bytes(),
                    false,
                )
                .await;
            }
        }
        if day == 3 {
            // A folder moved after files were added inside it: one SharePoint has, one it
            // has not yet.
            env.patch(
                day_folders[1],
                json!({ "parent": archive_node.0.to_string() }),
            )
            .await;
        }
        if day == 4 {
            env.patch(
                projects_node,
                json!({ "parent": archive_node.0.to_string() }),
            )
            .await;
        }
        if day == 5 {
            for n in 0..3 {
                env.upload(
                    day_folders[1],
                    &format!("late-{n}.txt"),
                    format!("late {n}").as_bytes(),
                    false,
                )
                .await;
            }
        }
        send_due(&env.state, tick(&mut clock)).await;
        let source = env.source().await;
        assert_eq!(source["write_state"], "away", "day {day}: {source}");
    }
    let queue = env.db().sharepoint_queue(env.library).await.unwrap();
    assert!(queue.len() >= 200, "{} entries", queue.len());
    assert_eq!(env.source().await["writes"]["failed"], 0);
    assert_eq!(env.fake.writes(), 0, "nothing reached SharePoint all week");

    // What each entry is, and the SharePoint ids known before the drain.
    let entries: Vec<(i64, NodeId, Kind)> = queue
        .iter()
        .map(|entry| {
            let kind = match &entry.what {
                Queued::Content(_) => Kind::Content,
                Queued::Op { kind, .. } => match kind {
                    OpKind::Folder => Kind::Folder,
                    OpKind::Rename => Kind::Rename,
                    OpKind::Delete => Kind::Delete,
                    OpKind::Restore | OpKind::Purge => unreachable!("SharePoint never queues them"),
                },
            };
            (entry.seq, entry.node, kind)
        })
        .collect();
    let mut ids: HashMap<String, NodeId> = HashMap::new();
    for (_, node, _) in &entries {
        if let Some(item) = env.db().source_item_of(*node).await.unwrap()
            && let Some(id) = item.remote_id
        {
            ids.insert(id, *node);
        }
    }

    // What ShareCraft means SharePoint to end with, taken while SharePoint is still away (from
    // ShareCraft's tree and held bytes), so the end state is checked against it before any
    // listing could bring ShareCraft round to whatever SharePoint has.
    let intended = env.tree().await;
    assert!(
        intended
            .values()
            .flatten()
            .all(|text| !text.starts_with("refused")),
        "{intended:#?}"
    );
    let expect = |path: &str, text: &str| {
        assert_eq!(
            intended.get(path),
            Some(&Some(text.to_owned())),
            "{path} in {intended:#?}"
        );
    };
    expect("Day0/d0-00.txt", "day 0 file 0");
    expect("Archive/Day1/d1-15.txt", "day 1 file 15");
    expect("Archive/Day1/late-2.txt", "late 2");
    expect("f00.txt", "file 0 edited on day 0");
    expect("f37.txt", "file 37 edited on day 7");
    expect("renamed-0.txt", "file 3");
    expect("Archive/Projects/p3-4.txt", "project 3 4");
    expect("Archive/Projects/plan.txt", "the plan");
    assert_eq!(intended.get("f04.txt"), None, "deleted");
    assert_eq!(intended.get("f03.txt"), None, "renamed");
    assert_eq!(intended.get("Projects"), None, "moved");
    assert_eq!(intended.len(), 40 - 8 + 2 + 1 + 8 * 17 + 20 + 3);

    // Back, then throttled part way through the drain.
    env.fake.set_away(None);
    env.fake
        .throttle(503, 30, Spell::After { pass: 60, then: 3 });
    let mut rounds = 0;
    while env.queue_len().await > 0 {
        rounds += 1;
        assert!(rounds < 400, "the drain does not end");
        clock += time::Duration::minutes(5);
        send_due(&env.state, clock).await;
        if env.source().await["write_state"] == "away" {
            env.forget_client();
        }
    }
    assert!(env.fake.seen().throttled >= 1, "the drain was throttled");
    assert_eq!(env.source().await["write_state"], "ok");
    assert_eq!(env.source().await["writes"]["failed"], 0);

    // SharePoint ends with exactly what ShareCraft meant, before any listing.
    let theirs = fake_tree(&env);
    let differ = differences(&theirs, &intended);
    assert!(
        differ.is_empty(),
        "SharePoint, then what ShareCraft meant: {differ:#?}"
    );

    // And after the next listing, ShareCraft's tree is SharePoint's and nothing moved.
    for (_, node, _) in &entries {
        if let Some(item) = env.db().source_item_of(*node).await.unwrap()
            && let Some(id) = item.remote_id
        {
            ids.insert(id, *node);
        }
    }
    // The next listing (the poll after the drain) reads the new items in; it changes nothing.
    env.sync().await;
    let ours = env.tree().await;
    let listed = fake_tree(&env);
    let differ = differences(&listed, &ours);
    assert!(
        differ.is_empty(),
        "SharePoint, then ShareCraft: {differ:#?}"
    );
    assert_eq!(ours, intended, "the listing changed nothing");
    assert_eq!(theirs.len(), 40 - 8 + 2 + 1 + 8 * 17 + 20 + 3);
    assert!(ours.contains_key("Archive/Day1/late-2.txt"));
    assert!(ours.contains_key("Archive/Projects/p3-4.txt"));
    assert!(ours.contains_key("Archive/Projects/plan.txt"));

    // The writes went out in the order the changes were made.
    let by_item: HashMap<(NodeId, Kind), i64> = entries
        .iter()
        .map(|(seq, node, kind)| ((*node, *kind), *seq))
        .collect();
    let mut order = Vec::new();
    for (method, id) in env.fake.written() {
        let kind = match method.as_str() {
            "PUT" => Kind::Content,
            "POST" => Kind::Folder,
            "PATCH" => Kind::Rename,
            "DELETE" => Kind::Delete,
            other => panic!("an unexpected write {other}"),
        };
        let node = ids
            .get(&id)
            .unwrap_or_else(|| panic!("a write of an item no entry made: {method} {id}"));
        let seq = by_item
            .get(&(*node, kind))
            .unwrap_or_else(|| panic!("a {kind:?} write no entry asked for"));
        order.push(*seq);
    }
    let mut sorted = order.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(order, sorted, "the writes are in seq order, each once");
    // Every entry was one write. (The move of Day1, made before its create went out, is
    // folded into the create and then sent once more, as a move to where it already is.)
    assert_eq!(order.len(), entries.len());
}
