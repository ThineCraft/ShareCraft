//! `GET /api/desktop` (whether pages offer "Open in desktop", and where "Install DriveCraft"
//! points), the `desktop_installer_url` setting behind it, and that a document's id is the id the
//! sync interface knows the file by.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{TestServer, TestUser, spawn_server};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

const DEFAULT_URL: &str = "https://github.com/ThineCraft/DriveCraft/releases/latest";
const REDIRECT: &str = "http://127.0.0.1:50321/";

async fn call(
    server: &TestServer,
    user: Option<&TestUser>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = server.http(user).request(method, server.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let bytes = response.bytes().await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, body)
}

async fn put_sharing(server: &TestServer, admin: &TestUser, body: Value) -> (StatusCode, Value) {
    call(
        server,
        Some(admin),
        Method::PUT,
        "/api/settings/sharing",
        Some(body),
    )
    .await
}

#[tokio::test]
async fn desktop_state_defaults() {
    let server = spawn_server().await;
    let ann = server.user("Ann").await;
    let (status, body) = call(&server, Some(&ann), Method::GET, "/api/desktop", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({ "enabled": true, "installer_url": DEFAULT_URL })
    );
}

#[tokio::test]
async fn desktop_state_needs_sign_in() {
    let server = spawn_server().await;
    let (status, _) = call(&server, None, Method::GET, "/api/desktop", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn desktop_state_follows_settings() {
    let server = spawn_server().await;
    let ann = server.user("Ann").await;
    let admin = server.admin("Admin").await;

    let (status, out) = put_sharing(
        &server,
        &admin,
        json!({ "desktop_installer_url": "https://downloads.example.org/drivecraft/setup.exe" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        out["desktop_installer_url"],
        "https://downloads.example.org/drivecraft/setup.exe"
    );
    let (_, body) = call(&server, Some(&ann), Method::GET, "/api/desktop", None).await;
    assert_eq!(
        body,
        json!({ "enabled": true, "installer_url": "https://downloads.example.org/drivecraft/setup.exe" })
    );

    // Switching desktop sync off is what pages see as `enabled`.
    let (status, _) = put_sharing(&server, &admin, json!({ "desktop_sync": false })).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = call(&server, Some(&ann), Method::GET, "/api/desktop", None).await;
    assert_eq!(body["enabled"], false);

    // A blank address means the default again, and the sharing page shows it blank.
    let (status, out) = put_sharing(&server, &admin, json!({ "desktop_installer_url": "" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(out["desktop_installer_url"], "");
    let (_, body) = call(&server, Some(&ann), Method::GET, "/api/desktop", None).await;
    assert_eq!(
        body,
        json!({ "enabled": false, "installer_url": DEFAULT_URL })
    );

    // Only administrators change it.
    let (status, _) = call(
        &server,
        Some(&ann),
        Method::PUT,
        "/api/settings/sharing",
        Some(json!({ "desktop_installer_url": "https://example.org/x" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_stored_unsafe_installer_url_is_never_handed_to_pages() {
    let server = spawn_server().await;
    let ann = server.user("Ann").await;
    let admin = server.admin("Admin").await;
    // The records layer only checks the scheme and length; this value passes it but not the
    // server's own check, so pages get the default instead.
    server
        .records_db()
        .set_setting(
            admin.id,
            "desktop_installer_url",
            json!("https://example.org/\"onmouseover=\"x"),
        )
        .await
        .unwrap();
    let (status, body) = call(&server, Some(&ann), Method::GET, "/api/desktop", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({ "enabled": true, "installer_url": DEFAULT_URL })
    );
}

#[tokio::test]
async fn installer_url_must_be_https() {
    let server = spawn_server().await;
    let admin = server.admin("Admin").await;
    let too_long = format!("https://example.org/{}", "a".repeat(481));
    assert_eq!(too_long.chars().count(), 501);
    let at_limit = format!("https://example.org/{}", "a".repeat(480));
    assert_eq!(at_limit.chars().count(), 500);
    let bad = vec![
        json!("http://example.org/setup.exe"),
        json!("javascript:alert(1)"),
        json!("JavaScript:alert(1)"),
        json!("data:text/html,<script>alert(1)</script>"),
        json!("https://user:secret@example.org/setup.exe"),
        json!("https://user@example.org/setup.exe"),
        json!("https:example.org"),
        json!("https://"),
        json!("//example.org/setup.exe"),
        json!("/downloads/setup.exe"),
        json!(" https://example.org/setup.exe"),
        json!("https://example.org/a b"),
        json!("https://example.org/\"onmouseover=\"x"),
        json!("https://example.org/\u{0}"),
        json!("ftp://example.org/setup.exe"),
        json!(42),
        json!(true),
        json!(null),
        json!(too_long),
    ];
    for value in bad {
        let (status, body) =
            put_sharing(&server, &admin, json!({ "desktop_installer_url": value })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}: {body}");
    }
    // Nothing of a refused change was kept, even beside a good one.
    let (status, _) = put_sharing(
        &server,
        &admin,
        json!({ "desktop_sync": false, "desktop_installer_url": "http://example.org/" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, out) = call(
        &server,
        Some(&admin),
        Method::GET,
        "/api/settings/sharing",
        None,
    )
    .await;
    assert_eq!(out["desktop_sync"], true);
    assert_eq!(out["desktop_installer_url"], "");

    let (status, out) = put_sharing(
        &server,
        &admin,
        json!({ "desktop_installer_url": at_limit }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(out["desktop_installer_url"], at_limit.as_str());
}

/// A device key for `user`, signed in as DriveCraft does.
async fn key_for(server: &TestServer, user: &TestUser) -> String {
    let verifier = format!("verifier-{}", Uuid::new_v4().simple());
    let code = server
        .records_db()
        .add_device_code(
            user.id,
            "Test PC",
            &records::pkce_challenge(&verifier),
            REDIRECT,
        )
        .await
        .unwrap();
    let answer = reqwest::Client::new()
        .post(server.url("/api/sync/v1/keys"))
        .json(&json!({ "code": code, "verifier": verifier }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let body: Value = answer.json().await.unwrap();
    body["key"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn doc_id_is_sync_item_id() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let (status, site) = call(
        &server,
        Some(&root),
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Team" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let site = site["id"].as_str().unwrap().to_owned();
    let (_, page) = call(
        &server,
        Some(&root),
        Method::GET,
        &format!("/api/nodes/{site}/children"),
        None,
    )
    .await;
    let library = page["items"][0]["id"].as_str().unwrap().to_owned();
    let (status, created) = call(
        &server,
        Some(&root),
        Method::POST,
        "/api/docs",
        Some(json!({ "parent": library, "name": "Budget.xlsx", "editor": "gridcraft" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let created_id = created["id"].as_str().unwrap().to_owned();

    // The id the document page works with is the one `GET /api/docs/{id}` answers with.
    let (status, doc) = call(
        &server,
        Some(&root),
        Method::GET,
        &format!("/api/docs/{created_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    let doc_id = doc["id"].as_str().unwrap().to_owned();
    assert_eq!(doc_id, created_id);

    // And that id names the same file to the sync interface.
    let key = key_for(&server, &root).await;
    let answer = reqwest::Client::new()
        .get(server.url(&format!("/api/sync/v1/libraries/{library}/items/{doc_id}")))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let item: Value = answer.json().await.unwrap();
    assert_eq!(item["id"], doc_id.as_str());
    assert_eq!(item["name"], "Budget.xlsx");
}
