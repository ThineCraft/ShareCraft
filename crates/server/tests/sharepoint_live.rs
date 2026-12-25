//! Live rooms in read-and-write SharePoint libraries (design section 8): a GridCraft file there
//! co-authors live (other files keep their file session), the room opens from the held bytes
//! even while SharePoint is away, each checkpoint stages one coalesced write to the queue and the
//! last is sent when the room empties, a newer SharePoint version replaces under the room through
//! its outside-replacement recovery, the room's own write coming back is never taken for one, and
//! the room's Git checkpoints never become SharePoint versions. Against the fake Graph only;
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

use collab_core::ids::{ClientId, DocId, NodeId, Seq};
use common::live::FORMAT;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use fake_graph::{AwayMode, Config, FakeGraph};
use protocol::live::{
    LiveBuild, LiveClientMsg, LiveServerMsg, LocalNo, MajorReason, TicketPurpose,
};
use records::{NewGraphState, NewSource, SourceKind, SourceMode, VersionReason};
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
        Env::with(|_| {}).await
    }

    /// As [`Env::new`], with `more` changing the server's settings too.
    async fn with(more: fn(&mut server::Config)) -> Env {
        let fake = FakeGraph::start(Config::default()).unwrap();
        let bases = GraphBases::loopback(&fake.graph_base(), &fake.graph_base()).unwrap();
        let server = spawn_server_config_without_workers(|config| {
            config.graph_test_bases = Some(bases.clone());
            config.max_file_bytes = 512 * 1024 * 1024;
            common::enable_live_gridcraft(config);
            config.live_heartbeat = Duration::from_secs(1);
            config.live_checkpoint_quiet = Duration::from_millis(50);
            config.room_grace = common::SHORT_GRACE;
            more(config);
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

    /// `name` with `bytes` in SharePoint, listed and held by ShareCraft; its document.
    async fn held_file(&self, name: &str, bytes: &[u8]) -> DocId {
        self.file(name, bytes);
        self.sync().await;
        hold_due(&self.state).await;
        let node = self.node(name).await;
        let item = self.db().external_item(node).await.unwrap().unwrap();
        assert_eq!(item.sha256, Some(BlobRef::of(bytes).sha256), "held");
        DocId(node.0)
    }

    fn content(&self, name: &str) -> Option<Vec<u8>> {
        let id = self.fake.child(&self.drive, &self.root, name)?;
        self.fake.content(&self.drive, &id)
    }

    /// The session kind `GET /api/docs/{id}` answers.
    async fn session_kind(&self, doc: DocId) -> String {
        let (status, body) = call(
            &self.server,
            &self.admin,
            Method::GET,
            &format!("/api/docs/{}", doc.0),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["session"].as_str().unwrap().to_owned()
    }

    /// The bytes of `revision` of `doc`, as the editor loads its base.
    async fn bytes_at(&self, doc: DocId, revision: &str) -> Vec<u8> {
        let response = self
            .server
            .http(Some(&self.admin))
            .get(self.server.url(&format!("/api/docs/{}/content", doc.0)))
            .query(&[("revision", revision)])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.bytes().await.unwrap().to_vec()
    }

    /// The bytes of `doc`'s current version.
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

    /// The bytes of Git's current revision of `doc`, as the records name it.
    async fn git_current(&self, doc: DocId) -> [u8; 32] {
        let current = self
            .db()
            .document(doc)
            .await
            .unwrap()
            .unwrap()
            .revision
            .unwrap();
        self.git(doc)
            .into_iter()
            .find(|info| info.revision.to_string() == current)
            .and_then(|info| info.blob)
            .unwrap()
            .sha256
    }

    /// The Git history of `doc`, newest first.
    fn git(&self, doc: DocId) -> Vec<revisions::RevisionInfo> {
        let mut history = self.server.store().history(doc).unwrap();
        history.reverse();
        history
    }

    async fn pending_blob(&self, doc: DocId) -> Option<BlobRef> {
        self.db()
            .pending_write(NodeId(doc.0))
            .await
            .unwrap()
            .map(|pending| pending.blob)
    }

    /// Sends what is due once the 30-second coalescing wait is over.
    async fn send_later(&self) -> usize {
        send_due(
            &self.state,
            OffsetDateTime::now_utc() + time::Duration::seconds(31),
        )
        .await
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

/// Reads live frames from `socket` until `found` picks one.
async fn next_live<T>(
    socket: &mut common::Socket,
    found: impl Fn(LiveServerMsg) -> Option<T>,
) -> T {
    use futures_util::StreamExt;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                    if let Some(value) = found(serde_json::from_str(&text).unwrap()) {
                        return value;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended: {other:?}"),
            }
        }
    })
    .await
    .expect("live frame timed out")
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

/// Joins `doc` as a capable browser editor; the catch-up's base revision.
async fn join(env: &Env, doc: DocId) -> (common::Socket, Option<String>) {
    join_as(env, doc, FORMAT).await
}

/// [`join`] with the editor's live `format`.
async fn join_as(env: &Env, doc: DocId, format: &str) -> (common::Socket, Option<String>) {
    let mut socket = common::open_socket(env.server.addr, doc, &env.admin).await;
    send_live(
        &mut socket,
        &LiveClientMsg::LiveJoin {
            client: ClientId(Uuid::new_v4()),
            protocol: protocol::live::LIVE_PROTOCOL,
            format: format.to_owned(),
            resume: None,
            seen: None,
            can_checkpoint: true,
            build: LiveBuild::Browser,
            returning_through: None,
            engine: None,
        },
    )
    .await;
    let can_edit = next_live(&mut socket, |message| match message {
        LiveServerMsg::LiveJoined { can_edit, .. } => Some(can_edit),
        _ => None,
    })
    .await;
    assert!(can_edit, "a read-and-write SharePoint file is editable");
    let (head, revision) = next_live(&mut socket, |message| match message {
        LiveServerMsg::Catchup { head, revision, .. } => Some((head, revision)),
        _ => None,
    })
    .await;
    send_live(&mut socket, &LiveClientMsg::Heartbeat { seen: head }).await;
    (socket, revision)
}

async fn send_change(socket: &mut common::Socket, local: u64, seen: u64) {
    send_live(
        socket,
        &LiveClientMsg::Entry {
            local: LocalNo(local),
            seen: Seq(seen),
            format: FORMAT.to_owned(),
            payload: format!("change {local}"),
        },
    )
    .await;
}

/// A checkpoint ticket the room handed out.
struct Asked {
    ticket: Uuid,
    at: Seq,
    base: Option<String>,
    major: Option<MajorReason>,
}

async fn write_ticket(socket: &mut common::Socket) -> Asked {
    next_live(socket, |message| match message {
        LiveServerMsg::CheckpointTicket {
            ticket,
            purpose: TicketPurpose::Write,
            at,
            base,
            major,
        } => Some(Asked {
            ticket,
            at,
            base,
            major,
        }),
        _ => None,
    })
    .await
}

/// Uploads `file` as the checkpoint `asked` names; the answer.
async fn upload(env: &Env, doc: DocId, asked: &Asked, file: &[u8]) -> (StatusCode, Value) {
    let mut query = vec![
        ("ticket", asked.ticket.to_string()),
        ("at", asked.at.0.to_string()),
    ];
    if let Some(base) = &asked.base {
        query.push(("base", base.clone()));
    }
    let response = env
        .server
        .http(Some(&env.admin))
        .put(
            env.server
                .url(&format!("/api/docs/{}/live-checkpoint", doc.0)),
        )
        .query(&query)
        .header("x-sharecraft-session-data-length", 3)
        .body([b"ids".as_slice(), file].concat())
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

/// Makes change `local` and stores `file` as its checkpoint; the revision.
async fn checkpoint(
    env: &Env,
    doc: DocId,
    socket: &mut common::Socket,
    local: u64,
    file: &[u8],
) -> String {
    send_change(socket, local, local - 1).await;
    let asked = write_ticket(socket).await;
    assert_eq!(asked.at, Seq(local));
    let (status, body) = upload(env, doc, &asked, file).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["revision"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn gridcraft_file_opens_in_a_live_room() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    assert_eq!(env.session_kind(doc).await, "live");

    // The room's base is the held file, stored in Git as the base revision.
    let (mut socket, revision) = join(&env, doc).await;
    let revision = revision.expect("the room opens on the held bytes");
    assert_eq!(env.bytes_at(doc, &revision).await, b"book in sharepoint");
    assert_eq!(env.git(doc).len(), 1);

    // Changes are checkpointed as in an ordinary library.
    let saved = checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    assert_eq!(env.bytes_at(doc, &saved).await, b"book one");
    assert_eq!(env.current_bytes(doc).await, b"book one");
}

#[tokio::test]
async fn other_files_keep_the_file_session() {
    let env = Env::new().await;
    // A one-seat editor's file.
    let letter = env.held_file("letter.docx", b"letter").await;
    assert_eq!(env.session_kind(letter).await, "file");

    // A GridCraft file of a read-only SharePoint library opens as it does today.
    let book = env.held_file("book.xlsx", b"book").await;
    env.db()
        .set_source_mode(env.library, SourceMode::ReadOnly)
        .await
        .unwrap();
    assert_eq!(env.session_kind(book).await, "file");
    assert!(env.git(book).is_empty(), "nothing was stored in Git");
}

/// A password-protected Word document is edited one person at a time, judged by the bytes the
/// library holds now, not its Git history: a save outside a room only queues its write, so a
/// password taken off there must bring co-authoring back while Git still holds the protected
/// version.
#[tokio::test]
async fn a_word_file_is_judged_by_its_held_bytes() {
    const LOCKED: &[u8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1 a protected package";
    let env = Env::with(common::enable_live_wordcraft).await;
    let doc = env.held_file("letter.docx", b"PK\x03\x04 a package").await;
    assert_eq!(env.session_kind(doc).await, "live");

    // In the room someone saves it with a password: Git's current version is the protected one,
    // and so is SharePoint's once the write is sent.
    let (mut socket, _) = join_as(&env, doc, "wordcraft/1").await;
    send_live(
        &mut socket,
        &LiveClientMsg::Entry {
            local: LocalNo(1),
            seen: Seq(0),
            format: "wordcraft/1".to_owned(),
            payload: "change 1".to_owned(),
        },
    )
    .await;
    let asked = write_ticket(&mut socket).await;
    let (status, body) = upload(&env, doc, &asked, LOCKED).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
    common::wait_out_grace().await;
    assert_eq!(env.send_later().await, 1);
    env.sync().await;
    hold_due(&env.state).await;
    assert_eq!(env.git_current(doc).await, BlobRef::of(LOCKED).sha256);
    assert_eq!(env.session_kind(doc).await, "file", "one person at a time");

    // The password comes off and the file is saved again in ShareCraft, outside a room: the
    // write waits in the queue, and Git still holds the protected version.
    const OPEN: &[u8] = b"PK\x03\x04 open again";
    // The file session opens once the room has ended.
    let mut tries = 0;
    let mut seat = loop {
        let mut seat = common::FileClient::open_as(&env.server, doc, &env.admin).await;
        seat.pump_until(|c| c.joined || c.closed).await;
        if seat.joined {
            break seat;
        }
        tries += 1;
        assert!(tries < 100, "the file session never opened");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let token = seat.token().expect("the file session's seat");
    let (status, answer) = call(
        &env.server,
        &env.admin,
        Method::GET,
        &format!("/api/docs/{}", doc.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let base = answer["revision"].as_str().unwrap().to_owned();
    let saved = env
        .server
        .http(Some(&env.admin))
        .put(env.server.url(&format!("/api/docs/{}/content", doc.0)))
        .query(&[("base", base.as_str())])
        .header("x-sharecraft-seat", token)
        .body(OPEN.to_vec())
        .send()
        .await
        .unwrap();
    assert!(saved.status().is_success(), "{}", saved.status());
    seat.close().await;
    assert_eq!(env.pending_blob(doc).await, Some(BlobRef::of(OPEN)));
    assert_eq!(env.git_current(doc).await, BlobRef::of(LOCKED).sha256);
    assert_eq!(env.session_kind(doc).await, "live", "edited together again");
}

#[tokio::test]
async fn room_opens_while_away_from_held_bytes() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"held book").await;
    // Listed but never fetched.
    env.file("unheld.xlsx", b"not here");
    env.sync().await;
    let unheld = DocId(env.node("unheld.xlsx").await.0);
    env.fake.set_away(Some(AwayMode::Unreachable));

    let (mut socket, revision) = join(&env, doc).await;
    let revision = revision.expect("the room opens on the held bytes");
    assert_eq!(env.bytes_at(doc, &revision).await, b"held book");
    // Editing carries on: the checkpoint waits in the queue.
    checkpoint(&env, doc, &mut socket, 1, b"edited away").await;
    assert_eq!(
        env.pending_blob(doc).await,
        Some(BlobRef::of(b"edited away"))
    );

    // A file whose bytes are not held gives the usual offline answer.
    let response = env
        .server
        .http(Some(&env.admin))
        .get(env.server.url(&format!("/api/docs/{}/content", unheld.0)))
        .send()
        .await
        .unwrap();
    let offline = response.status().as_u16();
    assert_ne!(offline, 200);
    let request = common::ws_request(
        env.server.addr,
        &format!("/ws/docs/{}", unheld.0),
        Some(&env.admin.cookie),
    );
    assert_eq!(common::handshake_status(request).await, offline);
}

#[tokio::test]
async fn checkpoints_stage_one_coalesced_write() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    for n in 1..=3_u64 {
        checkpoint(&env, doc, &mut socket, n, format!("book {n}").as_bytes()).await;
    }
    assert_eq!(env.pending_blob(doc).await, Some(BlobRef::of(b"book 3")));
    let before = env.fake.writes();
    assert_eq!(send_due(&env.state, OffsetDateTime::now_utc()).await, 0);
    assert_eq!(env.fake.writes(), before, "nothing before the 30 seconds");
    assert_eq!(env.send_later().await, 1);
    assert_eq!(
        env.fake.writes(),
        before + 1,
        "one write for three checkpoints"
    );
    assert_eq!(env.content("book.xlsx").unwrap(), b"book 3");
    assert!(env.pending_blob(doc).await.is_none());
}

#[tokio::test]
async fn last_save_flushed_when_room_empties() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    checkpoint(&env, doc, &mut socket, 1, b"last book").await;
    assert_eq!(
        send_due(&env.state, OffsetDateTime::now_utc()).await,
        0,
        "the save waits while the room is open"
    );

    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
    // The room empties and flushes its last save: it is due now, not in 30 seconds.
    let mut sent = 0;
    for _ in 0..100 {
        sent = send_due(&env.state, OffsetDateTime::now_utc()).await;
        if sent > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(sent, 1);
    assert_eq!(env.content("book.xlsx").unwrap(), b"last book");
}

#[tokio::test]
async fn newer_sharepoint_version_replaces_under_the_room() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    assert_eq!(env.send_later().await, 1);
    env.sync().await;
    hold_due(&env.state).await;

    // Someone edits the file in SharePoint; ShareCraft lists it and holds the new bytes.
    let id = env.fake.child(&env.drive, &env.root, "book.xlsx").unwrap();
    assert!(
        env.fake
            .set_content(&env.drive, &id, b"edited in sharepoint")
    );
    env.sync().await;
    hold_due(&env.state).await;
    assert_eq!(env.current_bytes(doc).await, b"edited in sharepoint");

    // The room's next checkpoint meets the newer version.
    send_change(&mut socket, 2, 1).await;
    let stale = write_ticket(&mut socket).await;
    let (status, body) = upload(&env, doc, &stale, b"book two").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // The outside-replacement recovery asks for the room's state and puts it back on top of
    // SharePoint's version (design section 8).
    let recovery = write_ticket(&mut socket).await;
    assert_eq!(
        (recovery.at, recovery.major),
        (Seq(2), Some(MajorReason::OutsideReplacement))
    );
    let (status, body) = upload(&env, doc, &recovery, b"room state at two").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let git = env.git(doc);
    assert_eq!(
        git[0].blob.unwrap().sha256,
        BlobRef::of(b"room state at two").sha256,
        "the room's unsaved change is current"
    );
    assert!(
        git.iter().any(|info| info
            .blob
            .is_some_and(|blob| blob.sha256 == BlobRef::of(b"edited in sharepoint").sha256)),
        "SharePoint's version is in the room's history below it"
    );
    assert_eq!(env.current_bytes(doc).await, b"room state at two");
    // It is queued as a normal save, and SharePoint's version is kept as covered.
    assert_eq!(
        env.pending_blob(doc).await,
        Some(BlobRef::of(b"room state at two"))
    );
    let versions = env.db().versions_of(NodeId(doc.0)).await.unwrap();
    let covered = versions
        .iter()
        .find(|version| version.reason == VersionReason::Covered)
        .unwrap_or_else(|| panic!("no covered version: {versions:?}"));
    assert!(covered.covered);
    assert_eq!(
        covered.sha256,
        Some(BlobRef::of(b"edited in sharepoint").sha256)
    );

    // Everyone loads the room's state and changes go on on top of it.
    let current = next_live(&mut socket, |message| match message {
        LiveServerMsg::Catchup {
            base: Seq(2),
            revision,
            ..
        } => revision,
        _ => None,
    })
    .await;
    assert_eq!(env.bytes_at(doc, &current).await, b"room state at two");
    next_live(&mut socket, |message| {
        matches!(message, LiveServerMsg::ChangesResumed).then_some(())
    })
    .await;
    // The room's change reaches SharePoint; nothing else is covered on the way.
    let before = env.fake.writes();
    assert_eq!(env.send_later().await, 1);
    assert_eq!(env.fake.writes(), before + 1);
    assert_eq!(env.content("book.xlsx").unwrap(), b"room state at two");
    let covered = env
        .db()
        .versions_of(NodeId(doc.0))
        .await
        .unwrap()
        .into_iter()
        .filter(|version| version.reason == VersionReason::Covered)
        .count();
    assert_eq!(covered, 1);

    send_change(&mut socket, 3, 2).await;
    let next = write_ticket(&mut socket).await;
    assert_eq!(next.base.as_deref(), Some(current.as_str()));
    let (status, body) = upload(&env, doc, &next, b"book three").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(env.send_later().await, 1);
    assert_eq!(env.content("book.xlsx").unwrap(), b"book three");
}

#[tokio::test]
async fn a_missed_stage_does_not_revert_the_room() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    assert_eq!(env.send_later().await, 1);
    env.sync().await;
    hold_due(&env.state).await;

    // A checkpoint whose write is lost from the queue (as a failed stage leaves it): Git holds
    // it, while the item still holds ShareCraft's own last sent bytes.
    checkpoint(&env, doc, &mut socket, 2, b"book two").await;
    assert!(
        env.db()
            .drop_write(NodeId(doc.0), &BlobRef::of(b"book two").sha256)
            .await
            .unwrap()
    );
    let revisions = env.git(doc).len();

    // The room's next checkpoint is not met by its own older save, and the queue catches up.
    send_change(&mut socket, 3, 2).await;
    let asked = write_ticket(&mut socket).await;
    assert_eq!(asked.major, None);
    let (status, body) = upload(&env, doc, &asked, b"book three").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(env.git(doc).len(), revisions + 1, "nothing adopted");
    assert_eq!(
        env.pending_blob(doc).await,
        Some(BlobRef::of(b"book three"))
    );

    // Lost again, the write is queued again when the room empties, and sent.
    assert!(
        env.db()
            .drop_write(NodeId(doc.0), &BlobRef::of(b"book three").sha256)
            .await
            .unwrap()
    );
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
    let mut sent = 0;
    for _ in 0..100 {
        sent = send_due(&env.state, OffsetDateTime::now_utc()).await;
        if sent > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(sent, 1);
    assert_eq!(env.content("book.xlsx").unwrap(), b"book three");
    assert!(
        env.db()
            .events_of_kind("live.checkpoint_stale")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn queued_write_is_not_replaced_by_a_newer_version() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    let revisions = env.git(doc).len();

    // SharePoint changes while the room's save waits in the queue.
    let id = env.fake.child(&env.drive, &env.root, "book.xlsx").unwrap();
    assert!(env.fake.set_content(&env.drive, &id, b"edited meanwhile"));
    env.sync().await;
    hold_due(&env.state).await;
    assert_eq!(env.git(doc).len(), revisions, "nothing adopted");

    // The room goes on; section 7 applies when the save is sent: SharePoint's version is
    // covered and ours goes on top.
    send_change(&mut socket, 2, 1).await;
    let asked = write_ticket(&mut socket).await;
    assert_eq!(asked.major, None);
    let (status, body) = upload(&env, doc, &asked, b"book two").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(env.send_later().await, 1);
    assert_eq!(env.content("book.xlsx").unwrap(), b"book two");
    let versions = env.db().versions_of(NodeId(doc.0)).await.unwrap();
    assert!(
        versions.iter().any(|version| version.covered
            && version.sha256 == Some(BlobRef::of(b"edited meanwhile").sha256)),
        "{versions:?}"
    );
}

#[tokio::test]
async fn own_echo_does_not_replace_the_room() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    assert_eq!(env.send_later().await, 1);
    let revisions = env.git(doc).len();

    // SharePoint lists the room's own write back.
    env.sync().await;
    hold_due(&env.state).await;
    assert_eq!(env.git(doc).len(), revisions, "nothing adopted");
    // The next write's answer names another hash (as when SharePoint rewrites an Office file
    // on upload): its echo is not taken for a newer version either.
    checkpoint(&env, doc, &mut socket, 2, b"book two").await;
    let revisions = env.git(doc).len();
    env.fake.rewrite_next_upload();
    assert_eq!(env.send_later().await, 1);
    env.sync().await;
    hold_due(&env.state).await;
    assert_eq!(env.git(doc).len(), revisions, "nothing adopted");
    // The item's bytes are compared before each checkpoint: with Git's current bytes, which
    // are the ones sent (see `a_missed_stage_does_not_revert_the_room` for the item holding
    // an older own write).
    let item = env
        .db()
        .external_item(NodeId(doc.0))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.sha256, Some(BlobRef::of(b"book two").sha256));

    // The room's next checkpoint goes on as before.
    send_change(&mut socket, 3, 2).await;
    let asked = write_ticket(&mut socket).await;
    assert_eq!(asked.major, None);
    let (status, body) = upload(&env, doc, &asked, b"book three").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        env.db()
            .events_of_kind("live.checkpoint_stale")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn git_history_not_in_history() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    for n in 1..=3_u64 {
        checkpoint(&env, doc, &mut socket, n, format!("book {n}").as_bytes()).await;
    }
    assert_eq!(env.send_later().await, 1);
    // Git keeps the room's checkpoints, internally.
    assert!(env.git(doc).len() >= 4);
    // History (Task 13) lists SharePoint's versions and what ShareCraft sent or kept: the
    // checkpoints that never went to SharePoint are none of them.
    let versions = env.db().versions_of(NodeId(doc.0)).await.unwrap();
    for checkpoint in [b"book 1".as_slice(), b"book 2"] {
        let sha256 = BlobRef::of(checkpoint).sha256;
        assert!(
            versions
                .iter()
                .all(|version| version.sha256 != Some(sha256)),
            "{versions:?}"
        );
    }
    assert!(
        versions
            .iter()
            .any(|version| version.sha256 == Some(BlobRef::of(b"book 3").sha256)),
        "{versions:?}"
    );
}

#[tokio::test]
async fn sharepoint_restore_to_an_older_version_is_taken_in() {
    let env = Env::new().await;
    // V: the version the room opened on, taken in from SharePoint.
    let doc = env.held_file("book.xlsx", b"version v").await;
    let (mut socket, _) = join(&env, doc).await;
    // W: the room's save, sent.
    checkpoint(&env, doc, &mut socket, 1, b"version w").await;
    assert_eq!(env.send_later().await, 1);
    env.sync().await;
    hold_due(&env.state).await;
    assert_eq!(env.git_current(doc).await, BlobRef::of(b"version w").sha256);

    // Someone in SharePoint restores V: a new tag, with bytes the room had before.
    let id = env.fake.child(&env.drive, &env.root, "book.xlsx").unwrap();
    assert!(env.fake.set_content(&env.drive, &id, b"version v"));
    env.sync().await;
    hold_due(&env.state).await;

    // It is taken in as SharePoint's newer version, not undone.
    assert_eq!(env.git_current(doc).await, BlobRef::of(b"version v").sha256);
    assert!(
        env.pending_blob(doc).await.is_none(),
        "W is not queued again"
    );
    assert_eq!(env.current_bytes(doc).await, b"version v");
    // The room's next checkpoint meets it as an outside replacement.
    send_change(&mut socket, 2, 1).await;
    let asked = write_ticket(&mut socket).await;
    let (status, body) = upload(&env, doc, &asked, b"version x").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

/// Discard of a live room's queued save: refused while the room is open (its next checkpoint
/// would queue the bytes again), and once it has closed the discard sticks. Neither a live-base
/// read nor opening the room again queues the discarded bytes, and the room opens on SharePoint's.
#[tokio::test]
async fn discarded_live_change_stays_discarded() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    assert_eq!(env.pending_blob(doc).await, Some(BlobRef::of(b"book one")));
    let route = format!("/api/libraries/{}/source/writes/{}", env.library.0, doc.0);

    // While the room is open the discard is refused, and the save stays queued.
    let (status, body) = call(&env.server, &env.admin, Method::DELETE, &route, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "sharepoint_room_open");
    assert_eq!(env.pending_blob(doc).await, Some(BlobRef::of(b"book one")));

    // Once the room has closed, the discard is made.
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
    let mut answer = (StatusCode::CONFLICT, Value::Null);
    for _ in 0..100 {
        answer = call(&env.server, &env.admin, Method::DELETE, &route, None).await;
        if answer.0 != StatusCode::CONFLICT {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(answer.0, StatusCode::NO_CONTENT, "{}", answer.1);
    assert!(env.pending_blob(doc).await.is_none());

    // A live-base read does not queue the discarded bytes again.
    let response = env
        .server
        .http(Some(&env.admin))
        .get(env.server.url(&format!("/api/docs/{}/live-base", doc.0)))
        .query(&[("at", "0")])
        .send()
        .await
        .unwrap();
    // The held bytes are brought in step before the position is judged, whatever the answer.
    assert_ne!(response.status(), StatusCode::BAD_REQUEST);
    assert!(env.pending_blob(doc).await.is_none(), "queued again");
    assert_eq!(
        env.git_current(doc).await,
        BlobRef::of(b"book in sharepoint").sha256
    );

    // Nor does opening the room: it opens on SharePoint's bytes.
    let (mut socket, revision) = join(&env, doc).await;
    let revision = revision.expect("the room opens on the held bytes");
    assert_eq!(env.bytes_at(doc, &revision).await, b"book in sharepoint");
    assert!(env.pending_blob(doc).await.is_none(), "queued again");
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(env.pending_blob(doc).await.is_none(), "queued again");
    assert_eq!(env.send_later().await, 0);
    assert_eq!(env.content("book.xlsx").unwrap(), b"book in sharepoint");
}

/// A room's edits after its last saved checkpoint (the room emptied before saving them) reach
/// the queue only when the file opens again: switching to read-only meanwhile would strand them,
/// so it is refused.
#[tokio::test]
async fn read_only_switch_waits_for_an_unsaved_tail() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    assert_eq!(env.send_later().await, 1);
    // A change the room never saves: its checkpoint ticket is not answered.
    send_change(&mut socket, 2, 1).await;
    write_ticket(&mut socket).await;
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
    let route = format!("/api/libraries/{}/source", env.library.0);
    let mut answer = (StatusCode::CONFLICT, Value::Null);
    for _ in 0..100 {
        send_due(&env.state, OffsetDateTime::now_utc()).await;
        answer = call(
            &env.server,
            &env.admin,
            Method::PATCH,
            &route,
            Some(json!({ "mode": "read_only" })),
        )
        .await;
        if answer.1["error"] != "sharepoint_room_open" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(answer.0, StatusCode::CONFLICT, "{}", answer.1);
    assert_eq!(
        answer.1["error"], "sharepoint_unsaved_edits",
        "{}",
        answer.1
    );
    let (config, _) = env.db().source_of(env.library).await.unwrap().unwrap();
    assert_eq!(config.mode, SourceMode::ReadWrite);
}

/// A room that opens while the switch to read-only is being made: it waits for the switch, and
/// then opens as the read-only file it now is, never as a live room whose saves are refused.
#[tokio::test]
async fn no_live_room_opens_during_the_read_only_switch() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (reached, release) = server::sharepoint_switch::hold_next_read_only_for_tests(env.library);
    let route = format!("/api/libraries/{}/source", env.library.0);
    let request = env
        .server
        .http(Some(&env.admin))
        .patch(env.server.url(&route))
        .json(&json!({ "mode": "read_only" }));
    let switch = tokio::spawn(async move { request.send().await.unwrap().status() });
    reached.notified().await;

    // Someone opens the file while the switch has looked for open rooms and found none.
    let addr = env.server.addr;
    let cookie_user = env.admin.clone();
    let opening = tokio::spawn(async move {
        let mut socket = common::open_socket(addr, doc, &cookie_user).await;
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
        // A live room answers `live_joined`; a file session closes on a live join.
        use futures_util::StreamExt;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match socket.next().await {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        if matches!(
                            serde_json::from_str::<LiveServerMsg>(&text),
                            Ok(LiveServerMsg::LiveJoined { .. })
                        ) {
                            return true;
                        }
                    }
                    Some(Ok(_)) => {}
                    _ => return false,
                }
            }
        })
        .await
        .unwrap_or(false)
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    release.notify_one();
    assert_eq!(switch.await.unwrap(), StatusCode::OK);
    assert!(
        !opening.await.unwrap(),
        "a live room opened on a read-only file"
    );
    let (config, _) = env.db().source_of(env.library).await.unwrap().unwrap();
    assert_eq!(config.mode, SourceMode::ReadOnly);
}

#[tokio::test]
async fn read_only_switch_waits_for_open_rooms() {
    let env = Env::new().await;
    let doc = env.held_file("book.xlsx", b"book in sharepoint").await;
    let (mut socket, _) = join(&env, doc).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    assert_eq!(env.send_later().await, 1);
    let route = format!("/api/libraries/{}/source", env.library.0);

    let (status, body) = call(
        &env.server,
        &env.admin,
        Method::PATCH,
        &route,
        Some(json!({ "mode": "read_only" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "sharepoint_room_open");
    assert_eq!(
        body["message"],
        "Someone is editing a file in this library. Try again when they have closed it."
    );
    let (config, _) = env.db().source_of(env.library).await.unwrap().unwrap();
    assert_eq!(config.mode, SourceMode::ReadWrite);

    // Once the room has closed (and its last save is sent), the switch is made.
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
    let mut answer = (StatusCode::CONFLICT, Value::Null);
    for _ in 0..100 {
        send_due(&env.state, OffsetDateTime::now_utc()).await;
        answer = call(
            &env.server,
            &env.admin,
            Method::PATCH,
            &route,
            Some(json!({ "mode": "read_only" })),
        )
        .await;
        if answer.0 == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let (config, _) = env.db().source_of(env.library).await.unwrap().unwrap();
    assert_eq!(config.mode, SourceMode::ReadOnly);
}
