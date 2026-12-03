//! When the branch moved (D180, D184): outside commits go first and ShareCraft's version goes on
//! top; the outside version of a file ShareCraft changed is kept as covered. Against the fake
//! GitHub only. Owned by the GitHub track.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;
mod github_env;

use github_env::Env;
use reqwest::{Method, StatusCode};
use serde_json::json;
use server::source_sync::sync_once;
use time::OffsetDateTime;

#[tokio::test]
async fn an_outside_commit_to_another_file_is_kept_under_ours() {
    let env = Env::new().await;
    env.upload(env.library, "ours.txt", b"ours").await;
    let theirs = env.fake.push("main", &[("readme.md", b"theirs".to_vec())]);
    env.drain().await;
    let commits = env.fake.commits_on("main");
    assert_eq!(commits[0].author_name, "Ada Admin", "ours is the head");
    assert_eq!(commits[0].parent.as_deref(), Some(theirs.sha.as_str()));
    assert_eq!(
        env.fake.file_at("main", "ours.txt").as_deref(),
        Some(&b"ours"[..])
    );
    assert_eq!(
        env.fake.file_at("main", "readme.md").as_deref(),
        Some(&b"theirs"[..])
    );
    assert!(env.fake.moves().iter().all(|(_, force)| !force));
}

#[tokio::test]
async fn the_same_file_changed_outside_goes_under_ours_and_is_kept() {
    let env = Env::new().await;
    let readme = env.upload(env.library, "readme.md", b"ours").await;
    env.fake.push("main", &[("readme.md", b"theirs".to_vec())]);
    env.drain().await;
    assert_eq!(
        env.fake.file_at("main", "readme.md").as_deref(),
        Some(&b"ours"[..]),
        "our bytes at the head"
    );
    let head = &env.fake.commits_on("main")[0];
    assert!(
        head.message.contains("readme.md replaces the version from"),
        "{}",
        head.message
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
    assert_eq!(covered, 1, "theirs in History as covered");
    env.events("github.covered", 1).await;
}

async fn covered_count(env: &Env, node: collab_core::ids::NodeId) -> usize {
    env.server
        .records_db()
        .versions_of(node)
        .await
        .unwrap()
        .into_iter()
        .filter(|v| v.covered)
        .count()
}

/// While the outside version cannot be kept, nothing goes on top of it; once it can, it is kept
/// and ours goes on top, naming it.
async fn nothing_overwrites_an_outside_version_not_kept(
    env: &Env,
    readme: collab_core::ids::NodeId,
    heal: impl AsyncFnOnce(),
) {
    env.drain().await;
    assert_eq!(
        env.fake.file_at("main", "readme.md").as_deref(),
        Some(&b"theirs"[..]),
        "theirs stays the head while it is not kept"
    );
    assert_eq!(env.queued().await, 1, "ours waits");
    assert_eq!(covered_count(env, readme).await, 0);
    heal().await;
    // Past the wait the refused tries left (github_move_wait after the turn's time).
    env.send_at(std::time::Duration::from_secs(1200)).await;
    assert_eq!(
        env.fake.file_at("main", "readme.md").as_deref(),
        Some(&b"ours"[..])
    );
    assert_eq!(covered_count(env, readme).await, 1);
    let head = &env.fake.commits_on("main")[0];
    assert!(
        head.message.contains("readme.md replaces the version from"),
        "{}",
        head.message
    );
}

#[tokio::test]
async fn a_content_store_failure_keeps_the_outside_version_on_top() {
    let env = Env::new().await;
    let readme = env.upload(env.library, "readme.md", b"ours").await;
    env.fake.push("main", &[("readme.md", b"theirs".to_vec())]);
    server::github::set_keep_fails_for_tests(env.library, true);
    nothing_overwrites_an_outside_version_not_kept(&env, readme, async || {
        server::github::set_keep_fails_for_tests(env.library, false);
    })
    .await;
}

#[tokio::test]
async fn a_records_failure_keeps_the_outside_version_on_top() {
    let env = Env::new().await;
    let readme = env.upload(env.library, "readme.md", b"ours").await;
    env.fake.push("main", &[("readme.md", b"theirs".to_vec())]);
    let db = env.server.records_db();
    let pool = db.test_pool();
    sqlx::query(
        "create function refuse_covered() returns trigger language plpgsql as \
         $$ begin if new.covered then raise exception 'refused'; end if; return new; end $$",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "create trigger refuse_covered before insert on source_versions \
         for each row execute function refuse_covered()",
    )
    .execute(pool)
    .await
    .unwrap();
    nothing_overwrites_an_outside_version_not_kept(&env, readme, async || {
        sqlx::query("drop trigger refuse_covered on source_versions")
            .execute(pool)
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_covered_version_is_named_after_a_restart() {
    let env = Env::new().await;
    let readme = env.upload(env.library, "readme.md", b"ours").await;
    let theirs = env.fake.push("main", &[("readme.md", b"theirs".to_vec())]);
    // As a server that kept theirs and took the head before it restarted left it: the covered
    // version in History, the head recorded, nothing in memory.
    let db = env.server.records_db();
    let library = env.library;
    db.record_version(&records::NewVersion {
        library,
        node: readme,
        graph_version: Some(&theirs.sha),
        label: Some(&server::github::git_blob_id(b"theirs")),
        size: 6,
        modified_ns: None,
        modified_by: Some("Theo"),
        by_user: None,
        blob: None,
        reason: records::VersionReason::Covered,
        covered: true,
        now: OffsetDateTime::now_utc(),
    })
    .await
    .unwrap();
    db.github_sent(library, &theirs.sha, false).await.unwrap();
    env.drain().await;
    assert_eq!(covered_count(&env, readme).await, 1, "kept once");
    let head = &env.fake.commits_on("main")[0];
    assert_eq!(head.parent.as_deref(), Some(theirs.sha.as_str()));
    assert!(
        head.message.contains(&format!(
            "readme.md replaces the version from {} by Theo",
            &theirs.sha[..7]
        )),
        "{}",
        head.message
    );
}

#[tokio::test]
async fn a_file_deleted_on_github_that_we_edited_is_written_back() {
    let env = Env::new().await;
    env.upload(env.library, "readme.md", b"kept").await;
    env.fake.push_removal("main", &["readme.md"]);
    env.drain().await;
    assert_eq!(
        env.fake.file_at("main", "readme.md").as_deref(),
        Some(&b"kept"[..])
    );
    env.events("github.recreated", 1).await;
}

#[tokio::test]
async fn a_file_added_on_github_can_be_changed_here() {
    let env = Env::new().await;
    env.fake
        .push("main", &[("new.md", b"from github".to_vec())]);
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    env.upload(env.library, "new.md", b"changed here").await;
    env.drain().await;
    assert_eq!(
        env.fake.file_at("main", "new.md").as_deref(),
        Some(&b"changed here"[..])
    );
}

#[tokio::test]
async fn our_delete_of_a_file_changed_on_github_is_dropped() {
    let env = Env::new().await;
    let notes = env.child(env.library, "notes").await;
    let a = env.child(notes, "a.md").await;
    let (status, body) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/nodes/{}", a.0),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    env.fake
        .push("main", &[("notes/a.md", b"changed there".to_vec())]);
    env.drain().await;
    env.events("github.delete_dropped", 1).await;
    assert_eq!(
        env.fake.file_at("main", "notes/a.md").as_deref(),
        Some(&b"changed there"[..])
    );
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    // Back in ShareCraft.
    env.child(notes, "a.md").await;
    assert_eq!(env.queued().await, 0);
}

/// Deletes the folder `notes` in ShareCraft, lets `outside` change what GitHub has below it, and
/// sends with another change whose move is refused once (a rebuild): the delete is dropped once,
/// GitHub keeps the folder, and the sync brings GitHub's files back into it.
async fn folder_delete_dropped(outside: impl FnOnce(&Env), path: &str, bytes: &[u8]) {
    let env = Env::new().await;
    let notes = env.child(env.library, "notes").await;
    let (status, body) = env
        .call(
            &env.admin,
            Method::DELETE,
            &format!("/api/nodes/{}", notes.0),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    env.upload(env.library, "other.txt", b"other").await;
    outside(&env);
    env.fake
        .push_before_next_move(&[("unrelated.md", b"unrelated".to_vec())]);
    env.drain().await;
    env.events("github.delete_dropped", 1).await;
    assert_eq!(
        env.event_count("github.delete_dropped").await,
        1,
        "dropped and restored once"
    );
    assert_eq!(env.fake.file_at("main", path).as_deref(), Some(bytes));
    assert!(env.fake.file_at("main", "other.txt").is_some());
    // The tracking of what came back is at its place on the branch again, not in the bin's.
    let held: i64 = sqlx::query_scalar(
        "select count(*) from source_items where library_id = $1 \
         and repository_path like '.sharecraft-bin/%'",
    )
    .bind(env.library.0)
    .fetch_one(env.server.records_db().test_pool())
    .await
    .unwrap();
    assert_eq!(held, 0);
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    let notes = env.child(env.library, "notes").await;
    let name = path.rsplit('/').next().unwrap();
    let file = env.child(notes, name).await;
    let response = env
        .server
        .http(Some(&env.admin))
        .get(env.server.url(&format!("/api/docs/{}/content", file.0)))
        .send()
        .await
        .unwrap();
    assert_eq!(
        &response.bytes().await.unwrap()[..],
        bytes,
        "GitHub's version"
    );
}

#[tokio::test]
async fn our_delete_of_a_folder_with_a_file_changed_on_github_is_dropped() {
    folder_delete_dropped(
        |env| {
            env.fake
                .push("main", &[("notes/a.md", b"changed there".to_vec())]);
        },
        "notes/a.md",
        b"changed there",
    )
    .await;
}

#[tokio::test]
async fn our_delete_of_a_folder_with_a_file_added_on_github_is_dropped() {
    folder_delete_dropped(
        |env| {
            env.fake
                .push("main", &[("notes/new.md", b"added there".to_vec())]);
        },
        "notes/new.md",
        b"added there",
    )
    .await;
}

async fn content_of(env: &Env, node: collab_core::ids::NodeId) -> Vec<u8> {
    let response = env
        .server
        .http(Some(&env.admin))
        .get(env.server.url(&format!("/api/docs/{}/content", node.0)))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.bytes().await.unwrap().to_vec()
}

#[tokio::test]
async fn an_outside_edit_carried_by_our_folder_rename_shows_here() {
    let env = Env::new().await;
    let notes = env.child(env.library, "notes").await;
    let a = env.child(notes, "a.md").await;
    let (status, body) = env
        .call(
            &env.admin,
            Method::PATCH,
            &format!("/api/nodes/{}", notes.0),
            Some(json!({ "name": "papers" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    env.fake
        .push("main", &[("notes/a.md", b"edited there".to_vec())]);
    env.drain().await;
    assert_eq!(
        env.fake.file_at("main", "papers/a.md").as_deref(),
        Some(&b"edited there"[..]),
        "the folder moved whole, with GitHub's edit"
    );
    sync_once(&env.state, env.library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(content_of(&env, a).await, b"edited there", "it shows here");
    // A later save goes on top of GitHub's edit, not of the version before it.
    env.upload(notes, "a.md", b"mine").await;
    env.drain().await;
    assert_eq!(
        env.fake.file_at("main", "papers/a.md").as_deref(),
        Some(&b"mine"[..])
    );
    let head = &env.fake.commits_on("main")[0];
    assert!(
        head.message.starts_with("Update papers/a.md"),
        "{}",
        head.message
    );
}

#[tokio::test]
async fn a_rename_of_something_github_deleted_is_dropped() {
    let env = Env::new().await;
    let notes = env.child(env.library, "notes").await;
    let a = env.child(notes, "a.md").await;
    let (status, body) = env
        .call(
            &env.admin,
            Method::PATCH,
            &format!("/api/nodes/{}", a.0),
            Some(json!({ "name": "b.md" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    env.fake.push_removal("main", &["notes/a.md"]);
    env.drain().await;
    env.events("github.rename_dropped", 1).await;
    assert!(env.fake.file_at("main", "notes/b.md").is_none());
    assert_eq!(env.queued().await, 0);
}

#[tokio::test]
async fn a_push_between_commit_and_move_is_rebuilt_not_forced() {
    let env = Env::new().await;
    env.upload(env.library, "ours.bin", b"\0ours").await;
    env.fake
        .push_before_next_move(&[("theirs.md", b"theirs".to_vec())]);
    env.drain().await;
    assert!(
        env.fake.moves().iter().all(|(_, force)| !force),
        "never forced"
    );
    assert!(env.fake.file_at("main", "ours.bin").is_some());
    assert!(env.fake.file_at("main", "theirs.md").is_some());
    let rebuilt: bool = sqlx::query_scalar(
        "select rebuilt from github_commits where library_id = $1 order by made_at desc, \
         rebuilt desc limit 1",
    )
    .bind(env.library.0)
    .fetch_one(env.server.records_db().test_pool())
    .await
    .unwrap();
    assert!(rebuilt);
    let blobs = env
        .fake
        .content_requests()
        .iter()
        .filter(|(kind, _)| kind == "blob")
        .count();
    assert_eq!(blobs, 2, "the write check's and ours.bin's, once");
}

#[tokio::test]
async fn five_refusals_in_a_row_then_a_minute() {
    let env = Env::new().await;
    env.upload(env.library, "ours.txt", b"ours").await;
    for i in 0..6 {
        env.fake
            .push_before_next_move(&[("theirs.md", format!("theirs {i}").into_bytes())]);
    }
    env.send_at(std::time::Duration::from_secs(600)).await;
    // Six tries (one and five again), each refused: the entry waits github_move_wait.
    assert_eq!(env.fake.moves().len(), 6);
    assert!(env.fake.file_at("main", "ours.txt").is_none());
    assert_eq!(env.queued().await, 1);
    let waiting: Option<time::OffsetDateTime> =
        sqlx::query_scalar("select next_try_at from source_writes where library_id = $1")
            .bind(env.library.0)
            .fetch_one(env.server.records_db().test_pool())
            .await
            .unwrap();
    assert!(waiting.is_some(), "held back");
}
