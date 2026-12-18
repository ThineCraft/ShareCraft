//! The queue worker of read-and-write SharePoint libraries: a save is the file's revision at once
//! and goes to SharePoint after the 30-second wait, saves coalesce into one write, a new file
//! gets its SharePoint id and a later save uses it, a lost answer is adopted rather than sent
//! twice, a restart loses nothing, a listing leaves queued items alone, and S3 rows stay the S3
//! worker's. The dependency rule (`runnable`) is tested on its own. Against the fake Graph only;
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

use std::collections::HashMap;
use std::time::Duration;

use collab_core::ids::{DocId, NodeId, UserId};
use common::fake_s3::FakeS3;
use common::{FileClient, TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{Config, FakeGraph};
use records::{
    EntryState, NewGraphState, NewOp, NewSource, OpKind, PendingState, PendingWrite, QueueEntry,
    Queued, S3_ENDPOINTS, S3Place, SourceKind, SourceMode, Tri, VersionReason, Versioning,
    s3_location,
};
use reqwest::{Method, StatusCode};
use revisions::BlobRef;
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::sharepoint_queue::{Adopt, adopt, runnable, send_due};
use server::source_sync::{sync_once, token_context};
use server::source_write::write_due;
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
}

/// The settings every server of these tests runs with: the fake Graph, and files up to 512 MiB.
fn configure(config: &mut server::Config, bases: &GraphBases) {
    config.graph_test_bases = Some(bases.clone());
    config.max_file_bytes = 512 * 1024 * 1024;
}

impl Env {
    /// A server, the fake Graph with an empty library and the library connected read and write.
    async fn new() -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| configure(config, &bases)).await;
        let admin = server.admin("Ada Admin").await;
        let state = server.app_state().await;
        state
            .graphs()
            .set_retries_for_tests(1, Duration::from_millis(1));
        let library = common::Site::library(&server).await;
        let drive = fake.add_drive("team", "Documents").unwrap();
        let root = fake.root_id(&drive).unwrap();
        // The app may write to the site, as a read-and-write library needs.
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

    fn file(&self, name: &str, bytes: &[u8]) -> String {
        self.fake
            .add_file(&self.drive, &self.root, name, bytes)
            .unwrap()
    }

    async fn sync(&self) {
        let _ = sync_once(&self.state, self.library, OffsetDateTime::now_utc())
            .await
            .unwrap();
    }

    async fn node(&self, name: &str) -> NodeId {
        self.db()
            .live_children(self.library)
            .await
            .unwrap()
            .into_iter()
            .find(|node| node.name == name)
            .unwrap_or_else(|| panic!("no node called {name}"))
            .id
    }

    async fn revision(&self, node: NodeId) -> String {
        let (status, body) = call(
            &self.server,
            &self.admin,
            Method::GET,
            &format!("/api/docs/{}", node.0),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["revision"].as_str().unwrap().to_owned()
    }

    /// A save by the seat holder `editor` from `base`, which must be accepted; its revision.
    async fn save(&self, editor: &FileClient, node: NodeId, base: &str, bytes: &[u8]) -> String {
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
        let (status, body) = answer(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["changed"], true, "{body}");
        body["revision"].as_str().unwrap().to_owned()
    }

    /// Uploads `name` into the library's top folder; the answer.
    async fn upload(&self, name: &str, bytes: &[u8], replace: bool) -> (StatusCode, Value) {
        let library = self.library.0.to_string();
        let mut query = vec![("parent", library.as_str()), ("name", name)];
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
        answer(response).await
    }

    /// Uploads the new file `name`; its node.
    async fn new_file(&self, name: &str, bytes: &[u8]) -> NodeId {
        let (status, body) = self.upload(name, bytes, false).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["saving"], true, "{body}");
        NodeId(body["id"].as_str().unwrap().parse().unwrap())
    }

    fn content(&self, name: &str) -> Option<Vec<u8>> {
        let id = self.fake.child(&self.drive, &self.root, name)?;
        self.fake.content(&self.drive, &id)
    }

    async fn pending(&self, node: NodeId) -> Option<PendingWrite> {
        self.db().pending_write(node).await.unwrap()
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

#[tokio::test]
async fn save_is_applied_at_once_and_sent_after_30_seconds() {
    let env = Env::new().await;
    env.file("sheet.xlsx", b"sheet in sharepoint");
    env.sync().await;
    let node = env.node("sheet.xlsx").await;
    let editor = FileClient::connect_as(&env.server, DocId(node.0), &env.admin).await;
    assert!(
        editor.can_edit,
        "a read-and-write SharePoint file is editable"
    );
    let base = env.revision(node).await;
    let revision = env.save(&editor, node, &base, b"edited sheet").await;

    // The page sees the new revision at once.
    assert_eq!(env.revision(node).await, revision);
    let pending = env.pending(node).await.expect("the save is queued");
    assert!(
        pending.seq.is_some(),
        "a SharePoint save has its place in the queue"
    );

    let now = OffsetDateTime::now_utc();
    send_due(&env.state, now + seconds(29)).await;
    assert_eq!(
        env.content("sheet.xlsx").unwrap(),
        b"sheet in sharepoint",
        "nothing is sent before the 30 seconds are up"
    );

    assert_eq!(send_due(&env.state, now + seconds(30)).await, 1);
    assert_eq!(env.content("sheet.xlsx").unwrap(), b"edited sheet");
    assert!(env.pending(node).await.is_none());
    // The page still agrees on the revision, and the bytes sent are a version of ours.
    assert_eq!(env.revision(node).await, revision);
    let item = env.db().source_item_of(node).await.unwrap().unwrap();
    let id = env.fake.child(&env.drive, &env.root, "sheet.xlsx").unwrap();
    assert_eq!(item.remote_id.as_deref(), Some(id.as_str()));
    assert!(
        item.blob_sha
            .as_deref()
            .is_some_and(|tag| tag.starts_with("q12-")),
        "the tag is SharePoint's answer: {:?}",
        item.blob_sha
    );
    let versions = env.db().versions_of(node).await.unwrap();
    let sent = versions
        .iter()
        .find(|v| v.reason == VersionReason::Sent)
        .unwrap_or_else(|| panic!("no sent version: {versions:?}"));
    assert_eq!(sent.by_user, Some(env.admin.id));
    assert_eq!(sent.sha256, Some(BlobRef::of(b"edited sheet").sha256));
    assert!(sent.modified_ns.is_some());
    // No Git revision was made for the SharePoint file.
    assert!(env.server.records_revisions(DocId(node.0)).await.is_empty());
}

#[tokio::test]
async fn a_session_opened_read_only_queues_its_saves_after_the_switch() {
    let env = Env::new().await;
    env.db()
        .set_source_mode(env.library, SourceMode::ReadOnly)
        .await
        .unwrap();
    env.file("sheet.xlsx", b"sheet in sharepoint");
    env.sync().await;
    let node = env.node("sheet.xlsx").await;
    // Opened while the library is read-only: a viewer's seat, and the session stays open.
    let viewer = FileClient::connect_as(&env.server, DocId(node.0), &env.admin).await;
    assert!(!viewer.can_edit);
    env.db()
        .set_source_mode(env.library, SourceMode::ReadWrite)
        .await
        .unwrap();
    // Someone joins the same session after the switch, and saves.
    let editor = FileClient::connect_as(&env.server, DocId(node.0), &env.admin).await;
    assert!(editor.can_edit);
    let base = env.revision(node).await;
    let revision = env
        .save(&editor, node, &base, b"saved after the switch")
        .await;
    // The save is queued for SharePoint, not committed to Git.
    let pending = env.pending(node).await.expect("the save is queued");
    assert_eq!(pending.revision, revision);
    assert!(pending.seq.is_some());
    assert!(env.server.records_revisions(DocId(node.0)).await.is_empty());
    drop(viewer);
}

#[tokio::test]
async fn saves_coalesce_into_one_write() {
    let env = Env::new().await;
    env.file("sheet.xlsx", b"sheet in sharepoint");
    env.sync().await;
    let node = env.node("sheet.xlsx").await;
    let editor = FileClient::connect_as(&env.server, DocId(node.0), &env.admin).await;
    let mut base = env.revision(node).await;
    for n in 0..5 {
        base = env
            .save(&editor, node, &base, format!("version {n}").as_bytes())
            .await;
    }
    let before = env.fake.writes();
    let now = OffsetDateTime::now_utc();
    send_due(&env.state, now).await;
    assert_eq!(env.fake.writes(), before);
    send_due(&env.state, now + seconds(31)).await;
    assert_eq!(env.fake.writes(), before + 1);
    assert_eq!(env.content("sheet.xlsx").unwrap(), b"version 4");
    assert!(env.pending(node).await.is_none());
}

#[tokio::test]
async fn new_file_gets_its_graph_id_and_later_save_uses_it() {
    let env = Env::new().await;
    env.sync().await;
    let node = env.new_file("notes.xlsx", b"first bytes").await;
    // An upload is sent at once.
    assert_eq!(send_due(&env.state, OffsetDateTime::now_utc()).await, 1);
    let id = env
        .fake
        .child(&env.drive, &env.root, "notes.xlsx")
        .expect("made in SharePoint");
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"first bytes");
    let item = env.db().source_item_of(node).await.unwrap().unwrap();
    assert_eq!(item.remote_id.as_deref(), Some(id.as_str()));
    assert!(env.pending(node).await.is_none());

    // A new version goes to the same item.
    let (status, body) = env.upload("notes.xlsx", b"second bytes", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = env.fake.writes();
    assert_eq!(send_due(&env.state, OffsetDateTime::now_utc()).await, 1);
    assert_eq!(env.fake.writes(), before + 1);
    assert_eq!(env.fake.content(&env.drive, &id).unwrap(), b"second bytes");
    assert_eq!(
        env.fake.child(&env.drive, &env.root, "notes.xlsx"),
        Some(id.clone())
    );
    assert!(
        env.fake
            .child(&env.drive, &env.root, "notes (2).xlsx")
            .is_none()
    );
}

#[tokio::test]
async fn a_save_right_after_a_create_goes_to_the_created_item() {
    let env = Env::new().await;
    env.sync().await;
    let node = env.new_file("fresh.xlsx", b"made here").await;
    assert_eq!(send_due(&env.state, OffsetDateTime::now_utc()).await, 1);
    let id = env.fake.child(&env.drive, &env.root, "fresh.xlsx").unwrap();
    // The finish recorded the id with it: no listing is needed to learn it.
    let item = env.db().source_item_of(node).await.unwrap().unwrap();
    assert_eq!(item.remote_id.as_deref(), Some(id.as_str()));

    // Someone edits the new file before any listing ran.
    let editor = FileClient::connect_as(&env.server, DocId(node.0), &env.admin).await;
    let base = env.revision(node).await;
    env.save(&editor, node, &base, b"edited at once").await;
    let before = env.fake.writes();
    let now = OffsetDateTime::now_utc();
    assert_eq!(send_due(&env.state, now + seconds(31)).await, 1);
    assert_eq!(env.fake.writes(), before + 1);
    assert!(env.pending(node).await.is_none(), "sent, not left waiting");
    assert_eq!(
        env.fake.content(&env.drive, &id).unwrap(),
        b"edited at once"
    );
    assert!(
        env.fake
            .child(&env.drive, &env.root, "fresh (2).xlsx")
            .is_none()
    );
}

#[tokio::test]
async fn lost_create_answer_is_adopted_not_duplicated() {
    let env = Env::new().await;
    env.sync().await;
    let node = env
        .new_file("lost.xlsx", b"bytes whose answer is lost")
        .await;
    env.fake.lose_next_answer();
    let now = OffsetDateTime::now_utc();
    send_due(&env.state, now).await;
    // SharePoint made it; ShareCraft does not know.
    let id = env
        .fake
        .child(&env.drive, &env.root, "lost.xlsx")
        .expect("the write was made");
    assert!(env.pending(node).await.is_some(), "nothing is lost");

    // The lost answer looked like SharePoint going away: tried again five minutes on.
    send_due(&env.state, now + seconds(300)).await;
    send_due(&env.state, now + seconds(600)).await;
    assert!(env.pending(node).await.is_none(), "the entry is finished");
    let item = env.db().source_item_of(node).await.unwrap().unwrap();
    assert_eq!(item.remote_id.as_deref(), Some(id.as_str()));
    assert_eq!(env.fake.writes(), 1, "nothing was sent twice");
    assert!(
        env.fake
            .child(&env.drive, &env.root, "lost (2).xlsx")
            .is_none()
    );
}

#[tokio::test]
async fn restart_mid_queue_loses_nothing() {
    let env = Env::new().await;
    env.sync().await;
    env.state.writes().set_paused_for_tests(true);
    let names = ["one.xlsx", "two.xlsx", "three.xlsx"];
    let mut nodes = Vec::new();
    for (n, name) in names.iter().enumerate() {
        nodes.push(env.new_file(name, format!("file {n}").as_bytes()).await);
    }
    // A new server on the same data folder and database, as after a restart.
    let bases = GraphBases::loopback(&env.fake.graph_base(), &env.fake.graph_base()).unwrap();
    let mut config = common::config_at(env.server.data_dir.path(), &env.server.db);
    configure(&mut config, &bases);
    let restarted = server::prepare(config).await.unwrap();
    restarted
        .graphs()
        .set_retries_for_tests(1, Duration::from_millis(1));
    assert_eq!(send_due(&restarted, OffsetDateTime::now_utc()).await, 3);

    let mut ids = Vec::new();
    for (n, name) in names.iter().enumerate() {
        let id = env
            .fake
            .child(&env.drive, &env.root, name)
            .unwrap_or_else(|| panic!("{name} was not sent"));
        assert_eq!(
            env.fake.content(&env.drive, &id).unwrap(),
            format!("file {n}").as_bytes()
        );
        assert!(env.pending(nodes[n]).await.is_none());
        ids.push(id);
    }
    // Sent in the order they were made: SharePoint numbers its items as it makes them.
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted);
}

#[tokio::test]
async fn listing_leaves_queued_items_alone() {
    let env = Env::new().await;
    let a = env.file("a.xlsx", b"a in sharepoint");
    let c = env.file("c.txt", b"c in sharepoint");
    env.sync().await;
    let a_node = env.node("a.xlsx").await;
    let c_node = env.node("c.txt").await;

    // A save of a.xlsx waits to be sent; a delete of c.txt is queued.
    let editor = FileClient::connect_as(&env.server, DocId(a_node.0), &env.admin).await;
    let base = env.revision(a_node).await;
    let revision = env.save(&editor, a_node, &base, b"a edited here").await;
    env.db()
        .queue_op(&NewOp {
            library: env.library,
            node: c_node,
            kind: OpKind::Delete,
            name: None,
            parent: None,
            old_name: None,
            old_parent: None,
            base_tag: None,
            by: env.admin.id,
            now: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();

    // Meanwhile SharePoint changes a.xlsx and renames c.txt.
    assert!(env.fake.set_content(&env.drive, &a, b"a changed outside"));
    assert!(env.fake.rename(&env.drive, &c, "c moved.txt"));
    env.sync().await;

    // The queued save is still the file's revision, and its entry waits.
    assert_eq!(env.revision(a_node).await, revision);
    assert!(env.pending(a_node).await.is_some());
    // The item whose delete is queued is neither renamed nor added again.
    let names: Vec<String> = env
        .db()
        .live_children(env.library)
        .await
        .unwrap()
        .into_iter()
        .map(|node| node.name)
        .collect();
    assert!(names.contains(&"c.txt".to_owned()), "{names:?}");
    assert!(!names.contains(&"c moved.txt".to_owned()), "{names:?}");
}

#[tokio::test]
async fn s3_queue_untouched() {
    let env = Env::new().await;
    env.sync().await;
    // An S3 library beside, read and write, with a new file staged for its bucket.
    let s3 = FakeS3::start().await;
    s3.bucket("queue-bucket-7f1");
    s3.require_keys("AKIDQUEUEEXAMPLE", "planted-queue-secret-1c4");
    let bucket_library = env.s3_library(&s3).await;
    let response = env
        .server
        .http(Some(&env.admin))
        .post(env.server.url("/api/docs/upload"))
        .query(&[
            ("parent", bucket_library.0.to_string().as_str()),
            ("name", "bucket.txt"),
        ])
        .body(b"bucket bytes".to_vec())
        .send()
        .await
        .unwrap();
    let (status, body) = answer(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let node = NodeId(body["id"].as_str().unwrap().parse().unwrap());
    let row = env.pending(node).await.unwrap();
    assert_eq!(
        row.seq, None,
        "an S3 row has no place in the SharePoint queue"
    );

    assert_eq!(send_due(&env.state, OffsetDateTime::now_utc()).await, 0);
    assert!(
        env.pending(node).await.is_some(),
        "send_due wrote an S3 row"
    );
    assert!(s3.object("queue-bucket-7f1", "bucket.txt").is_none());
    assert_eq!(env.fake.writes(), 0);

    write_due(&env.state, OffsetDateTime::now_utc()).await;
    assert!(env.pending(node).await.is_none());
    assert_eq!(
        s3.object("queue-bucket-7f1", "bucket.txt").unwrap().bytes,
        b"bucket bytes"
    );
}

impl Env {
    /// A new library connected read and write to `s3`'s bucket, listed once.
    async fn s3_library(&self, s3: &FakeS3) -> NodeId {
        let db = self.db();
        let site = db.node(self.library).await.unwrap().unwrap().site;
        let (status, body) = call(
            &self.server,
            &self.admin,
            Method::POST,
            &format!("/api/sites/{}/libraries", site.0),
            Some(json!({ "name": "Bucket", "kind": "document" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let library = NodeId(body["id"].as_str().unwrap().parse().unwrap());
        sqlx::query(
            "insert into settings (key, value, changed_at) values ($1, $2, now()) \
             on conflict (key) do update set value = excluded.value",
        )
        .bind(S3_ENDPOINTS)
        .bind(json!([{
            "name": "queue-endpoint-3d2",
            "url": s3.origin(),
            "region": "us-east-1",
            "path_style": true,
            "allow": ["127.0.0.0/8"],
        }]))
        .execute(db.test_pool())
        .await
        .unwrap();
        let token = self
            .state
            .secret_store()
            .put(&db, b"planted-queue-secret-1c4", &token_context(library))
            .await
            .unwrap();
        db.connect_s3_source(
            &NewSource {
                library,
                kind: SourceKind::S3,
                owner: String::new(),
                repo: String::new(),
                branch: String::new(),
                folder: String::new(),
                location: Some(s3_location("queue-endpoint-3d2", "queue-bucket-7f1", "")),
                mode: SourceMode::ReadOnly,
                token: Some(token),
                poll_seconds: 300,
                connected_by: self.admin.id,
            },
            &S3Place {
                endpoint: "queue-endpoint-3d2".to_owned(),
                bucket: "queue-bucket-7f1".to_owned(),
                prefix: String::new(),
                access_key_id: "AKIDQUEUEEXAMPLE".to_owned(),
                versioning: Versioning::Unknown,
                conditional: Tri::Unknown,
            },
        )
        .await
        .unwrap();
        db.set_source_mode(library, SourceMode::ReadWrite)
            .await
            .unwrap();
        let _ = sync_once(&self.state, library, OffsetDateTime::now_utc())
            .await
            .unwrap();
        library
    }
}

// ---- the dependency rule -------------------------------------------------------------------

fn at(seconds: i64) -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH + time::Duration::days(20_000) + time::Duration::seconds(seconds)
}

fn id(n: u128) -> NodeId {
    NodeId(Uuid::from_u128(n))
}

const LIBRARY: u128 = 1000;

/// A content entry of `node` at `seq`, staged at 0 s, flushed when `flush`.
fn content(seq: i64, node: u128, flush: bool, state: PendingState) -> QueueEntry {
    QueueEntry {
        seq,
        library: id(LIBRARY),
        node: id(node),
        by: UserId(Uuid::from_u128(7)),
        made_at: at(0),
        what: Queued::Content(PendingWrite {
            node: id(node),
            library: id(LIBRARY),
            path: format!("file-{node}"),
            blob: BlobRef::of(format!("bytes of {node}").as_bytes()),
            revision: "0".repeat(40),
            base_tag: None,
            by: UserId(Uuid::from_u128(7)),
            state,
            error: None,
            attempts: 0,
            next_try_at: None,
            flush,
            first_staged_at: at(0),
            staged_at: at(0),
            seq: Some(seq),
            waiting: None,
            room: false,
        }),
    }
}

/// A structure change of `node` at `seq`.
fn op(seq: i64, node: u128, kind: OpKind, state: EntryState) -> QueueEntry {
    QueueEntry {
        seq,
        library: id(LIBRARY),
        node: id(node),
        by: UserId(Uuid::from_u128(7)),
        made_at: at(0),
        what: Queued::Op {
            kind,
            name: Some(format!("name-{seq}")),
            parent: Some(id(LIBRARY)),
            old_name: None,
            old_parent: None,
            base_tag: None,
            state,
            error: None,
            attempts: 0,
            next_try_at: None,
        },
    }
}

fn ancestors(pairs: &[(u128, &[u128])]) -> HashMap<NodeId, Vec<NodeId>> {
    pairs
        .iter()
        .map(|(node, above)| (id(*node), above.iter().map(|n| id(*n)).collect()))
        .collect()
}

#[test]
fn upload_into_new_folder_waits_for_the_folder() {
    // A folder made (seq 1), then a file uploaded into it (seq 2).
    let queue = vec![
        op(1, 10, OpKind::Folder, EntryState::Ready),
        content(2, 11, true, PendingState::Scanning),
    ];
    let above = ancestors(&[(10, &[LIBRARY]), (11, &[10, LIBRARY])]);
    assert_eq!(runnable(&queue, &above, at(1)), vec![1]);
    // Once the folder is made, the file goes.
    assert_eq!(runnable(&queue[1..], &above, at(1)), vec![2]);

    // A file staged first (seq 5), then moved into a folder made later (seq 6): it waits for
    // the folder all the same.
    let queue = vec![
        content(5, 21, true, PendingState::Scanning),
        op(6, 20, OpKind::Folder, EntryState::Ready),
    ];
    let above = ancestors(&[(20, &[LIBRARY]), (21, &[20, LIBRARY])]);
    assert_eq!(runnable(&queue, &above, at(1)), vec![6]);
    assert_eq!(runnable(&queue[..1], &above, at(1)), vec![5]);
}

#[test]
fn structure_entries_keep_their_order() {
    // A swap of two names: a → tmp, b → a, tmp → b.
    let queue = vec![
        op(1, 30, OpKind::Rename, EntryState::Ready),
        op(2, 31, OpKind::Rename, EntryState::Ready),
        op(3, 30, OpKind::Rename, EntryState::Ready),
    ];
    let above = ancestors(&[(30, &[LIBRARY]), (31, &[LIBRARY])]);
    assert_eq!(runnable(&queue, &above, at(1)), vec![1]);
    assert_eq!(runnable(&queue[1..], &above, at(1)), vec![2]);
    assert_eq!(runnable(&queue[2..], &above, at(1)), vec![3]);
    // A content entry of another file is not held up by them.
    let mut with_save = queue.clone();
    with_save.push(content(4, 32, true, PendingState::Scanning));
    let above = ancestors(&[(30, &[LIBRARY]), (31, &[LIBRARY]), (32, &[LIBRARY])]);
    assert_eq!(runnable(&with_save, &above, at(1)), vec![1, 4]);
}

#[test]
fn failed_entry_blocks_only_its_item() {
    let mut failed = content(1, 40, true, PendingState::Failed);
    if let Queued::Content(write) = &mut failed.what {
        write.error = Some("SharePoint does not allow that name.".to_owned());
    }
    let above = ancestors(&[
        (40, &[LIBRARY]),
        (41, &[LIBRARY]),
        (42, &[LIBRARY]),
        (43, &[LIBRARY]),
    ]);
    // The failed save holds back its own file's rename. That rename is held, not ready to go,
    // so it does not keep the rename of another file waiting; the save of another file goes.
    let queue = vec![
        failed.clone(),
        op(2, 40, OpKind::Rename, EntryState::Ready),
        content(3, 41, true, PendingState::Scanning),
        op(5, 43, OpKind::Rename, EntryState::Ready),
    ];
    assert_eq!(runnable(&queue, &above, at(1)), vec![3, 5]);
    // A failed folder create holds back what is below it, and only that.
    let queue = vec![
        op(6, 44, OpKind::Folder, EntryState::Failed),
        op(7, 45, OpKind::Rename, EntryState::Ready),
        op(8, 43, OpKind::Rename, EntryState::Ready),
    ];
    let below = ancestors(&[(43, &[LIBRARY]), (44, &[LIBRARY]), (45, &[44, LIBRARY])]);
    assert_eq!(runnable(&queue, &below, at(1)), vec![8]);
    // A failed delete holds back nothing of another item. Neither failed entry goes by itself.
    let queue = vec![
        failed,
        content(3, 41, true, PendingState::Scanning),
        op(4, 42, OpKind::Delete, EntryState::Failed),
        op(5, 43, OpKind::Rename, EntryState::Ready),
    ];
    assert_eq!(runnable(&queue, &above, at(1)), vec![3, 5]);
}

#[test]
fn content_waits_its_30_seconds_and_its_retry_time() {
    let mut waiting = content(2, 51, true, PendingState::Waiting);
    if let Queued::Content(write) = &mut waiting.what {
        write.next_try_at = Some(at(100));
    }
    let queue = vec![content(1, 50, false, PendingState::Scanning), waiting];
    let above = ancestors(&[(50, &[LIBRARY]), (51, &[LIBRARY])]);
    assert!(runnable(&queue, &above, at(29)).is_empty());
    assert_eq!(runnable(&queue, &above, at(30)), vec![1]);
    assert_eq!(runnable(&queue, &above, at(100)), vec![1, 2]);
}

#[test]
fn a_taken_name_is_adopted_only_when_it_is_ours() {
    let ours = "11111111-2222-3333-4444-555555555555";
    let staged = at(0);
    let after = i64::try_from((at(10) - OffsetDateTime::UNIX_EPOCH).whole_nanoseconds()).unwrap();
    let before = i64::try_from((at(-10) - OffsetDateTime::UNIX_EPOCH).whole_nanoseconds()).unwrap();
    // The same size and hash: the lost write itself.
    assert_eq!(
        adopt((5, Some("HASH="), None, None), (5, "HASH="), ours, staged),
        Adopt::AsIs
    );
    // Rewritten (another hash), but written by ShareCraft's app after the change was made:
    // ours, sent again to make sure of the bytes.
    assert_eq!(
        adopt(
            (7, Some("OTHER="), Some(ours), Some(after)),
            (5, "HASH="),
            ours,
            staged
        ),
        Adopt::SendAgain
    );
    // By our app, but before the change was made: someone else's file for all we know.
    assert_eq!(
        adopt(
            (7, Some("OTHER="), Some(ours), Some(before)),
            (5, "HASH="),
            ours,
            staged
        ),
        Adopt::No
    );
    // By another app, or a person.
    assert_eq!(
        adopt(
            (7, Some("OTHER="), Some("someone-else"), Some(after)),
            (5, "HASH="),
            ours,
            staged
        ),
        Adopt::No
    );
    assert_eq!(
        adopt((5, None, None, Some(after)), (5, "HASH="), ours, staged),
        Adopt::No
    );
}

/// An empty file uploaded as a session and finished at once is created in SharePoint with 0
/// bytes.
#[tokio::test]
async fn empty_file_to_sharepoint() {
    let env = Env::new().await;
    env.sync().await;
    let (status, started) = call(
        &env.server,
        &env.admin,
        Method::POST,
        "/api/uploads",
        Some(json!({
            "parent": env.library.0.to_string(),
            "name": "empty.docx",
            "size": 0,
            "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let id = started["id"].as_str().unwrap().to_owned();
    let (status, done) = call(
        &env.server,
        &env.admin,
        Method::POST,
        &format!("/api/uploads/{id}/finish"),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {done}");
    assert_eq!(send_due(&env.state, OffsetDateTime::now_utc()).await, 1);
    assert_eq!(env.content("empty.docx"), Some(Vec::new()));
}
