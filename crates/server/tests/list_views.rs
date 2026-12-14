//! Shared and personal list views, and filtered list queries over their generated tables.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::time::Duration;

use common::{Site, StoppableServer, TestServer, TestUser, spawn_server};
use records::test_support::TestDb;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

static DATABASE_WIDE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

async fn answer(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let text = response.text().await.unwrap();
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    (status, body)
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
    answer(request.send().await.unwrap()).await
}

async fn grant(server: &Site, root: &TestUser, list: Uuid, user: &TestUser, role: &str) {
    let (status, body) = call(
        server,
        root,
        Method::PUT,
        &format!("/api/nodes/{list}/access"),
        Some(json!({ "email": user.email, "role": role })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

fn field(column: Uuid) -> Value {
    json!({
        "column": column, "required": false, "hidden": false, "default": null,
        "read_only": false, "indexed": false, "unique": false
    })
}

fn view(id: Uuid, name: &str, columns: &[Uuid]) -> Value {
    json!({
        "id": id,
        "name": name,
        "parent": null,
        "columns": columns.iter().map(|column| json!({
            "column": column, "width": null
        })).collect::<Vec<_>>(),
        "filters": [],
        "sort": [],
        "page_size": 25,
        "mode": "table",
        "kanban": null,
        "pinned": []
    })
}

struct World {
    server: TestServer,
    root: TestUser,
    list: Uuid,
    content_type: Uuid,
    status: Uuid,
    supplier: Uuid,
    order_date: Uuid,
    tags: Uuid,
}

struct Shape {
    root: TestUser,
    list: Uuid,
    content_type: Uuid,
    status: Uuid,
    supplier: Uuid,
    order_date: Uuid,
    tags: Uuid,
}

async fn setup(server: &Site) -> Shape {
    let root = server.admin("Root").await;
    let (status_code, site) = call(
        server,
        &root,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Team" })),
    )
    .await;
    assert_eq!(status_code, StatusCode::CREATED, "{site}");
    let site = Uuid::parse_str(site["id"].as_str().unwrap()).unwrap();
    let status = Uuid::new_v4();
    let supplier = Uuid::new_v4();
    let order_date = Uuid::new_v4();
    let tags = Uuid::new_v4();
    for (id, name, kind) in [
        (
            status,
            "Status",
            json!({
                "kind": "choice", "multiple": false,
                "choices": [
                    { "value": "Open", "colour": null },
                    { "value": "Closed", "colour": null }
                ]
            }),
        ),
        (
            supplier,
            "Supplier",
            json!({ "kind": "text", "multiline": false, "max_length": 255 }),
        ),
        (
            order_date,
            "Order date",
            json!({ "kind": "date", "time": false }),
        ),
        (
            tags,
            "Tags",
            json!({
                "kind": "choice", "multiple": true,
                "choices": [
                    { "value": "Urgent", "colour": null },
                    { "value": "Normal", "colour": null }
                ]
            }),
        ),
    ] {
        let (status_code, body) = call(
            server,
            &root,
            Method::POST,
            "/api/columns",
            Some(json!({
                "id": id, "name": name, "description": "", "group": "General", "kind": kind
            })),
        )
        .await;
        assert_eq!(status_code, StatusCode::CREATED, "{body}");
    }
    let content_type = Uuid::new_v4();
    let (status_code, body) = call(
        server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type, "name": "Purchase order", "description": "",
            "parent": null,
            "fields": [field(status), field(supplier), field(order_date), field(tags)],
            "groups": [], "changes": []
        })),
    )
    .await;
    assert_eq!(status_code, StatusCode::CREATED, "{body}");
    let (status_code, body) = call(
        server,
        &root,
        Method::POST,
        &format!("/api/sites/{site}/lists"),
        Some(json!({ "name": "Orders", "type": content_type, "description": "" })),
    )
    .await;
    assert_eq!(status_code, StatusCode::CREATED, "{body}");
    let list = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();
    Shape {
        root,
        list,
        content_type,
        status,
        supplier,
        order_date,
        tags,
    }
}

impl World {
    async fn new() -> Self {
        let server = spawn_server().await;
        let shape = setup(&server).await;
        Self {
            server,
            root: shape.root,
            list: shape.list,
            content_type: shape.content_type,
            status: shape.status,
            supplier: shape.supplier,
            order_date: shape.order_date,
            tags: shape.tags,
        }
    }

    async fn add(&self, status: &str, supplier: &str, date: &str) -> Value {
        let (status_code, body) = call(
            &self.server,
            &self.root,
            Method::POST,
            &format!("/api/lists/{}/items", self.list),
            Some(json!({
                "values": {
                    (self.status.to_string()): status,
                    (self.supplier.to_string()): supplier,
                    (self.order_date.to_string()): date
                },
                "groups": {}
            })),
        )
        .await;
        assert_eq!(status_code, StatusCode::CREATED, "{body}");
        body
    }

    async fn save_shared(&self, body: Value, version: u32) -> Value {
        let id = body["id"].as_str().unwrap();
        let (status, answer) = call(
            &self.server,
            &self.root,
            Method::PUT,
            &format!("/api/lists/{}/views/shared/{id}", self.list),
            Some(json!({ "view": body, "views_version": version })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    async fn query(&self, body: Value) -> (StatusCode, Value) {
        call(
            &self.server,
            &self.root,
            Method::POST,
            &format!("/api/lists/{}/query", self.list),
            Some(body),
        )
        .await
    }
}

#[tokio::test]
async fn views_are_read_once_per_tip() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let before = w.server.state().await.list_cache_stats_for_tests();

    let (status, first) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/views", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, queried) = w.query(json!({})).await;
    assert_eq!(status, StatusCode::OK, "{queried}");
    let one_tip = w.server.state().await.list_cache_stats_for_tests();
    assert_eq!(one_tip.view_reads, before.view_reads + 1);

    let id = Uuid::new_v4();
    w.save_shared(view(id, "Shared", &[w.status]), 0).await;
    let (status, second) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/views", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let (status, queried) = w.query(json!({ "view": id })).await;
    assert_eq!(status, StatusCode::OK, "{queried}");
    let two_tips = w.server.state().await.list_cache_stats_for_tests();
    assert_eq!(two_tips.view_reads, before.view_reads + 2);
}

#[tokio::test]
async fn status_and_relative_date_sorted_by_supplier_then_date() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let year = OffsetDateTime::now_utc().year();
    w.add("Open", "Acme", &format!("{year}-02-01")).await;
    w.add("Open", "Acme", &format!("{year}-11-01")).await;
    w.add("Open", "Bravo", &format!("{year}-06-01")).await;
    w.add("Closed", "Ahead", &format!("{year}-12-01")).await;
    let id = Uuid::new_v4();
    let mut saved = view(id, "Open this year", &[w.status, w.supplier, w.order_date]);
    saved["filters"] = json!([
        { "column": w.status, "condition": { "op": "any_of", "values": ["Open"] } },
        { "column": w.order_date, "condition": { "op": "relative", "period": "this_year" } }
    ]);
    saved["sort"] = json!([
        { "column": w.supplier, "descending": false },
        { "column": w.order_date, "descending": true }
    ]);
    w.save_shared(saved, 0).await;

    let (status, result) = w
        .query(json!({ "view": id, "offset": 0, "limit": 25, "tz": "UTC" }))
        .await;

    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["total"], 3);
    assert_eq!(result["dropped"], 0);
    let rows = result["items"].as_array().unwrap();
    assert_eq!(rows[0]["values"][w.supplier.to_string()], "Acme");
    assert_eq!(
        rows[0]["values"][w.order_date.to_string()],
        format!("{year}-11-01")
    );
    assert_eq!(rows[1]["values"][w.supplier.to_string()], "Acme");
    assert_eq!(
        rows[1]["values"][w.order_date.to_string()],
        format!("{year}-02-01")
    );
    assert_eq!(rows[2]["values"][w.supplier.to_string()], "Bravo");
}

#[tokio::test]
async fn query_rows_carry_version() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let created = w.add("Open", "Before", "2026-01-01").await;
    let item = created["item"]["id"].as_str().unwrap();
    let path = format!("/api/lists/{}/items/{item}", w.list);
    let (query_status, query) = w
        .query(json!({ "offset": 0, "limit": 25, "tz": "UTC" }))
        .await;
    assert_eq!(query_status, StatusCode::OK, "{query}");
    let row = query["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == item)
        .unwrap();
    let query_version = row["version"].clone();

    let (get_status, current) = call(&w.server, &w.root, Method::GET, &path, None).await;
    assert_eq!(get_status, StatusCode::OK, "{current}");
    assert_eq!(query_version, current["version"]);

    let (save_status, saved) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &path,
        Some(json!({
            "values": { (w.supplier.to_string()): "Current" },
            "version": current["version"]
        })),
    )
    .await;
    assert_eq!(save_status, StatusCode::OK, "{saved}");

    let (stale_status, stale) = call(
        &w.server,
        &w.root,
        Method::PATCH,
        &path,
        Some(json!({
            "values": { (w.supplier.to_string()): "Stale" },
            "version": query_version
        })),
    )
    .await;
    assert_eq!(stale_status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["error"], "item_changed");
    assert_eq!(stale["version"], saved["version"]);
}

#[tokio::test]
async fn shared_view_needs_manage_site() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let viewer = w.server.user("Viewer").await;
    grant(&w.server, &w.root, w.list, &viewer, "viewer").await;
    let id = Uuid::new_v4();

    let (status, body) = call(
        &w.server,
        &viewer,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{id}", w.list),
        Some(json!({ "view": view(id, "Shared", &[w.status]), "views_version": 0 })),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
}

#[tokio::test]
async fn shared_view_is_versioned_in_git() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let item = w.add("Open", "Acme", "2026-01-01").await;
    let item = Uuid::parse_str(item["item"]["id"].as_str().unwrap()).unwrap();
    let store = w.server.store();
    let tip_before = store.list_tip(w.list).unwrap().unwrap();
    let history_before = store.item_history(w.list, item, None, 100).unwrap();
    let id = Uuid::new_v4();

    w.save_shared(view(id, "Shared", &[w.status]), 0).await;

    let tip_after = store.list_tip(w.list).unwrap().unwrap();
    let record = store.read_list_record(w.list).unwrap().unwrap();
    let history_after = store.item_history(w.list, item, None, 100).unwrap();
    assert_ne!(tip_after, tip_before);
    assert_eq!(record.views.len(), 1);
    assert_eq!(record.views[0].id, id);
    assert_eq!(record.views_version, 1);
    assert_eq!(history_after, history_before);
    let events = w
        .server
        .records_db()
        .events_of_kind("list.views.changed")
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].detail, json!({ "list": w.list, "views": 1 }));
}

#[tokio::test]
async fn stale_views_version_is_409() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let first = Uuid::new_v4();
    w.save_shared(view(first, "First", &[w.status]), 0).await;
    let second = Uuid::new_v4();

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{second}", w.list),
        Some(json!({
            "view": view(second, "Second", &[w.status]),
            "views_version": 0
        })),
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "views_changed");
    assert_eq!(body["views_version"], 1);
    assert_eq!(body["shared"].as_array().unwrap().len(), 1);
    assert_eq!(body["shared"][0]["id"], first.to_string());
}

#[tokio::test]
async fn personal_views_are_private() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let ann = w.server.user("Ann").await;
    let bob = w.server.user("Bob").await;
    grant(&w.server, &w.root, w.list, &ann, "viewer").await;
    grant(&w.server, &w.root, w.list, &bob, "viewer").await;
    let client_id = Uuid::new_v4();
    let (status, saved) = call(
        &w.server,
        &ann,
        Method::PUT,
        &format!("/api/lists/{}/views/personal/{client_id}", w.list),
        Some(json!({ "view": view(client_id, "Mine", &[w.status]) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_ne!(saved["view"]["id"], client_id.to_string());
    assert_eq!(saved["version"], 1);

    let (status, ann_views) = call(
        &w.server,
        &ann,
        Method::GET,
        &format!("/api/lists/{}/views", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ann_views}");
    assert_eq!(ann_views["personal"].as_array().unwrap().len(), 1);
    let (status, bob_views) = call(
        &w.server,
        &bob,
        Method::GET,
        &format!("/api/lists/{}/views", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bob_views}");
    assert!(bob_views["personal"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn view_survives_a_removed_column() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    w.add("Open", "Acme", "2026-01-01").await;
    let id = Uuid::new_v4();
    let mut saved = view(id, "By supplier", &[w.status, w.supplier, w.order_date]);
    saved["filters"] = json!([{
        "column": w.supplier,
        "condition": { "op": "contains", "text": "Acme" }
    }]);
    saved["sort"] = json!([{ "column": w.supplier, "descending": false }]);
    w.save_shared(saved, 0).await;
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1,
            "fields": [field(w.status), field(w.order_date)],
            "groups": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, result) = w
        .query(json!({ "view": id, "offset": 0, "limit": 25, "tz": "UTC" }))
        .await;

    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["dropped"], 2);
    assert_eq!(result["total"], 1);
}

#[tokio::test]
async fn deleting_the_default_view_clears_it() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    w.save_shared(view(id, "Default", &[w.status]), 0).await;
    let personal_id = Uuid::new_v4();
    let mut personal = view(personal_id, "From default", &[w.status]);
    personal["parent"] = json!(id);
    let (status, personal_answer) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/personal/{personal_id}", w.list),
        Some(json!({ "view": personal })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{personal_answer}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/default-view", w.list),
        Some(json!({ "view": id, "views_version": 1 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["views_version"], 2);
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::DELETE,
        &format!("/api/lists/{}/views/shared/{id}?views_version=2", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::GET,
        &format!("/api/lists/{}/views", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["default_view"], Value::Null);
    assert!(body["shared"].as_array().unwrap().is_empty());
    assert_eq!(body["views_version"], 3);
    assert_eq!(body["personal"][0]["view"]["parent"], Value::Null);
    assert_eq!(body["personal"][0]["version"], 2);
}

#[tokio::test]
async fn views_of_an_unseen_list_are_not_found() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let user = w.server.user("No view").await;

    let (status, body) = call(
        &w.server,
        &user,
        Method::GET,
        &format!("/api/lists/{}/items", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "not_found");

    let (status, body) = call(
        &w.server,
        &user,
        Method::GET,
        &format!("/api/lists/{}/views", w.list),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "not_found");
}

#[tokio::test]
async fn viewer_cannot_save_shared_view() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let viewer = w.server.user("Viewer").await;
    grant(&w.server, &w.root, w.list, &viewer, "viewer").await;

    let (status, body) = call(
        &w.server,
        &viewer,
        Method::GET,
        &format!("/api/lists/{}/views", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let id = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &viewer,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{id}", w.list),
        Some(json!({
            "view": view(id, "Viewer's view", &[w.status]),
            "views_version": 0
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
}

#[tokio::test]
async fn invalid_time_zone_is_422() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;

    let (status, body) = w
        .query(json!({ "offset": 0, "limit": 25, "tz": "Mars/Olympus" }))
        .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_time_zone");
}

#[tokio::test]
async fn filter_on_unknown_column_is_422() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let unknown = Uuid::new_v4();

    let (status, body) = w
        .query(json!({
            "filters": [{
                "column": unknown,
                "condition": { "op": "contains", "text": "x" }
            }],
            "offset": 0, "limit": 25, "tz": "UTC"
        }))
        .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_view");
    assert_eq!(body["column"], unknown.to_string());
}

#[tokio::test]
async fn views_survive_start_up_repair() {
    let _exclusive = DATABASE_WIDE.write().await;
    let data_dir = tempfile::tempdir().unwrap();
    let db = TestDb::create().await;
    let mut server = StoppableServer::start(data_dir.path(), &db, |_| {});
    server.state().await;
    let shape = setup(&server).await;
    let id = Uuid::new_v4();
    let mut saved = view(id, "Open", &[shape.status]);
    saved["filters"] = json!([{
        "column": shape.status,
        "condition": { "op": "any_of", "values": ["Open"] }
    }]);
    let (status, body) = call(
        &server,
        &shape.root,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{id}", shape.list),
        Some(json!({ "view": saved, "views_version": 0 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &server,
        &shape.root,
        Method::POST,
        &format!("/api/lists/{}/items", shape.list),
        Some(json!({
            "values": {
                (shape.status.to_string()): "Open",
                (shape.supplier.to_string()): "Acme",
                (shape.order_date.to_string()): "2026-01-01"
            },
            "groups": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let query = json!({ "view": id, "offset": 0, "limit": 25, "tz": "UTC" });
    let (status, before) = call(
        &server,
        &shape.root,
        Method::POST,
        &format!("/api/lists/{}/query", shape.list),
        Some(query.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{before}");
    let map = server.records_db().list_map(shape.list).await.unwrap();
    server.stop();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop table {} cascade",
        records::item_table(map.table_no)
    )))
    .execute(db.db.test_pool())
    .await
    .unwrap();
    server = StoppableServer::start(data_dir.path(), &db, |_| {});
    server.state().await;

    let (status, after) = call(
        &server,
        &shape.root,
        Method::POST,
        &format!("/api/lists/{}/query", shape.list),
        Some(query),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after, before);
    let record = revisions::RevisionStore::open(&server::library_path(data_dir.path()))
        .unwrap()
        .read_list_record(shape.list)
        .unwrap()
        .unwrap();
    assert_eq!(record.views.len(), 1);
    assert_eq!(record.views[0].id, id);
}

#[tokio::test]
async fn missing_personal_update_is_404() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let missing = Uuid::new_v4();

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/personal/{missing}", w.list),
        Some(json!({
            "view": view(missing, "Missing", &[w.status]),
            "version": 1
        })),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "not_found");
}

#[tokio::test]
async fn view_routes_validate_shape_name_and_paging() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let mut bad_shape = view(id, "Bad shape", &[w.status]);
    bad_shape["page_size"] = json!(30);
    for (method, path, body) in [
        (
            Method::PUT,
            format!("/api/lists/{}/views/shared/{id}", w.list),
            json!({ "view": bad_shape.clone(), "views_version": 0 }),
        ),
        (
            Method::PUT,
            format!("/api/lists/{}/views/personal/{id}", w.list),
            json!({ "view": bad_shape }),
        ),
    ] {
        let (status, answer) = call(&w.server, &w.root, method, &path, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"], "invalid_view");
    }
    let bad_name = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{bad_name}", w.list),
        Some(json!({
            "view": view(bad_name, "bad/name", &[w.status]),
            "views_version": 0
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_view");
    let missing = Uuid::new_v4();
    let missing_id = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{missing_id}", w.list),
        Some(json!({
            "view": view(missing_id, "Missing column", &[missing]),
            "views_version": 0
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_view");
    assert_eq!(body["column"], missing.to_string());
    for body in [
        json!({ "offset": -1, "limit": 25, "tz": "UTC" }),
        json!({ "offset": 0, "limit": 0, "tz": "UTC" }),
        json!({ "offset": 0, "limit": 201, "tz": "UTC" }),
    ] {
        let (status, answer) = w.query(body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"], "invalid_view");
    }
}

#[tokio::test]
async fn query_fit_errors_are_422_with_column() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let cases = [
        (
            json!({
                "filters": [{
                    "column": w.status,
                    "condition": { "op": "contains", "text": "Open" }
                }],
                "offset": 0, "limit": 25, "tz": "UTC"
            }),
            w.status,
        ),
        (
            json!({
                "sort": [{ "column": w.tags, "descending": false }],
                "offset": 0, "limit": 25, "tz": "UTC"
            }),
            w.tags,
        ),
    ];
    for (request, column) in cases {
        let (status, body) = w.query(request).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "invalid_view");
        assert_eq!(body["column"], column.to_string());
    }
}

#[tokio::test]
async fn saved_date_range_bounds_are_checked() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    for (from, to) in [
        (json!("tomorrow"), json!(null)),
        (json!(null), json!("2026-12-05T10:30:00")),
        (json!("2026-12-01"), json!("")),
    ] {
        let id = Uuid::new_v4();
        let mut bad = view(id, "Bad range", &[w.order_date]);
        bad["filters"] = json!([{
            "column": w.order_date,
            "condition": { "op": "between", "from": from, "to": to }
        }]);
        for (method, path, body) in [
            (
                Method::PUT,
                format!("/api/lists/{}/views/shared/{id}", w.list),
                json!({ "view": bad.clone(), "views_version": 0 }),
            ),
            (
                Method::PUT,
                format!("/api/lists/{}/views/personal/{id}", w.list),
                json!({ "view": bad.clone() }),
            ),
            (
                Method::POST,
                format!("/api/lists/{}/query", w.list),
                json!({ "filters": bad["filters"].clone(), "tz": "UTC" }),
            ),
        ] {
            let (status, answer) = call(&w.server, &w.root, method, &path, Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {answer}");
            assert_eq!(answer["error"], "invalid_view", "{path}: {answer}");
            assert_eq!(
                answer["column"],
                w.order_date.to_string(),
                "{path}: {answer}"
            );
        }
    }

    let id = Uuid::new_v4();
    let mut good = view(id, "Good range", &[w.order_date]);
    good["filters"] = json!([{
        "column": w.order_date,
        "condition": { "op": "between", "from": "2026-12-01", "to": "2026-12-31T23:00:00+13:00" }
    }]);
    w.save_shared(good, 0).await;
    let (status, result) = w.query(json!({ "view": id, "tz": "UTC" })).await;
    assert_eq!(status, StatusCode::OK, "{result}");
}

/// The fingerprint of a view as the page holds it.
fn fingerprint(view: &Value) -> String {
    serde_json::from_value::<revisions::ViewRecord>(view.clone())
        .unwrap()
        .fingerprint()
}

/// An automatic copy of `shared`, as the page sends it.
fn copy_of(shared: &Value) -> Value {
    let mut copy = shared.clone();
    copy["id"] = json!(Uuid::new_v4());
    copy["parent"] = shared["id"].clone();
    copy["auto"] = json!(true);
    copy["base"] = json!(fingerprint(shared));
    copy
}

impl World {
    async fn views(&self, user: &TestUser) -> Value {
        let (status, body) = call(
            &self.server,
            user,
            Method::GET,
            &format!("/api/lists/{}/views", self.list),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Stores a personal view as it is, as one saved before a limit was.
    async fn store_unchecked(&self, view: &Value) {
        self.server
            .records_db()
            .create_personal_view(
                self.list,
                self.root.id,
                &serde_json::from_value(view.clone()).unwrap(),
            )
            .await
            .unwrap();
    }

    async fn put_personal(
        &self,
        user: &TestUser,
        view: &Value,
        version: Option<i64>,
    ) -> (StatusCode, Value) {
        let id = view["id"].as_str().unwrap();
        let mut body = json!({ "view": view });
        if let Some(version) = version {
            body["version"] = json!(version);
        }
        call(
            &self.server,
            user,
            Method::PUT,
            &format!("/api/lists/{}/views/personal/{id}", self.list),
            Some(body),
        )
        .await
    }

    /// Publishes `view` over the shared view `id`, with a `views_version` that is never right.
    async fn publish(&self, id: Uuid, view: &Value, base: &str) -> (StatusCode, Value) {
        call(
            &self.server,
            &self.root,
            Method::PUT,
            &format!("/api/lists/{}/views/shared/{id}", self.list),
            Some(json!({ "view": view, "base": base, "views_version": 999 })),
        )
        .await
    }
}

#[tokio::test]
async fn a_copy_never_changes_the_shared_view() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let shared = w
        .save_shared(view(Uuid::new_v4(), "Open", &[w.status, w.supplier]), 0)
        .await["view"]
        .clone();
    let tip = w.server.store().list_tip(w.list).unwrap();

    let mut copy = copy_of(&shared);
    copy["page_size"] = json!(50);
    let (status, created) = w.put_personal(&w.root, &copy, None).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["version"], 1);
    assert_eq!(created["view"]["auto"], true);
    assert_eq!(created["view"]["name"], "Open");
    assert_eq!(created["view"]["parent"], shared["id"]);
    assert_eq!(created["view"]["base"], fingerprint(&shared));

    // A second create is told which copy to save to.
    let (status, body) = w.put_personal(&w.root, &copy_of(&shared), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "copy_exists");
    assert_eq!(body["view"], created["view"]);
    assert_eq!(body["version"], 1);

    let mut changed = created["view"].clone();
    changed["page_size"] = json!(100);
    changed["auto"] = json!(false);
    changed["parent"] = json!(null);
    let (status, saved) = w.put_personal(&w.root, &changed, Some(1)).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["version"], 2);
    assert_eq!(saved["view"]["page_size"], 100);
    assert_eq!(saved["view"]["auto"], true);
    assert_eq!(saved["view"]["parent"], shared["id"]);

    let views = w.views(&w.root).await;
    assert_eq!(views["shared"], json!([shared]));
    assert_eq!(views["views_version"], 1);
    assert_eq!(views["personal"], json!([saved]));
    assert_eq!(w.server.store().list_tip(w.list).unwrap(), tip);
}

#[tokio::test]
async fn publishing_over_a_newer_view_is_409() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let first = w.save_shared(view(id, "Open", &[w.status]), 0).await["view"].clone();
    let mut newer = first.clone();
    newer["page_size"] = json!(50);
    w.save_shared(newer.clone(), 1).await;
    let mut mine = copy_of(&first);
    mine["page_size"] = json!(100);

    let (status, body) = w.publish(id, &mine, &fingerprint(&first)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        json!({
            "error": "shared_view_changed",
            "shared": [newer.clone()],
            "default_view": null,
            "views_version": 2
        })
    );

    // Having seen the newer one, the manager publishes theirs anyway.
    let (status, body) = w.publish(id, &mine, &fingerprint(&newer)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["view"]["page_size"], 100);
    assert_eq!(body["views_version"], 3);

    // A base that is null is no base, so the version counts as before.
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/views/shared/{id}", w.list),
        Some(json!({ "view": mine, "base": null, "views_version": 2 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "views_changed");
}

#[tokio::test]
async fn publishing_a_deleted_view_is_409() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let unsaved = view(id, "Open", &[w.status]);

    let (status, body) = w.publish(id, &unsaved, &fingerprint(&unsaved)).await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "shared_view_changed");
    assert_eq!(body["shared"], json!([]));
    assert_eq!(body["views_version"], 0);
    assert_eq!(w.views(&w.root).await["shared"], json!([]));
}

#[tokio::test]
async fn publishing_ignores_other_shared_views() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let first = w.save_shared(view(id, "Open", &[w.status]), 0).await["view"].clone();
    let other = w
        .save_shared(view(Uuid::new_v4(), "Other", &[w.supplier]), 1)
        .await["view"]
        .clone();
    let mut mine = copy_of(&first);
    mine["page_size"] = json!(50);

    let (status, body) = w.publish(id, &mine, &fingerprint(&first)).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["views_version"], 3);
    assert_eq!(
        w.views(&w.root).await["shared"],
        json!([body["view"], other])
    );
}

#[tokio::test]
async fn two_managers_cannot_both_publish_over_one_view() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let first = w.save_shared(view(id, "Open", &[w.status]), 0).await["view"].clone();
    let base = fingerprint(&first);
    let mut one = copy_of(&first);
    one["page_size"] = json!(50);
    let mut two = copy_of(&first);
    two["page_size"] = json!(100);

    let (one, two) = tokio::join!(w.publish(id, &one, &base), w.publish(id, &two, &base));

    let (won, lost) = if one.0 == StatusCode::OK {
        (one, two)
    } else {
        (two, one)
    };
    assert_eq!(won.0, StatusCode::OK, "{}", won.1);
    assert_eq!(lost.0, StatusCode::CONFLICT, "{}", lost.1);
    assert_eq!(lost.1["error"], "shared_view_changed");
    assert_eq!(lost.1["shared"], json!([won.1["view"]]));
}

#[tokio::test]
async fn published_view_has_no_copy_marks() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let first = w.save_shared(view(id, "Open", &[w.status]), 0).await["view"].clone();

    let mut mine = copy_of(&first);
    mine["page_size"] = json!(50);
    let (status, published) = w.publish(id, &mine, &fingerprint(&first)).await;
    assert_eq!(status, StatusCode::OK, "{published}");
    // A plain save loses the marks as well.
    let plain = w
        .save_shared(
            copy_of(&first),
            published["views_version"].as_u64().unwrap() as u32,
        )
        .await;

    for answer in [&published, &plain] {
        let saved = answer["view"].as_object().unwrap();
        assert_eq!(saved["parent"], Value::Null);
        assert!(!saved.contains_key("auto"), "{answer}");
        assert!(!saved.contains_key("base"), "{answer}");
    }
    assert_eq!(published["view"]["id"], id.to_string());
    let record = w.server.store().read_list_record(w.list).unwrap().unwrap();
    assert_eq!(record.views.len(), 2);
    for saved in &record.views {
        assert!(!saved.auto);
        assert_eq!(saved.base, None);
        assert_eq!(saved.parent, None);
    }
}

#[tokio::test]
async fn query_uses_the_pins_sent() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let mut items = Vec::new();
    for supplier in ["Acme", "Bravo", "Clark"] {
        items.push(w.add("Open", supplier, "2026-01-01").await["item"]["id"].clone());
    }
    let id = Uuid::new_v4();
    let mut saved = view(id, "Pinned", &[w.supplier]);
    saved["pinned"] = json!([items[0]]);
    w.save_shared(saved, 0).await;
    let pinned = |answer: &Value| {
        answer["pinned"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].clone())
            .collect::<Vec<_>>()
    };

    for (body, expected) in [
        (json!({ "view": id }), vec![items[0].clone()]),
        (
            json!({ "view": id, "pinned": [items[2], items[1]] }),
            vec![items[2].clone(), items[1].clone()],
        ),
        (json!({ "view": id, "pinned": [] }), vec![]),
        (json!({ "pinned": [items[1]] }), vec![items[1].clone()]),
    ] {
        let (status, answer) = w.query(body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(pinned(&answer), expected, "{body}");
        assert_eq!(answer["total"], 3 - expected.len(), "{body}");
    }

    let ids = |count: usize| (0..count).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
    let (status, answer) = w.query(json!({ "pinned": ids(50) })).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, answer) = w.query(json!({ "pinned": ids(51) })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert_eq!(answer["error"], "invalid_view");
}

#[tokio::test]
async fn a_view_with_200_ids_in_ten_filters_saves_and_queries() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let people = (0..10).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
    for (number, id) in people.iter().enumerate() {
        let (status, body) = call(
            &w.server,
            &w.root,
            Method::POST,
            "/api/columns",
            Some(json!({
                "id": id, "name": format!("Person {number}"), "description": "",
                "group": "General",
                "kind": { "kind": "person", "multiple": false, "groups": false }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let fields = [w.status, w.supplier, w.order_date, w.tags]
        .iter()
        .chain(&people)
        .map(|column| field(*column))
        .collect::<Vec<_>>();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1,
            "fields": fields,
            "groups": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let filters = people
        .iter()
        .map(|column| {
            json!({
                "column": column,
                "condition": {
                    "op": "any_of_ids",
                    "ids": (0..200).map(|_| Uuid::new_v4()).collect::<Vec<_>>()
                }
            })
        })
        .collect::<Vec<_>>();
    let id = Uuid::new_v4();
    let mut large = view(id, "Large", &[w.status]);
    large["filters"] = json!(filters);

    let shared = w.save_shared(large.clone(), 0).await;
    assert_eq!(shared["view"], large);
    let (status, copy) = w.put_personal(&w.root, &copy_of(&large), None).await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    assert_eq!(copy["view"]["filters"], large["filters"]);
    for body in [json!({ "view": id }), json!({ "filters": filters })] {
        let (status, answer) = w.query(body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["total"], 0);
    }
}

#[tokio::test]
async fn only_view_saves_and_queries_take_large_bodies() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let padded = |size: usize| json!({ "padding": "x".repeat(size) });
    let large_routes = [
        (
            Method::PUT,
            format!("/api/lists/{}/views/shared/{id}", w.list),
        ),
        (
            Method::PUT,
            format!("/api/lists/{}/views/personal/{id}", w.list),
        ),
        (Method::POST, format!("/api/lists/{}/query", w.list)),
    ];
    for (method, path) in large_routes {
        // Read in full, then refused for what it holds.
        let (status, body) = call(
            &w.server,
            &w.root,
            method.clone(),
            &path,
            Some(padded(1_900_000)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        // The server may close the connection before the whole body is sent.
        let refused = w
            .server
            .http(Some(&w.root))
            .request(method, w.server.url(&path))
            .json(&padded(2 * 1024 * 1024))
            .send()
            .await;
        if let Ok(response) = refused {
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        }
    }
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/lists/{}/default-view", w.list),
        Some(padded(20_000)),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
}

#[tokio::test]
async fn viewer_can_save_a_copy() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let viewer = w.server.user("Viewer").await;
    grant(&w.server, &w.root, w.list, &viewer, "viewer").await;
    let shared = w
        .save_shared(view(Uuid::new_v4(), "Open", &[w.status]), 0)
        .await["view"]
        .clone();

    let (status, copy) = w.put_personal(&viewer, &copy_of(&shared), None).await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    assert_eq!(copy["view"]["auto"], true);
    let mut changed = copy["view"].clone();
    changed["page_size"] = json!(50);
    changed["base"] = json!("0123456789abcdef0123456789abcdef");
    let (status, saved) = w.put_personal(&viewer, &changed, Some(1)).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved, json!({ "view": changed, "version": 2 }));
    assert_eq!(w.views(&viewer).await["personal"], json!([saved]));
    assert_eq!(w.views(&w.root).await["personal"], json!([]));
}

#[tokio::test]
async fn a_copy_of_a_deleted_shared_view_is_an_ordinary_view() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let (status, taken) = w
        .put_personal(&w.root, &view(Uuid::new_v4(), "Open", &[w.status]), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{taken}");
    let never_saved = view(Uuid::new_v4(), "Open", &[w.status]);

    let (status, body) = w.put_personal(&w.root, &copy_of(&never_saved), None).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let mut expected = view(Uuid::nil(), "Open (mine)", &[w.status]);
    expected["id"] = body["view"]["id"].clone();
    assert_eq!(body, json!({ "view": expected, "version": 1 }));
    // The personal view made on purpose keeps the plain rule about names.
    let (status, body) = w
        .put_personal(&w.root, &view(Uuid::new_v4(), "Open", &[w.status]), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "name_taken");
}

#[tokio::test]
async fn a_copy_left_by_a_halted_delete_reads_as_an_ordinary_view() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    // What a delete leaves when it stops between the shared record and people's copies.
    let left: revisions::ViewRecord =
        serde_json::from_value(copy_of(&view(Uuid::new_v4(), "Open", &[w.status]))).unwrap();
    w.server
        .records_db()
        .create_personal_view(w.list, w.root.id, &left)
        .await
        .unwrap();
    let mut expected = view(left.id, "Open", &[w.status]);

    let views = w.views(&w.root).await;
    assert_eq!(
        views["personal"],
        json!([{ "view": expected.clone(), "version": 1 }])
    );

    expected["page_size"] = json!(50);
    let (status, saved) = w.put_personal(&w.root, &expected, Some(1)).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved, json!({ "view": expected, "version": 2 }));
    let stored = w
        .server
        .records_db()
        .personal_views(w.list, w.root.id)
        .await
        .unwrap();
    assert_eq!(stored, vec![(serde_json::from_value(expected).unwrap(), 2)]);
}

impl World {
    /// Sends a request that the test keeps the server from finishing, and goes away.
    async fn abandon(&self, method: Method, path: &str, body: Option<Value>) {
        let mut request = self
            .server
            .http(Some(&self.root))
            .request(method, self.server.url(path))
            .timeout(Duration::from_secs(2));
        if let Some(body) = body {
            request = request.json(&body);
        }
        assert!(request.send().await.unwrap_err().is_timeout());
        // Time for the server to notice that the connection has closed.
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    /// Waits until the server has recorded `count` changes of shared views.
    async fn wait_for_view_events(&self, count: usize) {
        let db = self.server.records_db();
        for _ in 0..50 {
            if db.events_of_kind("list.views.changed").await.unwrap().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the change of shared views was never recorded");
    }

    async fn personal(&self) -> Vec<(revisions::ViewRecord, i32)> {
        self.server
            .records_db()
            .personal_views(self.list, self.root.id)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn an_abandoned_delete_still_frees_the_copies() {
    // Index builds in other tests would wait for the transaction held open here.
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let shared = w.save_shared(view(id, "Open", &[w.status]), 0).await["view"].clone();
    let (status, copy) = w.put_personal(&w.root, &copy_of(&shared), None).await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    let db = w.server.records_db();
    let mut blocker = db.test_pool().begin().await.unwrap();
    sqlx::query("select id from list_personal_views where list_id = $1 for update")
        .bind(w.list)
        .execute(&mut *blocker)
        .await
        .unwrap();

    w.abandon(
        Method::DELETE,
        &format!("/api/lists/{}/views/shared/{id}?views_version=1", w.list),
        None,
    )
    .await;
    blocker.commit().await.unwrap();

    // The save was the first change. The delete records its own after freeing the copies.
    w.wait_for_view_events(2).await;
    let personal = w.personal().await;
    assert!(!personal[0].0.auto);
    assert_eq!(personal[0].0.parent, None);
}

#[tokio::test]
async fn an_abandoned_save_keeps_the_list_locked_until_it_ends() {
    // Index builds in other tests would wait for the transaction held open here.
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let db = w.server.records_db();
    let mut blocker = db.test_pool().begin().await.unwrap();
    sqlx::query("lock table events in exclusive mode")
        .execute(&mut *blocker)
        .await
        .unwrap();

    let shared_views = || {
        let record = w.server.store().read_list_record(w.list).unwrap().unwrap();
        record.views.len()
    };

    // The first save is in Git, but cannot record its event yet; the second must wait for it.
    for (name, version) in [("First", 0), ("Second", 1)] {
        let id = Uuid::new_v4();
        w.abandon(
            Method::PUT,
            &format!("/api/lists/{}/views/shared/{id}", w.list),
            Some(json!({ "view": view(id, name, &[w.status]), "views_version": version })),
        )
        .await;
        assert_eq!(shared_views(), 1, "{name}");
    }

    blocker.commit().await.unwrap();
    w.wait_for_view_events(2).await;
    assert_eq!(shared_views(), 2);
}

#[tokio::test]
async fn an_abandoned_copy_is_still_made() {
    // Index builds in other tests would wait for the transaction held open here.
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let mut copy = view(Uuid::new_v4(), "All items", &[w.status]);
    copy["auto"] = json!(true);
    let db = w.server.records_db();
    let mut blocker = db.test_pool().begin().await.unwrap();
    sqlx::query("select id from lists where id = $1 for update")
        .bind(w.list)
        .execute(&mut *blocker)
        .await
        .unwrap();

    w.abandon(
        Method::PUT,
        &format!("/api/lists/{}/views/personal/{}", w.list, Uuid::new_v4()),
        Some(json!({ "view": copy })),
    )
    .await;
    blocker.commit().await.unwrap();

    for _ in 0..50 {
        if !w.personal().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(w.personal().await.len(), 1);
}

#[tokio::test]
async fn an_abandoned_default_view_change_keeps_the_list_locked_until_it_ends() {
    // Index builds in other tests would wait for the transaction held open here.
    let _exclusive = DATABASE_WIDE.write().await;
    let w = World::new().await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    w.save_shared(view(first, "First", &[w.status]), 0).await;
    w.save_shared(view(second, "Second", &[w.status]), 1).await;
    let db = w.server.records_db();
    let mut blocker = db.test_pool().begin().await.unwrap();
    sqlx::query("lock table events in exclusive mode")
        .execute(&mut *blocker)
        .await
        .unwrap();

    let stored_default = || {
        let record = w.server.store().read_list_record(w.list).unwrap().unwrap();
        (record.default_view, record.views_version)
    };

    // The first change is in Git, but cannot record its event yet; the second must wait for it.
    for (view, version) in [(first, 2), (second, 3)] {
        w.abandon(
            Method::PUT,
            &format!("/api/lists/{}/default-view", w.list),
            Some(json!({ "view": view, "views_version": version })),
        )
        .await;
    }
    assert_eq!(stored_default(), (Some(first), 3));

    // Both changes are recorded, in order, once the events table is free again.
    blocker.commit().await.unwrap();
    w.wait_for_view_events(4).await;
    assert_eq!(stored_default(), (Some(second), 4));
}

#[tokio::test]
async fn publishing_what_is_already_stored_succeeds_without_a_write() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let first = w.save_shared(view(id, "Open", &[w.status]), 0).await["view"].clone();
    let base = fingerprint(&first);
    let mut mine = copy_of(&first);
    mine["page_size"] = json!(50);
    let (status, published) = w.publish(id, &mine, &base).await;
    assert_eq!(status, StatusCode::OK, "{published}");
    let tip = w.server.store().list_tip(w.list).unwrap();

    // The same request again, as after an answer that was lost or reported a failure.
    let (status, again) = w.publish(id, &mine, &base).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, published);
    assert_eq!(w.server.store().list_tip(w.list).unwrap(), tip);

    // Another name, or other settings, is another publish.
    let mut renamed = mine.clone();
    renamed["name"] = json!("Open orders");
    let mut changed = mine;
    changed["page_size"] = json!(100);
    for view in [renamed, changed] {
        let (status, body) = w.publish(id, &view, &base).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "shared_view_changed");
    }
}

#[tokio::test]
async fn a_view_over_the_size_limits_is_refused_but_still_opens() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    w.add("Open", "Acme", "2026-01-01").await;
    let mut large = view(Uuid::new_v4(), "Large", &[w.supplier]);
    large["filters"] = json!([{
        "column": w.supplier,
        "condition": { "op": "contains", "text": "x".repeat(1001) }
    }]);
    let (status, body) = w.put_personal(&w.root, &large, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_view");

    // Stored before the limit: it opens without the filter, which counts as dropped.
    w.server
        .records_db()
        .create_personal_view(
            w.list,
            w.root.id,
            &serde_json::from_value(large.clone()).unwrap(),
        )
        .await
        .unwrap();
    let (status, answer) = w.query(json!({ "view": large["id"] })).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["dropped"], 1);
    assert_eq!(answer["total"], 1);
}

#[tokio::test]
async fn filters_and_lanes_over_the_length_limits_are_refused_but_still_open() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let amount = Uuid::new_v4();
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": amount, "name": "Amount", "description": "", "group": "General",
            "kind": { "kind": "number", "decimals": null, "min": null, "max": null }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(
        &w.server,
        &w.root,
        Method::PUT,
        &format!("/api/types/{}", w.content_type),
        Some(json!({
            "version": 1,
            "fields": [
                field(w.status), field(w.supplier), field(w.order_date), field(w.tags),
                field(amount)
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    w.add("Open", "Acme", "2026-01-01").await;

    let filters = [
        json!({ "column": amount, "condition":
            { "op": "range", "min": "9".repeat(140_000), "max": null } }),
        json!({ "column": amount, "condition":
            { "op": "range", "min": null, "max": format!("0.{}", "1".repeat(11)) } }),
        json!({ "column": w.status, "condition":
            { "op": "any_of", "values": ["x".repeat(1001)] } }),
        json!({ "column": w.supplier, "condition": { "op": "contains", "text": "a\u{0}b" } }),
    ];
    for (index, filter) in filters.iter().enumerate() {
        let (status, body) = w.query(json!({ "filters": [filter] })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{index} {body}");
        assert_eq!(body["error"], "invalid_view");
        let mut large = view(Uuid::new_v4(), &format!("Large {index}"), &[w.supplier]);
        large["filters"] = json!([filter]);
        let (status, body) = w.put_personal(&w.root, &large, None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{index} {body}");
        assert_eq!(body["error"], "invalid_view");
        // The database stores no text with U+0000, so there is no such view to open.
        if index == 3 {
            continue;
        }
        w.store_unchecked(&large).await;
        let (status, answer) = w.query(json!({ "view": large["id"] })).await;
        assert_eq!(status, StatusCode::OK, "{index} {answer}");
        assert_eq!(answer["dropped"], 1);
        assert_eq!(answer["total"], 1);
    }

    let mut lanes = view(Uuid::new_v4(), "Lanes", &[w.supplier]);
    lanes["mode"] = json!("kanban");
    lanes["kanban"] = json!({ "column": w.status, "order": ["x".repeat(1001), "Open"] });
    let (status, body) = w.put_personal(&w.root, &lanes, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "invalid_view");
    w.store_unchecked(&lanes).await;
    let (status, answer) = w.query(json!({ "view": lanes["id"] })).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["total"], 1);
}

#[tokio::test]
async fn deleting_a_shared_view_leaves_its_copies_as_ordinary_views() {
    let _shared = DATABASE_WIDE.read().await;
    let w = World::new().await;
    let id = Uuid::new_v4();
    let shared = w.save_shared(view(id, "Open", &[w.status]), 0).await["view"].clone();
    let (status, copy) = w.put_personal(&w.root, &copy_of(&shared), None).await;
    assert_eq!(status, StatusCode::OK, "{copy}");

    let (status, body) = call(
        &w.server,
        &w.root,
        Method::DELETE,
        &format!("/api/lists/{}/views/shared/{id}?views_version=1", w.list),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let mut expected = view(Uuid::nil(), "Open", &[w.status]);
    expected["id"] = copy["view"]["id"].clone();
    assert_eq!(
        w.views(&w.root).await["personal"],
        json!([{ "view": expected, "version": 2 }])
    );
    // A page still open on the copy cannot bring the link back.
    let (status, body) = w.put_personal(&w.root, &copy["view"], Some(2)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "view": expected, "version": 3 }));
}
