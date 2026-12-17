//! One GitHub commit per DriveCraft sync run (D261, design 5.5): the writes of a run (tagged with
//! `X-Sync-Run`) wait in the library's queue until the run ends, or two minutes after its last
//! write, and go as one commit. Writes with no run go as they always did. Against the fake GitHub
//! only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;
mod github_env;

use std::time::Duration;

use common::TestUser;
use github_env::{Env, ms};
use reqwest::StatusCode;
use reqwest::header::CONTENT_RANGE;
use revisions::BlobRef;
use serde_json::{Value, json};
use uuid::Uuid;

const REDIRECT: &str = "http://127.0.0.1:50321/";
const DEVICE: &str = "Test PC";

/// The key of the PC "Test PC" of `user`, signed in as DriveCraft does.
async fn key_for(env: &Env, user: &TestUser) -> String {
    key_named(env, user, DEVICE).await
}

/// The key of the PC `device` of `user`.
async fn key_named(env: &Env, user: &TestUser, device: &str) -> String {
    let verifier = format!("verifier-{}", Uuid::new_v4().simple());
    let code = env
        .server
        .records_db()
        .add_device_code(
            user.id,
            device,
            &records::pkce_challenge(&verifier),
            REDIRECT,
        )
        .await
        .unwrap();
    let answer = reqwest::Client::new()
        .post(env.server.url("/api/sync/v1/keys"))
        .json(&json!({ "code": code, "verifier": verifier }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let body: Value = answer.json().await.unwrap();
    body["key"].as_str().unwrap().to_owned()
}

/// Uploads `content` as a new file `name` in the library as the PC with `key`, tagged with `run`
/// when there is one.
async fn upload(env: &Env, key: &str, run: Option<&str>, name: &str, content: &[u8]) {
    let client = reqwest::Client::new();
    let tag = |request: reqwest::RequestBuilder| match run {
        Some(run) => request.header("X-Sync-Run", run),
        None => request,
    };
    let started = tag(client.post(env.server.url("/api/uploads")).bearer_auth(key))
        .json(&json!({
            "parent": env.library.0.to_string(),
            "name": name,
            "size": content.len(),
            "sha256": BlobRef::of(content).hex(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::CREATED);
    let id = started.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sent = tag(client
        .put(env.server.url(&format!("/api/uploads/{id}")))
        .bearer_auth(key))
    .header(
        CONTENT_RANGE,
        format!("bytes 0-{}/{}", content.len() - 1, content.len()),
    )
    .body(content.to_vec())
    .send()
    .await
    .unwrap();
    assert_eq!(sent.status(), StatusCode::OK);
    let done = tag(client
        .post(env.server.url(&format!("/api/uploads/{id}/finish")))
        .bearer_auth(key))
    .send()
    .await
    .unwrap();
    assert!(done.status().is_success(), "{}", done.status());
}

/// `POST /api/sync/v1/runs/{run}/end` as the PC with `key`.
async fn end(env: &Env, key: &str, run: &str) -> StatusCode {
    reqwest::Client::new()
        .post(env.server.url(&format!("/api/sync/v1/runs/{run}/end")))
        .bearer_auth(key)
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn run_of_three_writes_is_one_commit() {
    let env = Env::new().await;
    let key = key_for(&env, &env.admin).await;
    let run = Uuid::new_v4().to_string();
    let before = env.commits();
    for name in ["a.txt", "b.txt", "c.txt"] {
        upload(&env, &key, Some(&run), name, name.as_bytes()).await;
    }
    // Well past the quiet time, but the run is open: nothing goes.
    assert_eq!(env.send_at(ms(900)).await, 0);
    assert_eq!(env.commits(), before);
    assert_eq!(end(&env, &key, &run).await, StatusCode::NO_CONTENT);
    // Ended: they go at the next turn, with no quiet time to wait for.
    assert_eq!(env.send_at(Duration::ZERO).await, 3);
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 1, "one commit for the run");
    let head = &commits[0];
    assert!(
        head.message
            .starts_with("DriveCraft: 3 changes from Test PC\n"),
        "{}",
        head.message
    );
    assert_eq!(head.author_name, "Ada Admin");
    for name in ["a.txt", "b.txt", "c.txt"] {
        assert_eq!(
            env.fake.file_at("main", name).as_deref(),
            Some(name.as_bytes())
        );
    }
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn run_never_ended_commits_after_two_minutes() {
    let env = Env::new().await;
    let key = key_for(&env, &env.admin).await;
    let run = Uuid::new_v4().to_string();
    let before = env.commits();
    upload(&env, &key, Some(&run), "a.txt", b"a").await;
    upload(&env, &key, Some(&run), "b.txt", b"b").await;
    // Just under two minutes after the last write: still waiting.
    assert_eq!(env.send_at(Duration::from_secs(115)).await, 0);
    assert_eq!(env.commits(), before);
    // Past them: one commit, though nobody ended the run.
    assert_eq!(env.send_at(Duration::from_secs(125)).await, 2);
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 1);
    assert!(
        commits[0]
            .message
            .starts_with("DriveCraft: 2 changes from Test PC\n"),
        "{}",
        commits[0].message
    );
}

#[tokio::test]
async fn writes_without_a_run_commit_as_today() {
    let env = Env::new().await;
    let key = key_for(&env, &env.admin).await;
    let before = env.commits();
    upload(&env, &key, None, "solo.txt", b"solo").await;
    // The quiet time is all it waits for.
    assert_eq!(env.send_at(Duration::ZERO).await, 0);
    assert_eq!(env.send_at(ms(600)).await, 1);
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 1);
    assert!(
        commits[0].message.starts_with("Upload solo.txt\n\n"),
        "{}",
        commits[0].message
    );
}

#[tokio::test]
async fn a_run_belongs_to_the_person_who_began_it() {
    let env = Env::new().await;
    let bob = env.server.admin("Bob Builder").await;
    let ada_key = key_for(&env, &env.admin).await;
    let bob_key = key_for(&env, &bob).await;
    let run = Uuid::new_v4().to_string();
    let before = env.commits();
    upload(&env, &ada_key, Some(&run), "ada.txt", b"ada").await;
    // Bob ends "the run" by its id: answered, with no effect on Ada's.
    assert_eq!(end(&env, &bob_key, &run).await, StatusCode::NO_CONTENT);
    assert_eq!(env.send_at(ms(900)).await, 0, "Ada's run is still open");
    // Bob's writes under the same id are not Ada's run: his own run of that id is held on its
    // own, and ending Ada's does not release his.
    upload(&env, &bob_key, Some(&run), "bob.txt", b"bob").await;
    assert_eq!(end(&env, &ada_key, &run).await, StatusCode::NO_CONTENT);
    assert_eq!(env.send_at(Duration::ZERO).await, 1, "only Ada's goes");
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 1);
    assert_eq!(commits[0].author_name, "Ada Admin");
    assert_eq!(env.queued().await, 1, "Bob's waits for his own run");
}

#[tokio::test]
async fn browser_edit_during_a_run_commits_on_its_own() {
    let env = Env::new().await;
    let key = key_for(&env, &env.admin).await;
    let run = Uuid::new_v4().to_string();
    let before = env.commits();
    upload(&env, &key, Some(&run), "run.txt", b"run").await;
    // The same person edits in the browser while the run is open.
    env.upload(env.library, "browser.txt", b"browser").await;
    assert_eq!(env.send_at(ms(900)).await, 1, "only the browser edit goes");
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 1);
    assert!(
        commits[0].message.starts_with("Upload browser.txt\n\n"),
        "{}",
        commits[0].message
    );
    assert!(env.fake.file_at("main", "run.txt").is_none());
    assert_eq!(end(&env, &key, &run).await, StatusCode::NO_CONTENT);
    assert_eq!(env.send_at(Duration::ZERO).await, 1);
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 2);
    assert!(
        commits[0]
            .message
            .starts_with("DriveCraft: 1 change from Test PC\n"),
        "{}",
        commits[0].message
    );
}

#[tokio::test]
async fn two_runs_of_one_person_name_their_own_device() {
    let env = Env::new().await;
    let desk = key_named(&env, &env.admin, "Desk PC").await;
    let lap = key_named(&env, &env.admin, "Laptop").await;
    let (run_a, run_b) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
    let before = env.commits();
    upload(&env, &desk, Some(&run_a), "a1.txt", b"a1").await;
    upload(&env, &lap, Some(&run_b), "b1.txt", b"b1").await;
    upload(&env, &desk, Some(&run_a), "a2.txt", b"a2").await;
    upload(&env, &lap, Some(&run_b), "b2.txt", b"b2").await;
    assert_eq!(end(&env, &desk, &run_a).await, StatusCode::NO_CONTENT);
    // B is still open: only A goes, as one commit.
    assert_eq!(env.send_at(Duration::ZERO).await, 2);
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 1);
    assert!(
        commits[0]
            .message
            .starts_with("DriveCraft: 2 changes from Desk PC\n"),
        "{}",
        commits[0].message
    );
    assert_eq!(end(&env, &lap, &run_b).await, StatusCode::NO_CONTENT);
    assert_eq!(env.send_at(Duration::ZERO).await, 2);
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 2);
    assert!(
        commits[0]
            .message
            .starts_with("DriveCraft: 2 changes from Laptop\n"),
        "{}",
        commits[0].message
    );
}

#[tokio::test]
async fn interleaved_runs_keep_queue_order_one_commit_per_stretch() {
    let env = Env::new().await;
    let desk = key_named(&env, &env.admin, "Desk PC").await;
    let lap = key_named(&env, &env.admin, "Laptop").await;
    let (run_a, run_b) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
    let before = env.commits();
    upload(&env, &desk, Some(&run_a), "a1.txt", b"a1").await;
    upload(&env, &lap, Some(&run_b), "b1.txt", b"b1").await;
    upload(&env, &desk, Some(&run_a), "a2.txt", b"a2").await;
    upload(&env, &lap, Some(&run_b), "b2.txt", b"b2").await;
    assert_eq!(end(&env, &desk, &run_a).await, StatusCode::NO_CONTENT);
    assert_eq!(end(&env, &lap, &run_b).await, StatusCode::NO_CONTENT);
    assert_eq!(env.send_at(Duration::ZERO).await, 4);
    let commits = env.fake.commits_on("main");
    // Queue order is kept (a later change may depend on an earlier one of the other run), so each
    // stretch of one run is a commit; the newest is first.
    assert_eq!(commits.len(), before + 4);
    for (commit, device) in commits
        .iter()
        .zip(["Laptop", "Desk PC", "Laptop", "Desk PC"])
    {
        assert!(
            commit
                .message
                .starts_with(&format!("DriveCraft: 1 change from {device}\n")),
            "{}",
            commit.message
        );
    }
}

#[tokio::test]
async fn a_bad_run_id_is_refused() {
    let env = Env::new().await;
    let key = key_for(&env, &env.admin).await;
    let answer = reqwest::Client::new()
        .post(env.server.url("/api/uploads"))
        .bearer_auth(&key)
        .header("X-Sync-Run", "not-a-uuid")
        .json(&json!({
            "parent": env.library.0.to_string(),
            "name": "x.txt",
            "size": 1,
            "sha256": BlobRef::of(b"x").hex(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::UNPROCESSABLE_ENTITY);
}
