//! Write-back to a file share (D153 to D169; plans/2026-12-02-fileshare-writes-design.html).
//! Owned by the file-share track. Plan 0 leaves one test: until the track is built, a file-share
//! library stays read-only whatever its records say. Against the fake share only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::sync::Arc;

use common::fake_share::FakeShare;
use common::spawn_server_config_without_workers;
use records::{NewSource, SHARE_ROOTS, SourceKind, SourceMode};
use serde_json::{Value, json};
use server::source_sync::sync_once;
use time::OffsetDateTime;

#[cfg(windows)]
const ROOT: &str = r"C:\fileshare-writes";
#[cfg(not(windows))]
const ROOT: &str = "/fileshare-writes";

#[tokio::test]
async fn a_read_write_share_library_is_read_only_until_built() {
    let server = spawn_server_config_without_workers(|_| {}).await;
    let admin = server.admin("Ada Admin").await;
    let state = server.app_state().await;
    let share = FakeShare::new(ROOT);
    share.put("notes.txt", b"notes");
    state.shares().set_fs(Arc::new(share.clone()));
    let db = server.records_db();
    db.set_setting(admin.id, SHARE_ROOTS, json!([ROOT]))
        .await
        .unwrap();
    let library = common::Site::library(&server).await;
    db.connect_source(&NewSource {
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

    let response = server
        .http(Some(&admin))
        .post(server.url(&format!("/api/nodes/{}/children", library.0)))
        .json(&json!({ "kind": "folder", "name": "New folder" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "source_read_only", "{body}");
    let ops: i64 = sqlx::query_scalar("select count(*) from source_ops where library_id = $1")
        .bind(library.0)
        .fetch_one(db.test_pool())
        .await
        .unwrap();
    assert_eq!(ops, 0);
}
