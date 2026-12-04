//! Deleting list items and the list's own two-stage recycle bin.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{Site, TestServer, TestUser, spawn_server};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

static DATABASE_WIDE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

fn field(column: Uuid) -> Value {
    json!({
        "column": column, "required": false, "hidden": false, "default": null,
        "read_only": false, "indexed": false, "unique": false
    })
}

async fn call(
    server: &Site,
    user: &TestUser,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = server.http(Some(user)).request(method, server.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, body)
}

async fn grant(server: &Site, root: &TestUser, node: Uuid, user: &TestUser, role: &str) {
    let (status, body) = call(
        server,
        root,
        Method::PUT,
        &format!("/api/nodes/{node}/access"),
        Some(json!({ "email": user.email, "role": role })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

struct World {
    server: TestServer,
    root: TestUser,
    list: Uuid,
    title: Uuid,
}

impl World {
    async fn new() -> Self {
        let server = spawn_server().await;
        let root = server.admin("Root").await;
        let (status, site) = call(
            &server,
            &root,
            Method::POST,
            "/api/sites",
            Some(json!({ "name": "Team" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{site}");
        let site = Uuid::parse_str(site["id"].as_str().unwrap()).unwrap();
        let title = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/columns",
            Some(json!({
                "id": title, "name": "Title", "description": "", "group": "General",
                "kind": { "kind": "text", "multiline": false, "max_length": 255 }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let content_type = Uuid::new_v4();
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            "/api/types",
            Some(json!({
                "id": content_type, "name": "Purchase order", "description": "",
                "parent": null, "fields": [field(title)], "changes": [], "groups": []
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = call(
            &server,
            &root,
            Method::POST,
            &format!("/api/sites/{site}/lists"),
            Some(json!({ "name": "Orders", "type": content_type, "description": "" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let list = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();
        Self {
            server,
            root,
            list,
            title,
        }
    }

    async fn add(&self, title: &str) -> Value {
        let (status, body) = call(
            &self.server,
            &self.root,
            Method::POST,
            &format!("/api/lists/{}/items", self.list),
            Some(json!({ "values": { (self.title.to_string()): title }, "groups": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }

    async fn delete(&self, item: Uuid, version: &str) -> (StatusCode, Value) {
        call(
            &self.server,
            &self.root,
            Method::DELETE,
            &format!("/api/lists/{}/items/{item}?version={version}", self.list),
            None,
        )
        .await
    }
}

#[tokio::test]
async fn delete_restore_purge_round_trip() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("PO 100").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let version = saved["version"].as_str().unwrap();

    let (status, body) = w.delete(item, version).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, bin) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=1", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bin}");
    assert_eq!(bin["entries"][0]["item"], item.to_string());
    assert_eq!(bin["entries"][0]["title"], "PO 100");
    assert_eq!(bin["entries"][0]["deleted_by"]["name"], "Root");
    assert_eq!(bin["entries"][0]["stage"], 1);

    let (status, restored) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/restore", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["item"]["deleted"], Value::Null);
    assert_ne!(restored["version"], saved["version"]);

    let restored_version = restored["version"].as_str().unwrap();
    let (status, body) = w.delete(item, restored_version).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/second-stage", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/purge", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(
        w.server
            .store()
            .read_item(w.list, item)
            .unwrap()
            .unwrap()
            .purged
            .is_some()
    );
}

#[tokio::test]
async fn deleted_items_leave_pages() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let gone = w.add("Gone").await;
    let kept = w.add("Kept").await;
    let item = Uuid::parse_str(gone["item"]["id"].as_str().unwrap()).unwrap();
    let (status, body) = w.delete(item, gone["version"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (status, page) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["id"], kept["item"]["id"]);
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "values": { (w.title.to_string()): "Returned" }, "groups": {},
            "version": gone["version"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/items/{item}/restore", w.list),
        Some(json!({ "from": gone["version"], "version": gone["version"] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn purge_needs_second_stage_and_manage_site() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let editor = w.server.user("Ed").await;
    let viewer = w.server.user("Vi").await;
    grant(&w.server, &w.root, w.list, &editor, "editor").await;
    grant(&w.server, &w.root, w.list, &viewer, "viewer").await;
    let saved = w.add("Protected").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let (status, body) = w.delete(item, saved["version"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (status, body) = call(
        &w.server,
        &viewer,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=1", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entries"][0]["item"], item.to_string());

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/purge", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "wrong_place");
    let (status, body) = call(
        &w.server,
        &editor,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/second-stage", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &w.server,
        &editor,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=2", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = call(
        &w.server,
        &editor,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/purge", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/purge", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

#[tokio::test]
async fn purge_due_moves_and_purges_by_age() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let saved = w.add("Old").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let (status, body) = w.delete(item, saved["version"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, bin) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=1", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bin}");
    let deleted_at = OffsetDateTime::parse(
        bin["entries"][0]["deleted_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let state = w.server.app_state().await;

    assert_eq!(
        server::lists::items::purge_due(&state, deleted_at + Duration::days(94)).await,
        0
    );
    let (status, bin) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=2", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bin}");
    assert_eq!(bin["entries"][0]["item"], item.to_string());
    assert_eq!(
        server::lists::items::purge_due(&state, deleted_at + Duration::days(188)).await,
        1
    );
    assert!(
        w.server
            .store()
            .read_item(w.list, item)
            .unwrap()
            .unwrap()
            .purged
            .is_some()
    );
}

#[tokio::test]
async fn purged_item_keeps_history_in_git() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("First").await;
    let item = Uuid::parse_str(first["item"]["id"].as_str().unwrap()).unwrap();
    let (status, second) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "values": { (w.title.to_string()): "Second" }, "groups": {},
            "version": first["version"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let (status, body) = w.delete(item, second["version"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    for action in ["second-stage", "purge"] {
        let (status, body) = call(
            &w.server,
            &w.root,
            Method::POST,
            &format!("/api/lists/{}/bin/{item}/{action}", w.list),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    let (status, history) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items/{item}/history", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert_eq!(history["versions"].as_array().unwrap().len(), 2);
    let (status, old) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!(
            "/api/lists/{}/items/{item}/versions/{}",
            w.list,
            first["version"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{old}");
    assert_eq!(old["item"]["values"][w.title.to_string()], "First");
}

#[tokio::test]
async fn delete_from_stale_version_is_409() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = w.add("First").await;
    let item = Uuid::parse_str(first["item"]["id"].as_str().unwrap()).unwrap();
    let (status, second) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/items/{item}", w.list),
        Some(json!({
            "values": { (w.title.to_string()): "Second" }, "groups": {},
            "version": first["version"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");

    let (status, body) = w.delete(item, first["version"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "item_changed");
    assert_eq!(body["item"]["values"][w.title.to_string()], "Second");
    let (status, page) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/items", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 1);
}
