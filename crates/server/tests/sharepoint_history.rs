//! A SharePoint file's History (design section 9, D134, D136): SharePoint's versions, the
//! versions ShareCraft holds and the change still waiting, newest first, with the ShareCraft
//! person for ShareCraft's own versions; shown from the stored list while SharePoint is away.
//! Any version opens read-only through `GET /api/docs/{id}/content?revision=` (fetched and kept
//! when not held, refused while the scanner holds it), and Restore queues its bytes as a new
//! save, also while away; never while a live room is open, and taken into the room's history so
//! the next room opens on it. Against the fake Graph and the fake scanner only; every id and
//! secret here is made up.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "../../../xtask/src/fake_graph.rs"]
#[allow(dead_code)]
mod fake_graph;
#[path = "../../../xtask/src/fake_icap.rs"]
#[allow(dead_code)]
mod fake_icap;

mod common;

use std::time::Duration;

use collab_core::ids::{ClientId, DocId, NodeId};
use common::live::FORMAT;
use common::{FileClient, TIMEOUT, TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{AwayMode, Config, FakeGraph};
use fake_icap::{Behaviour, FakeIcap, eicar};
use protocol::live::{LiveBuild, LiveClientMsg, LiveServerMsg};
use records::{
    NewGraphState, NewSource, NewVersion, Principal, SCANNER_URL, SourceKind, SourceMode,
    VersionReason,
};
use reqwest::{Method, StatusCode};
use revisions::BlobRef;
use serde_json::{Value, json};
use server::AppState;
use server::graph::GraphBases;
use server::sharepoint_hold::hold_due;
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
    /// A server with live GridCraft, the fake Graph with an empty library, and the library
    /// connected read and write. No background worker runs: the test syncs, holds and sends.
    async fn new() -> Env {
        Env::with_grace(common::SHORT_GRACE).await
    }

    /// Like [`Env::new`], with empty rooms staying open for `grace`.
    async fn with_grace(grace: Duration) -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases.clone());
            config.max_file_bytes = 512 * 1024 * 1024;
            common::enable_live_gridcraft(config);
            config.live_heartbeat = Duration::from_secs(1);
            config.live_checkpoint_quiet = Duration::from_millis(50);
            config.room_grace = grace;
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

    fn file(&self, name: &str, bytes: &[u8]) -> String {
        self.fake
            .add_file(&self.drive, &self.root, name, bytes)
            .unwrap()
    }

    fn id_of(&self, name: &str) -> String {
        self.fake.child(&self.drive, &self.root, name).unwrap()
    }

    /// An edit made in SharePoint: a new version there.
    fn edit_in_sharepoint(&self, name: &str, bytes: &[u8]) {
        assert!(self.fake.set_content(&self.drive, &self.id_of(name), bytes));
    }

    fn content(&self, name: &str) -> Vec<u8> {
        self.fake.content(&self.drive, &self.id_of(name)).unwrap()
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

    /// `name` with `bytes` in SharePoint, listed (not held); its document.
    async fn listed_file(&self, name: &str, bytes: &[u8]) -> DocId {
        self.file(name, bytes);
        self.sync().await;
        DocId(self.node(name).await.0)
    }

    /// A ShareCraft change of `name` to `bytes` by `user`: an upload that replaces it, queued.
    async fn change(&self, user: &TestUser, name: &str, bytes: &[u8]) {
        let library = self.library.0.to_string();
        let response = self
            .server
            .http(Some(user))
            .post(self.server.url("/api/docs/upload"))
            .query(&[
                ("parent", library.as_str()),
                ("name", name),
                ("on_conflict", "replace"),
            ])
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{text}");
    }

    /// Sends what is due once the 30-second coalescing wait is over.
    async fn send_later(&self) -> usize {
        send_due(
            &self.state,
            OffsetDateTime::now_utc() + time::Duration::seconds(31),
        )
        .await
    }

    async fn history_as(&self, user: &TestUser, doc: DocId) -> (StatusCode, Value) {
        call(
            &self.server,
            user,
            Method::GET,
            &format!("/api/docs/{}/history", doc.0),
            None,
        )
        .await
    }

    /// History as the administrator, which must answer.
    async fn history(&self, doc: DocId) -> Value {
        let (status, body) = self.history_as(&self.admin, doc).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn restore_as(&self, user: &TestUser, doc: DocId, revision: &str) -> (StatusCode, Value) {
        call(
            &self.server,
            user,
            Method::POST,
            &format!("/api/docs/{}/history/restore", doc.0),
            Some(json!({ "revision": revision })),
        )
        .await
    }

    /// `GET /content?revision=` as the administrator: status and bytes.
    async fn open(&self, doc: DocId, revision: &str) -> (StatusCode, Vec<u8>) {
        let response = self
            .server
            .http(Some(&self.admin))
            .get(self.server.url(&format!("/api/docs/{}/content", doc.0)))
            .query(&[("revision", revision)])
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.bytes().await.unwrap().to_vec())
    }

    async fn current_bytes(&self, doc: DocId) -> Vec<u8> {
        let response = self
            .server
            .http(Some(&self.admin))
            .get(self.server.url(&format!("/api/docs/{}/content", doc.0)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.bytes().await.unwrap().to_vec()
    }

    fn downloads(&self) -> u64 {
        self.fake.seen().downloads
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
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

fn rows(history: &Value) -> &Vec<Value> {
    history["versions"].as_array().unwrap()
}

/// The row labelled `label` (SharePoint's version number).
fn labelled<'a>(history: &'a Value, label: &str) -> &'a Value {
    rows(history)
        .iter()
        .find(|row| row["label"] == label)
        .unwrap_or_else(|| panic!("no version {label}: {history}"))
}

fn revision_of(row: &Value) -> String {
    row["revision"].as_str().unwrap().to_owned()
}

/// The file as in the design's mock-up: 1.0 from SharePoint, never held; 2.0 sent from
/// ShareCraft by Ada; 3.0 from SharePoint, held as covered by a ShareCraft change; and Ada's
/// change still waiting. Its document.
async fn mock_up(env: &Env) -> DocId {
    let doc = env.listed_file("Budget 2027.xlsx", b"one").await;
    env.change(&env.admin, "Budget 2027.xlsx", b"two").await;
    assert_eq!(env.send_later().await, 1);
    env.sync().await;
    env.edit_in_sharepoint("Budget 2027.xlsx", b"three");
    env.sync().await;
    // As the queue keeps a version it writes over: held, covered, SharePoint's editor.
    let item = env
        .db()
        .external_item(NodeId(doc.0))
        .await
        .unwrap()
        .unwrap();
    let three = env.server.blob(b"three");
    env.db()
        .record_version(&NewVersion {
            library: env.library,
            node: NodeId(doc.0),
            graph_version: None,
            label: None,
            size: three.size,
            modified_ns: Some(item.mtime_ns),
            modified_by: Some("Fake Editor"),
            by_user: None,
            blob: Some(three),
            reason: VersionReason::Covered,
            covered: true,
            now: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    // Ada's change goes on top of 3.0 as ShareCraft holds it.
    hold_due(&env.state).await;
    env.change(&env.admin, "Budget 2027.xlsx", b"four").await;
    doc
}

#[tokio::test]
async fn history_joins_sharepoint_held_and_waiting() {
    let env = Env::new().await;
    let doc = mock_up(&env).await;

    let history = env.history(doc).await;
    assert_eq!(history["online"], true);
    assert_eq!(history["kept"], true);
    let versions = rows(&history);
    assert_eq!(versions.len(), 4, "{history}");

    // Newest first: the waiting change, 3.0, 2.0, 1.0.
    let waiting = &versions[0];
    assert_eq!(waiting["kind"], "waiting");
    assert_eq!(waiting["where"], "sharecraft");
    assert_eq!(waiting["by"], "Ada Admin");
    assert_eq!(waiting["current"], true);
    assert_eq!(waiting["can_restore"], false);
    assert_eq!(waiting["size"], 4);
    assert_eq!(versions[1]["label"], "3.0");
    assert_eq!(versions[2]["label"], "2.0");
    assert_eq!(versions[3]["label"], "1.0");

    let three = &versions[1];
    assert_eq!(three["kind"], "sharepoint");
    assert_eq!(three["where"], "sharepoint");
    assert_eq!(three["by"], "Fake Editor");
    assert_eq!(three["held"], true);
    assert_eq!(three["covered"], true);
    assert_eq!(three["current"], false);
    assert_eq!(three["can_restore"], true);

    let two = &versions[2];
    assert_eq!(two["where"], "sharecraft");
    assert_eq!(two["held"], true);
    assert_eq!(two["covered"], false);

    let one = &versions[3];
    assert_eq!(one["where"], "sharepoint");
    assert_eq!(one["held"], false);
    assert_eq!(one["can_restore"], true, "online: fetched when restored");

    // Every row has its own revision and a time.
    for row in versions {
        assert_eq!(revision_of(row).len(), 40, "{row}");
        assert!(row["at"].as_str().is_some(), "{row}");
    }
    // The stored list keeps SharePoint's versions.
    let stored = env.db().versions_of(NodeId(doc.0)).await.unwrap();
    for label in ["1.0", "2.0", "3.0"] {
        assert!(
            stored
                .iter()
                .any(|v| v.graph_version.as_deref() == Some(label)),
            "{stored:?}"
        );
    }
}

#[tokio::test]
async fn person_shown_for_sharecraft_versions() {
    let env = Env::new().await;
    let sam = env.server.user("Sam Sender").await;
    let doc = env.listed_file("notes.txt", b"from sharepoint").await;
    env.db()
        .set_node_access(
            env.admin.id,
            env.library,
            Principal::User(sam.id),
            Some("editor"),
        )
        .await
        .unwrap();
    env.change(&sam, "notes.txt", b"from sam").await;
    assert_eq!(env.send_later().await, 1);
    env.sync().await;

    let history = env.history(doc).await;
    // SharePoint shows ShareCraft's own sign-in as the editor; History shows Sam (D136).
    let sent = labelled(&history, "2.0");
    assert_eq!(sent["by"], "Sam Sender");
    assert_eq!(sent["where"], "sharecraft");
    assert_eq!(sent["current"], true);
    assert_eq!(sent["can_restore"], false);
    let first = labelled(&history, "1.0");
    assert_eq!(first["by"], "Fake Editor");
    assert_eq!(first["where"], "sharepoint");
}

#[tokio::test]
async fn history_shows_while_away_from_the_stored_list() {
    let env = Env::new().await;
    let doc = mock_up(&env).await;
    let online = env.history(doc).await;

    env.fake.set_away(Some(AwayMode::Unreachable));
    let away = env.history(doc).await;
    assert_eq!(away["online"], false);
    assert_eq!(rows(&away).len(), rows(&online).len(), "{away}");
    for (seen, now) in rows(&online).iter().zip(rows(&away)) {
        assert_eq!(seen["revision"], now["revision"]);
        assert_eq!(seen["label"], now["label"]);
        assert_eq!(seen["by"], now["by"]);
    }
    // Not held and away: it cannot be opened or restored until SharePoint is back.
    let one = labelled(&away, "1.0");
    assert_eq!(one["held"], false);
    assert_eq!(one["can_restore"], false);
    let (status, body) = env.restore_as(&env.admin, doc, &revision_of(one)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_item_not_held");
    let (status, _) = env.open(doc, &revision_of(one)).await;
    // The usual offline answer for a file whose bytes are not here.
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    // A held one opens.
    let (status, bytes) = env.open(doc, &revision_of(labelled(&away, "3.0"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"three");
}

#[tokio::test]
async fn open_unheld_version_fetches_and_keeps_it() {
    let env = Env::new().await;
    let doc = env.listed_file("plan.txt", b"first plan").await;
    env.edit_in_sharepoint("plan.txt", b"second plan");
    env.sync().await;
    let history = env.history(doc).await;
    let first = labelled(&history, "1.0");
    assert_eq!(first["held"], false);
    let revision = revision_of(first);

    let before = env.downloads();
    let (status, bytes) = env.open(doc, &revision).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"first plan");
    assert_eq!(env.downloads(), before + 1);
    // Kept, as opened, and held from now on: no second download.
    let kept = env
        .db()
        .version_by_revision(NodeId(doc.0), &revision)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.reason, VersionReason::Opened);
    assert_eq!(kept.sha256, Some(BlobRef::of(b"first plan").sha256));
    let (status, bytes) = env.open(doc, &revision).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"first plan");
    assert_eq!(env.downloads(), before + 1);
    assert_eq!(labelled(&env.history(doc).await, "1.0")["held"], true);
    // The current file is unchanged.
    assert_eq!(env.current_bytes(doc).await, b"second plan");
    // Text that names no version of this file is not found.
    let (status, _) = env.open(doc, &"ab".repeat(20)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

async fn wait_scan_row(db: &records::Db, bytes: &[u8]) {
    let digest = BlobRef::of(bytes).sha256;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        if db.scan_state(&digest).await.unwrap().is_some() {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "scan row timed out");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn open_version_waits_for_scan() {
    let env = Env::new().await;
    let mut infected = b"old version ".to_vec();
    infected.extend_from_slice(&eicar());
    let doc = env.listed_file("report.txt", &infected).await;
    env.edit_in_sharepoint("report.txt", b"clean now");
    env.sync().await;
    let revision = revision_of(labelled(&env.history(doc).await, "1.0"));
    let scanner = FakeIcap::start("127.0.0.1:0".parse().unwrap(), Behaviour::default()).unwrap();
    env.db()
        .set_setting(env.admin.id, SCANNER_URL, json!(scanner.url()))
        .await
        .unwrap();

    let url = env.server.url(&format!("/api/docs/{}/content", doc.0));
    let http = env.server.http(Some(&env.admin));
    let opening = tokio::spawn(async move {
        let response = http
            .get(url)
            .query(&[("revision", revision.as_str())])
            .send()
            .await
            .unwrap();
        (response.status(), response.json::<Value>().await.unwrap())
    });
    wait_scan_row(&env.db(), &infected).await;
    assert_eq!(
        server::scan_once(&env.state, OffsetDateTime::now_utc()).await,
        1
    );
    let (status, body) = opening.await.unwrap();
    assert_eq!(status, StatusCode::LOCKED, "{body}");
    assert_eq!(body["scan"], "infected");
}

#[tokio::test]
async fn restore_queues_a_new_save_and_works_away() {
    let env = Env::new().await;
    let doc = env.listed_file("letter.txt", b"draft one").await;
    env.change(&env.admin, "letter.txt", b"draft two").await;
    assert_eq!(env.send_later().await, 1);
    env.sync().await;
    env.edit_in_sharepoint("letter.txt", b"draft three");
    env.sync().await;
    let history = env.history(doc).await;
    let two = revision_of(labelled(&history, "2.0"));
    let one = revision_of(labelled(&history, "1.0"));

    // SharePoint is away: a held version is restored all the same, as a queued save.
    env.fake.set_away(Some(AwayMode::Unreachable));
    let (status, body) = env.restore_as(&env.admin, doc, &two).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let restored = body["revision"].as_str().unwrap().to_owned();
    let pending = env
        .db()
        .pending_write(NodeId(doc.0))
        .await
        .unwrap()
        .expect("queued");
    assert_eq!(pending.blob, BlobRef::of(b"draft two"));
    assert_eq!(pending.revision, restored);
    assert_eq!(pending.by, env.admin.id);
    assert!(pending.flush, "not held back by the coalescing wait");
    assert_eq!(env.current_bytes(doc).await, b"draft two");
    let events = env
        .db()
        .events_of_kind("sharepoint.version_restored")
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].detail["revision"], two.as_str());
    assert_eq!(events[0].actor, Some(env.admin.id));
    // It shows as the change waiting.
    let away = env.history(doc).await;
    assert_eq!(rows(&away)[0]["kind"], "waiting");
    assert_eq!(rows(&away)[0]["revision"], restored.as_str());
    // A version not held cannot be restored while away.
    let (status, body) = env.restore_as(&env.admin, doc, &one).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_item_not_held");

    // Back: it goes to SharePoint and becomes a new version there.
    env.fake.set_away(None);
    assert_eq!(send_due(&env.state, OffsetDateTime::now_utc()).await, 1);
    assert_eq!(env.content("letter.txt"), b"draft two");
    env.sync().await;
    let back = env.history(doc).await;
    assert_eq!(labelled(&back, "4.0")["current"], true);
    // A version not held is fetched and restored when online.
    let (status, body) = env.restore_as(&env.admin, doc, &one).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(env.current_bytes(doc).await, b"draft one");
}

#[tokio::test]
async fn restore_needs_edit() {
    let env = Env::new().await;
    let viewer = env.server.user("Val Viewer").await;
    env.db()
        .set_node_access(
            env.admin.id,
            env.library,
            Principal::User(viewer.id),
            Some("viewer"),
        )
        .await
        .unwrap();
    let doc = env.listed_file("memo.txt", b"memo one").await;
    env.edit_in_sharepoint("memo.txt", b"memo two");
    env.sync().await;

    // A viewer sees History, with nothing to restore.
    let (status, history) = env.history_as(&viewer, doc).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert!(rows(&history).iter().all(|row| row["can_restore"] == false));
    let one = revision_of(labelled(&history, "1.0"));
    let (status, body) = env.restore_as(&viewer, doc, &one).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        env.db()
            .pending_write(NodeId(doc.0))
            .await
            .unwrap()
            .is_none()
    );
    // Someone with no access is told nothing.
    let stranger = env.server.user("Nobody Here").await;
    let (status, _) = env.history_as(&stranger, doc).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = env.restore_as(&stranger, doc, &one).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn read_only_library_history_online_only() {
    let env = Env::new().await;
    let doc = env.listed_file("minutes.txt", b"minutes one").await;
    env.edit_in_sharepoint("minutes.txt", b"minutes two");
    env.db()
        .set_source_mode(env.library, SourceMode::ReadOnly)
        .await
        .unwrap();
    env.sync().await;

    let history = env.history(doc).await;
    assert_eq!(history["kept"], false);
    assert_eq!(history["online"], true);
    assert_eq!(rows(&history).len(), 2, "{history}");
    assert!(rows(&history).iter().all(|row| row["can_restore"] == false));
    // Nothing stored.
    assert!(
        env.db()
            .versions_of(NodeId(doc.0))
            .await
            .unwrap()
            .is_empty()
    );
    // An older version opens all the same, and nothing is kept.
    let one = revision_of(labelled(&history, "1.0"));
    let (status, bytes) = env.open(doc, &one).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"minutes one");
    assert!(
        env.db()
            .versions_of(NodeId(doc.0))
            .await
            .unwrap()
            .is_empty()
    );
    // Restore is refused: the library takes no changes.
    let (status, body) = env.restore_as(&env.admin, doc, &one).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_read_only");
    // Away: the usual offline answer.
    env.fake.set_away(Some(AwayMode::Unreachable));
    let (status, body) = env.history_as(&env.admin, doc).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "source_unavailable");
}

/// In a read-only library an older version opens on its own: the current file is neither
/// fetched nor asked about, so its refusal (here: infected) does not stand in the way.
#[tokio::test]
async fn read_only_version_opens_while_the_current_file_is_refused() {
    let env = Env::new().await;
    let doc = env.listed_file("notes.txt", b"notes one").await;
    let mut infected = b"notes two ".to_vec();
    infected.extend_from_slice(&eicar());
    env.edit_in_sharepoint("notes.txt", &infected);
    env.db()
        .set_source_mode(env.library, SourceMode::ReadOnly)
        .await
        .unwrap();
    env.sync().await;
    let one = revision_of(labelled(&env.history(doc).await, "1.0"));
    let scanner = FakeIcap::start("127.0.0.1:0".parse().unwrap(), Behaviour::default()).unwrap();
    env.db()
        .set_setting(env.admin.id, SCANNER_URL, json!(scanner.url()))
        .await
        .unwrap();
    let downloads = env.downloads();

    let url = env.server.url(&format!("/api/docs/{}/content", doc.0));
    let http = env.server.http(Some(&env.admin));
    let mut opening = tokio::spawn(async move {
        let response = http
            .get(url)
            .query(&[("revision", one.as_str())])
            .send()
            .await
            .unwrap();
        (response.status(), response.bytes().await.unwrap().to_vec())
    });
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let (status, bytes) = loop {
        let _ = server::scan_once(&env.state, OffsetDateTime::now_utc()).await;
        if let Ok(answer) = tokio::time::timeout(Duration::from_millis(20), &mut opening).await {
            break answer.unwrap();
        }
        assert!(tokio::time::Instant::now() < deadline, "opening timed out");
    };
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(bytes, b"notes one");
    assert_eq!(
        env.downloads() - downloads,
        1,
        "only the version was fetched"
    );
}

/// A file session nobody is in any more (in its grace) is ended when a restore asks; while
/// someone is in it, the restore waits.
#[tokio::test]
async fn restore_ends_an_empty_file_session_at_once() {
    let env = Env::with_grace(common::LONG_GRACE).await;
    let doc = env.listed_file("letter.docx", b"letter one").await;
    hold_due(&env.state).await;
    env.edit_in_sharepoint("letter.docx", b"letter two");
    env.sync().await;
    hold_due(&env.state).await;
    let one = revision_of(labelled(&env.history(doc).await, "1.0"));

    // Someone has the file open in the editor: the restore waits, theirs included.
    let mut editor = FileClient::connect_as(&env.server, doc, &env.admin).await;
    let (status, body) = env.restore_as(&env.admin, doc, &one).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "sharepoint_room_open");
    assert!(
        env.db()
            .pending_write(NodeId(doc.0))
            .await
            .unwrap()
            .is_none()
    );

    // They leave. The empty session would stay open for a minute; the restore ends it and is
    // made at once (a moment's retry covers the leave reaching the session).
    editor.close().await;
    let mut answer = env.restore_as(&env.admin, doc, &one).await;
    for _ in 0..40 {
        if answer.0 != StatusCode::CONFLICT {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        answer = env.restore_as(&env.admin, doc, &one).await;
    }
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        env.db()
            .pending_write(NodeId(doc.0))
            .await
            .unwrap()
            .map(|pending| pending.blob),
        Some(BlobRef::of(b"letter one"))
    );
    assert_eq!(env.current_bytes(doc).await, b"letter one");
}

#[tokio::test]
async fn history_is_for_sharepoint_files_only() {
    let env = Env::new().await;
    let elsewhere = common::Site::library(&env.server).await;
    let response = env
        .server
        .http(Some(&env.admin))
        .post(env.server.url("/api/docs/upload"))
        .query(&[
            ("parent", elsewhere.0.to_string()),
            ("name", "plain.txt".to_owned()),
        ])
        .body(b"plain".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let body: Value = response.json().await.unwrap();
    let doc = DocId(body["id"].as_str().unwrap().parse().unwrap());
    let (status, _) = env.history_as(&env.admin, doc).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = env.restore_as(&env.admin, doc, &"ab".repeat(20)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

async fn send_live(socket: &mut common::Socket, message: &LiveClientMsg) {
    use futures_util::SinkExt;
    socket
        .send(tokio_tungstenite::tungstenite::Message::text(
            serde_json::to_string(message).unwrap(),
        ))
        .await
        .unwrap();
}

/// Joins `doc`'s live room as a browser editor; the catch-up's base revision.
async fn join(env: &Env, doc: DocId) -> (common::Socket, Option<String>) {
    use futures_util::StreamExt;
    let mut socket = common::open_socket(env.server.addr, doc, &env.admin).await;
    send_live(
        &mut socket,
        &LiveClientMsg::LiveJoin {
            client: ClientId(Uuid::new_v4()),
            protocol: protocol::live::LIVE_PROTOCOL,
            format: FORMAT.to_owned(),
            resume: None,
            seen: None,
            can_checkpoint: true,
            build: LiveBuild::Browser,
            returning_through: None,
            engine: None,
        },
    )
    .await;
    let revision = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                    if let LiveServerMsg::Catchup { revision, .. } =
                        serde_json::from_str(&text).unwrap()
                    {
                        return revision;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended: {other:?}"),
            }
        }
    })
    .await
    .expect("catch-up timed out");
    (socket, revision)
}

/// The bytes of `revision` of `doc` as the editor loads its base (Git first).
async fn bytes_at(env: &Env, doc: DocId, revision: &str) -> Vec<u8> {
    let (status, bytes) = env.open(doc, revision).await;
    assert_eq!(status, StatusCode::OK);
    bytes
}

/// Leaves the room, then restores `revision` once the room has closed: the answer.
async fn restore_after_leaving(
    env: &Env,
    doc: DocId,
    mut socket: common::Socket,
    revision: &str,
) -> (StatusCode, Value) {
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
    common::wait_out_grace().await;
    let mut answer = env.restore_as(&env.admin, doc, revision).await;
    for _ in 0..100 {
        if answer.0 != StatusCode::CONFLICT {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        answer = env.restore_as(&env.admin, doc, revision).await;
    }
    answer
}

#[tokio::test]
async fn restore_waits_while_a_live_room_is_open() {
    let env = Env::new().await;
    let doc = env.listed_file("book.xlsx", b"book one").await;
    hold_due(&env.state).await;
    // A room was open on 1.0, so the room's history holds its bytes.
    let (mut socket, _) = join(&env, doc).await;
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
    common::wait_out_grace().await;
    env.edit_in_sharepoint("book.xlsx", b"book two");
    env.sync().await;
    hold_due(&env.state).await;
    let one = revision_of(labelled(&env.history(doc).await, "1.0"));

    let (socket, revision) = join(&env, doc).await;
    assert_eq!(bytes_at(&env, doc, &revision.unwrap()).await, b"book two");
    let (status, body) = env.restore_as(&env.admin, doc, &one).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "sharepoint_room_open");
    assert_eq!(
        body["message"],
        "This file is open for editing, or was a moment ago. Try again in a minute, once it has closed."
    );
    assert!(
        env.db()
            .pending_write(NodeId(doc.0))
            .await
            .unwrap()
            .is_none()
    );
    // Once the room has closed, the restore is made; the next room opens on it, though the
    // room's history holds those bytes already.
    let (status, body) = restore_after_leaving(&env, doc, socket, &one).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (socket, revision) = join(&env, doc).await;
    let revision = revision.expect("the room opens on a revision");
    assert_eq!(bytes_at(&env, doc, &revision).await, b"book one");
    assert_eq!(
        env.db()
            .pending_write(NodeId(doc.0))
            .await
            .unwrap()
            .map(|pending| pending.blob),
        Some(BlobRef::of(b"book one"))
    );
    drop(socket);
}
