//! Connecting a file-share library read and write by default, the checks, and switching both
//! ways (D154, D155). Against the fake share only.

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
use records::{NewSource, Principal, SHARE_ROOTS, SourceKind, SourceMode};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::source_sync::sync_once;
use time::OffsetDateTime;

#[cfg(windows)]
const ROOT: &str = r"C:\fileshare-switch";
#[cfg(not(windows))]
const ROOT: &str = "/fileshare-switch";

const NOT_WRITABLE: &str =
    "Connected read-only: the server\u{2019}s account may read this folder but not change it.";

struct Env {
    server: TestServer,
    fake: FakeShare,
    admin: TestUser,
    owner: TestUser,
    site: NodeId,
    state: AppState,
}

impl Env {
    async fn new() -> Self {
        let server = spawn_server_config_without_workers(|_| {}).await;
        let admin = server.admin("Share admin").await;
        let owner = server.user("Site owner").await;
        let library = common::Site::library(&server).await;
        let db = server.records_db();
        let site = db.node(library).await.unwrap().unwrap().site;
        db.set_node_access(admin.id, site, Principal::User(owner.id), Some("owner"))
            .await
            .unwrap();
        let state = server.app_state().await;
        let fake = FakeShare::new(ROOT);
        fake.put("Guide.txt", b"guide");
        state.shares().set_fs(Arc::new(fake.clone()));
        db.set_setting(admin.id, SHARE_ROOTS, json!([ROOT]))
            .await
            .unwrap();
        Self {
            server,
            fake,
            admin,
            owner,
            site,
            state,
        }
    }

    async fn call(
        &self,
        user: &TestUser,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .server
            .http(Some(user))
            .request(method, self.server.url(path));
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

    async fn connect(&self, body: Value) -> NodeId {
        let (status, answer) = self
            .call(
                &self.admin,
                Method::POST,
                &format!("/api/sites/{}/libraries/share", self.site.0),
                Some(body),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
        NodeId(answer["id"].as_str().unwrap().parse().unwrap())
    }

    async fn status(&self, user: &TestUser, library: NodeId) -> Value {
        let (status, answer) = self
            .call(
                user,
                Method::GET,
                &format!("/api/libraries/{}/source", library.0),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    async fn patch(&self, user: &TestUser, library: NodeId, body: Value) -> (StatusCode, Value) {
        self.call(
            user,
            Method::PATCH,
            &format!("/api/libraries/{}/source", library.0),
            Some(body),
        )
        .await
    }

    async fn mode(&self, library: NodeId) -> SourceMode {
        self.server
            .records_db()
            .source_of(library)
            .await
            .unwrap()
            .unwrap()
            .0
            .mode
    }

    /// Lists, then waits for the settling the first listing starts.
    async fn first_listing(&self, library: NodeId) {
        sync_once(&self.state, library, OffsetDateTime::now_utc())
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + common::TIMEOUT;
        loop {
            let mode = self.server.records_db().mode_state(library).await.unwrap();
            if !mode.settling
                && (mode.reason.is_some() || self.mode(library).await == SourceMode::ReadWrite)
            {
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "never settled");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn events_of(&self, kind: &str) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + common::TIMEOUT;
        loop {
            let found = self.server.records_db().events_of_kind(kind).await.unwrap();
            if !found.is_empty() {
                return found.into_iter().map(|e| e.detail).collect();
            }
            assert!(tokio::time::Instant::now() < deadline, "no {kind} event");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn old_library(&self) -> NodeId {
        let library = common::Site::library(&self.server).await;
        self.server
            .records_db()
            .connect_source(&NewSource {
                library,
                kind: SourceKind::Share,
                owner: String::new(),
                repo: String::new(),
                branch: String::new(),
                folder: String::new(),
                location: Some(ROOT.to_owned()),
                mode: SourceMode::ReadOnly,
                token: None,
                poll_seconds: 300,
                connected_by: self.admin.id,
            })
            .await
            .unwrap();
        library
    }
}

#[tokio::test]
async fn a_new_share_library_settles_read_and_write() {
    let env = Env::new().await;
    let library = env.connect(json!({"name": "Shared", "path": ROOT})).await;

    let before = env.status(&env.admin, library).await;
    assert_eq!(before["mode_settling"], true, "{before}");
    assert_eq!(before["mode"], "read_only", "{before}");

    env.first_listing(library).await;

    assert_eq!(env.mode(library).await, SourceMode::ReadWrite);
    let after = env.status(&env.admin, library).await;
    assert_eq!(after["mode_settling"], false, "{after}");
    assert_eq!(after["mode"], "read_write", "{after}");
    let checks = env.events_of("source.write_check").await;
    assert_eq!(checks[0]["passed"], true);
    assert!(env.fake.exists(".sharecraft-bin"));
}

#[tokio::test]
async fn a_folder_the_account_cannot_change_settles_read_only_with_the_reason() {
    let env = Env::new().await;
    env.fake.deny_writes(ROOT);
    let library = env.connect(json!({"name": "Shared", "path": ROOT})).await;

    env.first_listing(library).await;

    assert_eq!(env.mode(library).await, SourceMode::ReadOnly);
    let status = env.status(&env.owner, library).await;
    assert_eq!(status["mode_reason"], NOT_WRITABLE, "{status}");
    let checks = env.events_of("source.write_check").await;
    assert_eq!(checks[0]["passed"], false);
    assert_eq!(checks[0]["reason"], "not_writable");
}

#[tokio::test]
async fn too_little_disk_settles_read_only_with_the_disk_sentence() {
    let env = Env::new().await;
    env.fake.put("big.bin", vec![0_u8; 4096]);
    env.state.set_free_bytes_for_tests(Some(1024));
    let library = env.connect(json!({"name": "Shared", "path": ROOT})).await;

    env.first_listing(library).await;

    assert_eq!(env.mode(library).await, SourceMode::ReadOnly);
    let status = env.status(&env.admin, library).await;
    let reason = status["mode_reason"].as_str().unwrap();
    assert!(reason.starts_with("This server needs "), "{reason}");
    assert!(
        reason.ends_with("Free some room, then try again."),
        "{reason}"
    );
    let checks = env.events_of("source.write_check").await;
    assert_eq!(checks[0]["reason"], "not_enough_disk");
}

#[tokio::test]
async fn read_only_at_connect_never_writes() {
    let env = Env::new().await;
    let library = env
        .connect(json!({"name": "Shared", "path": ROOT, "mode": "read_only"}))
        .await;

    sync_once(&env.state, library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(env.mode(library).await, SourceMode::ReadOnly);
    assert!(env.fake.calls().is_empty(), "{:?}", env.fake.calls());
    assert_eq!(
        env.status(&env.admin, library).await["mode_settling"],
        false
    );
}

#[tokio::test]
async fn an_owner_cannot_switch_to_read_write() {
    let env = Env::new().await;
    let library = env.old_library().await;

    let (status, answer) = env
        .patch(&env.owner, library, json!({"mode": "read_write"}))
        .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["error"], "read_write_admin_only");
    assert!(env.fake.calls().is_empty());
}

#[tokio::test]
async fn an_admin_switch_runs_the_checks() {
    let env = Env::new().await;
    let library = env.old_library().await;
    sync_once(&env.state, library, OffsetDateTime::now_utc())
        .await
        .unwrap();

    env.fake.deny_writes(ROOT);
    let (status, answer) = env
        .patch(&env.admin, library, json!({"mode": "read_write"}))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "share_not_writable");
    let message = answer["message"].as_str().unwrap();
    assert!(message.ends_with("may read this folder but not change it. Give that account permission to modify the folder, or keep the library read-only."), "{message}");
    if cfg!(windows) {
        assert!(
            message.contains('('),
            "the account is named to administrators: {message}"
        );
    }
    env.fake.allow_writes(ROOT);

    env.state.set_free_bytes_for_tests(Some(1));
    let (status, answer) = env
        .patch(&env.admin, library, json!({"mode": "read_write"}))
        .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{answer}");
    assert_eq!(answer["error"], "not_enough_disk");
    assert_eq!(env.mode(library).await, SourceMode::ReadOnly);

    env.state.set_free_bytes_for_tests(None);
    let (status, answer) = env
        .patch(&env.admin, library, json!({"mode": "read_write"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(env.mode(library).await, SourceMode::ReadWrite);
    assert!(!env.events_of("source.mode_changed").await.is_empty());

    let (status, answer) = env
        .patch(&env.owner, library, json!({"mode": "read_only"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(env.mode(library).await, SourceMode::ReadOnly);
}

#[tokio::test]
async fn switching_back_is_refused_while_changes_wait() {
    let env = Env::new().await;
    let library = env.connect(json!({"name": "Shared", "path": ROOT})).await;
    env.first_listing(library).await;
    assert_eq!(env.mode(library).await, SourceMode::ReadWrite);
    let (status, answer) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/nodes/{}/children", library.0),
            Some(json!({"kind": "folder", "name": "New folder"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");

    let (status, answer) = env
        .patch(&env.owner, library, json!({"mode": "read_only"}))
        .await;

    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(env.mode(library).await, SourceMode::ReadWrite);
}

#[tokio::test]
async fn an_old_share_library_stays_read_only() {
    let env = Env::new().await;
    let library = env.old_library().await;

    sync_once(&env.state, library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    sync_once(&env.state, library, OffsetDateTime::now_utc())
        .await
        .unwrap();

    assert_eq!(env.mode(library).await, SourceMode::ReadOnly);
    assert!(env.fake.calls().is_empty());
}

#[tokio::test]
async fn a_non_admin_never_sees_the_account() {
    let env = Env::new().await;
    let library = env.old_library().await;
    sync_once(&env.state, library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    env.fake.deny_writes(ROOT);
    env.patch(&env.admin, library, json!({"mode": "read_write"}))
        .await;

    let status = env.status(&env.owner, library).await;
    let shown = status.to_string();
    if let Ok(user) = std::env::var("USERNAME") {
        assert!(!shown.contains(&format!("({user})")), "{shown}");
    }
    let events = env.events_of("source.write_check").await;
    assert!(
        events.iter().all(|e| !e.to_string().contains('(')),
        "events never name the account: {events:?}"
    );
}

#[tokio::test]
async fn a_settling_that_fails_part_way_stays_settling() {
    let env = Env::new().await;
    let library = env.connect(json!({"name": "Shared", "path": ROOT})).await;
    // Making it read and write fails until the trigger goes.
    let pool = env.server.records_db().test_pool().clone();
    sqlx::query(
        "create function refuse_mode() returns trigger language plpgsql as \
         $$ begin raise exception 'refused for the test'; end $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "create trigger refuse_mode before update on library_sources for each row \
         when (new.mode = 'read_write' and old.mode <> 'read_write') \
         execute function refuse_mode()",
    )
    .execute(&pool)
    .await
    .unwrap();

    sync_once(&env.state, library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let mode = env.server.records_db().mode_state(library).await.unwrap();
    assert!(
        mode.settling,
        "still waiting to become read and write: {mode:?}"
    );
    assert_eq!(env.mode(library).await, SourceMode::ReadOnly);

    sqlx::query("drop trigger refuse_mode on library_sources")
        .execute(&pool)
        .await
        .unwrap();
    // The next listing settles first; the mode it changes sets that listing aside, and the
    // one after it records as usual.
    let _ = sync_once(&env.state, library, OffsetDateTime::now_utc()).await;
    let mode = env.server.records_db().mode_state(library).await.unwrap();
    assert!(!mode.settling, "settled by the next listing: {mode:?}");
    assert_eq!(env.mode(library).await, SourceMode::ReadWrite);
    sync_once(&env.state, library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    let item = env
        .server
        .records_db()
        .source_items(library)
        .await
        .unwrap()
        .into_iter()
        .find(|item| item.repository_path == "Guide.txt")
        .expect("listed");
    assert_eq!(item.remote_id.as_deref(), Some("Guide.txt"));
}

#[tokio::test]
async fn a_site_owner_connects_read_only_unless_an_administrator() {
    let env = Env::new().await;
    let path = format!("/api/sites/{}/libraries/share", env.site.0);

    let (status, answer) = env
        .call(
            &env.owner,
            Method::POST,
            &path,
            Some(json!({"name": "Asked", "path": ROOT, "mode": "read_write"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["error"], "read_write_admin_only");

    let (status, answer) = env
        .call(
            &env.owner,
            Method::POST,
            &path,
            Some(json!({"name": "Shared", "path": ROOT})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let library = NodeId(answer["id"].as_str().unwrap().parse().unwrap());
    sync_once(&env.state, library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(env.mode(library).await, SourceMode::ReadOnly);
    assert_eq!(
        env.status(&env.owner, library).await["mode_settling"],
        false
    );
}

#[tokio::test]
async fn a_switch_with_a_bad_field_changes_nothing() {
    let env = Env::new().await;
    let library = env.connect(json!({"name": "Shared", "path": ROOT})).await;
    env.first_listing(library).await;
    assert_eq!(env.mode(library).await, SourceMode::ReadWrite);

    let (status, answer) = env
        .patch(
            &env.owner,
            library,
            json!({"mode": "read_only", "poll_seconds": 5}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    let (status, answer) = env
        .patch(
            &env.owner,
            library,
            json!({"mode": "read_only", "branch": "main"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");

    assert_eq!(env.mode(library).await, SourceMode::ReadWrite);
}
