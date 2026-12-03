//! The test library of the GitHub write-back tests: a read-and-write library on the fake GitHub
//! with the short test windows. Owned by the GitHub track.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::time::Duration;

use collab_core::ids::NodeId;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::AppState;
use server::source_sync::sync_once;
use server::write_queue::send_due;
use time::OffsetDateTime;

use crate::common::fake_github::FakeGithub;
use crate::common::{
    self, TIMEOUT, TestServer, TestUser, spawn_server_config_without_workers, start_fake_github,
};
pub const TOKEN: &str = "github_pat_planted_write_token_2";

pub struct Env {
    pub server: TestServer,
    pub fake: FakeGithub,
    pub admin: TestUser,
    pub state: AppState,
    pub library: NodeId,
}

pub fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

impl Env {
    /// A read-and-write library on `octo-org/docs` (`readme.md`, `notes/a.md`), with the short
    /// test windows: quiet 300 ms, oldest 1 s, pace gap 10 ms.
    pub async fn new() -> Env {
        Env::with(|_| {}).await
    }

    pub async fn with(change: impl FnOnce(&mut server::config::Config)) -> Env {
        let fake = start_fake_github("octo-org", "docs").await;
        fake.commit(
            "main",
            &[
                ("readme.md", b"hello".to_vec()),
                ("notes/a.md", b"a".to_vec()),
            ],
        );
        fake.require_token(TOKEN);
        let origin = fake.origin();
        let server = spawn_server_config_without_workers(move |c| {
            c.github_api = origin;
            c.github_commit_quiet = ms(300);
            c.github_commit_oldest = ms(1000);
            c.github_pace_gap = ms(10);
            c.github_room_commit_every = ms(1000);
            c.github_move_retries = 5;
            c.github_move_wait = ms(300);
            change(c);
        })
        .await;
        let admin = server.admin("Ada Admin").await;
        let state = server.app_state().await;
        let some = common::Site::library(&server).await;
        let site = server.records_db().node(some).await.unwrap().unwrap().site;
        let response = server
            .http(Some(&admin))
            .post(server.url(&format!("/api/sites/{}/libraries/github", site.0)))
            .json(&json!({ "name": "Docs", "repository": "octo-org/docs", "token": TOKEN }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let answer: Value = response.json().await.unwrap();
        let library = NodeId(answer["id"].as_str().unwrap().parse().unwrap());
        sync_once(&state, library, OffsetDateTime::now_utc())
            .await
            .unwrap();
        let env = Env {
            server,
            fake,
            admin,
            state,
            library,
        };
        let (status, body) = env
            .call(
                &env.admin,
                Method::PATCH,
                &format!("/api/libraries/{}/source", library.0),
                Some(json!({ "mode": "read_write" })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        env
    }

    pub async fn call(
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

    pub async fn child(&self, parent: NodeId, name: &str) -> NodeId {
        self.server
            .records_db()
            .live_children(parent)
            .await
            .unwrap()
            .into_iter()
            .find(|node| node.name == name)
            .unwrap_or_else(|| panic!("no node called {name}"))
            .id
    }

    /// Uploads `name` into `parent` as `user` (replacing one of that name); its node.
    pub async fn upload_as(
        &self,
        user: &TestUser,
        parent: NodeId,
        name: &str,
        bytes: &[u8],
    ) -> NodeId {
        let parent_text = parent.0.to_string();
        let response = self
            .server
            .http(Some(user))
            .post(self.server.url("/api/docs/upload"))
            .query(&[
                ("parent", parent_text.as_str()),
                ("name", name),
                ("on_conflict", "replace"),
            ])
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "{status} {text}");
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        match body["id"].as_str() {
            Some(id) => NodeId(id.parse().unwrap()),
            None => self.child(parent, name).await,
        }
    }

    pub async fn upload(&self, parent: NodeId, name: &str, bytes: &[u8]) -> NodeId {
        self.upload_as(&self.admin, parent, name, bytes).await
    }

    pub async fn new_folder(&self, parent: NodeId, name: &str) -> NodeId {
        let (status, body) = self
            .call(
                &self.admin,
                Method::POST,
                &format!("/api/nodes/{}/children", parent.0),
                Some(json!({ "kind": "folder", "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        NodeId(body["id"].as_str().unwrap().parse().unwrap())
    }

    /// One turn of the write worker at `at` from now.
    pub async fn send_at(&self, after: Duration) -> usize {
        let at = OffsetDateTime::now_utc() + time::Duration::try_from(after).unwrap();
        send_due(&self.state, at).await
    }

    /// Turns of the write worker well past every window, until nothing more goes.
    pub async fn drain(&self) -> usize {
        let mut acted = 0;
        for _ in 0..10 {
            let now = self.send_at(Duration::from_secs(600)).await;
            if now == 0 {
                break;
            }
            acted += now;
        }
        acted
    }

    pub async fn queued(&self) -> usize {
        self.server
            .records_db()
            .write_queue(self.library)
            .await
            .unwrap()
            .len()
    }

    pub fn commits(&self) -> usize {
        self.fake.commits_on("main").len()
    }

    pub async fn events(&self, kind: &str, count: usize) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        loop {
            let found: Vec<Value> = sqlx::query_scalar(
                "select detail from events where kind = $1 and node_id = $2 order by id",
            )
            .bind(kind)
            .bind(self.library.0)
            .fetch_all(self.server.records_db().test_pool())
            .await
            .unwrap();
            if found.len() >= count {
                return found;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{kind}: {} of {count} events",
                found.len()
            );
            tokio::time::sleep(ms(20)).await;
        }
    }

    pub async fn event_count(&self, kind: &str) -> i64 {
        sqlx::query_scalar("select count(*) from events where kind = $1 and node_id = $2")
            .bind(kind)
            .bind(self.library.0)
            .fetch_one(self.server.records_db().test_pool())
            .await
            .unwrap()
    }
}
