//! Write-back to a file share (D153 to D169; plans/2026-12-02-fileshare-writes-design.html):
//! the queue sends every change in order, and what the share refuses is handled in one place.
//! Against the fake share only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use collab_core::ids::{DocId, NodeId};
use common::fake_share::{FakeCall, FakeShare};
use common::{FileClient, TestServer, TestUser, spawn_server_config_without_workers};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::source_sync::sync_once;
use server::write_queue::send_due;
use time::OffsetDateTime;
use uuid::Uuid;

#[cfg(windows)]
const ROOT: &str = r"C:\fileshare-writes";
#[cfg(not(windows))]
const ROOT: &str = "/fileshare-writes";

const LOCKED: &str =
    "Open in another program on the share. It goes to the share when that program closes it.";
const DENIED: &str = "The server\u{2019}s account may not change this item on the share.";

struct Env {
    server: TestServer,
    fake: FakeShare,
    admin: TestUser,
    state: AppState,
    library: NodeId,
    /// The site the library is in, and an ordinary library there.
    site: NodeId,
    ordinary: NodeId,
}

fn seconds(n: i64) -> time::Duration {
    time::Duration::seconds(n)
}

impl Env {
    /// A file-share library connected read and write over a share holding `files`.
    async fn new(files: &[(&str, &[u8])]) -> Self {
        let server = spawn_server_config_without_workers(|_| {}).await;
        let admin = server.admin("Share admin").await;
        let site_library = common::Site::library(&server).await;
        let db = server.records_db();
        let site = db.node(site_library).await.unwrap().unwrap().site;
        let state = server.app_state().await;
        let fake = FakeShare::new(ROOT);
        for (path, bytes) in files {
            fake.put(path, bytes);
        }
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
        let env = Self {
            server,
            fake,
            admin,
            state,
            library,
            site,
            ordinary: site_library,
        };
        env.settle().await;
        env.fake.clear_calls();
        env
    }

    async fn settle(&self) {
        sync_once(&self.state, self.library, OffsetDateTime::now_utc())
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + common::TIMEOUT;
        loop {
            let mode = self
                .db()
                .source_of(self.library)
                .await
                .unwrap()
                .unwrap()
                .0
                .mode;
            if mode == records::SourceMode::ReadWrite {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "never read and write: {:?} {:?}",
                self.db().source_of(self.library).await.unwrap().unwrap().1,
                self.db().mode_state(self.library).await.unwrap()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn db(&self) -> records::Db {
        self.server.records_db()
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        call(&self.server, &self.admin, method, path, body).await
    }

    async fn folder(&self, parent: NodeId, name: &str) -> NodeId {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/api/nodes/{}/children", parent.0),
                Some(json!({"kind": "folder", "name": name})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        NodeId(body["id"].as_str().unwrap().parse().unwrap())
    }

    async fn upload(&self, parent: NodeId, name: &str, bytes: &[u8]) -> (StatusCode, Value) {
        let parent = parent.0.to_string();
        let response = self
            .server
            .http(Some(&self.admin))
            .post(self.server.url("/api/docs/upload"))
            .query(&[
                ("parent", parent.as_str()),
                ("name", name),
                ("on_conflict", "replace"),
            ])
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap();
        answer(response).await
    }

    async fn file(&self, parent: NodeId, name: &str, bytes: &[u8]) -> NodeId {
        let (status, body) = self.upload(parent, name, bytes).await;
        assert!(status.is_success(), "{status} {body}");
        NodeId(body["id"].as_str().unwrap().parse().unwrap())
    }

    async fn change(&self, node: NodeId, change: Value) -> (StatusCode, Value) {
        self.call(
            Method::PATCH,
            &format!("/api/nodes/{}", node.0),
            Some(change),
        )
        .await
    }

    async fn rename(&self, node: NodeId, name: &str) {
        let (status, body) = self.change(node, json!({"name": name})).await;
        assert!(status.is_success(), "{status} {body}");
    }

    async fn delete(&self, node: NodeId) {
        let (status, body) = self
            .call(Method::DELETE, &format!("/api/nodes/{}", node.0), None)
            .await;
        assert!(status.is_success(), "{status} {body}");
    }

    /// The live child `name` of `parent`.
    async fn node(&self, parent: NodeId, name: &str) -> NodeId {
        let id: Uuid = sqlx::query_scalar(
            "select id from nodes where parent_id = $1 and name = $2 and deleted_at is null",
        )
        .bind(parent.0)
        .bind(name)
        .fetch_one(self.db().test_pool())
        .await
        .unwrap();
        NodeId(id)
    }

    async fn name_of(&self, node: NodeId) -> String {
        self.db().node(node).await.unwrap().unwrap().name
    }

    async fn queued(&self) -> usize {
        self.db().write_queue(self.library).await.unwrap().len()
    }

    async fn remote(&self, node: NodeId) -> Option<String> {
        self.db()
            .source_item_of(node)
            .await
            .unwrap()
            .and_then(|item| item.remote_id)
    }

    async fn away_reason(&self) -> Option<records::AwayReason> {
        self.db()
            .away(self.library)
            .await
            .unwrap()
            .map(|away| away.reason)
    }

    /// How many `kind` events were logged: events are written by their own task, so this waits
    /// a moment for the first, then a little for any that follow it.
    async fn events(&self, kind: &str) -> usize {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while self.db().events_of_kind(kind).await.unwrap().is_empty()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.db().events_of_kind(kind).await.unwrap().len()
    }

    /// Restores the bin entry `entry`.
    async fn restore(&self, entry: NodeId) -> Value {
        let (status, body) = self
            .call(Method::POST, &format!("/api/bin/{}/restore", entry.0), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Purges the bin entry `entry` (to the second stage, then out).
    async fn purge(&self, entry: NodeId) {
        for _ in 0..2 {
            let (status, body) = self
                .call(Method::DELETE, &format!("/api/bin/{}", entry.0), None)
                .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        }
    }

    /// The first stage of the site's bin.
    async fn bin(&self) -> Vec<Value> {
        let (status, body) = self
            .call(
                Method::GET,
                &format!("/api/sites/{}/bin", self.site.0),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["items"].as_array().unwrap().clone()
    }

    /// Copies `node` into `parent`.
    async fn copy(&self, node: NodeId, parent: NodeId) -> (StatusCode, Value) {
        self.call(
            Method::POST,
            &format!("/api/nodes/{}/copy", node.0),
            Some(json!({"parent": parent.0.to_string()})),
        )
        .await
    }

    /// The bytes ShareCraft serves for the file `node`.
    async fn download(&self, node: NodeId) -> Vec<u8> {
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

    /// The paths in the holding folder's deleted part.
    fn held_paths(&self) -> Vec<String> {
        self.fake
            .paths()
            .into_iter()
            .filter(|p| p.starts_with(".sharecraft-bin/deleted/"))
            .collect()
    }

    /// Every write call but the holding folder's own housekeeping.
    fn sent(&self) -> Vec<FakeCall> {
        self.fake
            .calls()
            .into_iter()
            .filter(|call| !call.path().starts_with(".sharecraft"))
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

fn later(n: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + seconds(n)
}

/// Turns of the worker at `now` until one acts on nothing (an entry waiting for the one before
/// it goes in a later turn, as the worker loops).
async fn send_all(state: &AppState, now: OffsetDateTime) {
    for _ in 0..8 {
        if send_due(state, now).await == 0 {
            return;
        }
    }
}

#[tokio::test]
async fn a_read_write_share_library_takes_changes() {
    let env = Env::new(&[("old.txt", b"old")]).await;
    let old = env.node(env.library, "old.txt").await;

    let folder = env.folder(env.library, "Reports").await;
    let file = env.file(folder, "q1.txt", b"first quarter").await;
    env.rename(file, "q1-final.txt").await;
    env.delete(old).await;
    send_all(&env.state, later(31)).await;

    assert_eq!(env.queued().await, 0);
    assert!(env.fake.exists("Reports"));
    assert_eq!(
        env.fake.bytes("Reports/q1-final.txt").as_deref(),
        Some(b"first quarter".as_slice())
    );
    assert!(!env.fake.exists("old.txt"));
    assert!(
        env.fake
            .paths()
            .iter()
            .any(|p| p.starts_with(".sharecraft-bin/deleted/") && p.ends_with("/old.txt")),
        "{:?}",
        env.fake.paths()
    );
    // In order: the folder, the file under the name it has by then (its rename, made before
    // it was ever on the share, sends nothing of its own), the delete into the holding folder.
    let sent = env.sent();
    assert_eq!(sent.first(), Some(&FakeCall::CreateDir("Reports".into())));
    let put = sent
        .iter()
        .position(|c| c.path() == "Reports/q1-final.txt")
        .unwrap();
    let held = env
        .fake
        .calls()
        .iter()
        .position(|c| matches!(c, FakeCall::Rename(from, _) if from == "old.txt"))
        .unwrap();
    assert!(put > 0 && held > 0, "{:?}", env.fake.calls());
    assert_eq!(
        env.remote(file).await.as_deref(),
        Some("Reports/q1-final.txt")
    );
    assert_eq!(env.remote(folder).await.as_deref(), Some("Reports"));
}

#[tokio::test]
async fn a_save_after_a_rename_goes_to_the_new_name() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let file = env.node(env.library, "a.txt").await;

    env.rename(file, "b.txt").await;
    env.upload(env.library, "b.txt", b"two").await;
    send_all(&env.state, later(31)).await;

    assert!(!env.fake.exists("a.txt"));
    assert_eq!(env.fake.bytes("b.txt").as_deref(), Some(b"two".as_slice()));
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_rename_after_a_save_moves_the_saved_file() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let file = env.node(env.library, "a.txt").await;

    env.upload(env.library, "a.txt", b"two").await;
    env.rename(file, "c.txt").await;
    send_all(&env.state, later(31)).await;

    assert!(
        !env.fake.exists("a.txt"),
        "{:?} {:?} {:?}",
        env.fake.calls(),
        env.db().write_queue(env.library).await.unwrap(),
        env.db().source_item_of(file).await.unwrap()
    );
    assert_eq!(env.fake.bytes("c.txt").as_deref(), Some(b"two".as_slice()));
    assert_eq!(env.remote(file).await.as_deref(), Some("c.txt"));
}

#[tokio::test]
async fn saves_of_one_file_coalesce() {
    let env = Env::new(&[("a.txt", b"one")]).await;

    for bytes in [b"two".as_slice(), b"three", b"four"] {
        env.upload(env.library, "a.txt", bytes).await;
    }
    send_all(&env.state, later(31)).await;

    let replaces = env
        .sent()
        .iter()
        .filter(|c| matches!(c, FakeCall::Replace { target, .. } if target == "a.txt"))
        .count();
    assert_eq!(replaces, 1, "{:?}", env.fake.calls());
    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"four".as_slice()));
}

#[tokio::test]
async fn a_taken_name_is_numbered_here_too() {
    let env = Env::new(&[]).await;
    let file = env.file(env.library, "plan.txt", b"plan").await;
    env.fake.take_name_before_rename("plan.txt");

    send_all(&env.state, later(31)).await;

    assert_eq!(
        env.fake.bytes("plan (2).txt").as_deref(),
        Some(b"plan".as_slice())
    );
    assert_eq!(env.name_of(file).await, "plan (2).txt");
    assert_eq!(env.remote(file).await.as_deref(), Some("plan (2).txt"));
}

#[tokio::test]
async fn a_locked_file_holds_back_only_its_own_entries() {
    let env = Env::new(&[("a.docx", b"one")]).await;
    env.fake.lock("a.docx");
    env.upload(env.library, "a.docx", b"two").await;
    env.folder(env.library, "Elsewhere").await;

    let now = later(31);
    send_all(&env.state, now).await;

    assert!(env.fake.exists("Elsewhere"));
    assert_eq!(env.fake.bytes("a.docx").as_deref(), Some(b"one".as_slice()));
    let queue = env.db().write_queue(env.library).await.unwrap();
    assert_eq!(queue.len(), 1);
    let node = env.node(env.library, "a.docx").await;
    let pending = env.db().pending_write(node).await.unwrap().unwrap();
    assert_eq!(pending.waiting.as_deref(), Some(LOCKED));
    // The database keeps microseconds: compared in whole seconds, rounded.
    let wait_from = |at: OffsetDateTime, next: OffsetDateTime| -> i64 {
        let wait: time::Duration = next - at + time::Duration::milliseconds(500);
        wait.whole_seconds()
    };
    assert_eq!(wait_from(now, pending.next_try_at.unwrap()), 30);

    // Still open at the next try: it waits twice as long, and is logged once.
    send_all(&env.state, now + seconds(31)).await;
    let pending = env.db().pending_write(node).await.unwrap().unwrap();
    assert_eq!(
        wait_from(now + seconds(31), pending.next_try_at.unwrap()),
        60
    );
    assert_eq!(env.events("share.locked").await, 1);

    env.fake.unlock("a.docx");
    send_all(&env.state, now + seconds(400)).await;
    assert_eq!(env.fake.bytes("a.docx").as_deref(), Some(b"two".as_slice()));
    assert_eq!(env.queued().await, 0);
    assert_eq!(env.events("share.locked").await, 1);
}

#[tokio::test]
async fn a_denied_item_fails_alone_when_the_folder_is_writable() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    env.fake.deny_writes("a.txt");
    env.upload(env.library, "a.txt", b"two").await;

    send_all(&env.state, later(31)).await;

    let node = env.node(env.library, "a.txt").await;
    let pending = env.db().pending_write(node).await.unwrap().unwrap();
    assert_eq!(pending.error.as_deref(), Some(DENIED));
    assert_eq!(env.away_reason().await, None);
}

#[tokio::test]
async fn a_denied_folder_takes_the_library_away_forbidden() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    env.fake.deny_writes(ROOT);
    env.upload(env.library, "a.txt", b"two").await;

    send_all(&env.state, later(31)).await;

    assert_eq!(
        env.away_reason().await,
        Some(records::AwayReason::Forbidden)
    );
    assert_eq!(env.queued().await, 1);
}

#[tokio::test]
async fn an_offline_share_goes_away_and_everything_queues() {
    let env = Env::new(&[]).await;
    env.folder(env.library, "One").await;
    env.folder(env.library, "Two").await;
    env.fake.go_offline_after(1);

    let now = later(1);
    send_due(&env.state, now).await;

    assert!(env.fake.exists("One"));
    assert_eq!(
        env.away_reason().await,
        Some(records::AwayReason::Unreachable)
    );
    // The routes still answer while it is away; the changes wait.
    env.folder(env.library, "Three").await;
    assert_eq!(env.queued().await, 2);
    assert_eq!(env.events("share.away").await, 1);

    env.fake.offline(false);
    send_due(&env.state, now + seconds(10)).await;
    assert!(!env.fake.exists("Two"), "nothing before the reprobe time");
    send_due(&env.state, now + seconds(301)).await;
    send_due(&env.state, now + seconds(302)).await;
    assert!(env.fake.exists("Two"));
    assert!(env.fake.exists("Three"));
    assert_eq!(env.queued().await, 0);
    assert_eq!(env.away_reason().await, None);
    assert_eq!(env.events("share.back").await, 1);
}

#[tokio::test]
async fn a_full_share_goes_away_full() {
    let env = Env::new(&[]).await;
    env.folder(env.library, "One").await;
    env.fake.fill(true);

    send_due(&env.state, later(1)).await;

    assert_eq!(env.away_reason().await, Some(records::AwayReason::Full));
    assert_eq!(env.queued().await, 1);
}

#[tokio::test]
async fn a_gone_root_goes_away_gone() {
    let env = Env::new(&[]).await;
    env.folder(env.library, "One").await;
    env.fake.remove("");

    send_due(&env.state, later(1)).await;

    assert_eq!(env.away_reason().await, Some(records::AwayReason::Gone));
    assert_eq!(env.queued().await, 1);
}

#[tokio::test]
async fn an_entry_in_flight_at_a_restart_is_adopted_not_repeated() {
    let env = Env::new(&[("a.txt", b"one"), ("b.txt", b"bee")]).await;
    let b = env.node(env.library, "b.txt").await;
    env.upload(env.library, "a.txt", b"two").await;
    env.rename(b, "c.txt").await;
    // The worker made both steps and stopped before recording them.
    env.fake.put("a.txt", b"two");
    env.fake.rename("b.txt", "c.txt");

    send_all(&env.state, later(31)).await;

    assert!(env.sent().is_empty(), "{:?}", env.fake.calls());
    assert_eq!(env.queued().await, 0);
    assert_eq!(env.remote(b).await.as_deref(), Some("c.txt"));
    assert!(!env.fake.exists("c (2).txt"));
}

#[tokio::test]
async fn a_bad_windows_name_is_refused_at_once() {
    let env = Env::new(&[]).await;
    for name in ["a:b", "con", "x."] {
        let (status, body) = env
            .call(
                Method::POST,
                &format!("/api/nodes/{}/children", env.library.0),
                Some(json!({"kind": "folder", "name": name})),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {body}");
        assert_eq!(body["error"], "invalid_name", "{name}: {body}");
    }
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_case_only_clash_is_name_taken() {
    let env = Env::new(&[("Report.txt", b"one")]).await;
    let (status, body) = env
        .call(
            Method::POST,
            &format!("/api/nodes/{}/children", env.library.0),
            Some(json!({"kind": "folder", "name": "report.TXT"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "name_taken", "{body}");
}

// ---- delete, restore, purge and copies (D162, D163) ----------------------------------------

/// A file made through ShareCraft and sent, so ShareCraft holds its bytes.
async fn sent_file(env: &Env, name: &str, bytes: &[u8]) -> NodeId {
    let node = env.file(env.library, name, bytes).await;
    send_all(&env.state, later(31)).await;
    assert_eq!(env.fake.bytes(name).as_deref(), Some(bytes));
    node
}

#[tokio::test]
async fn a_delete_moves_into_the_holding_folder() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let node = env.node(env.library, "a.txt").await;

    env.delete(node).await;
    let now = later(31);
    send_all(&env.state, now).await;

    let held = format!(
        ".sharecraft-bin/deleted/{}/{}/a.txt",
        now.date(),
        node.0.simple()
    );
    assert!(!env.fake.exists("a.txt"));
    assert_eq!(env.fake.bytes(&held).as_deref(), Some(b"one".as_slice()));
    assert_eq!(env.bin().await.len(), 1);
    let record = env.db().held(node).await.unwrap().expect("a held row");
    assert_eq!(record.root, held);
    assert_eq!(record.library, env.library);
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_restore_before_the_delete_went_out_touches_nothing() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let node = env.node(env.library, "a.txt").await;
    env.delete(node).await;

    env.restore(node).await;
    send_all(&env.state, later(31)).await;

    assert!(env.fake.calls().is_empty(), "{:?}", env.fake.calls());
    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"one".as_slice()));
    assert_eq!(env.queued().await, 0);
    assert!(env.bin().await.is_empty());
}

#[tokio::test]
async fn a_restore_after_renames_it_back() {
    let env = Env::new(&[]).await;
    let node = sent_file(&env, "a.txt", b"ours").await;
    env.delete(node).await;
    send_all(&env.state, later(31)).await;
    assert!(!env.fake.exists("a.txt"));
    env.fake.clear_calls();

    env.restore(node).await;
    send_all(&env.state, later(62)).await;

    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"ours".as_slice()));
    assert!(env.held_paths().is_empty(), "{:?}", env.fake.paths());
    assert!(env.db().held(node).await.unwrap().is_none());
    assert_eq!(env.queued().await, 0);
    // Put back with one rename, not written again.
    assert!(
        env.fake
            .calls()
            .iter()
            .all(|call| !matches!(call, FakeCall::CreateNew(_) | FakeCall::Replace { .. })),
        "{:?}",
        env.fake.calls()
    );
}

#[tokio::test]
async fn a_restore_when_the_holding_copy_is_gone_writes_the_held_bytes() {
    let env = Env::new(&[]).await;
    let node = sent_file(&env, "a.txt", b"held bytes").await;
    env.delete(node).await;
    send_all(&env.state, later(31)).await;
    for path in env.held_paths().into_iter().rev() {
        env.fake.remove(&path);
    }

    env.restore(node).await;
    send_all(&env.state, later(62)).await;

    let bytes = env.fake.bytes("a.txt").expect("written back");
    use sha2::Digest as _;
    assert_eq!(
        sha2::Sha256::digest(&bytes),
        sha2::Sha256::digest(b"held bytes")
    );
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_file_never_held_here_comes_back_from_the_holding_folder() {
    let env = Env::new(&[("a.txt", b"only on the share")]).await;
    let node = env.node(env.library, "a.txt").await;
    env.delete(node).await;
    send_all(&env.state, later(31)).await;
    assert!(!env.fake.exists("a.txt"));

    env.restore(node).await;
    send_all(&env.state, later(62)).await;

    assert_eq!(
        env.fake.bytes("a.txt").as_deref(),
        Some(b"only on the share".as_slice())
    );
    assert!(env.held_paths().is_empty(), "{:?}", env.fake.paths());
    assert_eq!(env.remote(node).await.as_deref(), Some("a.txt"));
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_folder_of_files_never_held_here_comes_back_whole() {
    let env = Env::new(&[("docs/a.txt", b"one"), ("docs/inner/b.txt", b"two")]).await;
    let docs = env.node(env.library, "docs").await;
    let a = env.node(docs, "a.txt").await;
    let inner = env.node(docs, "inner").await;
    let b = env.node(inner, "b.txt").await;
    env.delete(docs).await;
    send_all(&env.state, later(31)).await;
    assert!(!env.fake.exists("docs"));

    env.restore(docs).await;
    send_all(&env.state, later(62)).await;

    assert_eq!(
        env.fake.bytes("docs/a.txt").as_deref(),
        Some(b"one".as_slice())
    );
    assert_eq!(
        env.fake.bytes("docs/inner/b.txt").as_deref(),
        Some(b"two".as_slice())
    );
    assert_eq!(env.remote(docs).await.as_deref(), Some("docs"));
    assert_eq!(env.remote(a).await.as_deref(), Some("docs/a.txt"));
    assert_eq!(env.remote(inner).await.as_deref(), Some("docs/inner"));
    assert_eq!(env.remote(b).await.as_deref(), Some("docs/inner/b.txt"));
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_restore_to_a_taken_name_is_numbered() {
    let env = Env::new(&[]).await;
    let node = sent_file(&env, "a.txt", b"ours").await;
    env.delete(node).await;
    send_all(&env.state, later(31)).await;
    // Someone puts another a.txt on the share before ShareCraft lists it.
    env.fake.put("a.txt", b"theirs");

    env.restore(node).await;
    send_all(&env.state, later(62)).await;

    assert_eq!(
        env.fake.bytes("a.txt").as_deref(),
        Some(b"theirs".as_slice())
    );
    assert_eq!(
        env.fake.bytes("a (2).txt").as_deref(),
        Some(b"ours".as_slice())
    );
    assert_eq!(env.name_of(node).await, "a (2).txt");
    assert_eq!(env.remote(node).await.as_deref(), Some("a (2).txt"));
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_purge_removes_the_held_item_and_its_empty_day() {
    let env = Env::new(&[("a.txt", b"one"), ("b.txt", b"two")]).await;
    let a = env.node(env.library, "a.txt").await;
    env.delete(a).await;
    send_all(&env.state, later(31)).await;
    assert!(!env.held_paths().is_empty());

    env.purge(a).await;
    send_all(&env.state, later(62)).await;

    assert!(env.held_paths().is_empty(), "{:?}", env.fake.paths());
    assert!(
        !env.fake.exists(".sharecraft-bin/deleted"),
        "{:?}",
        env.fake.paths()
    );
    assert!(env.db().held(a).await.unwrap().is_none());
    assert_eq!(env.fake.bytes("b.txt").as_deref(), Some(b"two".as_slice()));
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_purge_while_away_waits_in_the_queue() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let a = env.node(env.library, "a.txt").await;
    env.delete(a).await;
    send_all(&env.state, later(31)).await;
    env.fake.offline(true);

    env.purge(a).await;
    let now = later(62);
    send_all(&env.state, now).await;
    assert_eq!(
        env.away_reason().await,
        Some(records::AwayReason::Unreachable)
    );
    assert_eq!(env.queued().await, 1);

    env.fake.offline(false);
    send_all(&env.state, now + seconds(301)).await;
    assert!(env.held_paths().is_empty(), "{:?}", env.fake.paths());
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_purge_in_a_read_only_library_writes_nothing() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let a = env.node(env.library, "a.txt").await;
    env.delete(a).await;
    send_all(&env.state, later(31)).await;
    let held = env.held_paths();
    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/libraries/{}/source", env.library.0),
            Some(json!({"mode": "read_only"})),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    env.fake.clear_calls();

    env.purge(a).await;
    send_all(&env.state, later(62)).await;

    assert!(env.fake.calls().is_empty(), "{:?}", env.fake.calls());
    assert_eq!(env.held_paths(), held);
    assert!(env.db().held(a).await.unwrap().is_none());
    assert_eq!(env.events("source.held_left").await, 1);
}

#[tokio::test]
async fn the_sweep_removes_only_unnamed_items_older_than_94_days() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let a = env.node(env.library, "a.txt").await;
    let now = OffsetDateTime::now_utc();
    let old = (now - time::Duration::days(95)).date();
    let recent = (now - time::Duration::days(93)).date();
    let unnamed = format!(".sharecraft-bin/deleted/{old}/e1/old.txt");
    let named = format!(".sharecraft-bin/deleted/{old}/e2/kept.txt");
    let covered = format!(".sharecraft-bin/covered/{old}/e3/covered.txt");
    let young = format!(".sharecraft-bin/deleted/{recent}/e4/young.txt");
    for path in [&unnamed, &named, &covered, &young] {
        env.fake.put(path, b"held");
    }
    env.fake.put(&format!("{old}/e5/outside.txt"), b"outside");
    env.db()
        .hold_record(a, env.library, &named, 1, now)
        .await
        .unwrap();

    let swept = server::share::sweep_share_holding(&env.state, now).await;

    assert_eq!(swept, 2, "{:?}", env.fake.paths());
    assert!(!env.fake.exists(&unnamed));
    assert!(!env.fake.exists(&covered));
    assert!(env.fake.exists(&named));
    assert!(env.fake.exists(&young));
    assert!(env.fake.exists(&format!("{old}/e5/outside.txt")));
    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"one".as_slice()));
    assert_eq!(env.events("source.holding_swept").await, 1);
}

#[tokio::test]
async fn copy_out_of_a_share_library_works() {
    let env = Env::new(&[("a.txt", b"share bytes")]).await;
    let a = env.node(env.library, "a.txt").await;

    let (status, body) = env.copy(a, env.ordinary).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let copy = NodeId(body["node"]["id"].as_str().unwrap().parse().unwrap());
    assert_eq!(env.download(copy).await, b"share bytes");

    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/libraries/{}/source", env.library.0),
            Some(json!({"mode": "read_only"})),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = env.copy(a, env.ordinary).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let copy = NodeId(body["node"]["id"].as_str().unwrap().parse().unwrap());
    assert_eq!(env.download(copy).await, b"share bytes");
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn copy_in_and_within_queue_new_files() {
    let env = Env::new(&[("a.txt", b"share bytes")]).await;
    let a = env.node(env.library, "a.txt").await;
    let docs = env.folder(env.library, "Docs").await;
    let outside = env
        .file(env.ordinary, "outside.txt", b"ordinary bytes")
        .await;

    let (status, body) = env.copy(outside, env.library).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = env.copy(a, docs).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(env.queued().await, 3);
    send_all(&env.state, later(31)).await;

    assert_eq!(
        env.fake.bytes("outside.txt").as_deref(),
        Some(b"ordinary bytes".as_slice())
    );
    assert_eq!(
        env.fake.bytes("Docs/a.txt").as_deref(),
        Some(b"share bytes".as_slice())
    );
    assert_eq!(
        env.fake.bytes("a.txt").as_deref(),
        Some(b"share bytes".as_slice())
    );
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_copy_of_more_than_1000_items_is_refused_before_anything() {
    let files: Vec<(String, Vec<u8>)> = (0..1000)
        .map(|n| (format!("Big/f{n}.txt"), b"x".to_vec()))
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    let env = Env::new(&refs).await;
    let big = env.node(env.library, "Big").await;

    let (status, body) = env.copy(big, env.ordinary).await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_too_many_objects", "{body}");
    assert_eq!(body["count"], 1001, "{body}");
    let made: i64 = sqlx::query_scalar("select count(*) from nodes where parent_id = $1")
        .bind(env.ordinary.0)
        .fetch_one(env.db().test_pool())
        .await
        .unwrap();
    assert_eq!(made, 0);
}

#[tokio::test]
async fn moving_between_libraries_copies_then_deletes() {
    let env = Env::new(&[("a.txt", b"share bytes")]).await;
    let a = env.node(env.library, "a.txt").await;
    let outside = env.file(env.ordinary, "in.txt", b"ordinary bytes").await;

    // Out of the share: a copy in the ordinary library, the original into the holding folder.
    let (status, body) = env
        .change(a, json!({"parent": env.ordinary.0.to_string()}))
        .await;
    assert!(status.is_success(), "{status} {body}");
    let moved = env.node(env.ordinary, "a.txt").await;
    assert_eq!(env.download(moved).await, b"share bytes");
    // Into the share: queued as a new file, the original in the bin.
    let (status, body) = env
        .change(outside, json!({"parent": env.library.0.to_string()}))
        .await;
    assert!(status.is_success(), "{status} {body}");
    send_all(&env.state, later(31)).await;

    assert!(!env.fake.exists("a.txt"));
    assert!(
        env.held_paths().iter().any(|p| p.ends_with("/a.txt")),
        "{:?}",
        env.fake.paths()
    );
    assert_eq!(
        env.fake.bytes("in.txt").as_deref(),
        Some(b"ordinary bytes".as_slice())
    );
    assert_eq!(env.queued().await, 0);
}

// ---- listings, holding and editors (D164, D165) --------------------------------------------

const SEAT: &str = "x-sharecraft-seat";

impl Env {
    async fn list(&self) {
        sync_once(&self.state, self.library, OffsetDateTime::now_utc())
            .await
            .unwrap();
    }

    async fn status(&self) -> Value {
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

    /// The live children of `parent`, by name.
    async fn names(&self, parent: NodeId) -> Vec<String> {
        let mut names: Vec<String> = sqlx::query_scalar(
            "select name from nodes where parent_id = $1 and deleted_at is null",
        )
        .bind(parent.0)
        .fetch_all(self.db().test_pool())
        .await
        .unwrap();
        names.sort();
        names
    }

    async fn revision(&self, node: NodeId) -> String {
        let (status, body) = self
            .call(Method::GET, &format!("/api/docs/{}", node.0), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["revision"].as_str().unwrap().to_owned()
    }
}

fn now_ns() -> i64 {
    i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos()).unwrap()
}

#[tokio::test]
async fn our_own_write_is_not_an_outside_change() {
    let env = Env::new(&[]).await;
    let node = sent_file(&env, "a.txt", b"ours").await;
    let before = env.db().external_item(node).await.unwrap().unwrap();
    let versions = env.db().versions_of(node).await.unwrap().len();

    env.list().await;

    let after = env.db().external_item(node).await.unwrap().unwrap();
    assert_eq!(after.tag, before.tag);
    assert_eq!(after.revision, before.revision);
    assert_eq!(env.db().versions_of(node).await.unwrap().len(), versions);
    assert_eq!(env.names(env.library).await, ["a.txt"]);
}

#[tokio::test]
async fn a_listing_leaves_an_item_with_a_waiting_entry_alone() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let a = env.node(env.library, "a.txt").await;
    env.rename(a, "b.txt").await;

    // The share still has the old name: the listing neither adds it again nor renames it back.
    env.list().await;

    assert_eq!(env.names(env.library).await, ["b.txt"]);
    assert_eq!(env.name_of(a).await, "b.txt");
    assert_eq!(env.queued().await, 1);
}

#[tokio::test]
async fn our_names_are_never_listed() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    env.fake.put(".sharecraft-tmp-1234.tmp", b"temp");
    env.fake.put(".sharecraft-write-check-1", b"check");
    env.fake
        .put(".sharecraft-bin/deleted/2026-01-01/e1/x.txt", b"held");

    env.list().await;

    assert_eq!(env.names(env.library).await, ["a.txt"]);
}

#[tokio::test]
async fn stale_temps_are_swept_after_a_listing() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let hour = 3_600_000_000_000_i64;
    env.fake
        .put_at(".sharecraft-tmp-old.tmp", b"old", now_ns() - hour);
    env.fake
        .put_at(".sharecraft-tmp-new.tmp", b"new", now_ns() + hour);
    env.fake.put_at("visitor.tmp", b"theirs", now_ns() - hour);

    env.list().await;

    assert!(!env.fake.exists(".sharecraft-tmp-old.tmp"));
    assert!(env.fake.exists(".sharecraft-tmp-new.tmp"));
    assert!(env.fake.exists("visitor.tmp"));
}

#[tokio::test]
async fn a_listing_brings_an_unreachable_library_back() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    env.folder(env.library, "One").await;
    env.fake.offline(true);
    send_due(&env.state, later(1)).await;
    assert_eq!(
        env.away_reason().await,
        Some(records::AwayReason::Unreachable)
    );

    env.fake.offline(false);
    env.list().await;

    assert_eq!(env.away_reason().await, None);
    assert_eq!(env.events("share.back").await, 1);
}

#[tokio::test]
async fn the_holder_holds_every_file_and_the_cache_limit_does_not_count_them() {
    let env = Env::new(&[
        ("a.txt", b"first"),
        ("b.txt", b"second"),
        ("c.txt", b"third"),
    ])
    .await;
    // A cache far too small for them: held files are kept, not cached.
    env.state.shares().set_cache_max_bytes_for_tests(4);

    assert_eq!(server::sharepoint_hold::hold_due(&env.state).await, 3);

    let held = env.db().holding(env.library).await.unwrap();
    assert_eq!((held.files, held.files_held), (3, 3));
    let status = env.status().await;
    assert_eq!(status["holding"]["ready"], true, "{status}");
    assert_eq!(status["holding"]["out_of_room"], false, "{status}");
}

#[tokio::test]
async fn the_holder_stops_when_the_disk_is_short() {
    let env = Env::new(&[("a.txt", b"a file of some size")]).await;
    env.state.set_free_bytes_for_tests(Some(3));

    assert_eq!(server::sharepoint_hold::hold_due(&env.state).await, 0);

    let status = env.status().await;
    assert_eq!(status["holding"]["out_of_room"], true, "{status}");
    env.state.set_free_bytes_for_tests(None);
    assert_eq!(server::sharepoint_hold::hold_due(&env.state).await, 1);
    let status = env.status().await;
    assert_eq!(status["holding"]["out_of_room"], false, "{status}");
}

#[tokio::test]
async fn the_holder_passes_over_a_file_too_large_and_holds_the_rest() {
    let env = Env::new(&[
        ("a.txt", b"a".as_slice()),
        ("b.txt", b"b".as_slice()),
        ("c.txt", b"c".as_slice()),
    ])
    .await;
    // The holder takes files in id order: the first is counted too large for the disk.
    let mut ids = [
        env.node(env.library, "a.txt").await,
        env.node(env.library, "b.txt").await,
        env.node(env.library, "c.txt").await,
    ];
    ids.sort_by_key(|id| id.0);
    sqlx::query(
        "update source_items set size = 1000, \
         blob_sha = regexp_replace(blob_sha, '^x[0-9]+-', 'x1000-') where node_id = $1",
    )
    .bind(ids[0].0)
    .execute(env.db().test_pool())
    .await
    .unwrap();
    env.state.set_free_bytes_for_tests(Some(4));

    assert_eq!(server::sharepoint_hold::hold_due(&env.state).await, 2);

    let status = env.status().await;
    assert_eq!(status["holding"]["out_of_room"], true, "{status}");
    assert_eq!(status["holding"]["files_held"], 2, "{status}");
}

#[tokio::test]
async fn a_file_larger_than_half_the_cache_opens_in_a_read_write_library() {
    let env = Env::new(&[("big.txt", b"larger than half the cache")]).await;
    env.state.shares().set_cache_max_bytes_for_tests(10);
    let big = env.node(env.library, "big.txt").await;

    assert_eq!(env.download(big).await, b"larger than half the cache");
}

#[tokio::test]
async fn an_editor_save_queues_and_answers_a_new_revision_at_once() {
    let env = Env::new(&[("sheet.xlsx", b"share sheet")]).await;
    let sheet = env.node(env.library, "sheet.xlsx").await;
    let base = env.revision(sheet).await;
    let mut editor = FileClient::connect_as(&env.server, DocId(sheet.0), &env.admin).await;
    assert!(editor.can_edit);
    let token = editor.token().expect("the editor holds the seat");

    let response = env
        .server
        .http(Some(&env.admin))
        .put(env.server.url(&format!("/api/docs/{}/content", sheet.0)))
        .header(SEAT, token)
        .query(&[("base", base.as_str())])
        .body(b"saved in the editor".to_vec())
        .send()
        .await
        .unwrap();
    let (status, body) = answer(response).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true, "{body}");
    let revision = body["revision"].as_str().unwrap();
    assert_ne!(revision, base);
    assert_eq!(env.revision(sheet).await, revision);
    assert_eq!(env.queued().await, 1);
    send_all(&env.state, later(31)).await;
    assert_eq!(
        env.fake.bytes("sheet.xlsx").as_deref(),
        Some(b"saved in the editor".as_slice())
    );
    editor.close().await;
}

#[tokio::test]
async fn switching_to_read_only_narrows_the_seat_at_the_next_check() {
    let env = Env::new(&[("sheet.xlsx", b"share sheet")]).await;
    let sheet = env.node(env.library, "sheet.xlsx").await;
    let mut editor = FileClient::connect_as(&env.server, DocId(sheet.0), &env.admin).await;
    assert!(editor.can_edit);

    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/libraries/{}/source", env.library.0),
            Some(json!({"mode": "read_only"})),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");

    editor
        .pump_until(|c| !c.can_edit && c.token().is_none())
        .await;
    editor.close().await;
}

#[tokio::test]
async fn a_folder_move_is_recorded_whole_or_not_at_all() {
    let env = Env::new(&[
        ("Reports/q1.txt", b"first"),
        ("Reports/deep/q2.txt", b"second"),
    ])
    .await;
    let folder = env.node(env.library, "Reports").await;
    let q1 = env.node(folder, "q1.txt").await;
    let deep = env.node(folder, "deep").await;
    let q2 = env.node(deep, "q2.txt").await;
    // Recording the new paths of what is below the folder fails until the trigger goes.
    let pool = env.db().test_pool().clone();
    sqlx::query(
        "create function refuse_rebase() returns trigger language plpgsql as \
         $$ begin raise exception 'refused for the test'; end $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "create trigger refuse_rebase before update on source_items for each row \
         when (new.remote_id like 'Archive/%') execute function refuse_rebase()",
    )
    .execute(&pool)
    .await
    .unwrap();

    env.rename(folder, "Archive").await;
    send_all(&env.state, later(31)).await;

    assert!(env.fake.exists("Archive/deep/q2.txt"), "moved on the share");
    assert_eq!(env.queued().await, 1, "not taken as sent");
    assert_eq!(env.remote(folder).await.as_deref(), Some("Reports"));
    assert_eq!(env.remote(q1).await.as_deref(), Some("Reports/q1.txt"));

    sqlx::query("drop trigger refuse_rebase on source_items")
        .execute(&pool)
        .await
        .unwrap();
    send_all(&env.state, later(62)).await;

    assert_eq!(env.queued().await, 0);
    assert_eq!(env.remote(folder).await.as_deref(), Some("Archive"));
    assert_eq!(env.remote(q1).await.as_deref(), Some("Archive/q1.txt"));
    assert_eq!(env.remote(q2).await.as_deref(), Some("Archive/deep/q2.txt"));
}

/// An empty file uploaded as a session and finished at once reaches the share with 0 bytes.
#[tokio::test]
async fn empty_file_to_file_share() {
    let env = Env::new(&[]).await;
    let (status, started) = env
        .call(
            Method::POST,
            "/api/uploads",
            Some(json!({
                "parent": env.library.0.to_string(),
                "name": "empty.txt",
                "size": 0,
                "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let id = started["id"].as_str().unwrap().to_owned();
    let (status, done) = env
        .call(Method::POST, &format!("/api/uploads/{id}/finish"), None)
        .await;
    assert!(status.is_success(), "{status} {done}");
    let node = NodeId(done["id"].as_str().unwrap().parse().unwrap());
    send_all(&env.state, later(31)).await;
    assert_eq!(env.queued().await, 0);
    assert_eq!(env.fake.bytes("empty.txt").as_deref(), Some(b"".as_slice()));
    assert!(env.download(node).await.is_empty());
}
