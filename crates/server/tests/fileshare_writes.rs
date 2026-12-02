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

use collab_core::ids::NodeId;
use common::fake_share::{FakeCall, FakeShare};
use common::{TestServer, TestUser, spawn_server_config_without_workers};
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
