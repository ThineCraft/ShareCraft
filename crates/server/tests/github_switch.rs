//! Switching a GitHub library to read and write after its checks (D171, D172, D181). Against the
//! fake GitHub only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::time::Duration;

use collab_core::ids::NodeId;
use common::fake_github::{FakeGithub, FakeRule};
use common::{
    TIMEOUT, TestServer, TestUser, spawn_server_config_without_workers, start_fake_github,
};
use records::{Principal, SourceMode};
use reqwest::StatusCode;
use serde_json::{Value, json};
use server::AppState;
use server::source_sync::sync_once;
use time::OffsetDateTime;

const TOKEN: &str = "github_pat_planted_write_token_1";

struct Env {
    server: TestServer,
    fake: FakeGithub,
    admin: TestUser,
    state: AppState,
    library: NodeId,
}

impl Env {
    /// A library connected to `octo-org/docs` on `main` with `token` (none: a public repository
    /// read without one), synced once.
    async fn new(token: Option<&str>) -> Env {
        let fake = start_fake_github("octo-org", "docs").await;
        fake.commit(
            "main",
            &[
                ("readme.md", b"hello".to_vec()),
                ("notes/a.md", b"a".to_vec()),
            ],
        );
        if let Some(token) = token {
            fake.require_token(token);
        }
        let origin = fake.origin();
        let server = spawn_server_config_without_workers(|c| c.github_api = origin).await;
        let admin = server.admin("Ada Admin").await;
        let state = server.app_state().await;
        let some = common::Site::library(&server).await;
        let site = server.records_db().node(some).await.unwrap().unwrap().site;
        let mut body = json!({ "name": "Docs", "repository": "octo-org/docs" });
        if let Some(token) = token {
            body["token"] = token.into();
        }
        let response = server
            .http(Some(&admin))
            .post(server.url(&format!("/api/sites/{}/libraries/github", site.0)))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let answer: Value = response.json().await.unwrap();
        let library = NodeId(answer["id"].as_str().unwrap().parse().unwrap());
        sync_once(&state, library, OffsetDateTime::now_utc())
            .await
            .unwrap();
        Env {
            server,
            fake,
            admin,
            state,
            library,
        }
    }

    async fn switch(&self, user: &TestUser, mode: &str) -> (StatusCode, Value) {
        let response = self
            .server
            .http(Some(user))
            .patch(
                self.server
                    .url(&format!("/api/libraries/{}/source", self.library.0)),
            )
            .json(&json!({ "mode": mode }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(!text.contains(TOKEN), "the token leaked: {text}");
        assert!(!text.contains("ghp_"), "a token leaked: {text}");
        (status, serde_json::from_str(&text).unwrap())
    }

    async fn mode(&self) -> SourceMode {
        self.server
            .records_db()
            .source_of(self.library)
            .await
            .unwrap()
            .unwrap()
            .0
            .mode
    }

    /// The details of `kind` events about the library, once `count` are recorded.
    async fn events(&self, kind: &str, count: usize) -> Vec<Value> {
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
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Asserts the switch is refused with `status` and `code`, and the sentence holds `words`;
    /// the library stays read-only and the branch unchanged.
    async fn refused(&self, status: StatusCode, code: &str, words: &str) {
        let head: Vec<String> = self
            .fake
            .commits_on("main")
            .into_iter()
            .map(|c| c.sha)
            .collect();
        let (got, body) = self.switch(&self.admin, "read_write").await;
        assert_eq!(got, status, "{body}");
        assert_eq!(body["error"], code, "{body}");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains(words), "{message}");
        assert_eq!(self.mode().await, SourceMode::ReadOnly);
        let after: Vec<String> = self
            .fake
            .commits_on("main")
            .into_iter()
            .map(|c| c.sha)
            .collect();
        assert_eq!(after, head, "the branch changed");
    }
}

#[tokio::test]
async fn an_owner_cannot_switch_to_read_write() {
    let env = Env::new(Some(TOKEN)).await;
    let olive = env.server.user("Olive Owner").await;
    env.server
        .records_db()
        .set_node_access(
            env.admin.id,
            env.library,
            Principal::User(olive.id),
            Some("owner"),
        )
        .await
        .unwrap();
    let blobs = env.fake.count("create_blob");
    let (status, body) = env.switch(&olive, "read_write").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "read_write_admin_only");
    assert_eq!(env.fake.count("create_blob"), blobs);
    assert_eq!(env.mode().await, SourceMode::ReadOnly);
}

#[tokio::test]
async fn no_token_is_refused() {
    let env = Env::new(None).await;
    env.refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        "github_write_check_failed",
        "This library has no token. Add a token that may write to the repository, then try again.",
    )
    .await;
    let events = env.events("github.write_check", 1).await;
    assert_eq!(events[0]["passed"], false);
    assert_eq!(events[0]["check"], "token");
}

#[tokio::test]
async fn an_archived_repository_is_refused() {
    let env = Env::new(Some(TOKEN)).await;
    env.fake.archive();
    env.refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        "github_write_check_failed",
        "The repository is archived on GitHub, so ShareCraft can only read it.",
    )
    .await;
    let env = Env::new(Some(TOKEN)).await;
    env.fake.delete_branch("main");
    env.refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        "github_write_check_failed",
        "The branch is gone from GitHub.",
    )
    .await;
}

#[tokio::test]
async fn a_read_only_token_is_refused() {
    let env = Env::new(Some(TOKEN)).await;
    env.fake.refuse_write_next(403);
    env.refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        "github_write_check_failed",
        "The token may read this repository but not write to it. Give it Contents: read and write.",
    )
    .await;
}

#[tokio::test]
async fn each_rule_is_refused_with_its_name() {
    for ruleset in [false, true] {
        for (rule, words) in [
            (FakeRule::PullRequests, "requires pull requests"),
            (FakeRule::StatusChecks, "requires status checks"),
            (FakeRule::Signed, "requires signed commits"),
            (FakeRule::PushLimited, "limits who may push"),
        ] {
            let env = Env::new(Some(TOKEN)).await;
            if ruleset {
                env.fake.ruleset("main", rule);
            } else {
                env.fake.protect("main", rule);
            }
            env.refused(
                StatusCode::CONFLICT,
                "github_branch_protected",
                &format!("The branch {words}, so ShareCraft can only read it."),
            )
            .await;
        }
    }
}

#[tokio::test]
async fn linear_history_and_no_force_push_are_no_obstacle() {
    let env = Env::new(Some(TOKEN)).await;
    env.fake.protect("main", FakeRule::LinearHistory);
    env.fake.protect("main", FakeRule::NoForcePush);
    env.fake.ruleset("main", FakeRule::LinearHistory);
    env.fake.ruleset("main", FakeRule::NoForcePush);
    let (status, body) = env.switch(&env.admin, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(env.mode().await, SourceMode::ReadWrite);
}

#[tokio::test]
async fn a_passing_check_switches_and_records() {
    let env = Env::new(Some(TOKEN)).await;
    let head = env.fake.last_commit("main");
    let (status, body) = env.switch(&env.admin, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "read_write", "{body}");
    assert_eq!(body["write_check"]["classic_token"], false);
    assert_eq!(env.mode().await, SourceMode::ReadWrite);
    let checks = env.events("github.write_check", 1).await;
    assert_eq!(checks[0]["passed"], true);
    let modes = env.events("source.mode_changed", 1).await;
    assert_eq!(modes[0]["mode"], "read_write");
    let items = env
        .server
        .records_db()
        .source_items(env.library)
        .await
        .unwrap();
    assert!(!items.is_empty());
    for item in items {
        assert_eq!(
            item.remote_id.as_deref(),
            Some(item.repository_path.as_str())
        );
    }
    // No commit on the branch: the check's blob is on no branch.
    assert_eq!(env.fake.last_commit("main"), head);
    assert_eq!(env.fake.count("create_blob"), 1);
    assert_eq!(env.fake.count("move"), 0);
    let _ = &env.state;
}

#[tokio::test]
async fn the_check_changes_nothing_on_the_branch() {
    let env = Env::new(Some(TOKEN)).await;
    let head = env.fake.last_commit("main");
    env.fake.protect("main", FakeRule::PullRequests);
    let (status, _) = env.switch(&env.admin, "read_write").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(env.fake.last_commit("main"), head);
    let env = Env::new(Some(TOKEN)).await;
    let head = env.fake.last_commit("main");
    let (status, _) = env.switch(&env.admin, "read_write").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(env.fake.last_commit("main"), head);
    assert_eq!(env.fake.commits_on("main").len(), 1);
}

#[tokio::test]
async fn a_classic_token_is_named_classic() {
    let env = Env::new(Some("ghp_planted_classic_token_2")).await;
    let response = env
        .server
        .http(Some(&env.admin))
        .patch(
            env.server
                .url(&format!("/api/libraries/{}/source", env.library.0)),
        )
        .json(&json!({ "mode": "read_write" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(!text.contains("ghp_planted"), "{text}");
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["write_check"]["classic_token"], true);
    let checks = env.events("github.write_check", 1).await;
    assert_eq!(checks[0]["token"], "classic");
}

#[tokio::test]
async fn the_token_kind_is_for_those_who_manage_the_library() {
    let env = Env::new(Some(TOKEN)).await;
    let vic = env.server.user("Vic Viewer").await;
    env.server
        .records_db()
        .set_node_access(
            env.admin.id,
            env.library,
            Principal::User(vic.id),
            Some("viewer"),
        )
        .await
        .unwrap();
    let status_as = |user: &TestUser| {
        let request = env
            .server
            .http(Some(user))
            .get(
                env.server
                    .url(&format!("/api/libraries/{}/source", env.library.0)),
            );
        async move {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.json::<Value>().await.unwrap()
        }
    };
    assert_eq!(status_as(&env.admin).await["token_kind"], "fine_grained");
    assert_eq!(status_as(&vic).await["token_kind"], Value::Null);
}

#[tokio::test]
async fn lfs_paths_are_marked_not_refused() {
    let env = Env::new(Some(TOKEN)).await;
    env.server
        .records_db()
        .set_lfs_paths(env.library, &["notes/a.md".to_owned()])
        .await
        .unwrap();
    let (status, body) = env.switch(&env.admin, "read_write").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["write_check"]["lfs_paths"], 1);
}

#[tokio::test]
async fn no_token_text_in_any_answer() {
    // Every refusal and the pass, checked by `switch` for the token's text.
    let env = Env::new(Some(TOKEN)).await;
    for status in [401, 403, 422, 500] {
        env.fake.refuse_write_next(status);
        let (got, _) = env.switch(&env.admin, "read_write").await;
        assert_ne!(got, StatusCode::OK);
    }
    env.fake.fail_next(502);
    let (got, _) = env.switch(&env.admin, "read_write").await;
    assert_ne!(got, StatusCode::OK);
    let (got, _) = env.switch(&env.admin, "read_write").await;
    assert_eq!(got, StatusCode::OK);
    let details: Vec<Value> =
        sqlx::query_scalar("select detail from events where node_id = $1 order by id")
            .bind(env.library.0)
            .fetch_all(env.server.records_db().test_pool())
            .await
            .unwrap();
    for detail in details {
        let text = detail.to_string();
        assert!(!text.contains(TOKEN), "{text}");
        assert!(!text.contains(&env.fake.origin()), "{text}");
    }
}
