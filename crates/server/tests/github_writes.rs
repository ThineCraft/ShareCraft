//! Write-back to GitHub (D170 to D190; plans/2026-12-02-github-writes-design.html): queued
//! changes become one commit per person after a pause. Owned by the GitHub track. Against the
//! fake GitHub only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;
mod github_env;

use std::time::Duration;

use github_env::{Env, ms};
use records::{NewGithubCommit, SourceMode};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use server::source_sync::sync_once;
use time::OffsetDateTime;

#[tokio::test]
async fn a_read_write_github_library_commits() {
    let env = Env::new().await;
    assert_eq!(
        env.server
            .records_db()
            .source_of(env.library)
            .await
            .unwrap()
            .unwrap()
            .0
            .mode,
        SourceMode::ReadWrite
    );
    let before = env.commits();
    env.upload(env.library, "budget.txt", b"\0binary budget")
        .await;
    assert_eq!(env.send_at(ms(600)).await, 1);
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 1);
    let head = &commits[0];
    assert_eq!(head.author_name, "Ada Admin");
    assert!(
        head.author_email.ends_with("@users.sharecraft.invalid"),
        "{}",
        head.author_email
    );
    assert!(
        head.message.starts_with("Upload budget.txt\n\n"),
        "{}",
        head.message
    );
    assert!(
        head.message
            .ends_with("Edited-in: ShareCraft\nShareCraft-Person: Ada Admin"),
        "{}",
        head.message
    );
    assert_eq!(
        env.fake.file_at("main", "budget.txt").as_deref(),
        Some(&b"\0binary budget"[..])
    );
    assert_eq!(env.queued().await, 0);
    let committed = env.events("github.committed", 1).await;
    assert_eq!(committed[0]["commit"], head.sha.as_str());
    // An edit of a file the branch has.
    env.upload(env.library, "readme.md", b"hello again").await;
    env.drain().await;
    assert_eq!(
        env.fake.file_at("main", "readme.md").as_deref(),
        Some(&b"hello again"[..])
    );
    assert!(
        env.fake.commits_on("main")[0]
            .message
            .starts_with("Update readme.md")
    );
}

#[tokio::test]
async fn changes_wait_for_the_quiet_time() {
    let env = Env::new().await;
    let before = env.commits();
    env.upload(env.library, "a.txt", b"a").await;
    assert_eq!(env.send_at(Duration::ZERO).await, 0);
    assert_eq!(env.commits(), before);
    assert_eq!(env.send_at(ms(400)).await, 1);
    assert_eq!(env.commits(), before + 1);
}

#[tokio::test]
async fn the_oldest_waits_at_most_two_minutes() {
    let env = Env::new().await;
    let before = env.commits();
    let started = std::time::Instant::now();
    let mut n = 0;
    // A change every 200 ms keeps the 300 ms quiet time from ending.
    while started.elapsed() < ms(1300) {
        env.upload(env.library, &format!("f{n}.txt"), b"x").await;
        n += 1;
        let sent = env.send_at(Duration::ZERO).await;
        if started.elapsed() < ms(900) {
            assert_eq!(sent, 0, "sent before the oldest waited 1 s");
        }
        if sent > 0 {
            break;
        }
        tokio::time::sleep(ms(200)).await;
    }
    assert_eq!(env.commits(), before + 1, "sent at github_commit_oldest");
}

#[tokio::test]
async fn a_hundred_entries_send_at_once() {
    let env = Env::with(|c| c.github_commit_max_entries = 5).await;
    let before = env.commits();
    for i in 0..4 {
        env.upload(env.library, &format!("f{i}.txt"), b"x").await;
    }
    assert_eq!(env.send_at(Duration::ZERO).await, 0);
    env.upload(env.library, "f4.txt", b"x").await;
    assert_eq!(env.send_at(Duration::ZERO).await, 5);
    assert_eq!(env.commits(), before + 1);
}

#[tokio::test]
async fn update_now_sends_at_once() {
    let env = Env::new().await;
    let before = env.commits();
    env.upload(env.library, "a.txt", b"a").await;
    let (status, _) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/libraries/{}/source/sync", env.library.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(env.send_at(Duration::ZERO).await, 1);
    assert_eq!(env.commits(), before + 1);
}

#[tokio::test]
async fn two_people_make_two_chained_commits_and_one_move() {
    let env = Env::new().await;
    let bob = env.server.admin("Bob Builder").await;
    let before = env.commits();
    env.upload(env.library, "ada.txt", b"ada").await;
    env.upload_as(&bob, env.library, "bob.txt", b"bob").await;
    assert_eq!(env.send_at(ms(600)).await, 2);
    let commits = env.fake.commits_on("main");
    assert_eq!(commits.len(), before + 2);
    assert_eq!(commits[0].author_name, "Bob Builder");
    assert_eq!(commits[1].author_name, "Ada Admin");
    assert_eq!(commits[0].parent.as_deref(), Some(commits[1].sha.as_str()));
    assert_eq!(env.fake.moves().len(), 1, "one move of the branch");
    assert!(env.fake.moves().iter().all(|(_, force)| !force));
}

#[tokio::test]
async fn an_upload_waits_for_the_scan() {
    let env = Env::new().await;
    let before = env.commits();
    env.upload(env.library, "held.txt", b"\0held").await;
    let sha = sha256_hex(b"\0held");
    sqlx::query("update blobs set scan = 'pending', scan_hold = true where sha256 = $1")
        .bind(&sha)
        .execute(env.server.records_db().test_pool())
        .await
        .unwrap();
    env.upload(env.library, "free.txt", b"\0free").await;
    assert_eq!(env.send_at(ms(600)).await, 1);
    assert_eq!(env.commits(), before + 1);
    assert!(env.fake.file_at("main", "held.txt").is_none());
    assert!(env.fake.file_at("main", "free.txt").is_some());
    let blobs = env
        .fake
        .content_requests()
        .iter()
        .filter(|(kind, _)| kind == "blob")
        .count();
    assert_eq!(
        blobs, 2,
        "the write check's blob and free.txt's, not held.txt's"
    );
    sqlx::query("update blobs set scan = 'clean', scan_hold = false where sha256 = $1")
        .bind(&sha)
        .execute(env.server.records_db().test_pool())
        .await
        .unwrap();
    env.drain().await;
    assert!(env.fake.file_at("main", "held.txt").is_some());
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn a_new_empty_folder_waits_for_its_first_file() {
    let env = Env::new().await;
    let before = env.commits();
    let folder = env.new_folder(env.library, "Plans").await;
    env.drain().await;
    assert_eq!(env.commits(), before, "an empty folder makes no commit");
    assert_eq!(env.queued().await, 1, "its entry waits");
    env.upload(folder, "q1.txt", b"q1").await;
    env.drain().await;
    assert_eq!(env.commits(), before + 1);
    assert!(env.fake.file_at("main", "Plans/q1.txt").is_some());
    assert_eq!(env.queued().await, 0, "both done");
}

#[tokio::test]
async fn a_commit_landed_before_a_restart_is_not_made_twice() {
    let env = Env::new().await;
    env.upload(env.library, "late.txt", b"late").await;
    // As if the commit was made and the branch moved, and the server stopped before it
    // finished the entries: the branch has it, recorded as ShareCraft's.
    let parent = env.fake.last_commit("main");
    let landed = env.fake.push("main", &[("late.txt", b"late".to_vec())]);
    env.server
        .records_db()
        .record_github_commit(&NewGithubCommit {
            library: env.library,
            commit: landed.sha.clone(),
            parent,
            by: Some(env.admin.id),
            entries: 1,
            rebuilt: false,
            made_at: OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    let before = env.commits();
    env.drain().await;
    assert_eq!(env.commits(), before, "no commit made twice");
    assert_eq!(env.queued().await, 0, "the entry is finished");
}

#[tokio::test]
async fn renames_landed_before_a_restart_are_finished_where_they_landed() {
    let env = Env::new().await;
    let readme = env.child(env.library, "readme.md").await;
    let notes = env.child(env.library, "notes").await;
    for (node, name) in [(readme, "intro.md"), (notes, "papers")] {
        let (status, body) = env
            .call(
                &env.admin,
                Method::PATCH,
                &format!("/api/nodes/{}", node.0),
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // The commit lands and the branch moves; the server stops before it finishes the entries.
    server::github::stop_after_next_move_for_tests(env.library);
    env.send_at(ms(600)).await;
    assert!(env.fake.file_at("main", "intro.md").is_some());
    assert!(env.fake.file_at("main", "papers/a.md").is_some());
    assert_eq!(env.queued().await, 2, "not finished");
    // Later saves, then the next turns.
    env.upload(env.library, "intro.md", b"later").await;
    env.upload(notes, "a.md", b"later a").await;
    env.drain().await;
    assert_eq!(env.queued().await, 0);
    assert_eq!(env.event_count("github.rename_dropped").await, 0);
    assert_eq!(
        env.fake.file_at("main", "intro.md").as_deref(),
        Some(&b"later"[..])
    );
    assert_eq!(
        env.fake.file_at("main", "papers/a.md").as_deref(),
        Some(&b"later a"[..])
    );
    assert!(
        env.fake.file_at("main", "readme.md").is_none(),
        "not made again"
    );
    assert!(
        env.fake.file_at("main", "notes/a.md").is_none(),
        "not made again"
    );
}

#[tokio::test]
async fn the_sync_after_our_commit_changes_nothing() {
    let env = Env::new().await;
    env.upload(env.library, "mine.txt", b"mine").await;
    env.drain().await;
    let node = env.child(env.library, "mine.txt").await;
    let doc: Value = env
        .call(
            &env.admin,
            Method::GET,
            &format!("/api/docs/{}", node.0),
            None,
        )
        .await
        .1;
    let synced = env.event_count("source.synced").await;
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    let again: Value = env
        .call(
            &env.admin,
            Method::GET,
            &format!("/api/docs/{}", node.0),
            None,
        )
        .await
        .1;
    assert_eq!(doc["revision"], again["revision"], "no new revision");
    assert_eq!(env.event_count("source.synced").await, synced, "no event");
}

#[tokio::test]
async fn a_file_over_50_mib_is_refused() {
    let env = Env::with(|c| c.max_file_bytes = 512 * 1024 * 1024).await;
    let (status, body) = env
        .call(
            &env.admin,
            Method::POST,
            "/api/uploads",
            Some(json!({
                "parent": env.library.0.to_string(),
                "name": "big.bin",
                "size": 50u64 * 1024 * 1024 + 1,
                "sha256": "ab".repeat(32),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["error"], "source_file_too_large", "{body}");
    assert_eq!(body["limit"], 52_428_800, "{body}");
}

#[tokio::test]
async fn a_200_file_drop_is_paced() {
    let env = Env::with(|c| c.github_commit_max_entries = 1000).await;
    let before = env.commits();
    let drop = env.new_folder(env.library, "drop").await;
    for i in 0..200 {
        env.upload(drop, &format!("{i}.bin"), format!("\0{i}").as_bytes())
            .await;
    }
    env.drain().await;
    assert_eq!(env.commits(), before + 1, "one commit");
    let requests = env.fake.content_requests();
    let trees = requests.iter().filter(|(k, _)| k == "tree").count();
    let commits = requests.iter().filter(|(k, _)| k == "commit").count();
    let moves = requests.iter().filter(|(k, _)| k == "ref").count();
    assert_eq!((trees, commits, moves), (1, 1, 1));
    // Every content request at least the gap after the one before (the write check's blob
    // came long before).
    let sent: Vec<std::time::Instant> = requests.iter().skip(1).map(|(_, at)| *at).collect();
    let first = sent.first().unwrap();
    let last = sent.last().unwrap();
    let n = u32::try_from(sent.len() - 1).unwrap();
    assert!(
        last.duration_since(*first) >= ms(9) * n,
        "paced on the whole"
    );
    // And never in a burst: any ten gaps in a row take at least half their paced time (one
    // arrival may follow another closely when the one before it was late).
    for run in sent.windows(11) {
        let span = run[10].duration_since(run[0]);
        assert!(span >= ms(50), "ten requests in {span:?}");
    }
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_batch_of_more_blobs_than_an_hour_takes_goes_over_several_hours() {
    // Six content requests an hour: the write check took one.
    let env = Env::with(|c| c.github_pace_hourly = 6).await;
    let before = env.commits();
    for i in 0..8 {
        env.upload(
            env.library,
            &format!("{i}.bin"),
            format!("\0{i}").as_bytes(),
        )
        .await;
    }
    env.send_at(ms(600)).await;
    assert_eq!(away_reason(&env).await.as_deref(), Some("throttled"));
    assert_eq!(env.commits(), before, "not yet");
    // The next hour carries on from where the last stopped.
    server::github::renew_pacers_for_tests();
    env.send_at(Duration::from_secs(2 * 3600)).await;
    assert_eq!(env.commits(), before + 1, "one commit");
    assert_eq!(env.queued().await, 0);
    for i in 0..8 {
        assert!(env.fake.file_at("main", &format!("{i}.bin")).is_some());
    }
    let blobs = env
        .fake
        .content_requests()
        .iter()
        .filter(|(kind, _)| kind == "blob")
        .count();
    assert_eq!(blobs, 1 + 8, "the write check's, and each file's once");
}

// ---- Away, limits and rules after the switch (Task 7) ----

async fn away_reason(env: &Env) -> Option<String> {
    env.server
        .records_db()
        .away(env.library)
        .await
        .unwrap()
        .map(|a| a.reason.as_str().to_owned())
}

async fn status(env: &Env) -> Value {
    let (code, body) = env
        .call(
            &env.admin,
            reqwest::Method::GET,
            &format!("/api/libraries/{}/source", env.library.0),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn github_down_takes_it_away_and_editing_carries_on() {
    let env = Env::new().await;
    env.upload(env.library, "a.bin", b"\0a").await;
    env.fake.fail_next(502);
    env.send_at(ms(600)).await;
    assert_eq!(away_reason(&env).await.as_deref(), Some("unreachable"));
    // Editing carries on: the routes answer, the entries stay.
    env.upload(env.library, "b.bin", b"\0b").await;
    assert_eq!(env.queued().await, 2);
    env.events("github.away", 1).await;
    // The re-probe five minutes on sends them and brings it back.
    env.send_at(std::time::Duration::from_secs(400)).await;
    assert_eq!(away_reason(&env).await, None);
    assert_eq!(env.queued().await, 0);
    env.events("github.back", 1).await;
}

#[tokio::test]
async fn a_secondary_limit_waits_for_its_retry_time() {
    let env = Env::new().await;
    env.upload(env.library, "a.bin", b"\0a").await;
    env.fake.secondary_limit_next(600);
    env.send_at(ms(600)).await;
    assert_eq!(away_reason(&env).await.as_deref(), Some("throttled"));
    let before = env.fake.content_requests().len();
    let (code, _) = env
        .call(
            &env.admin,
            reqwest::Method::POST,
            &format!("/api/libraries/{}/source/sync", env.library.0),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED);
    env.send_at(std::time::Duration::from_secs(400)).await;
    assert_eq!(
        env.fake.content_requests().len(),
        before,
        "no request before GitHub's retry time, even with Update now"
    );
    env.send_at(std::time::Duration::from_secs(700)).await;
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_revoked_token_is_away_sign_in_until_a_commit_goes_through() {
    let env = Env::new().await;
    env.upload(env.library, "a.bin", b"\0a").await;
    env.fake.refuse_write_next(401);
    env.send_at(ms(600)).await;
    assert_eq!(away_reason(&env).await.as_deref(), Some("sign_in"));
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(
        away_reason(&env).await.as_deref(),
        Some("sign_in"),
        "a read does not bring it back"
    );
    env.send_at(std::time::Duration::from_secs(400)).await;
    assert_eq!(away_reason(&env).await, None);
}

#[tokio::test]
async fn a_lost_write_permission_is_away_forbidden() {
    let env = Env::new().await;
    env.upload(env.library, "a.bin", b"\0a").await;
    env.fake.refuse_write_next(403);
    env.send_at(ms(600)).await;
    assert_eq!(away_reason(&env).await.as_deref(), Some("forbidden"));
    assert_eq!(env.queued().await, 1);
}

#[tokio::test]
async fn a_rule_added_after_the_switch_takes_it_away_protected() {
    let env = Env::new().await;
    env.upload(env.library, "a.txt", b"a").await;
    env.fake
        .ruleset("main", common::fake_github::FakeRule::PullRequests);
    env.send_at(ms(600)).await;
    assert_eq!(away_reason(&env).await.as_deref(), Some("protected"));
    assert_eq!(env.queued().await, 1, "the queue kept");
    let body = status(&env).await;
    assert_eq!(
        body["write_error"], "The branch requires pull requests, so ShareCraft can only read it.",
        "{body}"
    );
}

#[tokio::test]
async fn an_archived_or_deleted_branch_is_away_gone() {
    let env = Env::new().await;
    env.upload(env.library, "a.txt", b"a").await;
    env.fake.archive();
    env.send_at(ms(600)).await;
    assert_eq!(away_reason(&env).await.as_deref(), Some("gone"));
    let env = Env::new().await;
    env.upload(env.library, "a.txt", b"a").await;
    env.fake.delete_branch("main");
    env.send_at(ms(600)).await;
    assert_eq!(away_reason(&env).await.as_deref(), Some("gone"));
}

#[tokio::test]
async fn an_entry_git_cannot_hold_fails_alone() {
    let env = Env::new().await;
    env.upload(env.library, "bad.bin", b"\0bad").await;
    env.upload(env.library, "good.txt", b"good").await;
    env.fake.refuse_write_next(422);
    env.send_at(ms(600)).await;
    env.drain().await;
    assert!(
        env.fake.file_at("main", "good.txt").is_some(),
        "the others commit"
    );
    assert!(env.fake.file_at("main", "bad.bin").is_none());
    let queue = env
        .server
        .records_db()
        .write_queue(env.library)
        .await
        .unwrap();
    assert_eq!(queue.len(), 1);
    match &queue[0].what {
        records::Queued::Content(write) => {
            assert_eq!(write.state, records::PendingState::Failed);
            assert_eq!(write.error.as_deref(), Some(server::github::REJECTED));
        }
        other => panic!("{other:?}"),
    }
    env.events("github.write_failed", 1).await;
    // Retry works through the shared route.
    let node = queue[0].node;
    let (code, body) = env
        .call(
            &env.admin,
            reqwest::Method::POST,
            &format!(
                "/api/libraries/{}/source/writes/{}/retry",
                env.library.0, node.0
            ),
            None,
        )
        .await;
    assert!(code.is_success(), "{code} {body}");
    env.drain().await;
    assert!(env.fake.file_at("main", "bad.bin").is_some());
}

#[tokio::test]
async fn nothing_in_the_queue_expires() {
    let env = Env::new().await;
    env.upload(env.library, "a.txt", b"a").await;
    env.fake
        .ruleset("main", common::fake_github::FakeRule::PullRequests);
    env.send_at(ms(600)).await;
    env.send_at(std::time::Duration::from_secs(86_400)).await;
    assert_eq!(
        env.queued().await,
        1,
        "a day later the entry is still there"
    );
}
// ---- LFS and the way back (Task 8) ----

async fn upload_refused(env: &Env, name: &str) -> (StatusCode, Value) {
    let parent = env.library.0.to_string();
    let response = env
        .server
        .http(Some(&env.admin))
        .post(env.server.url("/api/docs/upload"))
        .query(&[
            ("parent", parent.as_str()),
            ("name", name),
            ("on_conflict", "replace"),
        ])
        .body(b"x".to_vec())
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

#[tokio::test]
async fn an_lfs_path_is_read_only() {
    let env = Env::new().await;
    env.fake.push(
        "main",
        &[
            (
                ".gitattributes",
                b"*.psd filter=lfs diff=lfs merge=lfs -text\n".to_vec(),
            ),
            (
                "art.psd",
                b"version https://git-lfs.github.com/spec/v1\n".to_vec(),
            ),
        ],
    );
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    let before = env.commits();
    for name in ["art.psd", "new.psd"] {
        let (status, body) = upload_refused(&env, name).await;
        assert_eq!(status, StatusCode::CONFLICT, "{name}: {body}");
        assert_eq!(body["error"], "github_lfs_path", "{body}");
        assert_eq!(
            body["message"],
            "This file is stored with Git LFS, so ShareCraft can only read it."
        );
    }
    let readme = env.child(env.library, "readme.md").await;
    let (status, body) = env
        .call(
            &env.admin,
            Method::PATCH,
            &format!("/api/nodes/{}", readme.0),
            Some(json!({ "name": "readme.psd" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "github_lfs_path");
    // An editor's save and History's restore are refused as an upload is.
    let art = env.child(env.library, "art.psd").await;
    // The file's answer says so, for the page's note.
    let (status, body) = env
        .call(
            &env.admin,
            Method::GET,
            &format!("/api/docs/{}", art.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["external"]["lfs"], true, "{body}");
    let (_, body) = env
        .call(
            &env.admin,
            Method::GET,
            &format!("/api/docs/{}", readme.0),
            None,
        )
        .await;
    assert!(body["external"].get("lfs").is_none(), "{body}");
    let saved = server::source_write::checkpoint_for_tests(
        &env.state,
        collab_core::ids::DocId(art.0),
        revisions::BlobRef {
            sha256: [7; 32],
            size: 5,
        },
        env.admin.id,
    )
    .await;
    assert!(
        saved.as_ref().is_err_and(|e| e.contains("Git LFS")),
        "{saved:?}"
    );
    let (status, body) = env
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/docs/{}/history/restore", art.0),
            Some(json!({ "revision": "0".repeat(40) })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "github_lfs_path", "{body}");
    assert_eq!(env.queued().await, 0, "nothing waits");
    env.drain().await;
    assert_eq!(env.commits(), before, "nothing committed");
}

async fn switch_back(env: &Env, discard: bool) -> (StatusCode, Value) {
    let mut body = json!({ "mode": "read_only" });
    if discard {
        body["discard_waiting"] = true.into();
    }
    env.call(
        &env.admin,
        Method::PATCH,
        &format!("/api/libraries/{}/source", env.library.0),
        Some(body),
    )
    .await
}

#[tokio::test]
async fn back_to_read_only_asks_while_changes_wait() {
    let env = Env::new().await;
    for name in ["a.txt", "b.txt", "c.txt"] {
        env.upload(env.library, name, b"x").await;
    }
    let (status, body) = switch_back(&env, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "source_writes_pending");
    assert_eq!(body["count"], 3);
}

#[tokio::test]
async fn back_to_read_only_discards_into_history_when_told() {
    let env = Env::new().await;
    let readme = env.upload(env.library, "readme.md", b"not sent").await;
    let (status, body) = switch_back(&env, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "read_only");
    assert_eq!(env.queued().await, 0);
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    let response = env
        .server
        .http(Some(&env.admin))
        .get(env.server.url(&format!("/api/docs/{}/content", readme.0)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        &response.bytes().await.unwrap()[..],
        b"hello",
        "the branch's version"
    );
    let covered = env
        .server
        .records_db()
        .versions_of(readme)
        .await
        .unwrap()
        .into_iter()
        .filter(|v| v.covered)
        .count();
    assert_eq!(covered, 1, "the discarded bytes in History");
}

/// A switch back made while a turn's commits are made but the branch has not moved yet waits
/// for the turn: the change lands, nothing is discarded, and the library ends read-only. Never
/// both (a change kept in History as discarded that is on the branch too).
#[tokio::test]
async fn a_switch_back_waits_for_the_turn_under_way() {
    let env = Env::new().await;
    env.upload(env.library, "readme.md", b"sent").await;
    let (reached, release) = server::github::pause_before_next_move_for_tests(env.library);
    let switching = async {
        reached.notified().await;
        let mut switch = Box::pin(switch_back(&env, true));
        assert!(
            tokio::time::timeout(Duration::from_millis(500), &mut switch)
                .await
                .is_err(),
            "the switch waits while the turn is under way"
        );
        release.notify_one();
        switch.await
    };
    let ((status, body), _) = tokio::join!(switching, env.drain());
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "read_only");
    assert_eq!(
        env.fake.file_at("main", "readme.md").as_deref(),
        Some(&b"sent"[..]),
        "the turn under way landed"
    );
    assert_eq!(env.event_count("source.write_discarded").await, 0);
    assert_eq!(env.queued().await, 0);
}

/// A switch back that is refused (a file has live edits not saved yet) drops nothing: the
/// changes that wait stay queued.
#[tokio::test]
async fn a_refused_switch_back_keeps_what_waits() {
    let env = Env::new().await;
    let readme = env.upload(env.library, "readme.md", b"waiting").await;
    sqlx::query("insert into live_logs (document_id, head, format) values ($1, 3, 'xlsx')")
        .bind(readme.0)
        .execute(env.server.records_db().test_pool())
        .await
        .unwrap();
    let (status, body) = switch_back(&env, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "sharepoint_unsaved_edits", "{body}");
    assert_eq!(env.queued().await, 1, "nothing dropped");
    assert_eq!(env.event_count("source.write_discarded").await, 0);
    let covered = env
        .server
        .records_db()
        .versions_of(readme)
        .await
        .unwrap()
        .into_iter()
        .filter(|v| v.covered)
        .count();
    assert_eq!(covered, 0, "nothing kept as discarded");
}

async fn change_source(env: &Env, body: Value) -> (StatusCode, Value) {
    env.call(
        &env.admin,
        Method::PATCH,
        &format!("/api/libraries/{}/source", env.library.0),
        Some(body),
    )
    .await
}

#[tokio::test]
async fn a_read_write_library_keeps_its_branch_and_folder() {
    let env = Env::new().await;
    env.fake.commit("dev", &[("dev.md", b"dev".to_vec())]);
    for body in [json!({ "branch": "dev" }), json!({ "folder": "notes" })] {
        let (status, answer) = change_source(&env, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}: {answer}");
        assert_eq!(answer["error"], "github_read_write", "{answer}");
    }
    let (config, _) = env
        .server
        .records_db()
        .source_of(env.library)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (config.branch.as_str(), config.folder.as_str()),
        ("main", "")
    );
    // The poll time is not the branch: it still changes.
    let (status, answer) = change_source(&env, json!({ "poll_seconds": 600 })).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

#[tokio::test]
async fn a_protected_branch_chosen_while_read_only_is_checked_on_the_way_back() {
    let env = Env::new().await;
    env.fake.commit("dev", &[("dev.md", b"dev".to_vec())]);
    env.fake
        .ruleset("dev", common::fake_github::FakeRule::PullRequests);
    let (status, body) = switch_back(&env, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = change_source(&env, json!({ "branch": "dev" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = change_source(&env, json!({ "mode": "read_write" })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "github_branch_protected", "{body}");
    let before = env.fake.commits_on("dev").len();
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    env.drain().await;
    assert_eq!(
        env.fake.commits_on("dev").len(),
        before,
        "nothing committed"
    );
    assert_eq!(
        env.server
            .records_db()
            .source_of(env.library)
            .await
            .unwrap()
            .unwrap()
            .0
            .mode,
        SourceMode::ReadOnly
    );
}

#[tokio::test]
async fn disconnect_asks_the_same() {
    let env = Env::new().await;
    env.upload(env.library, "a.txt", b"x").await;
    let (status, body) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/libraries/{}/source", env.library.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["count"], 1);
}

/// An empty file uploaded as a session and finished at once is committed with 0 bytes.
#[tokio::test]
async fn empty_file_to_github() {
    let env = Env::new().await;
    let (status, started) = env
        .call(
            &env.admin,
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
        .call(
            &env.admin,
            Method::POST,
            &format!("/api/uploads/{id}/finish"),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {done}");
    assert_eq!(env.send_at(ms(600)).await, 1);
    assert_eq!(
        env.fake.file_at("main", "empty.txt").as_deref(),
        Some(&b""[..])
    );
    assert_eq!(env.queued().await, 0);
}
