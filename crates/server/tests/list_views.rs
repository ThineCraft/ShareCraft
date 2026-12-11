//! Shared and personal list views, and filtered list queries over their generated tables.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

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
