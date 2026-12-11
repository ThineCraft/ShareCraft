//! Deleting list items and the list's own two-stage recycle bin.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use collab_core::ids::NodeId;
use common::{Site, TestServer, TestUser, spawn_server};
use reqwest::{Method, StatusCode};
use revisions::{Author, ListChange};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

static DATABASE_WIDE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

fn field(column: Uuid, unique: bool) -> Value {
    json!({
        "column": column, "required": false, "hidden": false, "default": null,
        "read_only": false, "indexed": false, "unique": unique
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
    site: Uuid,
    list: Uuid,
    title: Uuid,
}

impl World {
    async fn new() -> Self {
        Self::with_unique_title(false).await
    }

    async fn with_unique_title(unique: bool) -> Self {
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
                "parent": null, "fields": [field(title, unique)], "changes": [], "groups": []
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
            site,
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

    async fn set_quota(&self, bytes: u64) {
        let (status, body) = call(
            &self.server,
            &self.root,
            Method::PUT,
            &format!("/api/sites/{}/quota", self.site),
            Some(json!({ "bytes": bytes })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    async fn set_deleted_at(&self, item: Uuid, deleted_at: OffsetDateTime) {
        let list = self
            .server
            .records_db()
            .list(self.list)
            .await
            .unwrap()
            .unwrap();
        let sql = format!(
            "update {} set deleted_at = $2 where id = $1",
            records::item_table(list.table_no)
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(item)
            .bind(deleted_at)
            .execute(self.server.records_db().test_pool())
            .await
            .unwrap();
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

    let events: Vec<(String, Option<Uuid>, Option<Uuid>, Value)> = sqlx::query_as(
        "select kind, actor, node_id, detail from events \
         where node_id = $1 and kind in \
         ('list.item.deleted', 'list.item.restored', 'list.item.purged') order by id",
    )
    .bind(w.list)
    .fetch_all(w.server.records_db().test_pool())
    .await
    .unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event.0.as_str())
            .collect::<Vec<_>>(),
        [
            "list.item.deleted",
            "list.item.restored",
            "list.item.deleted",
            "list.item.purged"
        ]
    );
    assert!(
        events
            .iter()
            .all(|event| event.1 == Some(w.root.id.0) && event.2 == Some(w.list))
    );
    assert!(
        events
            .iter()
            .all(|event| event.3["item"] == item.to_string())
    );
    assert!(events.last().unwrap().3.get("title").is_none());
}

#[tokio::test]
async fn bin_pages_with_before() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let mut deleted = Vec::new();
    for title in ["First", "Second", "Third"] {
        let saved = w.add(title).await;
        let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
        assert_eq!(
            w.delete(item, saved["version"].as_str().unwrap()).await.0,
            StatusCode::NO_CONTENT
        );
        deleted.push(item.to_string());
    }

    let (status, first) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=1&limit=2", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["entries"].as_array().unwrap().len(), 2);
    assert_eq!(first["more"], true);
    let before = first["entries"][1]["item"].as_str().unwrap();

    let (status, compatible) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=1&limit=2&before={before}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{compatible}");
    assert_eq!(compatible["entries"].as_array().unwrap().len(), 1);

    let cursor = first["next"].as_str().unwrap();
    let restored = Uuid::parse_str(before).unwrap();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{restored}/restore", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    deleted.retain(|item| item != before);

    let (status, second) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=1&limit=2&before={cursor}", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["entries"].as_array().unwrap().len(), 1);
    assert_eq!(second["more"], false);

    let mut seen = first["entries"]
        .as_array()
        .unwrap()
        .iter()
        .take(1)
        .chain(second["entries"].as_array().unwrap())
        .map(|entry| entry["item"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    seen.sort();
    deleted.sort();
    assert_eq!(seen, deleted);
}

#[tokio::test]
async fn bin_survives_one_damaged_record() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let damaged = w.add("Damaged").await;
    let damaged_id = Uuid::parse_str(damaged["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        w.delete(damaged_id, damaged["version"].as_str().unwrap())
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let healthy = w.add("Healthy").await;
    let healthy_id = Uuid::parse_str(healthy["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        w.delete(healthy_id, healthy["version"].as_str().unwrap())
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let list = w.server.records_db().list(w.list).await.unwrap().unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "update {} set version = $2 where id = $1",
        records::item_table(list.table_no)
    )))
    .bind(damaged_id)
    .bind("0000000000000000000000000000000000000000")
    .execute(w.server.records_db().test_pool())
    .await
    .unwrap();

    let (status, bin) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=1", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bin}");
    let entries = bin["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let damaged = entries
        .iter()
        .find(|entry| entry["item"] == damaged_id.to_string())
        .unwrap();
    assert_eq!(damaged["title"], "");
    assert_eq!(damaged["damaged"], true);
    let healthy = entries
        .iter()
        .find(|entry| entry["item"] == healthy_id.to_string())
        .unwrap();
    assert_eq!(healthy["title"], "Healthy");
    assert_eq!(healthy["damaged"], false);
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
        &viewer,
        Method::DELETE,
        &format!(
            "/api/lists/{}/items/{item}?version={}",
            w.list,
            saved["version"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = call(
        &w.server,
        &viewer,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/restore", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = call(
        &w.server,
        &viewer,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/second-stage", w.list),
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
async fn stage_two_restore_needs_manage_site() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let editor = w.server.user("Ed").await;
    grant(&w.server, &w.root, w.list, &editor, "editor").await;
    let saved = w.add("Managers only").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        w.delete(item, saved["version"].as_str().unwrap()).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &w.server,
            &editor,
            Method::POST,
            &format!("/api/lists/{}/bin/{item}/second-stage", w.list),
            None,
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );

    let (status, body) = call(
        &w.server,
        &editor,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/restore", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/restore", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn purge_due_moves_and_purges_by_age() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let saved = w.add("Old").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let (status, body) = w.delete(item, saved["version"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let deleted_at = OffsetDateTime::now_utc() - Duration::days(92);
    w.set_deleted_at(item, deleted_at).await;
    let state = w.server.app_state().await;

    assert_eq!(
        server::lists::items::purge_due(&state, deleted_at + Duration::days(92)).await,
        0
    );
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
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/second-stage", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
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
        server::lists::items::purge_due(&state, deleted_at + Duration::days(94)).await,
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
    let (status, bin) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/bin?stage=1", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bin}");
    assert!(bin["entries"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn bin_listing_uses_the_rows_version_during_a_restore() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Still listable").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        w.delete(item, saved["version"].as_str().unwrap()).await.0,
        StatusCode::NO_CONTENT
    );
    let store = w.server.store();
    let tip = store.list_tip(w.list).unwrap().unwrap();
    let mut restored = store.read_item(w.list, item).unwrap().unwrap();
    restored.deleted = None;
    restored.bin_stage = None;
    store
        .write_list(&ListChange {
            author: &Author {
                id: w.root.id.0.to_string(),
                name: "Root".into(),
            },
            message: &format!("list: restore {item}"),
            list: w.list,
            expected_tip: Some(&tip),
            list_record: None,
            items: &[restored],
            remove: &[],
        })
        .unwrap();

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
}

#[tokio::test]
async fn bin_housekeeping_works_at_quota() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let saved = w.add("Full site").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    let before = w
        .server
        .records_db()
        .site_usage(NodeId(w.site))
        .await
        .unwrap()
        .used;
    w.set_quota(1).await;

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
    assert_eq!(
        w.server
            .records_db()
            .site_usage(NodeId(w.site))
            .await
            .unwrap()
            .used,
        before,
        "list-bin commits and purge neither reserve nor return quota"
    );
}

#[tokio::test]
async fn restored_and_redeleted_item_is_not_purged_at_its_old_deadline() {
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let saved = w.add("A new deletion").await;
    let item = Uuid::parse_str(saved["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        w.delete(item, saved["version"].as_str().unwrap()).await.0,
        StatusCode::NO_CONTENT
    );
    let now = OffsetDateTime::now_utc();
    w.set_deleted_at(item, now - Duration::days(94)).await;
    let selected = w
        .server
        .records_db()
        .due_list_items(now)
        .await
        .unwrap()
        .into_iter()
        .find(|due| due.list == w.list && due.item == item)
        .unwrap();

    let (status, restored) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{item}/restore", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(
        w.delete(item, restored["version"].as_str().unwrap())
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &w.server,
            &w.root,
            Method::POST,
            &format!("/api/lists/{}/bin/{item}/second-stage", w.list),
            None,
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let current = w
        .server
        .records_db()
        .list_bin_item(w.list, item)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(current.version, selected.version);
    assert_ne!(current.deleted_at, selected.deleted_at);

    let state = w.server.app_state().await;
    assert_eq!(server::lists::items::purge_due(&state, now).await, 0);
    assert!(
        w.server
            .store()
            .read_item(w.list, item)
            .unwrap()
            .unwrap()
            .purged
            .is_none()
    );
}

#[tokio::test]
async fn restore_unique_refusal_names_the_column() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::with_unique_title(true).await;
    let first = w.add("Taken").await;
    let first_id = Uuid::parse_str(first["item"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        w.delete(first_id, first["version"].as_str().unwrap())
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    w.add("Taken").await;

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        &format!("/api/lists/{}/bin/{first_id}/restore", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_value");
    assert_eq!(body["column"], w.title.to_string());
    assert_eq!(body["reason"], "That value is already used.");
}

#[tokio::test]
async fn unknown_history_restore_and_version_are_404() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let saved = w.add("Known").await;
    let unknown = Uuid::new_v4();
    let version = saved["version"].as_str().unwrap();

    for (method, path, body) in [
        (
            Method::POST,
            format!("/api/lists/{}/items/{unknown}/restore", w.list),
            Some(json!({ "from": version, "version": version })),
        ),
        (
            Method::GET,
            format!("/api/lists/{}/items/{unknown}/versions/{version}", w.list),
            None,
        ),
    ] {
        let (status, response) = call(&w.server, &w.root, method, &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{response}");
    }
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
