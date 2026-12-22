//! Room passes (desktop co-editing, D434 to D436): the five-minute pass a PC gets, with its
//! device key, for the live room of one document.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::{DocId, NodeId};
use common::{
    Site, TestServer, TestUser, enable_live_gridcraft, spawn_server, spawn_server_config,
};
use records::{Editor, Principal, pkce_challenge};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

/// The line the child process of [`pass_is_not_logged`] prints when its scenario ran through.
const DONE: &str = "room pass scenario done";

/// Sends one request as DriveCraft does: no cookie, no `Origin`, the key as a bearer token.
async fn sync(
    site: &Site,
    method: Method,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = reqwest::Client::builder()
        .timeout(common::TIMEOUT)
        .build()
        .unwrap()
        .request(method, site.url(path));
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, body)
}

/// Signs `user`'s PC `device` in: the key, and the key's id.
async fn key_for(site: &Site, user: &TestUser, device: &str) -> (String, Uuid) {
    let verifier = format!("verifier-{}", Uuid::new_v4().simple());
    let code = site
        .records_db()
        .add_device_code(
            user.id,
            device,
            &pkce_challenge(&verifier),
            "http://127.0.0.1:50321/",
        )
        .await
        .unwrap();
    let (status, body) = sync(
        site,
        Method::POST,
        "/api/sync/v1/keys",
        None,
        Some(json!({ "code": code, "verifier": verifier })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    (
        body["key"].as_str().unwrap().to_owned(),
        body["id"].as_str().unwrap().parse().unwrap(),
    )
}

async fn live_server() -> TestServer {
    spawn_server_config(enable_live_gridcraft).await
}

/// A workbook of `owner`'s: the document and the id of the library it is in.
async fn workbook(server: &Site, owner: &TestUser) -> (DocId, NodeId) {
    let doc = DocId(Uuid::new_v4());
    server
        .create_document(doc, "Budget.xlsx", Editor::GridCraft, owner)
        .await;
    let facts = server
        .records_db()
        .sync_node_facts(&[NodeId(doc.0)])
        .await
        .unwrap();
    let library = facts[&NodeId(doc.0)].library.expect("in a library");
    (doc, library)
}

fn pass_path(library: NodeId, item: DocId) -> String {
    format!(
        "/api/sync/v1/libraries/{}/items/{}/room-pass",
        library.0, item.0
    )
}

async fn ask(server: &Site, key: &str, library: NodeId, item: DocId) -> (StatusCode, Value) {
    sync(
        server,
        Method::POST,
        &pass_path(library, item),
        Some(key),
        None,
    )
    .await
}

#[tokio::test]
async fn pass_is_issued_for_a_live_item() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (key, key_id) = key_for(&server, &ann, "Ann's laptop").await;

    let before = OffsetDateTime::now_utc();
    let (status, body) = ask(&server, &key, library, doc).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pass = body["pass"].as_str().unwrap();
    assert!(pass.starts_with("rp_") && pass.len() > 40);
    let origin = server.origin();
    let socket = origin.replacen("http", "ws", 1);
    assert_eq!(body["room_url"], format!("{socket}/ws/docs/{}", doc.0));
    assert_eq!(
        body["base_url"],
        format!("{origin}/api/docs/{}/live-base", doc.0)
    );
    assert_eq!(
        body["checkpoint_url"],
        format!("{origin}/api/docs/{}/live-checkpoint", doc.0)
    );
    assert_eq!(body["can_edit"], true);
    let expires = OffsetDateTime::parse(body["expires_at"].as_str().unwrap(), &Rfc3339).unwrap();
    let ahead = (expires - before).as_seconds_f64();
    assert!((295.0..=305.0).contains(&ahead), "{ahead}");

    // It names this document, this person and this key.
    let stored = server
        .records_db()
        .room_pass(pass, OffsetDateTime::now_utc())
        .await
        .unwrap()
        .expect("the pass is known");
    assert_eq!(
        (stored.doc, stored.user, stored.device_key),
        (doc, ann.id, key_id)
    );
}

#[tokio::test]
async fn pass_is_stored_hashed_and_ends_with_time_key_and_account() {
    let server = live_server().await;
    let root = server.admin("root").await;
    let ann = server.user("ann").await;
    let (doc, _) = workbook(&server, &ann).await;
    let (_, key_id) = key_for(&server, &ann, "Ann's laptop").await;
    let db = server.records_db();
    let now = OffsetDateTime::now_utc();
    let pass = db.add_room_pass(doc, ann.id, key_id, now).await.unwrap();

    let clear: i64 =
        sqlx::query_scalar("select count(*) from room_passes where hash = convert_to($1, 'UTF8')")
            .bind(&pass)
            .fetch_one(db.test_pool())
            .await
            .unwrap();
    assert_eq!(clear, 0);

    let later = |seconds| now + time::Duration::seconds(seconds);
    assert!(db.room_pass(&pass, later(299)).await.unwrap().is_some());
    assert!(db.room_pass(&pass, later(300)).await.unwrap().is_none());
    assert!(db.room_pass("rp_nothing", now).await.unwrap().is_none());

    db.set_disabled(root.id, ann.id, true).await.unwrap();
    assert!(db.room_pass(&pass, now).await.unwrap().is_none());
    db.set_disabled(root.id, ann.id, false).await.unwrap();

    assert!(db.remove_device_key(ann.id, key_id).await.unwrap());
    assert!(db.room_pass(&pass, now).await.unwrap().is_none());
}

#[tokio::test]
async fn pass_refused_when_live_editing_is_off() {
    let server = spawn_server().await;
    let ann = server.user("ann").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (status, body) = ask(&server, &key, library, doc).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, json!({ "error": "not_live" }));
}

#[tokio::test]
async fn pass_refused_without_read_access() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (key, _) = key_for(&server, &bob, "Bob's PC").await;
    let (status, body) = ask(&server, &key, library, doc).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "not_found" }));
}

#[tokio::test]
async fn pass_refused_for_an_unknown_item() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (key, _) = key_for(&server, &ann, "Ann's laptop").await;
    for (library, item) in [
        (library, DocId(Uuid::new_v4())),
        (NodeId(Uuid::new_v4()), doc),
        (library, DocId(library.0)),
    ] {
        let (status, body) = ask(&server, &key, library, item).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "not_found");
    }
}

#[tokio::test]
async fn read_only_person_gets_can_edit_false() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    server
        .records_db()
        .set_access(ann.id, doc, Principal::User(bob.id), Some("viewer"))
        .await
        .unwrap();
    let (key, _) = key_for(&server, &bob, "Bob's PC").await;
    let (status, body) = ask(&server, &key, library, doc).await;
    assert_eq!(status, StatusCode::OK, "{}", body["error"]);
    assert_eq!(body["can_edit"], false);
}

/// Runs [`logging_scenario`] in a child process of this test binary, so the server's log lines
/// are captured, and scans everything the child wrote for a pass.
#[test]
fn pass_is_not_logged() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "logging_scenario",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .output()
        .unwrap();
    let mut written = String::from_utf8_lossy(&output.stdout).into_owned();
    written.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(!written.contains("rp_"), "a pass is in the output");
    assert!(
        output.status.success() && written.contains(DONE),
        "the scenario failed:\n{written}"
    );
}

/// A pass issued and refused. Run only by [`pass_is_not_logged`].
#[tokio::test]
#[ignore = "run in a child process by pass_is_not_logged"]
async fn logging_scenario() {
    let server = live_server().await;
    let ann = server.user("ann").await;
    let bob = server.user("bob").await;
    let (doc, library) = workbook(&server, &ann).await;
    let (anns, _) = key_for(&server, &ann, "Ann's laptop").await;
    let (bobs, _) = key_for(&server, &bob, "Bob's PC").await;
    let (status, _) = ask(&server, &anns, library, doc).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = ask(&server, &bobs, library, doc).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    println!("{DONE}");
}
