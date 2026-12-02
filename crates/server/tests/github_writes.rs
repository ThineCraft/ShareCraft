//! Write-back to GitHub (D170 to D190; plans/2026-12-02-github-writes-design.html). Owned by the
//! GitHub track. Plan 0 leaves one test: until the track is built, a GitHub library stays
//! read-only whatever its records say. Against the fake GitHub only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{spawn_server_config_without_workers, start_fake_github};
use records::{NewSource, SourceKind, SourceMode};
use serde_json::{Value, json};
use server::source_sync::sync_once;
use time::OffsetDateTime;

const SEAT: &str = "x-sharecraft-seat";

#[tokio::test]
async fn a_read_write_github_library_is_read_only_until_built() {
    let fake = start_fake_github("octo-org", "docs").await;
    fake.commit("main", &[("readme.md", b"hello".to_vec())]);
    let origin = fake.origin();
    let server = spawn_server_config_without_workers(|c| c.github_api = origin).await;
    let admin = server.admin("Ada Admin").await;
    let state = server.app_state().await;
    let db = server.records_db();
    let library = common::Site::library(&server).await;
    db.connect_source(&NewSource {
        library,
        kind: SourceKind::Github,
        owner: "octo-org".to_owned(),
        repo: "docs".to_owned(),
        branch: "main".to_owned(),
        folder: String::new(),
        location: None,
        mode: SourceMode::ReadOnly,
        token: None,
        poll_seconds: 300,
        connected_by: admin.id,
    })
    .await
    .unwrap();
    sync_once(&state, library, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert!(
        db.set_source_mode(library, SourceMode::ReadWrite)
            .await
            .unwrap()
    );

    let refused = |response: reqwest::Response| async move {
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], "source_read_only", "{body}");
    };
    refused(
        server
            .http(Some(&admin))
            .post(server.url(&format!("/api/nodes/{}/children", library.0)))
            .json(&json!({ "kind": "folder", "name": "New folder" }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let readme = db
        .source_items(library)
        .await
        .unwrap()
        .into_iter()
        .find(|item| item.path == "readme.md")
        .unwrap()
        .node;
    refused(
        server
            .http(Some(&admin))
            .put(server.url(&format!("/api/docs/{}/content", readme.0)))
            .header(SEAT, "no-seat")
            .body(b"changed".to_vec())
            .send()
            .await
            .unwrap(),
    )
    .await;
    let ops: i64 = sqlx::query_scalar("select count(*) from source_ops where library_id = $1")
        .bind(library.0)
        .fetch_one(db.test_pool())
        .await
        .unwrap();
    assert_eq!(ops, 0);
}
