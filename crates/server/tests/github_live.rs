//! Live rooms in read-and-write GitHub libraries (D178): a GridCraft file there co-authors live,
//! each checkpoint stages one coalesced save to the GitHub queue, an open room is committed at most
//! every `github_room_commit_every` (1 s here) and at once when its last person leaves, several
//! editors make one commit with co-authors, an outside push keeps GitHub's version under
//! ShareCraft's (D180), the switch back refuses while a room is open (D186), and a file under Git
//! LFS never opens as editable (D177). Against the fake GitHub only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;
mod github_env;

use std::time::{Duration, Instant};

use collab_core::ids::{ClientId, DocId, NodeId, Seq};
use common::live::FORMAT;
use common::{FileClient, TestUser};
use github_env::{Env, ms};
use protocol::live::{
    LiveBuild, LiveClientMsg, LiveServerMsg, LocalNo, MajorReason, TicketPurpose,
};
use records::VersionReason;
use reqwest::{Method, StatusCode};
use revisions::BlobRef;
use serde_json::{Value, json};
use server::source_sync::sync_once;
use time::OffsetDateTime;
use uuid::Uuid;

/// A read-and-write library with live GridCraft, the room cadence `every`, and `book.xlsx` on
/// the branch, listed and held.
async fn live_env(every: Duration) -> (Env, DocId) {
    let env = Env::with(|c| {
        common::enable_live_gridcraft(c);
        c.live_heartbeat = Duration::from_secs(1);
        c.live_checkpoint_quiet = ms(50);
        c.room_grace = common::SHORT_GRACE;
        c.github_room_commit_every = every;
    })
    .await;
    env.fake
        .push("main", &[("book.xlsx", b"book on github".to_vec())]);
    sync(&env).await;
    let doc = DocId(env.child(env.library, "book.xlsx").await.0);
    (env, doc)
}

async fn sync(env: &Env) {
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
}

async fn session_kind(env: &Env, doc: DocId) -> String {
    let (status, body) = env
        .call(
            &env.admin,
            Method::GET,
            &format!("/api/docs/{}", doc.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["session"].as_str().unwrap().to_owned()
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

/// Joins `doc` as `user` from a browser editor (`checkpoints`: whether it may write them); the
/// catch-up's head.
async fn join(env: &Env, doc: DocId, user: &TestUser, checkpoints: bool) -> (common::Socket, Seq) {
    let mut socket = common::open_socket(env.server.addr, doc, user).await;
    send_live(
        &mut socket,
        &LiveClientMsg::LiveJoin {
            client: ClientId(Uuid::new_v4()),
            protocol: protocol::live::LIVE_PROTOCOL,
            format: FORMAT.to_owned(),
            resume: None,
            seen: None,
            can_checkpoint: checkpoints,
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
    assert!(can_edit, "a read-and-write GitHub file is editable");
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

/// Uploads `file` as the checkpoint `asked` names, as `user`; the answer.
async fn upload(
    env: &Env,
    user: &TestUser,
    doc: DocId,
    asked: &Asked,
    file: &[u8],
) -> (StatusCode, Value) {
    let mut query = vec![
        ("ticket", asked.ticket.to_string()),
        ("at", asked.at.0.to_string()),
    ];
    if let Some(base) = &asked.base {
        query.push(("base", base.clone()));
    }
    let response = env
        .server
        .http(Some(user))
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

/// Makes change `local` as the admin and stores `file` as its checkpoint.
async fn checkpoint(env: &Env, doc: DocId, socket: &mut common::Socket, local: u64, file: &[u8]) {
    send_change(socket, local, local - 1).await;
    let asked = write_ticket(socket).await;
    assert_eq!(asked.at, Seq(local));
    let (status, body) = upload(env, &env.admin, doc, &asked, file).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn leave(mut socket: common::Socket) {
    send_live(&mut socket, &LiveClientMsg::Leave).await;
    drop(socket);
}

async fn pending(env: &Env, doc: DocId) -> Option<BlobRef> {
    env.server
        .records_db()
        .pending_write(NodeId(doc.0))
        .await
        .unwrap()
        .map(|pending| pending.blob)
}

/// Turns of the sender at the real clock until one commits, for up to five seconds.
async fn send_until_sent(env: &Env) -> usize {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let sent = env.send_at(Duration::ZERO).await;
        if sent > 0 || Instant::now() > deadline {
            return sent;
        }
        tokio::time::sleep(ms(50)).await;
    }
}

fn book(env: &Env) -> Option<Vec<u8>> {
    env.fake.file_at("main", "book.xlsx")
}

#[tokio::test]
async fn a_gridcraft_file_opens_editable_in_a_live_room() {
    let (env, doc) = live_env(Duration::from_secs(60)).await;
    assert_eq!(session_kind(&env, doc).await, "live");
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    // The checkpoint waits in the GitHub queue as one coalesced save.
    assert_eq!(pending(&env, doc).await, Some(BlobRef::of(b"book one")));
    checkpoint(&env, doc, &mut socket, 2, b"book two").await;
    assert_eq!(pending(&env, doc).await, Some(BlobRef::of(b"book two")));
    assert_eq!(env.queued().await, 1, "one save for two checkpoints");
    // Nothing goes while the room is open and the cadence has not passed.
    let before = env.commits();
    assert_eq!(env.send_at(ms(500)).await, 0);
    assert_eq!(env.commits(), before);
}

/// Checkpoints every 100 ms for 3 s with a 1 s cadence: a handful of commits, never thirty, each
/// at least the cadence after the one before.
#[tokio::test]
async fn a_live_room_commits_at_most_every_cadence() {
    let (env, doc) = live_env(Duration::from_secs(1)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    let before = env.commits();
    let started = Instant::now();
    let mut landed: Vec<Instant> = Vec::new();
    let mut n = 0_u64;
    while started.elapsed() < Duration::from_secs(3) {
        n += 1;
        checkpoint(&env, doc, &mut socket, n, format!("book {n}").as_bytes()).await;
        if env.send_at(Duration::ZERO).await > 0 {
            landed.push(Instant::now());
        }
        tokio::time::sleep(ms(100)).await;
    }
    let made = env.commits() - before;
    assert!(n >= 10, "only {n} checkpoints");
    assert!(
        (2..=4).contains(&made),
        "{made} commits for {n} checkpoints"
    );
    assert_eq!(made, landed.len());
    for pair in landed.windows(2) {
        assert!(
            pair[1] - pair[0] >= ms(900),
            "two commits {:?} apart",
            pair[1] - pair[0]
        );
    }
    // Each landed commit holds a checkpoint of the room.
    let text = String::from_utf8(book(&env).unwrap()).unwrap();
    assert!(text.starts_with("book "), "{text}");
}

#[tokio::test]
async fn the_room_commits_when_the_last_person_leaves() {
    let (env, doc) = live_env(Duration::from_secs(60)).await;
    let bob = env.server.admin("Bob Builder").await;
    let (mut ada, _) = join(&env, doc, &env.admin, true).await;
    let (bobs, _) = join(&env, doc, &bob, false).await;
    checkpoint(&env, doc, &mut ada, 1, b"last book").await;
    let before = env.commits();
    // Ada leaves; Bob is still in the room, so the save waits for the cadence.
    leave(ada).await;
    tokio::time::sleep(ms(300)).await;
    assert_eq!(
        env.send_at(Duration::ZERO).await,
        0,
        "the room is still open"
    );
    assert_eq!(env.commits(), before);
    // The last person leaves: committed at once, without the 60 s cadence or the quiet time.
    leave(bobs).await;
    assert_eq!(send_until_sent(&env).await, 1);
    assert_eq!(env.commits(), before + 1);
    assert_eq!(book(&env).as_deref(), Some(&b"last book"[..]));
    assert_eq!(env.queued().await, 0);
    let head = &env.fake.commits_on("main")[0];
    assert_eq!(head.author_name, "Ada Admin");
    assert!(
        head.message.starts_with("Update book.xlsx"),
        "{}",
        head.message
    );
}

/// Two people edit in one room: one commit, the person whose checkpoint queued it as author and
/// the other as a `Co-authored-by` trailer.
#[tokio::test]
async fn two_editors_in_one_room_make_one_commit_with_a_co_author() {
    let (env, doc) = live_env(Duration::from_secs(60)).await;
    let bob = env.server.admin("Bob Builder").await;
    let (mut ada, head) = join(&env, doc, &env.admin, true).await;
    let (mut bobs, _) = join(&env, doc, &bob, false).await;
    send_change(&mut bobs, 1, head.0).await;
    send_change(&mut ada, 1, head.0).await;
    // Ada's tab writes the checkpoints; the last covers both changes.
    loop {
        let asked = write_ticket(&mut ada).await;
        let at = asked.at;
        let (status, body) = upload(
            &env,
            &env.admin,
            doc,
            &asked,
            format!("book at {}", at.0).as_bytes(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if at == Seq(head.0 + 2) {
            break;
        }
    }
    let before = env.commits();
    leave(ada).await;
    leave(bobs).await;
    assert_eq!(send_until_sent(&env).await, 1);
    assert_eq!(env.commits(), before + 1, "one commit for the room");
    let commit = &env.fake.commits_on("main")[0];
    let co: Vec<&str> = commit
        .message
        .lines()
        .filter_map(|line| line.strip_prefix("Co-authored-by: "))
        .collect();
    assert_eq!(co.len(), 1, "{}", commit.message);
    let co_name = co[0].split(" <").next().unwrap();
    assert!(
        co[0].ends_with("@users.sharecraft.invalid>"),
        "{}",
        commit.message
    );
    let mut people = vec![commit.author_name.as_str(), co_name];
    people.sort_unstable();
    assert_eq!(people, ["Ada Admin", "Bob Builder"], "{}", commit.message);
    assert!(
        commit.message.contains(&format!(
            "ShareCraft-Person: {}\nCo-authored-by: ",
            commit.author_name
        )),
        "{}",
        commit.message
    );
}

/// An outside push while the room's save waits: GitHub's version is kept as covered, and the
/// room's save goes on top of it, naming it (D180).
#[tokio::test]
async fn an_outside_push_while_the_room_waits_is_kept_under_ours() {
    let (env, doc) = live_env(Duration::from_secs(1)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    checkpoint(&env, doc, &mut socket, 1, b"room book").await;
    env.fake
        .push("main", &[("book.xlsx", b"pushed book".to_vec())]);
    sync(&env).await;
    // The room's change still waits and is still current here.
    assert_eq!(pending(&env, doc).await, Some(BlobRef::of(b"room book")));
    // Past the cadence the save goes on top of the outside commit.
    assert_eq!(env.send_at(Duration::from_secs(2)).await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"room book"[..]));
    let commits = env.fake.commits_on("main");
    assert!(
        commits[0]
            .message
            .contains("book.xlsx replaces the version from"),
        "{}",
        commits[0].message
    );
    let covered: Vec<_> = env
        .server
        .records_db()
        .versions_of(NodeId(doc.0))
        .await
        .unwrap()
        .into_iter()
        .filter(|v| v.covered)
        .collect();
    assert_eq!(covered.len(), 1);
    assert_eq!(covered[0].sha256, Some(BlobRef::of(b"pushed book").sha256));
}

/// An outside push between two commits of an open room, with nothing waiting: the sync takes it
/// into the room's history, the room's next checkpoint meets it and puts the room's state back on
/// top, and GitHub's version is kept as covered and named by the next commit (D180).
#[tokio::test]
async fn an_outside_push_between_commits_goes_under_the_room() {
    let (env, doc) = live_env(Duration::from_secs(1)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    assert_eq!(env.send_at(Duration::from_secs(2)).await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"book one"[..]));
    assert_eq!(pending(&env, doc).await, None);

    env.fake
        .push("main", &[("book.xlsx", b"edited on github".to_vec())]);
    sync(&env).await;
    assert_eq!(env.event_count("github.covered").await, 0, "nothing waited");

    // The room's next checkpoint meets GitHub's version and recovers on top of it.
    send_change(&mut socket, 2, 1).await;
    let stale = write_ticket(&mut socket).await;
    let (status, body) = upload(&env, &env.admin, doc, &stale, b"book two").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let recovery = write_ticket(&mut socket).await;
    assert_eq!(
        (recovery.at, recovery.major),
        (Seq(2), Some(MajorReason::OutsideReplacement))
    );
    let (status, body) = upload(&env, &env.admin, doc, &recovery, b"room state at two").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        pending(&env, doc).await,
        Some(BlobRef::of(b"room state at two"))
    );
    let covered = env.events("github.covered", 1).await;
    assert_eq!(covered[0]["path"], "book.xlsx");

    // A cadence after the first commit (made 2 s on), the room's change goes.
    assert_eq!(env.send_at(Duration::from_secs(4)).await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"room state at two"[..]));
    let head = &env.fake.commits_on("main")[0];
    assert!(
        head.message.contains("book.xlsx replaces the version from"),
        "{}",
        head.message
    );
    let kept: Vec<_> = env
        .server
        .records_db()
        .versions_of(NodeId(doc.0))
        .await
        .unwrap()
        .into_iter()
        .filter(|v| v.reason == VersionReason::Covered)
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(
        kept[0].sha256,
        Some(BlobRef::of(b"edited on github").sha256)
    );
}

/// A checkpoint that arrives while the room's last change is being committed waits the cadence
/// from that commit: it does not inherit the older change's first stage and go seconds later.
#[tokio::test]
async fn a_checkpoint_during_a_send_waits_the_cadence_from_that_commit() {
    let (env, doc) = live_env(Duration::from_secs(1)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    let (reached, release) = server::github::pause_before_next_move_for_tests(env.library);
    let state = env.state.clone();
    let landed_at = OffsetDateTime::now_utc() + time::Duration::seconds(2);
    let turn = tokio::spawn(async move { server::write_queue::send_due(&state, landed_at).await });
    reached.notified().await;
    checkpoint(&env, doc, &mut socket, 2, b"book two").await;
    release.notify_one();
    assert_eq!(turn.await.unwrap(), 1);
    assert_eq!(book(&env).as_deref(), Some(&b"book one"[..]));
    assert_eq!(pending(&env, doc).await, Some(BlobRef::of(b"book two")));
    // Half the cadence after that commit: book two still waits.
    let before = env.commits();
    let half = landed_at + time::Duration::milliseconds(500);
    assert_eq!(server::write_queue::send_due(&env.state, half).await, 0);
    assert_eq!(env.commits(), before);
    // A cadence after it, it goes.
    let after = landed_at + time::Duration::milliseconds(1100);
    assert_eq!(server::write_queue::send_due(&env.state, after).await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"book two"[..]));
}

/// Only a room's own change names the room's editors: an upload made outside any room of bytes
/// a room once had names nobody else.
#[tokio::test]
async fn an_upload_of_old_room_bytes_names_no_room_editor() {
    let (env, doc) = live_env(Duration::from_secs(60)).await;
    let bob = env.server.admin("Bob Builder").await;
    let (mut bobs, _) = join(&env, doc, &bob, true).await;
    for (local, bytes) in [(1_u64, &b"bob one"[..]), (2, b"bob two")] {
        send_change(&mut bobs, local, local - 1).await;
        let asked = write_ticket(&mut bobs).await;
        let (status, body) = upload(&env, &bob, doc, &asked, bytes).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    leave(bobs).await;
    assert_eq!(send_until_sent(&env).await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"bob two"[..]));
    common::wait_out_grace().await;

    // Ada uploads Bob's first version, outside any room.
    env.upload(env.library, "book.xlsx", b"bob one").await;
    assert_eq!(env.drain().await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"bob one"[..]));
    let head = &env.fake.commits_on("main")[0];
    assert_eq!(head.author_name, "Ada Admin");
    assert!(!head.message.contains("Co-authored-by"), "{}", head.message);
}

/// "Update now" sends a room's change before its cadence has passed.
#[tokio::test]
async fn update_now_sends_a_room_change_held_by_its_cadence() {
    let (env, doc) = live_env(Duration::from_secs(60)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    checkpoint(&env, doc, &mut socket, 1, b"book now").await;
    assert_eq!(
        env.send_at(Duration::from_secs(2)).await,
        0,
        "the cadence holds it"
    );
    let (status, body) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/libraries/{}/source/sync", env.library.0),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(env.send_at(Duration::ZERO).await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"book now"[..]));
}

async fn unstaged_notes(env: &Env, doc: DocId) -> i64 {
    sqlx::query_scalar("select count(*) from live_unstaged where node_id = $1")
        .bind(doc.0)
        .fetch_one(env.server.records_db().test_pool())
        .await
        .unwrap()
}

/// A room whose last stage fails as it closes keeps its checkpoint noted, and the write worker
/// queues it once the room has gone and the queue takes it: the room's last edits never stay in
/// Git only.
#[tokio::test]
async fn a_failed_last_stage_is_queued_after_the_room_closes() {
    let (env, doc) = live_env(Duration::from_secs(60)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    server::fail_live_stages_for_tests(NodeId(doc.0), true);
    checkpoint(&env, doc, &mut socket, 1, b"unqueued book").await;
    assert_eq!(pending(&env, doc).await, None, "the stage failed");
    leave(socket).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while unstaged_notes(&env, doc).await == 0 {
        assert!(Instant::now() < deadline, "the closing room noted nothing");
        tokio::time::sleep(ms(50)).await;
    }
    common::wait_out_grace().await;
    // Still failing: the note stays for the next turn.
    env.send_at(Duration::ZERO).await;
    assert_eq!(pending(&env, doc).await, None);
    assert_eq!(unstaged_notes(&env, doc).await, 1);

    server::fail_live_stages_for_tests(NodeId(doc.0), false);
    assert_eq!(send_until_sent(&env).await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"unqueued book"[..]));
    assert_eq!(unstaged_notes(&env, doc).await, 0);
}

async fn switch_back(env: &Env, discard: bool) -> (StatusCode, Value) {
    env.call(
        &env.admin,
        Method::PATCH,
        &format!("/api/libraries/{}/source", env.library.0),
        Some(json!({ "mode": "read_only", "discard_waiting": discard })),
    )
    .await
}

/// The switch back to read-only, and disconnecting, refuse while a room is open, with or without
/// a save waiting, and drop nothing (D186); once the room has closed and its save landed, the
/// switch goes ahead.
#[tokio::test]
async fn back_to_read_only_is_refused_while_a_room_is_open() {
    let (env, doc) = live_env(Duration::from_secs(60)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    let (status, body) = switch_back(&env, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "sharepoint_room_open", "{body}");

    checkpoint(&env, doc, &mut socket, 1, b"waiting book").await;
    for discard in [false, true] {
        let (status, body) = switch_back(&env, discard).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "sharepoint_room_open", "{body}");
    }
    let (status, body) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/libraries/{}/source", env.library.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "sharepoint_room_open", "{body}");
    assert_eq!(env.queued().await, 1, "nothing dropped");
    assert_eq!(env.event_count("source.write_discarded").await, 0);

    leave(socket).await;
    assert_eq!(send_until_sent(&env).await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"waiting book"[..]));
    common::wait_out_grace().await;
    let (status, body) = switch_back(&env, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "read_only");
}

/// A room's checkpoint staged while a sync takes in an outside push of the same file: GitHub's
/// version is kept as covered, and the room's save goes on top of it, naming it (D180, D184).
#[tokio::test]
async fn a_checkpoint_during_a_sync_keeps_the_outside_push() {
    let (env, doc) = live_env(Duration::from_secs(1)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    env.fake
        .push("main", &[("book.xlsx", b"pushed book".to_vec())]);
    let (reached, release) = server::github::pause_before_next_new_version_for_tests(env.library);
    let state = env.state.clone();
    let library = env.library;
    let syncing = tokio::spawn(async move {
        sync_once(&state, library, OffsetDateTime::now_utc())
            .await
            .is_ok()
    });
    reached.notified().await;
    checkpoint(&env, doc, &mut socket, 1, b"room book").await;
    release.notify_one();
    assert!(syncing.await.unwrap(), "the sync went through");
    assert_eq!(pending(&env, doc).await, Some(BlobRef::of(b"room book")));
    let covered: Vec<_> = env
        .server
        .records_db()
        .versions_of(NodeId(doc.0))
        .await
        .unwrap()
        .into_iter()
        .filter(|v| v.covered)
        .collect();
    assert_eq!(covered.len(), 1, "{covered:?}");
    assert_eq!(covered[0].sha256, Some(BlobRef::of(b"pushed book").sha256));
    assert_eq!(env.event_count("github.covered").await, 1);

    assert_eq!(env.send_at(Duration::from_secs(2)).await, 1);
    assert_eq!(book(&env).as_deref(), Some(&b"room book"[..]));
    let head = &env.fake.commits_on("main")[0];
    assert!(
        head.message.contains("book.xlsx replaces the version from"),
        "{}",
        head.message
    );
    leave(socket).await;
}

/// A disconnect looks at the library's rooms under its gate, as the switch back does: a room
/// being opened right then is answered as an open one, and nothing is changed.
#[tokio::test]
async fn a_disconnect_while_a_room_is_being_opened_is_refused() {
    let (env, _) = live_env(Duration::from_secs(60)).await;
    let opening = env.state.open_room_gate_for_tests(env.library).await;
    let (status, body) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/libraries/{}/source", env.library.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "sharepoint_room_open", "{body}");
    drop(opening);
    let (status, body) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/libraries/{}/source", env.library.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// A save staged while an emptied room's last save is being sent still goes at the next turn,
/// without the cadence: the send does not take the room for an open one again.
#[tokio::test]
async fn a_late_save_of_an_emptied_room_goes_at_the_next_turn() {
    let (env, doc) = live_env(Duration::from_secs(60)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    checkpoint(&env, doc, &mut socket, 1, b"book one").await;
    let (reached, release) = server::github::pause_before_next_move_for_tests(env.library);
    let state = env.state.clone();
    let turn = tokio::spawn(async move {
        server::write_queue::send_due(
            &state,
            OffsetDateTime::now_utc() + time::Duration::seconds(61),
        )
        .await
    });
    reached.notified().await;
    checkpoint(&env, doc, &mut socket, 2, b"book two").await;
    leave(socket).await;
    // The room empties (its last save is flushed) while the send is still under way.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !server::github::room_left_for_tests(NodeId(doc.0)) {
        assert!(Instant::now() < deadline, "the room never emptied");
        tokio::time::sleep(ms(50)).await;
    }
    release.notify_one();
    assert_eq!(turn.await.unwrap(), 1);
    assert_eq!(pending(&env, doc).await, Some(BlobRef::of(b"book two")));
    assert_eq!(
        env.send_at(Duration::ZERO).await,
        1,
        "no cadence, no quiet time"
    );
    assert_eq!(book(&env).as_deref(), Some(&b"book two"[..]));
}

/// GitHub going back to bytes it had before, kept once as covered and since written over by
/// ShareCraft, is a new outside change: kept again and named by the commit that covers it.
#[tokio::test]
async fn an_outside_revert_to_bytes_covered_before_is_kept_again() {
    let (env, doc) = live_env(Duration::from_secs(1)).await;
    let (mut socket, _) = join(&env, doc, &env.admin, true).await;
    for (round, ours) in [(1_u64, &b"ours one"[..]), (2, b"ours two")] {
        checkpoint(&env, doc, &mut socket, round, ours).await;
        env.fake
            .push("main", &[("book.xlsx", b"eve's book".to_vec())]);
        sync(&env).await;
        assert_eq!(env.send_at(Duration::from_secs(4 * round)).await, 1);
        assert_eq!(book(&env).as_deref(), Some(ours));
    }
    let covered = env
        .server
        .records_db()
        .versions_of(NodeId(doc.0))
        .await
        .unwrap()
        .into_iter()
        .filter(|v| v.covered && v.sha256 == Some(BlobRef::of(b"eve's book").sha256))
        .count();
    assert_eq!(covered, 2, "Eve's book is kept each time it covers ours");
    leave(socket).await;
}

/// A GridCraft file stored with Git LFS never opens in a live room or as editable: it keeps the
/// file session, with a read-only seat (D177).
#[tokio::test]
async fn an_lfs_file_does_not_open_as_editable() {
    let (env, _) = live_env(Duration::from_secs(60)).await;
    env.fake.push(
        "main",
        &[
            (
                ".gitattributes",
                b"art/*.xlsx filter=lfs diff=lfs merge=lfs -text\n".to_vec(),
            ),
            (
                "art/big.xlsx",
                b"version https://git-lfs.github.com/spec/v1\n".to_vec(),
            ),
        ],
    );
    sync(&env).await;
    let art = env.child(env.library, "art").await;
    let big = DocId(env.child(art, "big.xlsx").await.0);
    assert_eq!(session_kind(&env, big).await, "file");
    let mut editor = FileClient::connect_as(&env.server, big, &env.admin).await;
    assert!(!editor.can_edit, "an LFS file opens read-only");
    assert!(editor.token().is_none(), "no editing seat");
    editor.close().await;
    // The live checkpoint routes refuse it as there is no room to hold a ticket of.
    let (status, _) = env
        .call(
            &env.admin,
            Method::PUT,
            &format!(
                "/api/docs/{}/live-checkpoint?ticket={}&at=0",
                big.0,
                Uuid::new_v4()
            ),
            None,
        )
        .await;
    assert!(status.is_client_error(), "{status}");
    // Other GridCraft files of the library still open live.
    let book = DocId(env.child(env.library, "book.xlsx").await.0);
    assert_eq!(session_kind(&env, book).await, "live");
    assert_eq!(env.queued().await, 0);
}
