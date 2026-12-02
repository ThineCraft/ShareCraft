//! When both sides changed (D157, D158): ShareCraft goes on top and the share's version is
//! kept in the holding folder and in History; an edit beats a delete; a rename of an item gone
//! there is dropped. Against the fake share only.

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
use common::fake_share::FakeShare;
use common::{TestServer, TestUser, spawn_server_config_without_workers};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::source_sync::sync_once;
use server::write_queue::send_due;
use time::OffsetDateTime;
use uuid::Uuid;

#[cfg(windows)]
const ROOT: &str = r"C:\fileshare-conflicts";
#[cfg(not(windows))]
const ROOT: &str = "/fileshare-conflicts";

struct Env {
    server: TestServer,
    fake: FakeShare,
    admin: TestUser,
    state: AppState,
    library: NodeId,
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
        fake.clear_calls();
        Self {
            server,
            fake,
            admin,
            state,
            library,
        }
    }

    fn db(&self) -> records::Db {
        self.server.records_db()
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        call(&self.server, &self.admin, method, path, body).await
    }

    /// Uploads `bytes` as `name` in `parent`, replacing a file there.
    async fn upload(&self, parent: NodeId, name: &str, bytes: &[u8]) {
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
        let (status, body) = answer(response).await;
        assert!(status.is_success(), "{status} {body}");
    }

    /// The live child `name` of `parent`, if there is one.
    async fn child(&self, parent: NodeId, name: &str) -> Option<NodeId> {
        let id: Option<Uuid> = sqlx::query_scalar(
            "select id from nodes where parent_id = $1 and name = $2 and deleted_at is null",
        )
        .bind(parent.0)
        .bind(name)
        .fetch_optional(self.db().test_pool())
        .await
        .unwrap();
        id.map(NodeId)
    }

    async fn node(&self, parent: NodeId, name: &str) -> NodeId {
        self.child(parent, name).await.unwrap()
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

    async fn queued(&self) -> usize {
        self.db().write_queue(self.library).await.unwrap().len()
    }

    /// Turns of the worker until one acts on nothing.
    async fn send_all(&self) {
        let now = OffsetDateTime::now_utc() + time::Duration::seconds(31);
        for _ in 0..8 {
            if send_due(&self.state, now).await == 0 {
                return;
            }
        }
    }

    /// The paths in the holding folder's covered part.
    fn covered(&self) -> Vec<String> {
        self.fake
            .paths()
            .into_iter()
            .filter(|p| p.starts_with(".sharecraft-bin/covered/") && p.ends_with(".txt"))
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

fn sha(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes).into()
}

#[tokio::test]
async fn sharecraft_goes_on_top_and_the_share_version_is_kept() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let node = env.node(env.library, "a.txt").await;
    env.fake.put("a.txt", b"changed outside");

    env.upload(env.library, "a.txt", b"ours").await;
    env.send_all().await;

    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"ours".as_slice()));
    let covered = env.covered();
    assert_eq!(covered.len(), 1, "{:?}", env.fake.paths());
    assert_eq!(
        env.fake.bytes(&covered[0]).as_deref(),
        Some(b"changed outside".as_slice())
    );
    let versions = env.db().versions_of(node).await.unwrap();
    let kept = versions
        .iter()
        .find(|v| v.covered)
        .expect("a covered version");
    assert_eq!(kept.sha256, Some(sha(b"changed outside")));
    assert_eq!(env.events("share.covered").await, 1);

    let (status, history) = env
        .call(Method::GET, &format!("/api/docs/{}/history", node.0), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert!(
        history["versions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["covered"] == true && v["held"] == true),
        "{history}"
    );
}

#[tokio::test]
async fn a_change_in_the_instant_before_the_replace_is_kept() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    env.upload(env.library, "a.txt", b"ours").await;
    env.fake.change_before_replace("a.txt", b"in the instant");

    env.send_all().await;

    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"ours".as_slice()));
    let covered = env.covered();
    assert_eq!(covered.len(), 1, "{:?}", env.fake.paths());
    assert_eq!(
        env.fake.bytes(&covered[0]).as_deref(),
        Some(b"in the instant".as_slice())
    );
    assert_eq!(env.events("share.covered").await, 1);
}

#[tokio::test]
async fn same_bytes_with_a_new_time_is_not_a_change() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let node = env.node(env.library, "a.txt").await;
    // ShareCraft has read the file, so it knows its bytes.
    let read = server::external::materialise(&env.state, node).await;
    assert!(matches!(read, Ok(Some(_))), "the file was read");
    drop(read);
    env.fake.put("a.txt", b"one");

    env.upload(env.library, "a.txt", b"ours").await;
    env.send_all().await;

    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"ours".as_slice()));
    assert!(env.covered().is_empty(), "{:?}", env.fake.paths());
    assert_eq!(env.events("share.covered").await, 0);
}

#[tokio::test]
async fn an_edit_of_a_file_deleted_on_the_share_writes_it_back() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    env.fake.remove("a.txt");

    env.upload(env.library, "a.txt", b"ours").await;
    env.send_all().await;

    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"ours".as_slice()));
    assert_eq!(env.events("share.recreated").await, 1);
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_delete_of_a_file_changed_on_the_share_is_dropped() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let node = env.node(env.library, "a.txt").await;
    let (status, body) = env
        .call(Method::DELETE, &format!("/api/nodes/{}", node.0), None)
        .await;
    assert!(status.is_success(), "{status} {body}");
    env.fake.put("a.txt", b"changed outside");

    env.send_all().await;

    assert_eq!(
        env.fake.bytes("a.txt").as_deref(),
        Some(b"changed outside".as_slice())
    );
    assert_eq!(env.child(env.library, "a.txt").await, Some(node));
    assert_eq!(env.events("share.delete_dropped").await, 1);
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_rename_of_an_item_gone_from_the_share_is_dropped() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let node = env.node(env.library, "a.txt").await;
    let (status, body) = env
        .call(
            Method::PATCH,
            &format!("/api/nodes/{}", node.0),
            Some(json!({"name": "b.txt"})),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    env.fake.remove("a.txt");

    env.send_all().await;

    assert!(!env.fake.exists("b.txt"));
    assert_eq!(env.events("share.rename_dropped").await, 1);
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn new_files_in_a_folder_deleted_on_the_share_make_it_again() {
    let env = Env::new(&[("Docs/x.txt", b"x")]).await;
    let docs = env.node(env.library, "Docs").await;
    env.fake.remove("Docs/x.txt");
    env.fake.remove("Docs");

    env.upload(docs, "new.txt", b"new").await;
    env.send_all().await;

    assert_eq!(
        env.fake.bytes("Docs/new.txt").as_deref(),
        Some(b"new".as_slice())
    );
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_file_renamed_on_the_share_while_a_save_waits_ends_as_two() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    env.upload(env.library, "a.txt", b"ours").await;
    // Renamed in Explorer while the save waits: the save lands at the old name (D157).
    env.fake.rename("a.txt", "b.txt");

    env.send_all().await;

    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"ours".as_slice()));
    assert_eq!(env.fake.bytes("b.txt").as_deref(), Some(b"one".as_slice()));
}

/// The holding folder's id of the queued entry of `node`, as the sender names it.
async fn entry_of(env: &Env, node: NodeId) -> Uuid {
    let queue = env.db().write_queue(env.library).await.unwrap();
    let seq = queue.iter().find(|e| e.node == node).expect("queued").seq;
    Uuid::from_u128(u128::from(seq.unsigned_abs()))
}

#[tokio::test]
async fn a_cover_left_by_a_stopped_try_is_kept_by_the_next() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let node = env.node(env.library, "a.txt").await;
    env.upload(env.library, "a.txt", b"ours").await;
    let entry = entry_of(&env, node).await;
    // An earlier try wrote over a changed file and stopped before anything was recorded.
    let held = format!(
        ".sharecraft-bin/covered/2026-12-01/{}/a.txt",
        entry.simple()
    );
    env.fake.put(&held, b"changed outside");
    env.fake.put("a.txt", b"ours");

    env.send_all().await;

    assert_eq!(env.queued().await, 0);
    let versions = env.db().versions_of(node).await.unwrap();
    let kept = versions
        .iter()
        .find(|v| v.covered)
        .expect("the cover is kept in History");
    assert_eq!(kept.sha256, Some(sha(b"changed outside")));
    let named = env.db().share_holding_named(env.library).await.unwrap();
    assert!(named.contains(&held), "{named:?}");
    assert_eq!(env.events("share.covered").await, 1);
}

#[tokio::test]
async fn a_write_whose_cover_cannot_be_recorded_waits_and_keeps_it() {
    let env = Env::new(&[("a.txt", b"one")]).await;
    let node = env.node(env.library, "a.txt").await;
    env.fake.put("a.txt", b"changed outside");
    // Recording a covered version fails until the trigger goes.
    let pool = env.db().test_pool().clone();
    sqlx::query(
        "create function refuse_covered() returns trigger language plpgsql as \
         $$ begin raise exception 'refused for the test'; end $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "create trigger refuse_covered before insert on source_versions \
         for each row when (new.covered) execute function refuse_covered()",
    )
    .execute(&pool)
    .await
    .unwrap();

    env.upload(env.library, "a.txt", b"ours").await;
    env.send_all().await;

    assert_eq!(env.queued().await, 1, "not taken as sent");
    assert_eq!(env.covered().len(), 1, "{:?}", env.fake.paths());
    assert!(
        env.db()
            .versions_of(node)
            .await
            .unwrap()
            .iter()
            .all(|v| !v.covered)
    );

    sqlx::query("drop trigger refuse_covered on source_versions")
        .execute(&pool)
        .await
        .unwrap();
    // The next try finds the cover in the holding folder and keeps it.
    let now = OffsetDateTime::now_utc() + time::Duration::seconds(62);
    for _ in 0..8 {
        if send_due(&env.state, now).await == 0 {
            break;
        }
    }

    assert_eq!(env.queued().await, 0);
    let kept = env.db().versions_of(node).await.unwrap();
    let kept = kept
        .iter()
        .find(|v| v.covered)
        .expect("kept on the next try");
    assert_eq!(kept.sha256, Some(sha(b"changed outside")));
    let named = env.db().share_holding_named(env.library).await.unwrap();
    assert_eq!(
        named,
        env.covered(),
        "the held copy is named, so the sweep spares it"
    );
    assert_eq!(env.fake.bytes("a.txt").as_deref(), Some(b"ours".as_slice()));
}
