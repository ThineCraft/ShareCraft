//! Type changes that replace a column: the structure run starts a migration instead of dropping
//! and adding, and the list is served with the old column until the switch.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::{Site, TestUser, spawn_server};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

async fn call(
    site: &Site,
    user: &TestUser,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = site.http(Some(user)).request(method, site.url(path));
    if let Some(body) = body {
        request = request.json(&body);
    }
    answer(request.send().await.unwrap()).await
}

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

fn text_kind() -> Value {
    json!({ "kind": "text", "multiline": false, "max_length": 255 })
}

fn number_kind() -> Value {
    json!({ "kind": "number", "decimals": null, "min": null, "max": null })
}

fn field(column: Uuid) -> Value {
    json!({
        "column": column,
        "required": false,
        "hidden": false,
        "default": null,
        "read_only": false,
        "indexed": false,
        "unique": false,
    })
}

async fn new_column(site: &Site, user: &TestUser, id: Uuid, name: &str, kind: Value) {
    let (status, body) = call(
        site,
        user,
        Method::POST,
        "/api/columns",
        Some(json!({
            "id": id,
            "name": name,
            "description": "",
            "group": "General",
            "kind": kind,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn kind_change_from_types_starts_a_migration() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(&server, &root, old, "Amount", text_kind()).await;
    new_column(&server, &root, new, "Amount (number)", number_kind()).await;
    let content_type = Uuid::new_v4();
    let (status, body) = call(
        &server,
        &root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type,
            "name": "Invoice",
            "description": "",
            "parent": null,
            "fields": [field(old)],
            "groups": [],
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, site) = call(
        &server,
        &root,
        Method::POST,
        "/api/sites",
        Some(json!({ "name": "Finance" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    let site = site["id"].as_str().unwrap().to_owned();
    let (status, list) = call(
        &server,
        &root,
        Method::POST,
        &format!("/api/sites/{site}/lists"),
        Some(json!({ "name": "Invoices", "type": content_type, "description": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    let list = Uuid::parse_str(list["id"].as_str().unwrap()).unwrap();
    for amount in ["12", "7.5"] {
        let (status, saved) = call(
            &server,
            &root,
            Method::POST,
            &format!("/api/lists/{list}/items"),
            Some(json!({ "values": { (old.to_string()): amount }, "groups": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
    }

    let (status, changed) = call(
        &server,
        &root,
        Method::PUT,
        &format!("/api/types/{content_type}"),
        Some(json!({
            "version": 1,
            "fields": [field(new)],
            "replaced": [{
                "old": old,
                "new": new,
                // Ignored: the server makes the rule from the two columns' kinds.
                "rule": {
                    "rule": "plain",
                    "from": text_kind(),
                    "to": text_kind(),
                },
                "version": 0,
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        changed["replaced"],
        json!([{
            "old": old,
            "new": new,
            "rule": { "rule": "plain", "from": text_kind(), "to": number_kind() },
            "version": 2,
        }])
    );

    // The list stays readable, and shows the old column where the new one belongs.
    let (status, shown) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/lists/{list}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["structure_pending"], json!(false), "{shown}");
    assert_eq!(
        shown["resolved"]["root"]["fields"][0]["column"]["id"],
        json!(old),
        "{shown}"
    );
    let (status, items) = call(
        &server,
        &root,
        Method::GET,
        &format!("/api/lists/{list}/items"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{items}");

    // One migration is copying, with the rows counted.
    let records_db = server.records_db();
    let pool = records_db.test_pool();
    let rows: Vec<(String, Uuid, Uuid, i64, Value, Value)> = sqlx::query_as(
        "select state, old_id, new_id, total, source, target from list_migrations \
         where list_id = $1",
    )
    .bind(list)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (state, old_id, new_id, total, source, target) = &rows[0];
    assert_eq!(
        (state.as_str(), *old_id, *new_id, *total),
        ("copying", old, new, 2)
    );

    // The new physical column exists; the map still names only the old column.
    let table_no: i32 = sqlx::query_scalar("select table_no from lists where id = $1")
        .bind(list)
        .fetch_one(pool)
        .await
        .unwrap();
    let table = format!("lt_{table_no}");
    assert_eq!(source["table"], json!(table));
    let physical = target["physical"].as_str().unwrap().to_owned();
    assert_ne!(source["physical"], target["physical"]);
    let exists: bool = sqlx::query_scalar(
        "select exists (select 1 from information_schema.columns \
         where table_schema = current_schema() and table_name = $1 and column_name = $2)",
    )
    .bind(&table)
    .bind(&physical)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(exists, "{physical} is missing from {table}");
    let mapped: Vec<Uuid> =
        sqlx::query_scalar("select column_id from list_column_map where list_id = $1")
            .bind(list)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(mapped, vec![old]);
}

/// A base type holding one text column, and a number column outside it.
async fn typed(server: &Site, root: &TestUser) -> (Uuid, Uuid, Uuid) {
    let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
    new_column(server, root, old, "Amount", text_kind()).await;
    new_column(server, root, new, "Amount (number)", number_kind()).await;
    let content_type = Uuid::new_v4();
    let (status, body) = call(
        server,
        root,
        Method::POST,
        "/api/types",
        Some(json!({
            "id": content_type,
            "name": "Invoice",
            "description": "",
            "parent": null,
            "fields": [field(old)],
            "groups": [],
            "changes": [],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    (content_type, old, new)
}

async fn put_type(
    server: &Site,
    root: &TestUser,
    content_type: Uuid,
    version: u32,
    fields: &[Uuid],
    replaced: Value,
) -> (StatusCode, Value) {
    call(
        server,
        root,
        Method::PUT,
        &format!("/api/types/{content_type}"),
        Some(json!({
            "version": version,
            "fields": fields.iter().map(|column| field(*column)).collect::<Vec<_>>(),
            "replaced": replaced,
        })),
    )
    .await
}

#[tokio::test]
async fn replacement_of_an_unknown_column_is_refused() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let (content_type, old, new) = typed(&server, &root).await;

    let (status, body) = put_type(
        &server,
        &root,
        content_type,
        1,
        &[new],
        json!([{ "old": Uuid::new_v4(), "new": new }]),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_structure"))
    );
    let _ = old;
}

#[tokio::test]
async fn replacement_of_a_column_not_in_the_type_is_refused() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let (content_type, old, new) = typed(&server, &root).await;
    let outside = Uuid::new_v4();
    new_column(&server, &root, outside, "Outside", text_kind()).await;

    let (status, body) = put_type(
        &server,
        &root,
        content_type,
        1,
        &[old, new],
        json!([{ "old": outside, "new": new }]),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_structure"))
    );
}

#[tokio::test]
async fn a_new_column_cannot_replace_twice() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let (content_type, old, new) = typed(&server, &root).await;
    let (status, body) = put_type(
        &server,
        &root,
        content_type,
        1,
        &[new],
        json!([{ "old": old, "new": new }]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let other = Uuid::new_v4();
    new_column(&server, &root, other, "Other", text_kind()).await;
    let (status, body) = put_type(&server, &root, content_type, 2, &[new, other], json!([])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = put_type(
        &server,
        &root,
        content_type,
        3,
        &[new],
        json!([{ "old": other, "new": new }]),
    )
    .await;

    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_structure"))
    );
}

#[tokio::test]
async fn replacement_without_a_conversion_is_refused() {
    let server = spawn_server().await;
    let root = server.admin("Root").await;
    let (content_type, old, new) = typed(&server, &root).await;
    let person = Uuid::new_v4();
    new_column(
        &server,
        &root,
        person,
        "Owner",
        json!({ "kind": "person", "multiple": false, "groups": false }),
    )
    .await;
    let (status, body) = put_type(&server, &root, content_type, 1, &[old, person], json!([])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A person cannot become a number.
    let (status, body) = put_type(
        &server,
        &root,
        content_type,
        2,
        &[old, new],
        json!([{ "old": person, "new": new }]),
    )
    .await;

    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("no_conversion"))
    );
}
