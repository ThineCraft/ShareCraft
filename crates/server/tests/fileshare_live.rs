//! Live rooms in read-and-write file-share libraries: a GridCraft file there co-authors live, and
//! each checkpoint stages one coalesced save to the file-share queue, flushed when the room
//! empties, so the room's edits reach the share. An edit made on the share while the room is open
//! goes under the room's state and is kept, in the holding folder and in History. Against the fake
//! share only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use collab_core::ids::{ClientId, DocId, NodeId, Seq};
use common::fake_share::FakeShare;
use common::live::FORMAT;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use protocol::live::{
    LiveBuild, LiveClientMsg, LiveServerMsg, LocalNo, MajorReason, TicketPurpose,
};
use reqwest::{Method, StatusCode};
use revisions::BlobRef;
use serde_json::{Value, json};
use server::AppState;
use server::source_sync::sync_once;
use server::write_queue::send_due;
use time::OffsetDateTime;
use uuid::Uuid;

#[cfg(windows)]
const ROOT: &str = r"C:\fileshare-live";
#[cfg(not(windows))]
const ROOT: &str = "/fileshare-live";

struct Env {
    server: TestServer,
    fake: FakeShare,
    admin: TestUser,
    state: AppState,
    library: NodeId,
    doc: DocId,
}

impl Env {
    /// A file-share library connected read and write, with live GridCraft and `book.xlsx` on the
    /// share, listed.
    async fn new() -> Self {
        let server = spawn_server_config_without_workers(|c| {
            common::enable_live_gridcraft(c);
            c.live_heartbeat = Duration::from_secs(1);
            c.live_checkpoint_quiet = Duration::from_millis(50);
            c.room_grace = common::SHORT_GRACE;
        })
        .await;
        let admin = server.admin("Share admin").await;
        let site_library = common::Site::library(&server).await;
        let db = server.records_db();
        let site = db.node(site_library).await.unwrap().unwrap().site;
        let state = server.app_state().await;
        let fake = FakeShare::new(ROOT);
        fake.put("book.xlsx", b"book on the share");
        state.shares().set_fs(Arc::new(fake.clone()));
        db.set_setting(admin.id, records::SHARE_ROOTS, json!([ROOT]))
            .await
            .unwrap();
        let (status, answer) = call(
            &server,
            &admin,
            Method::POST,
            &format!("/api/sites/{}/libraries/share", site.0),
            Some(json!({"name": "Shared", "path": ROOT})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        let library = NodeId(answer["id"].as_str().unwrap().parse().unwrap());
        sync_once(&state, library, OffsetDateTime::now_utc())
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + common::TIMEOUT;
        while db.source_of(library).await.unwrap().unwrap().0.mode != records::SourceMode::ReadWrite
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "never read and write"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let id: Uuid = sqlx::query_scalar(
            "select id from nodes where parent_id = $1 and name = 'book.xlsx' \
             and deleted_at is null",
        )
        .bind(library.0)
        .fetch_one(db.test_pool())
        .await
        .unwrap();
        Self {
            server,
            fake,
            admin,
            state,
            library,
            doc: DocId(id),
        }
    }

    fn db(&self) -> records::Db {
        self.server.records_db()
    }

    async fn pending(&self) -> Option<BlobRef> {
        self.db()
            .pending_write(NodeId(self.doc.0))
            .await
            .unwrap()
            .map(|pending| pending.blob)
    }

    /// One turn of the worker at `after` from now.
    async fn send_at(&self, after: Duration) -> usize {
        let at = OffsetDateTime::now_utc() + time::Duration::try_from(after).unwrap();
        send_due(&self.state, at).await
    }

    /// Turns of the worker until the share holds `bytes` as the book, for up to five seconds.
    async fn sent(&self, bytes: &[u8]) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            self.send_at(Duration::ZERO).await;
            if self.fake.bytes("book.xlsx").as_deref() == Some(bytes) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the share holds {:?}",
                self.fake
                    .bytes("book.xlsx")
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// How many `kind` events were logged, waiting a moment for the first.
    async fn events(&self, kind: &str) -> usize {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while self.db().events_of_kind(kind).await.unwrap().is_empty()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.db().events_of_kind(kind).await.unwrap().len()
    }

    /// The paths in the holding folder's covered part.
    fn covered(&self) -> Vec<String> {
        self.fake
            .paths()
            .into_iter()
            .filter(|p| p.starts_with(".sharecraft-bin/covered/") && p.ends_with(".xlsx"))
            .collect()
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

/// Joins the book as the admin from a browser editor that writes checkpoints.
async fn join(env: &Env) -> common::Socket {
    join_at(env).await.0
}

/// [`join`], with the catch-up's head.
async fn join_at(env: &Env) -> (common::Socket, Seq) {
    let mut socket = common::open_socket(env.server.addr, env.doc, &env.admin).await;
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
    let can_edit = next_live(&mut socket, |message| match message {
        LiveServerMsg::LiveJoined { can_edit, .. } => Some(can_edit),
        _ => None,
    })
    .await;
    assert!(can_edit, "a read-and-write file-share file is editable");
    let head = next_live(&mut socket, |message| match message {
        LiveServerMsg::Catchup { head, .. } => Some(head),
        _ => None,
    })
    .await;
    send_live(&mut socket, &LiveClientMsg::Heartbeat { seen: head }).await;
    (socket, head)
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

async fn upload(env: &Env, asked: &Asked, file: &[u8]) -> (StatusCode, Value) {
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
                .url(&format!("/api/docs/{}/live-checkpoint", env.doc.0)),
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

async fn checkpoint(env: &Env, socket: &mut common::Socket, local: u64, file: &[u8]) {
    send_change(socket, local, local - 1).await;
    let asked = write_ticket(socket).await;
    assert_eq!(asked.at, Seq(local));
    let (status, body) = upload(env, &asked, file).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn leave(mut socket: common::Socket) {
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
}

#[tokio::test]
async fn a_live_checkpoint_reaches_the_share() {
    let env = Env::new().await;
    let mut socket = join(&env).await;
    checkpoint(&env, &mut socket, 1, b"book one").await;
    // The checkpoint waits in the file-share queue as a coalesced save.
    assert_eq!(env.pending().await, Some(BlobRef::of(b"book one")));
    checkpoint(&env, &mut socket, 2, b"book two").await;
    assert_eq!(env.pending().await, Some(BlobRef::of(b"book two")));
    assert_eq!(env.db().write_queue(env.library).await.unwrap().len(), 1);
    // Past the coalescing wait the room's save reaches the share while the room is open.
    env.send_at(Duration::from_secs(31)).await;
    assert_eq!(
        env.fake.bytes("book.xlsx").as_deref(),
        Some(b"book two".as_slice())
    );
    assert_eq!(env.pending().await, None);
    leave(socket).await;
}

#[tokio::test]
async fn the_last_leave_writes_the_room_to_the_share() {
    let env = Env::new().await;
    let mut socket = join(&env).await;
    checkpoint(&env, &mut socket, 1, b"last book").await;
    // Still in the room: the save waits for the coalescing time.
    env.send_at(Duration::ZERO).await;
    assert_eq!(
        env.fake.bytes("book.xlsx").as_deref(),
        Some(b"book on the share".as_slice())
    );
    // The last person leaves: written at once.
    leave(socket).await;
    env.sent(b"last book").await;
    assert_eq!(env.pending().await, None);
}

/// An edit made on the share while the room is open and nothing waits: the room's next
/// checkpoint goes back on top of it, and the share's version is kept in the holding folder and
/// in History.
#[tokio::test]
async fn an_outside_edit_on_the_share_is_kept_under_the_room() {
    let env = Env::new().await;
    let mut socket = join(&env).await;
    checkpoint(&env, &mut socket, 1, b"room book").await;
    env.send_at(Duration::from_secs(31)).await;
    assert_eq!(
        env.fake.bytes("book.xlsx").as_deref(),
        Some(b"room book".as_slice())
    );
    assert_eq!(env.pending().await, None);

    env.fake.put("book.xlsx", b"edited on the share");
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    server::sharepoint_hold::hold_due(&env.state).await;

    // The room's next checkpoint meets the share's version and recovers on top of it.
    send_change(&mut socket, 2, 1).await;
    let stale = write_ticket(&mut socket).await;
    let (status, body) = upload(&env, &stale, b"book two").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let recovery = write_ticket(&mut socket).await;
    assert_eq!(
        (recovery.at, recovery.major),
        (Seq(2), Some(MajorReason::OutsideReplacement))
    );
    let (status, body) = upload(&env, &recovery, b"room state at two").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(env.pending().await, Some(BlobRef::of(b"room state at two")));

    env.send_at(Duration::from_secs(31)).await;
    assert_eq!(
        env.fake.bytes("book.xlsx").as_deref(),
        Some(b"room state at two".as_slice())
    );
    let covered = env.covered();
    assert_eq!(covered.len(), 1, "{:?}", env.fake.paths());
    assert_eq!(
        env.fake.bytes(&covered[0]).as_deref(),
        Some(b"edited on the share".as_slice())
    );
    let kept: Vec<_> = env
        .db()
        .versions_of(NodeId(env.doc.0))
        .await
        .unwrap()
        .into_iter()
        .filter(|v| v.covered)
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(
        kept[0].sha256,
        Some(BlobRef::of(b"edited on the share").sha256)
    );
    assert_eq!(env.events("share.covered").await, 1);
    leave(socket).await;
}

/// A room opens on the share's current bytes: a version changed on the share after an earlier
/// room closed is the next room's base, not the earlier room's last state.
#[tokio::test]
async fn the_room_opens_on_the_share_current_bytes() {
    let env = Env::new().await;
    let mut socket = join(&env).await;
    checkpoint(&env, &mut socket, 1, b"room book").await;
    leave(socket).await;
    env.sent(b"room book").await;
    common::wait_out_grace().await;

    env.fake.put("book.xlsx", b"newer on the share");
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    let (mut socket, head) = join_at(&env).await;
    send_change(&mut socket, 1, head.0).await;
    let asked = write_ticket(&mut socket).await;
    // The ticket's base is the revision the room opened on: the share's bytes.
    let base = asked.base.clone().expect("a base revision");
    let response = env
        .server
        .http(Some(&env.admin))
        .get(env.server.url(&format!("/api/docs/{}/content", env.doc.0)))
        .query(&[("revision", base.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.bytes().await.unwrap().as_ref(),
        b"newer on the share"
    );
    leave(socket).await;
}

/// A room that cannot open because the share is away says so in the file share's words, not
/// SharePoint's.
#[tokio::test]
async fn a_room_refused_while_the_share_is_away_names_the_share() {
    let env = Env::new().await;
    env.fake.offline(true);
    let request = common::ws_request(
        env.server.addr,
        &format!("/ws/docs/{}", env.doc.0),
        Some(&env.admin.cookie),
    );
    let refused = tokio::time::timeout(common::TIMEOUT, tokio_tungstenite::connect_async(request))
        .await
        .expect("handshake timed out");
    let response = match refused {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => response,
        other => panic!("the room opened: {:?}", other.map(|(_, r)| r.status())),
    };
    assert_eq!(response.status().as_u16(), 503);
    let body: Value =
        serde_json::from_slice(response.body().as_deref().unwrap_or_default()).unwrap();
    assert_eq!(body["error"], "source_unavailable", "{body}");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(!message.contains("SharePoint"), "{message}");
    assert!(message.contains("share"), "{message}");
    env.fake.offline(false);
}
